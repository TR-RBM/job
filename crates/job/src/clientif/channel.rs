use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::route::Carried;
use super::{Lines, Read, message, send};

use crate::daemon::{Claimed, Shared};
use crate::durability::peer::Peer;

fn send_with(stream: &UnixStream, line: &str, descriptor: &OwnedFd) -> io::Result<()> {
    let mut bytes = line.as_bytes().to_vec();
    bytes.push(b'\n');
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    let mut control = vec![0u8; space];
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = space as _;
    unsafe {
        let first = libc::CMSG_FIRSTHDR(&header);
        (*first).cmsg_level = libc::SOL_SOCKET;
        (*first).cmsg_type = libc::SCM_RIGHTS;
        (*first).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
        std::ptr::write_unaligned(
            libc::CMSG_DATA(first).cast::<libc::c_int>(),
            descriptor.as_raw_fd(),
        );
    }
    let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &header, libc::MSG_NOSIGNAL) };
    if sent <= 0 {
        return Err(io::Error::last_os_error());
    }
    (&*stream).write_all(&bytes[sent as usize..])
}

const PUSH_EVERY: Duration = Duration::from_millis(200);
const STATE_EVERY: Duration = Duration::from_secs(2);

fn refusal(id: &serde_json::Number, condition: crate::management::Condition) -> String {
    json!({"re": id, "refused": {"condition": condition.word()}}).to_string()
}

pub fn claim(
    shared: &Arc<Shared>,
    id: &serde_json::Number,
    writer: &UnixStream,
    peer: Option<Peer>,
    mandate: bool,
) -> io::Result<()> {
    use crate::management::Condition;
    let Some(peer) = peer else {
        return (&*writer).write_all(format!("{}\n", refusal(id, Condition::Gone)).as_bytes());
    };
    let bound = crate::durability::peer::bind(writer, peer.pid);
    let checked = bound
        .as_ref()
        .map_err(|_| Condition::Gone)
        .and_then(|_| {
            if mandate {
                return shared.claim_mandate(peer.pid, peer.uid);
            }
            let portal = crate::management::portal().ok_or(Condition::NotPortal)?;
            crate::management::portal_conditions(&crate::management::read(peer.pid), &portal)
                .and_then(|terminal| shared.claim(peer.pid, peer.uid, &terminal))
        })
        .and_then(|claimed| match &bound {
            Ok(bound) => bound
                .still(peer.pid)
                .map(|()| claimed)
                .map_err(|_| Condition::Gone),
            Err(_) => Err(Condition::Gone),
        });
    let claimed = match checked {
        Ok(claimed) => claimed,
        Err(condition) => {
            crate::durability::audit::management(
                Some(peer),
                "",
                "",
                &["claim".to_owned()],
                condition.word(),
            );
            return (&*writer).write_all(format!("{}\n", refusal(id, condition)).as_bytes());
        }
    };
    let (ours, theirs) = UnixStream::pair()?;
    let answer = json!({"re": id, "ok": {
        "person": claimed.person,
        "session": claimed.session,
        "job": claimed.job,
        "mandate": claimed.mandate,
    }})
    .to_string();
    send_with(writer, &answer, &OwnedFd::from(theirs))?;
    crate::durability::audit::management(
        Some(peer),
        &claimed.person,
        &claimed.session,
        &["claim".to_owned()],
        "granted",
    );
    let shared = Arc::clone(shared);
    std::thread::spawn(move || {
        let _ = serve(&shared, ours, peer, &claimed);
    });
    Ok(())
}

fn serve(
    shared: &Arc<Shared>,
    stream: UnixStream,
    peer: Peer,
    claimed: &Claimed,
) -> io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut lines = Lines::over(stream);
    crate::durability::peer::enter(Some(peer));
    crate::service::access::enter(peer.uid);
    crate::management::channels::open(&claimed.label);
    let mut watches = super::watch::Watches::new();
    let served = carry(shared, &mut writer, &mut lines, peer, claimed, &mut watches);
    watches.close(Some((shared, claimed)));
    crate::management::channels::close(&claimed.label);
    shared.session_ended(&claimed.label);
    crate::durability::audit::management(
        Some(peer),
        &claimed.person,
        &claimed.session,
        &["end".to_owned()],
        "closed",
    );
    served
}

fn state_event(state: (usize, Option<u64>)) -> Value {
    json!({"event": "state", "candidate": state.0, "confirm_seconds": state.1})
}

fn waiting(state: (usize, Option<u64>)) -> (usize, bool) {
    (state.0, state.1.is_some())
}

