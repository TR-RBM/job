use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::Shared;
use crate::clientif::scoped::{self, Grant};
use crate::integrations::{Integration, Kind, message};

const SO_PEERPIDFD: libc::c_int = 77;
const GREETING_BYTES: u64 = 65536;
const GREETING_WAIT: Duration = Duration::from_secs(10);
const HEARTBEAT: Duration = Duration::from_secs(5);
const CONNECTIONS: usize = 4;
const VERSION: u64 = 1;
const REFUSALS_PER_MINUTE: u32 = 20;
const LINE_BYTES_IN: u64 = 4_194_304;
const LINE_BYTES_OUT: usize = 16_777_216;
const WRITE_WAIT: Duration = Duration::from_secs(10);
const BATCH: usize = 16;

struct Live {
    stream: UnixStream,
    guard: bool,
}

struct Listening {
    path: PathBuf,
    listener: Option<UnixListener>,
    shared: Arc<Shared>,
    opened_parent: Option<u32>,
}

static LISTENING: Mutex<Option<Listening>> = Mutex::new(None);
static LIVE: Mutex<BTreeMap<u64, Vec<(u64, Live)>>> = Mutex::new(BTreeMap::new());
static NEXT: Mutex<u64> = Mutex::new(0);
static REFUSALS: Mutex<(u64, u32)> = Mutex::new((0, 0));

pub fn path_beside(socket: &Path) -> PathBuf {
    socket.with_file_name("integrations.sock")
}

pub(super) fn prepare(shared: &Arc<Shared>, main_socket: &Path) {
    *LISTENING.lock().unwrap_or_else(|p| p.into_inner()) = Some(Listening {
        path: path_beside(main_socket),
        listener: None,
        shared: Arc::clone(shared),
        opened_parent: None,
    });
    settle(shared);
}

pub(super) fn settle(shared: &Shared) {
    let (wanted, state_root) = {
        let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        (
            daemon.level != crate::service::level::Level::OnDemand
                && daemon.integrations.has_external(),
            daemon.store.root.clone(),
        )
    };
    let mut listening = LISTENING.lock().unwrap_or_else(|p| p.into_inner());
    let Some(state) = listening.as_mut() else {
        return;
    };
    match (&state.listener, wanted) {
        (None, true) => match open(&state.path) {
            Ok(listener) => {
                state.opened_parent = open_parent(&state.path, &state_root);
                if let Ok(accepting) = listener.try_clone() {
                    let shared = Arc::clone(&state.shared);
                    std::thread::spawn(move || {
                        crate::service::access::enter_service();
                        accept(&shared, accepting);
                    });
                }
                state.listener = Some(listener);
            }
            Err(error) => crate::service::log::info(&format!(
                "job daemon: {}",
                crate::integrations::messages::with(
                    "cannot listen on {path}: {error}",
                    &[
                        ("path", state.path.display().to_string()),
                        ("error", error.to_string()),
                    ],
                )
            )),
        },
        (Some(listener), false) => {
            unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
            let _ = std::fs::remove_file(&state.path);
            state.listener = None;
            if let (Some(mode), Some(parent)) = (state.opened_parent.take(), state.path.parent()) {
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(mode));
            }
        }
        _ => {}
    }
}

pub(super) fn close_integration(id: u64) {
    let mut live = LIVE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(connections) = live.remove(&id) {
        for (_, connection) in connections {
            let _ = connection.stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

pub fn connected(id: u64) -> bool {
    LIVE.lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&id)
        .is_some_and(|connections| !connections.is_empty())
}

fn open_parent(path: &Path, state_root: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let parent = path.parent()?;
    if parent == state_root {
        crate::service::log::info(&format!(
            "job daemon: {}",
            crate::integrations::messages::with(
                "{path} lies in the private state directory, which only the service's user can enter; an integration under another user reaches it only with a runtime directory apart from it (JOB_RUNTIME_DIR, XDG_RUNTIME_DIR or the system service)",
                &[("path", path.display().to_string())],
            )
        ));
        return None;
    }
    let meta = std::fs::metadata(parent).ok()?;
    let mode = meta.mode() & 0o7777;
    if meta.uid() != unsafe { libc::geteuid() } || mode & 0o011 == 0o011 {
        return None;
    }
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(mode | 0o011)).ok()?;
    Some(mode)
}

fn open(path: &Path) -> std::io::Result<UnixListener> {
    if path.exists() {
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(std::io::Error::new(
                    ErrorKind::AddrInUse,
                    message("another service listens on this socket"),
                ));
            }
            Err(_) => std::fs::remove_file(path)?,
        }
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    Ok(listener)
}

fn accept(shared: &Arc<Shared>, listener: UnixListener) {
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let shared = Arc::clone(shared);
                std::thread::spawn(move || {
                    crate::service::access::enter_service();
                    serve(&shared, stream);
                });
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
}

pub(super) struct Peer {
    pub(super) uid: u32,
    pub(super) pid: i32,
    pidfd: Option<OwnedFd>,
    pub(super) inode: Option<u64>,
}

