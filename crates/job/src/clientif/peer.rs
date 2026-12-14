use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Lines, message, send};

use crate::daemon::Shared;

const WAIT: Duration = Duration::from_secs(5);

fn error(id: &serde_json::Number, text: String) -> String {
    json!({"re": id, "error": {"message": text}}).to_string()
}

pub(super) fn received(stream: &UnixStream) -> io::Result<Option<OwnedFd>> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    let mut control = vec![0u8; space];
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = space as _;
    let got = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut header, libc::MSG_CMSG_CLOEXEC) };
    if got < 0 {
        return Err(io::Error::last_os_error());
    }
    if got == 0 {
        return Ok(None);
    }
    let mut descriptor = None;
    unsafe {
        let mut entry = libc::CMSG_FIRSTHDR(&header);
        while !entry.is_null() {
            if (*entry).cmsg_level == libc::SOL_SOCKET && (*entry).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(entry).cast::<libc::c_int>();
                let count = ((*entry).cmsg_len as usize - libc::CMSG_LEN(0) as usize)
                    / std::mem::size_of::<libc::c_int>();
                for index in 0..count {
                    let fd = OwnedFd::from_raw_fd(std::ptr::read_unaligned(data.add(index)));
                    if descriptor.is_none() {
                        descriptor = Some(fd);
                    }
                }
            }
            entry = libc::CMSG_NXTHDR(&header, entry);
        }
    }
    Ok(descriptor)
}

fn unix_stream(fd: &OwnedFd) -> bool {
    let mut value: libc::c_int = 0;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let domain = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_DOMAIN,
            (&mut value as *mut libc::c_int).cast(),
            &mut length,
        )
    } == 0
        && value == libc::AF_UNIX;
    let mut kind: libc::c_int = 0;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let stream = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut kind as *mut libc::c_int).cast(),
            &mut length,
        )
    } == 0
        && kind == libc::SOCK_STREAM;
    domain && stream
}

pub(super) fn caller_service(shared: &Shared) -> Option<crate::daemon::JobFacts> {
    crate::durability::peer::current()
        .and_then(|peer| std::fs::read_to_string(format!("/proc/{}/cgroup", peer.pid)).ok())
        .and_then(|cgroup| shared.job_of_cgroup(&cgroup))
        .and_then(|id| shared.job_facts(id))
        .filter(|facts| facts.queue.as_deref() == Some(crate::services::QUEUE))
}

fn caller_is_a_service(shared: &Shared) -> bool {
    crate::durability::peer::current()
        .and_then(|peer| std::fs::read_to_string(format!("/proc/{}/cgroup", peer.pid)).ok())
        .and_then(|cgroup| shared.job_of_cgroup(&cgroup))
        .and_then(|id| shared.job_facts(id))
        .is_some_and(|facts| facts.queue.as_deref() == Some(crate::services::QUEUE))
}

fn mandate_of(shared: &Shared, management: Option<&String>) -> Value {
    let Some(id) = management
        .and_then(|value| value.strip_prefix("mandate:"))
        .and_then(|id| id.parse::<u64>().ok())
    else {
        return Value::Null;
    };
    match shared.mandate(id) {
        Some((mandate, current)) => json!({
            "id": mandate.id,
            "scope": mandate.scope,
            "actions": mandate.actions,
            "until_ms": mandate.until_ms,
            "current": current,
        }),
        None => json!({"id": id, "current": false}),
    }
}

pub fn with_user(mut value: Value) -> Value {
    let user = value["uid"]
        .as_u64()
        .and_then(|uid| u32::try_from(uid).ok())
        .and_then(crate::users::name_of);
    if let (Some(user), Some(fields)) = (user, value.as_object_mut()) {
        fields.insert("user".to_owned(), json!(user));
    }
    value
}

pub fn facts(shared: &Shared, stream: &UnixStream) -> Result<Value, String> {
    let peer = crate::durability::peer::of(stream)
        .ok_or_else(|| message("the socket names no peer; pass a connected Unix stream socket"))?;
    let bound = crate::durability::peer::bind(stream, peer.pid)?;
    let cgroup = std::fs::read_to_string(format!("/proc/{}/cgroup", peer.pid))
        .map_err(|error| format!("process {}: {error}", peer.pid))?;
    bound.still(peer.pid)?;
    let Some(job) = shared.job_of_cgroup(&cgroup) else {
        return Ok(with_user(
            json!({"pid": peer.pid, "uid": peer.uid, "job": null}),
        ));
    };
    let Some(facts) = shared.job_facts(job) else {
        return Ok(with_user(
            json!({"pid": peer.pid, "uid": peer.uid, "job": null}),
        ));
    };
    let carried = facts.labels.get(crate::management::CARRIED_LABEL);
    let management = facts.labels.get(crate::management::MANAGEMENT_LABEL);
    Ok(with_user(json!({
        "pid": peer.pid,
        "uid": peer.uid,
        "job": job,
        "queue": facts.queue,
        "carried": carried,
        "management": management,
        "mandate": mandate_of(shared, management),
    })))
}

pub fn serve(
    shared: &Arc<Shared>,
    id: &serde_json::Number,
    lines: &mut Lines,
    writer: &mut UnixStream,
) -> io::Result<()> {
    if !caller_is_a_service(shared) {
        return send(
            writer,
            &error(
                id,
                message("peer is answered only to a service of this machine"),
            ),
        );
    }
    if !lines.reader.buffer().is_empty() || !lines.waiting.is_empty() || !lines.partial.is_empty() {
        return send(
            writer,
            &error(
                id,
                message("send nothing after peer until it asks for the descriptor"),
            ),
        );
    }
    send(
        writer,
        &json!({"re": id, "ready": "descriptor"}).to_string(),
    )?;
    let stream = lines.reader.get_ref();
    stream.set_read_timeout(Some(WAIT))?;
    let descriptor = match received(stream) {
        Ok(Some(descriptor)) => descriptor,
        Ok(None) => {
            return send(
                writer,
                &error(
                    id,
                    message(
                        "no descriptor came with the next byte; send one byte with the socket attached (SCM_RIGHTS)",
                    ),
                ),
            );
        }
        Err(failure) => {
            return send(
                writer,
                &error(
                    id,
                    message("no descriptor came within 5 s: {failure}")
                        .replace("{failure}", &failure.to_string()),
                ),
            );
        }
    };
    if !unix_stream(&descriptor) {
        return send(
            writer,
            &error(
                id,
                message(
                    "the descriptor is not a Unix stream socket; peer names only the process at the other end of one",
                ),
            ),
        );
    }
    let connection = UnixStream::from(descriptor);
    match facts(shared, &connection) {
        Ok(peer) => send(writer, &json!({"re": id, "ok": peer}).to_string()),
        Err(text) => send(writer, &error(id, text)),
    }
}