fn pushed(
    shared: &Arc<Shared>,
    writer: &mut UnixStream,
    claimed: &Claimed,
    told: &mut (usize, bool),
    checked: &mut Instant,
) -> io::Result<bool> {
    let mut ended = false;
    for line in crate::management::channels::take(&claimed.label) {
        ended |= line.starts_with(crate::management::channels::ENDED);
        send(writer, &line)?;
    }
    if !ended && checked.elapsed() >= STATE_EVERY {
        *checked = Instant::now();
        let state = shared.session_state(&claimed.label);
        if waiting(state) != *told {
            *told = waiting(state);
            send(writer, &state_event(state).to_string())?;
        }
    }
    Ok(ended)
}

fn carry(
    shared: &Arc<Shared>,
    writer: &mut UnixStream,
    lines: &mut Lines,
    peer: Peer,
    claimed: &Claimed,
    watches: &mut super::watch::Watches,
) -> io::Result<()> {
    let mut told = waiting(shared.session_state(&claimed.label));
    let mut checked = Instant::now();
    let mut active = Instant::now();
    let mut sampler = None;
    loop {
        if pushed(shared, writer, claimed, &mut told, &mut checked)? {
            return Ok(());
        }
        let mut served = super::watch::Served {
            shared,
            uid: claimed.uid,
            mandate: claimed.mandate,
            sampler: &mut sampler,
        };
        watches.tick(&mut served, Some((shared, claimed)), writer)?;
        if claimed.mandate.is_none()
            && let Some(idle) = crate::management::idle()
            && active.elapsed() >= idle
        {
            if claimed.session.starts_with("ssh:") || !crate::auth::verifiable() {
                send(writer, &idle_ended(idle).to_string())?;
                return Ok(());
            }
            if !locked(shared, writer, lines, peer, claimed)? {
                return Ok(());
            }
            active = Instant::now();
            continue;
        }
        let line = match lines.glance(PUSH_EVERY) {
            None => continue,
            Some(Read::Line(line)) => line,
            Some(_) => return Ok(()),
        };
        let mut served = super::watch::Served {
            shared,
            uid: claimed.uid,
            mandate: claimed.mandate,
            sampler: &mut sampler,
        };
        let open = request(
            shared,
            writer,
            lines,
            peer,
            claimed,
            &line,
            watches,
            &mut served,
        )?;
        told = waiting(shared.session_state(&claimed.label));
        active = Instant::now();
        if !open {
            return Ok(());
        }
    }
}

fn idle_ended(idle: Duration) -> Value {
    json!({
        "event": "ended",
        "reason": "idle",
        "message": format!("nothing was asked for {} minutes, so this login ends", idle.as_secs() / 60),
    })
}

#[derive(PartialEq, Eq)]
enum Answer {
    Nothing,
    Written,
    Closed,
}