fn peer(stream: &UnixStream) -> Option<Peer> {
    let found = crate::durability::peer::of(stream)?;
    let mut fd: libc::c_int = -1;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_PEERPIDFD,
            (&mut fd as *mut libc::c_int).cast(),
            &mut length,
        )
    };
    let pidfd = (result == 0 && fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) });
    let inode = pidfd.as_ref().and_then(|pidfd| {
        let mut status: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::fstat(pidfd.as_raw_fd(), &mut status) } == 0).then_some(status.st_ino)
    });
    Some(Peer {
        uid: found.uid,
        pid: found.pid,
        pidfd,
        inode,
    })
}

fn refuse(stream: &mut UnixStream, text: &str, why: &str, peer: Option<&Peer>) {
    let _ = writeln!(stream, "{}", json!({"error": {"message": text}}));
    let now = crate::shim::now_ms() / 60_000;
    let mut refusals = REFUSALS.lock().unwrap_or_else(|p| p.into_inner());
    if refusals.0 != now {
        *refusals = (now, 0);
    }
    refusals.1 += 1;
    if refusals.1 <= REFUSALS_PER_MINUTE {
        crate::service::log::info(&format!(
            "job daemon: integration connection refused: {why} (uid {}, pid {}, pidfd inode {})",
            peer.map_or(-1, |peer| peer.uid as i64),
            peer.map_or(0, |peer| peer.pid),
            peer.and_then(|peer| peer.inode)
                .map_or("unknown".to_owned(), |inode| inode.to_string())
        ));
    }
}

struct Greeting {
    name: String,
    credential: Option<String>,
    guard: bool,
    client: Option<String>,
}

fn greeting(line: &str) -> Result<Greeting, String> {
    let unread = || message("the greeting is not readable");
    let value: Value = serde_json::from_str(line).map_err(|_| unread())?;
    let hello = value.get("hello").ok_or_else(unread)?;
    let min = hello
        .pointer("/versions/min")
        .and_then(Value::as_u64)
        .ok_or_else(unread)?;
    let max = hello
        .pointer("/versions/max")
        .and_then(Value::as_u64)
        .ok_or_else(unread)?;
    if min > VERSION || max < VERSION || min > max {
        return Err(message(
            "this service speaks version 1 of the integration interface only",
        ));
    }
    let name = hello
        .pointer("/integration/name")
        .and_then(Value::as_str)
        .ok_or_else(unread)?
        .to_owned();
    let credential = hello
        .pointer("/integration/credential")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let guard = match hello.get("role") {
        None | Some(Value::Null) => false,
        Some(Value::String(role)) if role == "guard" => true,
        Some(_) => return Err(message("the only role is guard")),
    };
    let client = hello
        .get("client")
        .and_then(Value::as_str)
        .filter(|name| name.len() <= 128)
        .map(str::to_owned);
    Ok(Greeting {
        name,
        credential,
        guard,
        client,
    })
}

fn admitted(integration: &Integration, peer: &Peer, greeting: &Greeting) -> bool {
    let Kind::External { uid, .. } = &integration.kind;
    integration.enabled
        && *uid == peer.uid
        && greeting
            .credential
            .as_deref()
            .is_some_and(|credential| integration.admits(credential))
}

fn register(id: u64, stream: &UnixStream, guard: bool) -> Result<u64, String> {
    let mut live = LIVE.lock().unwrap_or_else(|p| p.into_inner());
    let connections = live.entry(id).or_default();
    if connections.len() >= CONNECTIONS {
        return Err(message(
            "this integration has as many connections open as it may",
        ));
    }
    if guard && connections.iter().any(|(_, connection)| connection.guard) {
        return Err(message(
            "another connection of this integration holds the role guard",
        ));
    }
    let mut next = NEXT.lock().unwrap_or_else(|p| p.into_inner());
    *next += 1;
    let stream = stream.try_clone().map_err(|error| error.to_string())?;
    connections.push((*next, Live { stream, guard }));
    Ok(*next)
}

fn unregister(id: u64, number: u64) {
    let mut live = LIVE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(connections) = live.get_mut(&id) {
        connections.retain(|(known, _)| *known != number);
        if connections.is_empty() {
            live.remove(&id);
        }
    }
}

fn serve(shared: &Arc<Shared>, mut stream: UnixStream) {
    let Some(peer) = peer(&stream) else {
        refuse(
            &mut stream,
            &message("not admitted"),
            "no peer credentials",
            None,
        );
        return;
    };
    let _ = stream.set_read_timeout(Some(GREETING_WAIT));
    let _ = stream.set_write_timeout(Some(WRITE_WAIT));
    let Ok(reading) = stream.try_clone() else {
        return;
    };
    let mut bytes = greeting_bytes(&stream).unwrap_or_default();
    let mut line = std::str::from_utf8(&bytes)
        .map(str::to_owned)
        .unwrap_or_default();
    bytes
        .iter_mut()
        .for_each(|byte| unsafe { std::ptr::write_volatile(byte, 0) });
    if !line.ends_with('\n') {
        wipe(&mut line);
        refuse(
            &mut stream,
            &message("the greeting is not readable"),
            "no greeting",
            Some(&peer),
        );
        return;
    }
    let parsed = greeting(line.trim_end());
    wipe(&mut line);
    let mut greeting = match parsed {
        Ok(greeting) => greeting,
        Err(text) => {
            refuse(&mut stream, &text, "unreadable greeting", Some(&peer));
            return;
        }
    };
    let admission = {
        let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let found = daemon
            .integrations
            .integrations
            .values()
            .find(|integration| integration.name == greeting.name)
            .filter(|integration| admitted(integration, &peer, &greeting));
        if let Some(credential) = greeting.credential.as_mut() {
            wipe(credential);
        }
        greeting.credential = None;
        found.map(|integration| {
            (
                hello(&daemon, integration, &peer, greeting.guard),
                integration.id,
                register(integration.id, &stream, greeting.guard),
            )
        })
    };
    let Some((answer, id, registered)) = admission else {
        refuse(
            &mut stream,
            &message("not admitted"),
            "not admitted",
            Some(&peer),
        );
        return;
    };
    let number = match registered {
        Ok(number) => number,
        Err(text) => {
            refuse(
                &mut stream,
                &text,
                "connection limit or role taken",
                Some(&peer),
            );
            return;
        }
    };
    crate::service::log::info(&format!(
        "job daemon: integration {} connected{} (uid {}, pidfd inode {}, client {})",
        greeting.name,
        if greeting.guard {
            " with the role guard"
        } else {
            ""
        },
        peer.uid,
        peer.inode
            .map_or("unknown".to_owned(), |inode| inode.to_string()),
        greeting.client.as_deref().unwrap_or("unnamed"),
    ));
    let _ = stream.set_read_timeout(None);
    let reader = BufReader::new(reading);
    if send(&mut stream, &answer) {
        converse(shared, &mut stream, reader, &peer, id, greeting.guard);
    }
    unregister(id, number);
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

fn hello(daemon: &super::Daemon, integration: &Integration, peer: &Peer, guard: bool) -> String {
    let view = daemon.integration_view(integration);
    let mut hello = json!({
        "version": VERSION,
        "versions": {"min": VERSION, "max": VERSION},
        "job_version": crate::daemon::version(),
        "capabilities": ["alive", "subscribe", "jobs", "job", "tree", "processes", "decide", "open", "files", "environment", "act"],
        "now_ms": crate::shim::now_ms(),
        "started_ms": crate::operations::health::start(),
        "integration": {
            "id": view.id,
            "name": view.name,
            "kind": view.kind,
            "bounded_by_identity": view.bounded_by_identity,
        },
        "bindings": view.bindings.iter().map(|binding| json!({
            "id": binding.id,
            "scope": {"id": binding.scope_id, "kind": binding.scope_kind, "path": binding.scope_path},
            "rights": binding.rights,
        })).collect::<Vec<_>>(),
        "peer": {"uid": peer.uid, "pid": peer.pid, "pidfd_inode": peer.inode},
        "limits": {
            "line_bytes_in": LINE_BYTES_IN,
            "line_bytes_out": LINE_BYTES_OUT,
            "connections": CONNECTIONS,
            "heartbeat_ms": HEARTBEAT.as_millis() as u64,
        },
    });
    if guard {
        hello["role"] = json!("guard");
    }
    json!({"hello": hello}).to_string()
}

fn peer_ended(peer: &Peer) -> bool {
    let Some(pidfd) = &peer.pidfd else {
        return false;
    };
    let mut poll = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut poll, 1, 0) == 1 && poll.revents & libc::POLLIN != 0 }
}

const PUMP: Duration = Duration::from_millis(200);

fn grants_of(shared: &Shared, id: u64) -> Option<Vec<Grant>> {
    let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
    daemon
        .integrations
        .integrations
        .get(&id)
        .filter(|integration| integration.enabled)
        .map(|integration| {
            integration
                .bindings
                .values()
                .map(|binding| Grant {
                    scope: binding.scope,
                    rights: binding.rights.clone(),
                })
                .collect()
        })
}

fn greeting_bytes(stream: &UnixStream) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(GREETING_BYTES as usize);
    let mut one = [0u8; 1];
    let mut reading = stream;
    while (bytes.len() as u64) < GREETING_BYTES {
        if reading.read(&mut one)? == 0 {
            break;
        }
        bytes.push(one[0]);
        if one[0] == b'\n' {
            break;
        }
    }
    Ok(bytes)
}

fn wipe(text: &mut String) {
    let mut bytes = std::mem::take(text).into_bytes();
    bytes
        .iter_mut()
        .for_each(|byte| unsafe { std::ptr::write_volatile(byte, 0) });
}

fn send(stream: &mut UnixStream, line: &str) -> bool {
    writeln!(stream, "{line}").is_ok()
}

fn send_with(stream: &mut UnixStream, line: &str, descriptor: Option<&OwnedFd>) -> bool {
    let Some(descriptor) = descriptor else {
        return send(stream, line);
    };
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
        return false;
    }
    stream.write_all(&bytes[sent as usize..]).is_ok()
}

fn respond(
    shared: &Arc<Shared>,
    id: u64,
    peer: &Peer,
    guard: bool,
    line: &str,
    subscription: &mut Option<scoped::Subscription>,
) -> (String, Option<OwnedFd>) {
    let request = serde_json::from_str::<Value>(line)
        .ok()
        .filter(|request| request.get("op").and_then(Value::as_str) == Some("open"));
    let number = request
        .as_ref()
        .and_then(|request| request.get("id"))
        .and_then(Value::as_u64);
    let (Some(request), Some(number)) = (request, number) else {
        return (answer(shared, id, peer, guard, line, subscription), None);
    };
    let failed = |text: String| json!({"re": number, "error": {"message": text}}).to_string();
    let Some(grants) = grants_of(shared, id) else {
        return (
            failed(message("this integration is disabled or removed")),
            None,
        );
    };
    let args = match request.get("args") {
        None => serde_json::Map::new(),
        Some(Value::Object(args)) => args.clone(),
        Some(_) => return (failed(message("args is not an object")), None),
    };
    match super::integrations_files::open_answer(shared, id, peer, &args, &grants) {
        Ok((answer, descriptor)) => (format!("{{\"re\":{number},\"ok\":{answer}}}"), descriptor),
        Err(text) => (failed(text), None),
    }
}