fn answered(socket: &UnixStream) -> Answer {
    let mut byte = 0u8;
    let peeked = unsafe {
        libc::recv(
            socket.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    match peeked {
        1.. => Answer::Written,
        0 => Answer::Closed,
        _ => Answer::Nothing,
    }
}

fn refused_while_locked(writer: &mut UnixStream, line: &[u8]) -> io::Result<()> {
    let id = serde_json::from_slice::<Value>(line)
        .ok()
        .and_then(|request| request.get("id").cloned())
        .unwrap_or(Value::Null);
    send(
        writer,
        &json!({"re": id, "error": {"message": message("this console is locked; the password of its person unlocks it")}})
            .to_string(),
    )
}

fn locked(
    shared: &Arc<Shared>,
    writer: &mut UnixStream,
    lines: &mut Lines,
    peer: Peer,
    claimed: &Claimed,
) -> io::Result<bool> {
    let lock = |result: &str| {
        crate::durability::audit::management(
            Some(peer),
            &claimed.person,
            &claimed.session,
            &["lock".to_owned()],
            result,
        );
    };
    loop {
        let (ours, theirs) = UnixStream::pair()?;
        send_with(
            writer,
            &json!({"event": "locked"}).to_string(),
            &OwnedFd::from(theirs),
        )?;
        lock("locked");
        loop {
            if let Some(ended) = crate::management::channels::take_ended(&claimed.label) {
                send(writer, &ended)?;
                return Ok(false);
            }
            match answered(&ours) {
                Answer::Written => break,
                Answer::Closed => {
                    lock("closed without a password");
                    return Ok(false);
                }
                Answer::Nothing => {}
            }
            match lines.glance(PUSH_EVERY) {
                None => {}
                Some(Read::Line(line)) => refused_while_locked(writer, &line)?,
                Some(_) => return Ok(false),
            }
        }
        let store = crate::auth::Sessions::store(shared.as_ref());
        if crate::auth::unlock(&store, Some(peer), &claimed.person, &ours).is_ok() {
            send(writer, &json!({"event": "unlocked"}).to_string())?;
            lock("unlocked");
            return Ok(true);
        }
        lock("not unlocked");
    }
}

fn words_of(args: &Map<String, Value>) -> Vec<String> {
    args.get("words")
        .and_then(Value::as_array)
        .map(|words| {
            words
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn request(
    shared: &Arc<Shared>,
    writer: &mut UnixStream,
    lines: &mut Lines,
    peer: Peer,
    claimed: &Claimed,
    line: &[u8],
    watches: &mut super::watch::Watches,
    served: &mut super::watch::Served<'_>,
) -> io::Result<bool> {
    let Ok(Value::Object(request)) = serde_json::from_slice::<Value>(line) else {
        send(
            writer,
            &json!({"error": {"message": message("the line is not a JSON object")}}).to_string(),
        )?;
        return Ok(true);
    };
    let Some(Value::Number(id)) = request.get("id") else {
        send(
            writer,
            &json!({"error": {"message": message("id is missing or not a number")}}).to_string(),
        )?;
        return Ok(true);
    };
    let id = id.clone();
    let empty = Map::new();
    let args = request
        .get("args")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    match request.get("op").and_then(Value::as_str) {
        Some("route") => {
            let words = words_of(args);
            crate::durability::audit::management(
                Some(peer),
                &claimed.person,
                &claimed.session,
                &words,
                "asked",
            );
            let carried =
                super::route::serve(shared, &id, args, lines, writer, claimed.uid, Some(claimed))?;
            let result = match carried {
                Carried::Ended(status) => format!("exit {status}"),
                Carried::Refused => "refused".to_owned(),
                Carried::Gone => "gone".to_owned(),
            };
            crate::durability::audit::management(
                Some(peer),
                &claimed.person,
                &claimed.session,
                &words,
                &result,
            );
            return Ok(!matches!(carried, Carried::Gone));
        }
        Some("watch") => {
            let words = words_of(args);
            crate::durability::audit::management(
                Some(peer),
                &claimed.person,
                &claimed.session,
                &words,
                "view",
            );
            let domain = crate::daemon::management_domains::owner(shared, &words).is_some();
            let line = match id.as_u64() {
                Some(number) => watches.watch(
                    served,
                    domain.then_some((shared.as_ref(), claimed)),
                    number,
                    args,
                ),
                None => json!({"re": id, "error": {"message": message("a watch needs a whole number as its id")}})
                    .to_string(),
            };
            send(writer, &line)?;
        }
        Some("interest") => send(
            writer,
            &watches.interest(
                Some((shared.as_ref(), claimed)),
                id.as_u64().unwrap_or(0),
                args,
            ),
        )?,
        Some("end") => {
            let stopped = args
                .get("of")
                .and_then(Value::as_u64)
                .is_some_and(|of| watches.end(of, Some((shared.as_ref(), claimed))));
            send(
                writer,
                &json!({"re": id, "ok": {"stopped": stopped}}).to_string(),
            )?;
        }
        Some("recall") => {
            let answered = if claimed.mandate.is_some() {
                Err(message(
                    "recall gives a person's own earlier lines; a mandate's session has none",
                ))
            } else {
                super::recall::answer(args, &claimed.person)
            };
            let line = match answered {
                Ok(answer) => json!({"re": id, "ok": answer}).to_string(),
                Err(text) => json!({"re": id, "error": {"message": text}}).to_string(),
            };
            send(writer, &line)?;
        }
        Some(op @ ("grammar" | "names" | "commands")) => {
            let answered = match op {
                "grammar" => super::grammar::answer(shared, args).map(|answer| answer.to_string()),
                "names" => super::names::answer(
                    shared,
                    args,
                    None,
                    Some(&claimed.label),
                    &super::names::claimed(claimed),
                ),
                _ => super::table::answer(args).map(|answer| answer.to_string()),
            };
            let line = match answered {
                Ok(answer) => format!("{{\"re\":{id},\"ok\":{answer}}}"),
                Err(text) => json!({"re": id, "error": {"message": text}}).to_string(),
            };
            send(writer, &line)?;
        }
        _ => send(
            writer,
            &json!({"re": id, "error": {"message": message("the management channel answers route, watch, interest, end, recall, grammar, names and commands")}})
                .to_string(),
        )?,
    }
    Ok(true)
}