enum Incoming {
    Line(String),
    TooLong,
}

fn read_lines(mut reader: BufReader<UnixStream>, lines: std::sync::mpsc::SyncSender<Incoming>) {
    loop {
        let mut bytes = Vec::new();
        let read = (&mut reader)
            .take(LINE_BYTES_IN + 1)
            .read_until(b'\n', &mut bytes);
        let incoming = match read {
            Ok(0) | Err(_) => return,
            Ok(_) if bytes.ends_with(b"\n") => {
                Incoming::Line(String::from_utf8_lossy(&bytes).into_owned())
            }
            Ok(_) if bytes.len() as u64 > LINE_BYTES_IN => Incoming::TooLong,
            Ok(_) => return,
        };
        let last = matches!(incoming, Incoming::TooLong);
        if lines.send(incoming).is_err() || last {
            return;
        }
    }
}

fn is_decide(incoming: &Incoming) -> bool {
    let Incoming::Line(line) = incoming else {
        return false;
    };
    serde_json::from_str::<Value>(line)
        .ok()
        .is_some_and(|request| request.get("op").and_then(Value::as_str) == Some("decide"))
}

fn bounded_push(line: String) -> String {
    if line.len() > LINE_BYTES_OUT {
        json!({"push": "resync", "reason": "too_large"}).to_string()
    } else {
        line
    }
}

fn converse(
    shared: &Arc<Shared>,
    stream: &mut UnixStream,
    reader: BufReader<UnixStream>,
    peer: &Peer,
    id: u64,
    guard: bool,
) {
    let (sender, lines) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || read_lines(reader, sender));
    let mut quiet_since = Instant::now();
    let mut subscription: Option<scoped::Subscription> = None;
    let mut guarding = guard.then(Guarding::default);
    loop {
        if peer_ended(peer) {
            return;
        }
        let mut batch = Vec::new();
        match lines.recv_timeout(PUMP) {
            Ok(incoming) => {
                batch.push(incoming);
                while batch.len() < BATCH {
                    match lines.try_recv() {
                        Ok(incoming) => batch.push(incoming),
                        Err(_) => break,
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if guard {
            batch.sort_by_cached_key(|incoming| !is_decide(incoming));
        }
        for incoming in batch {
            let Incoming::Line(line) = incoming else {
                let refused = json!({"error": {"message": message("a request line is longer than line_bytes_in")}});
                let _ = send(stream, &refused.to_string());
                return;
            };
            quiet_since = Instant::now();
            let (answer, descriptor) =
                respond(shared, id, peer, guard, line.trim_end(), &mut subscription);
            if !send_with(stream, &answer, descriptor.as_ref()) {
                return;
            }
        }
        if let Some(guarding) = guarding.as_mut() {
            for pushed in guard_pushes(shared, id, guarding) {
                if !send(stream, &bounded_push(pushed)) {
                    return;
                }
                quiet_since = Instant::now();
            }
        }
        if let Some(open) = subscription.as_mut() {
            let Some(grants) = grants_of(shared, id) else {
                return;
            };
            let pumped = open.pump(shared, &grants);
            let ended = pumped.is_err();
            let lines = pumped
                .unwrap_or_else(|()| vec![json!({"push": "resync", "reason": "slow"}).to_string()]);
            for pushed in lines {
                if !send(stream, &bounded_push(pushed)) {
                    return;
                }
                quiet_since = Instant::now();
            }
            if ended {
                subscription = None;
            }
        }
        if quiet_since.elapsed() >= HEARTBEAT {
            let beat = json!({"push": "heartbeat", "now_ms": crate::shim::now_ms()});
            if !send(stream, &beat.to_string()) {
                return;
            }
            quiet_since = Instant::now();
        }
    }
}

fn answer(
    shared: &Arc<Shared>,
    id: u64,
    peer: &Peer,
    guard: bool,
    line: &str,
    subscription: &mut Option<scoped::Subscription>,
) -> String {
    let Ok(request) = serde_json::from_str::<Value>(line) else {
        return json!({"error": {"message": message("the request is not readable")}}).to_string();
    };
    let Some(number) = request.get("id").and_then(Value::as_u64) else {
        return json!({"error": {"message": message("a request needs an id that is a number")}})
            .to_string();
    };
    let Some(grants) = grants_of(shared, id) else {
        return json!({"re": number, "error": {"message": message("this integration is disabled or removed")}})
            .to_string();
    };
    let empty = serde_json::Map::new();
    let args = match request.get("args") {
        None => &empty,
        Some(Value::Object(args)) => args,
        Some(_) => {
            return json!({"re": number, "error": {"message": message("args is not an object")}})
                .to_string();
        }
    };
    let result = match request.get("op").and_then(Value::as_str) {
        Some("alive") => Ok("{}".to_owned()),
        Some("decide") if guard => decide(shared, id, peer, args),
        Some("decide") => Err(message(
            "decide is answered only on the connection with the role guard",
        )),
        Some("subscribe") if subscription.is_some() => Err(message(
            "this connection has a subscription already; a connection carries one",
        )),
        Some("subscribe") => {
            crate::daemon::caught_up(shared);
            scoped::subscribe(shared, args, &grants).map(|(answer, started)| {
                *subscription = Some(started);
                answer
            })
        }
        Some("jobs") => {
            crate::daemon::caught_up(shared);
            scoped::jobs_answer(shared, args, &grants)
        }
        Some("job") => scoped::job_answer(shared, args, &grants),
        Some("tree") => {
            crate::daemon::caught_up(shared);
            scoped::tree_answer(shared, &grants)
        }
        Some("processes") => scoped::processes_answer(shared, args, &grants),
        Some("act") => act(shared, id, peer, args),
        Some("files") => super::integrations_files::files_answer(shared, id, peer, args, &grants),
        Some("environment") => super::integrations_files::environment_answer(shared, args, &grants),
        Some(op) => Err(crate::integrations::messages::with(
            "there is no request `{op}` in this version of the integration interface",
            &[("op", op.chars().take(64).collect())],
        )),
        None => Err(message("a request needs an op")),
    };
    match result {
        Ok(answer) if answer.len() + 32 > LINE_BYTES_OUT => json!({"re": number, "error": {"message": message("the answer is longer than line_bytes_out; narrow the request")}}).to_string(),
        Ok(answer) => format!("{{\"re\":{number},\"ok\":{answer}}}"),
        Err(text) => json!({"re": number, "error": {"message": text}}).to_string(),
    }
}

pub fn peer_pidfd_supported() -> bool {
    let Ok((one, _other)) = UnixStream::pair() else {
        return false;
    };
    peer(&one).is_some_and(|peer| peer.pidfd.is_some())
}

const FINDING_SUMMARY: usize = 512;
const FINDING_EVIDENCE: usize = 256;

#[derive(Default)]
struct Guarding {
    sent: BTreeMap<String, (u64, String)>,
}

fn guard_pushes(shared: &Shared, id: u64, guarding: &mut Guarding) -> Vec<String> {
    use crate::integrations::guard::Outcome;
    let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
    let Some(integration) = daemon
        .integrations
        .integrations
        .get(&id)
        .filter(|integration| integration.enabled)
    else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let mut open: BTreeMap<String, (u64, String)> = BTreeMap::new();
    for (number, binding) in &integration.bindings {
        if binding.guard.is_none() {
            continue;
        }
        let spec = binding
            .rights
            .contains(&crate::integrations::Right::ReadSpec);
        let mut candidates: Vec<(&crate::model::Job, &crate::integrations::guard::Entry)> = daemon
            .jobs
            .values()
            .filter(|job| job.state == crate::model::State::Queued)
            .flat_map(|job| {
                job.guard
                    .iter()
                    .filter(|entry| {
                        entry.integration == id
                            && entry.binding == *number
                            && entry.open()
                            && entry.asked()
                    })
                    .map(move |entry| (job, entry))
            })
            .collect();
        candidates.sort_by_key(|(job, entry)| (entry.created_ms, job.id));
        for (job, entry) in candidates {
            let reason = if entry.outcome == Outcome::Held {
                "held"
            } else {
                "pending"
            };
            open.insert(entry.request.clone(), (job.id, reason.to_owned()));
            if guarding.sent.contains_key(&entry.request) {
                continue;
            }
            let mut line = json!({
                "push": "guard_request",
                "request": entry.request,
                "binding": entry.name,
                "job": job.id,
                "attempt": job.attempt,
                "queue": job.queue_id.map(|queue| daemon.objects.path(queue)),
                "asked_ms": entry.asked_ms,
                "deadline_ms": entry.deadline_ms(),
                "remote": job.spec.declared.on,
            });
            if entry.outcome == Outcome::Held {
                line["held"] = json!(true);
            }
            if spec {
                line["spec"] = json!({
                    "argv": job.spec.argv,
                    "cwd": job.spec.cwd,
                    "writable": writable_places(job),
                });
                if line.to_string().len() > LINE_BYTES_OUT {
                    if let Some(fields) = line.as_object_mut() {
                        fields.remove("spec");
                    }
                    line["spec_omitted"] = json!(true);
                }
            }
            lines.push(line.to_string());
            guarding
                .sent
                .insert(entry.request.clone(), (job.id, entry.name.clone()));
        }
    }
    let gone: Vec<String> = guarding
        .sent
        .keys()
        .filter(|request| !open.contains_key(*request))
        .cloned()
        .collect();
    for request in gone {
        let Some((job_id, name)) = guarding.sent.remove(&request) else {
            continue;
        };
        let reason = withdrawn_reason(&daemon, job_id, &request);
        lines.push(
            json!({"push": "guard_withdrawn", "request": request, "binding": name, "job": job_id, "reason": reason})
                .to_string(),
        );
    }
    lines
}

fn refused_action(reason: &str, text: String) -> serde_json::Value {
    json!({"outcome": "refused", "reason": reason, "message": text})
}

fn act(
    shared: &Arc<Shared>,
    id: u64,
    peer: &Peer,
    args: &serde_json::Map<String, Value>,
) -> Result<String, String> {
    use crate::integrations::actions::{self, Done, Kind, Mark};
    use crate::integrations::{Right, messages::with};
    let request = args
        .get("request")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty() && text.len() <= actions::MOST_REQUEST)
        .ok_or_else(|| {
            message("act needs `request`, an ID of the integration's own of at most 128 bytes")
        })?
        .to_owned();
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| message("act needs `action`"))?
        .to_owned();
    let job_id = args
        .get("job")
        .and_then(Value::as_u64)
        .ok_or_else(|| message("act needs `job`"))?;
    let attempt = args
        .get("attempt")
        .and_then(Value::as_u64)
        .ok_or_else(|| message("act needs `attempt`, the attempt the action concerns"))?;
    let finding = match args.get("finding") {
        None | Some(Value::Null) => None,
        Some(Value::Object(finding)) => Some(crate::integrations::guard::Finding {
            summary: bounded(finding.get("summary"), FINDING_SUMMARY)?.unwrap_or_default(),
            evidence: bounded(finding.get("evidence"), FINDING_EVIDENCE)?,
        }),
        Some(_) => return Err(message("finding is an object with summary and evidence")),
    };
    let text = match args.get("text") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.len() <= actions::MOST_REPORT => Some(text.clone()),
        Some(_) => return Err(message("a report's text is at most 1024 bytes")),
    };
    let right = match action.as_str() {
        "cancel" => Right::ActCancel,
        "suspend" | "continue" => Right::ActSuspend,
        "hold" | "lift" => Right::ActHold,
        "report" => Right::ActReport,
        "network-off" | "block-output" | "move-file" | "signal" => {
            return Ok(refused_action(
                "unsupported",
                with(
                    "this version of job does not carry out `{action}` for integrations",
                    &[("action", action.clone())],
                ),
            )
            .to_string());
        }
        other => {
            return Err(with(
                "there is no action `{action}`; the actions are cancel, suspend, continue, hold, lift and report",
                &[("action", other.chars().take(64).collect())],
            ));
        }
    };
    let now = crate::shim::now_ms();
    let finish = |root: &Path, answer: Value| -> Result<String, String> {
        actions::remember(
            root,
            id,
            &Done {
                request: request.clone(),
                at_ms: now,
                answer: answer.clone(),
            },
        )
        .map_err(|error| error.to_string())?;
        Ok(answer.to_string())
    };
    let journal = |binding: &str, outcome: &str, reason: Option<&str>| {
        crate::durability::audit::integration_read(
            Some(crate::durability::peer::Peer {
                uid: peer.uid,
                pid: peer.pid,
            }),
            "integration-action",
            &format!("{job_id}"),
            json!({
                "integration": id,
                "binding": binding,
                "request": request,
                "action": action,
                "attempt": attempt,
                "outcome": outcome,
                "reason": reason,
                "finding": finding,
                "pidfd_inode": peer.inode,
            }),
        )
        .map_err(|error| error.to_string())
    };
    let mut daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
    let root = daemon.store.root.clone();
    if let Some(done) = actions::index(&root, id, now).remove(&request) {
        return Ok(done.answer.to_string());
    }
    let Some(job) = daemon.jobs.get(&job_id) else {
        drop(daemon);
        return finish(
            &root,
            refused_action(
                "out_of_scope",
                message("that Job is outside the scope of this integration"),
            ),
        );
    };
    let chain = job
        .queue_id
        .map(|queue| daemon.objects.ancestors(queue))
        .unwrap_or_default();
    let Some(integration) = daemon
        .integrations
        .integrations
        .get(&id)
        .filter(|integration| integration.enabled)
    else {
        drop(daemon);
        return Err(message("this integration is disabled or removed"));
    };
    let visible = integration.bindings.values().any(|binding| {
        chain.contains(&binding.scope) && binding.rights.contains(&Right::ReadLifecycle)
    });
    let granting = integration
        .bindings
        .values()
        .find(|binding| chain.contains(&binding.scope) && binding.rights.contains(&right))
        .map(|binding| integration.binding_name(binding.number));
    let Some(binding) = granting else {
        drop(daemon);
        let (reason, text) = if visible {
            (
                "not_granted",
                with(
                    "no binding of this integration grants {right} on this Job's Queue",
                    &[("right", right.name().to_owned())],
                ),
            )
        } else {
            (
                "out_of_scope",
                message("that Job is outside the scope of this integration"),
            )
        };
        return finish(&root, refused_action(reason, text));
    };
    if job.attempt != attempt {
        let current = job.attempt;
        drop(daemon);
        let _ = journal(&binding, "refused", Some("stale_attempt"));
        return finish(
            &root,
            refused_action(
                "stale_attempt",
                with(
                    "the Job is at attempt {current}",
                    &[("current", current.to_string())],
                ),
            ),
        );
    }
    let state = job.state.clone();
    let applies = match action.as_str() {
        "cancel" => !state.terminal(),
        "suspend" => state == crate::model::State::Running,
        "continue" => state == crate::model::State::Suspended,
        "hold" | "lift" => matches!(
            state,
            crate::model::State::Queued | crate::model::State::Held
        ),
        _ => true,
    };
    if !applies {
        drop(daemon);
        let _ = journal(&binding, "refused", Some("wrong_state"));
        return finish(
            &root,
            refused_action(
                "wrong_state",
                with(
                    "`{action}` does not apply to a Job that is {state}",
                    &[
                        ("action", action.clone()),
                        ("state", format!("{state:?}").to_lowercase()),
                    ],
                ),
            ),
        );
    }
    match action.as_str() {
        "hold" | "report" | "lift" => {
            let kind = if action == "report" {
                Kind::Report
            } else {
                Kind::Hold
            };
            let Some(job) = daemon.jobs.get_mut(&job_id) else {
                return Err(message("that Job ended meanwhile"));
            };
            let before = job.marks.clone();
            if action == "lift" {
                let mut lifted = false;
                for mark in job.marks.iter_mut().filter(|mark| {
                    mark.kind == Kind::Hold
                        && mark.integration == id
                        && mark.attempt == attempt
                        && mark.lifted.is_none()
                }) {
                    mark.lifted = Some(crate::integrations::guard::Override {
                        uid: peer.uid,
                        ms: now,
                    });
                    lifted = true;
                }
                if !lifted {
                    drop(daemon);
                    return finish(
                        &root,
                        refused_action(
                            "wrong_state",
                            message("this integration holds no attempt of that Job"),
                        ),
                    );
                }
            } else {
                job.marks.push(Mark {
                    kind,
                    integration: id,
                    binding: binding.clone(),
                    request: request.clone(),
                    attempt,
                    at_ms: now,
                    text: text.clone(),
                    finding: finding.clone(),
                    lifted: None,
                });
            }
            let state = &mut *daemon;
            let saved = match state.jobs.get(&job_id) {
                Some(job) => state.store.save_job(job),
                None => Ok(()),
            };
            if let Err(error) = saved
                .map_err(|error| error.to_string())
                .and_then(|()| journal(&binding, "accepted", None))
            {
                if let Some(job) = state.jobs.get_mut(&job_id) {
                    job.marks = before;
                    let _ = state.store.save_job(job);
                }
                return Err(error);
            }
            if action == "lift" {
                daemon.admit(now);
            }
            drop(daemon);
            shared.changed.notify_all();
            finish(
                &root,
                json!({"outcome": "accepted", "action": action, "job": job_id, "attempt": attempt, "binding": binding}),
            )
        }
        _ => {
            drop(daemon);
            journal(&binding, "intent", None)?;
            let call = match action.as_str() {
                "cancel" => crate::model::Request::Cancel {
                    id: job_id,
                    session: format!("integration:{binding}"),
                },
                frozen => crate::model::Request::Freeze {
                    target: crate::freezer::Target::Job { id: job_id },
                    recursive: false,
                    frozen: frozen == "suspend",
                    timeout_ms: 10_000,
                },
            };
            let answer = match super::respond(shared, call) {
                crate::model::Response::Error { message } => {
                    let _ = journal(&binding, "refused", Some("wrong_state"));
                    refused_action("wrong_state", message)
                }
                _ => {
                    journal(&binding, "accepted", None)?;
                    json!({"outcome": "accepted", "action": action, "job": job_id, "attempt": attempt, "binding": binding})
                }
            };
            finish(&root, answer)
        }
    }
}

fn writable_places(job: &crate::model::Job) -> Option<Vec<String>> {
    job.spec.declared.confine.then(|| {
        let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
        let cwd = &job.spec.cwd;
        let mut places = crate::confine::default_places(
            cwd,
            &home,
            &crate::confine::tree_of(cwd),
            &crate::estimate::repository_of(cwd),
        );
        places.extend(
            job.spec
                .declared
                .allow_write
                .iter()
                .map(|path| cwd.join(path)),
        );
        places
            .iter()
            .map(|path| path.display().to_string())
            .collect()
    })
}

fn withdrawn_reason(daemon: &super::Daemon, job_id: u64, request: &str) -> &'static str {
    use crate::integrations::guard::Outcome;
    let Some(job) = daemon.jobs.get(&job_id) else {
        return "ended";
    };
    match &job.state {
        crate::model::State::Queued | crate::model::State::Held => {}
        state if state.terminal() => return "ended",
        _ => return "started",
    }
    match job.guard.iter().find(|entry| entry.request == request) {
        Some(entry) if entry.overridden.is_some() => "released",
        Some(entry) if entry.outcome == Outcome::Withdrawn => match entry.reason.as_deref() {
            Some("edited") => "edited",
            _ => "moved_out_of_scope",
        },
        Some(entry)
            if !matches!(
                entry.outcome,
                Outcome::Pending | Outcome::Held | Outcome::Degraded
            ) =>
        {
            "decided"
        }
        None => "edited",
        _ => "unbound",
    }
}

fn bounded(value: Option<&Value>, most: usize) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.len() <= most => Ok(Some(text.clone())),
        Some(_) => Err(crate::integrations::messages::with(
            "a finding's summary is text of at most 512 bytes and its evidence text of at most 256",
            &[],
        )),
    }
}

fn decide(
    shared: &Arc<Shared>,
    id: u64,
    peer: &Peer,
    args: &serde_json::Map<String, Value>,
) -> Result<String, String> {
    use crate::integrations::guard::{Finding, Outcome};
    let request = args
        .get("request")
        .and_then(Value::as_str)
        .ok_or_else(|| message("decide needs `request`"))?
        .to_owned();
    let outcome = match (
        args.get("answer").and_then(Value::as_str),
        args.get("on_deny").and_then(Value::as_str),
    ) {
        (Some("allow"), None) => Outcome::Allowed,
        (Some("deny"), Some("refuse")) => Outcome::Refused,
        (Some("deny"), Some("hold")) => Outcome::Held,
        _ => {
            return Err(message(
                "decide answers allow, or deny with on_deny refuse or hold",
            ));
        }
    };
    let finding = match args.get("finding") {
        None | Some(Value::Null) => None,
        Some(Value::Object(finding)) => Some(Finding {
            summary: bounded(finding.get("summary"), FINDING_SUMMARY)?.unwrap_or_default(),
            evidence: bounded(finding.get("evidence"), FINDING_EVIDENCE)?,
        }),
        Some(_) => return Err(message("finding is an object with summary and evidence")),
    };
    let now = crate::shim::now_ms();
    let mut daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
    let found = daemon.jobs.values().find_map(|job| {
        (job.state == crate::model::State::Queued)
            .then(|| {
                job.guard
                    .iter()
                    .position(|entry| {
                        entry.request == request && entry.integration == id && entry.open()
                    })
                    .map(|index| (job.id, index))
            })
            .flatten()
    });
    let still_guard = |daemon: &super::Daemon, binding: u64| {
        daemon
            .integrations
            .integrations
            .get(&id)
            .and_then(|integration| integration.bindings.get(&binding))
            .is_some_and(|binding| binding.guard.is_some())
    };
    let Some((job_id, index)) = found.filter(|(job_id, index)| {
        daemon
            .jobs
            .get(job_id)
            .and_then(|job| job.guard.get(*index))
            .is_some_and(|entry| still_guard(&daemon, entry.binding))
    }) else {
        return Ok(json!({"request": request, "outcome": "stale"}).to_string());
    };
    let before;
    let (name, line) = {
        let Some(job) = daemon.jobs.get_mut(&job_id) else {
            return Ok(json!({"request": request, "outcome": "stale"}).to_string());
        };
        let entry = &mut job.guard[index];
        before = Some(entry.clone());
        entry.journalled = false;
        entry.outcome = outcome;
        entry.decided_ms = Some(now);
        entry.finding = finding.clone();
        entry.overdue = false;
        let name = entry.name.clone();
        let line = match &finding {
            Some(finding) => crate::integrations::messages::with(
                "refused by guard {name}: {summary}",
                &[("name", name.clone()), ("summary", finding.summary.clone())],
            ),
            None => crate::integrations::messages::with(
                "refused by guard {name}",
                &[("name", name.clone())],
            ),
        };
        (name, line)
    };
    let restore = |daemon: &mut super::Daemon, save: bool| {
        if let (Some(job), Some(old)) = (daemon.jobs.get_mut(&job_id), before.clone()) {
            job.guard[index] = old;
            if save {
                let _ = daemon.store.save_job(job);
            }
        }
    };
    let saved = match daemon.jobs.get(&job_id) {
        Some(job) => daemon.store.save_job(job),
        None => Ok(()),
    };
    if let Err(error) = saved {
        restore(&mut daemon, false);
        return Err(error.to_string());
    }
    let journalled = crate::durability::audit::guard_decision(
        Some(crate::durability::peer::Peer {
            uid: peer.uid,
            pid: peer.pid,
        }),
        &format!("{job_id}"),
        json!({
            "integration": id,
            "binding": name,
            "request": request,
            "outcome": outcome,
            "pidfd_inode": peer.inode,
        }),
    );
    if let Err(error) = journalled {
        restore(&mut daemon, true);
        return Err(error.to_string());
    }
    let state = &mut *daemon;
    if let Some(job) = state.jobs.get_mut(&job_id) {
        job.guard[index].journalled = true;
        let _ = state.store.save_job(job);
    }
    if outcome == Outcome::Refused {
        daemon.end_unstarted(job_id, crate::model::StopKind::GuardRefused, line, now);
    }
    daemon.admit(now);
    drop(daemon);
    shared.changed.notify_all();
    Ok(json!({"request": request, "outcome": "accepted"}).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn place(name: &str) -> PathBuf {
        let place =
            std::env::temp_dir().join(format!("job-open-parent-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&place);
        std::fs::create_dir_all(&place).unwrap();
        std::fs::set_permissions(&place, std::fs::Permissions::from_mode(0o700)).unwrap();
        place
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o7777
    }

    #[test]
    fn a_runtime_directory_becomes_searchable_while_the_socket_is_open() {
        let runtime = place("runtime");
        let opened = open_parent(
            &runtime.join("integrations.sock"),
            Path::new("/nonexistent-state"),
        );
        assert_eq!(opened, Some(0o700));
        assert_eq!(mode(&runtime), 0o711);
        let _ = std::fs::remove_dir_all(&runtime);
    }

    #[test]
    fn the_state_directory_is_never_opened() {
        let state = place("state");
        assert_eq!(open_parent(&state.join("integrations.sock"), &state), None);
        assert_eq!(mode(&state), 0o700);
        let _ = std::fs::remove_dir_all(&state);
    }
}
