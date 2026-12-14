use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static LOCK: Mutex<()> = Mutex::new(());

static DESCRIPTOR: OnceLock<Option<RawFd>> = OnceLock::new();

pub const REQUEST_BYTES: usize = 2 * libc::PATH_MAX as usize + 64;

fn held(fd: RawFd) -> Option<RawFd> {
    (fd >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0).then_some(fd)
}

pub fn adopt() {
    let named = std::env::var("JOB_BROKER_FD").ok();
    if named.is_some() {
        unsafe { std::env::remove_var("JOB_BROKER_FD") };
    }
    let fd = named.and_then(|text| text.parse().ok()).and_then(held);
    let _ = DESCRIPTOR.set(fd);
}

fn descriptor() -> Option<RawFd> {
    DESCRIPTOR.get().copied().flatten()
}

pub fn active() -> bool {
    descriptor().is_some()
}

fn exchange(text: &str, fds: &[RawFd]) -> io::Result<(String, Option<OwnedFd>)> {
    if text.len() > REQUEST_BYTES {
        return Err(io::Error::other(format!(
            "a broker request of {} bytes is longer than the {REQUEST_BYTES} the broker reads",
            text.len()
        )));
    }
    let socket = descriptor().ok_or_else(|| io::Error::other("no broker"))?;
    let _held = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut vector = libc::iovec {
        iov_base: text.as_ptr() as *mut libc::c_void,
        iov_len: text.len(),
    };
    let mut control = [0u8; 64];
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut vector;
    message.msg_iovlen = 1;
    if !fds.is_empty() {
        let bytes = std::mem::size_of_val(fds) as u32;
        unsafe {
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = libc::CMSG_SPACE(bytes) as usize;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(bytes) as usize;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr(),
                libc::CMSG_DATA(header).cast::<RawFd>(),
                fds.len(),
            );
        }
    }
    if unsafe { libc::sendmsg(socket, &message, libc::MSG_NOSIGNAL) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = [0u8; 4096];
    let mut answer_vector = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    let mut answer_control = [0u8; 64];
    let mut answer: libc::msghdr = unsafe { std::mem::zeroed() };
    answer.msg_iov = &mut answer_vector;
    answer.msg_iovlen = 1;
    answer.msg_control = answer_control.as_mut_ptr().cast();
    answer.msg_controllen = answer_control.len();
    let got = unsafe { libc::recvmsg(socket, &mut answer, libc::MSG_CMSG_CLOEXEC) };
    if got <= 0 {
        return Err(io::Error::other("the broker did not answer"));
    }
    let mut received = None;
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&answer);
        if !header.is_null()
            && (*header).cmsg_level == libc::SOL_SOCKET
            && (*header).cmsg_type == libc::SCM_RIGHTS
        {
            let fd = std::ptr::read_unaligned(libc::CMSG_DATA(header).cast::<RawFd>());
            received = Some(OwnedFd::from_raw_fd(fd));
        }
    }
    if answer.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::other("the broker's answer was cut"));
    }
    let text = String::from_utf8_lossy(&buffer[..got as usize]).into_owned();
    match text.strip_prefix("error ") {
        Some(message) => Err(io::Error::other(format!("the broker refused: {message}"))),
        None => Ok((text, received)),
    }
}

pub fn spawn(
    id: u64,
    cgroup: Option<&Path>,
    terminal: Option<&Path>,
    gate: &impl AsRawFd,
    errors: &impl AsRawFd,
    record: &impl AsRawFd,
) -> io::Result<(i32, OwnedFd)> {
    let path =
        |path: Option<&Path>| path.map_or_else(|| "-".to_owned(), |p| p.display().to_string());
    let group = crate::service::access::supervisor_arguments()
        .get(1)
        .cloned()
        .unwrap_or_else(|| "-".to_owned());
    let request = format!("spawn {id} {} {} {group}", path(cgroup), path(terminal));
    let (text, pidfd) = exchange(
        &request,
        &[gate.as_raw_fd(), errors.as_raw_fd(), record.as_raw_fd()],
    )?;
    let pid = text
        .strip_prefix("ok ")
        .and_then(|pid| pid.trim().parse().ok())
        .ok_or_else(|| io::Error::other(format!("the broker answered {text}")))?;
    let pidfd = pidfd.ok_or_else(|| io::Error::other("the broker sent no pidfd"))?;
    Ok((pid, pidfd))
}

pub fn signal(pid: i32, start_ticks: u64, signal: i32) -> io::Result<()> {
    exchange(&format!("signal {pid} {start_ticks} {signal}"), &[]).map(|_| ())
}

pub fn remove_runtime(uid: u32) -> io::Result<()> {
    exchange(&format!("runtime-remove {uid}"), &[]).map(|_| ())
}

pub fn authenticate(
    mode: &str,
    user: &str,
    values: &[String],
    secret: &impl AsRawFd,
    verdict: &impl AsRawFd,
) -> io::Result<i32> {
    let mut request = format!("auth {mode} {user}");
    for value in values {
        request.push(' ');
        request.push_str(value);
    }
    let (text, _) = exchange(&request, &[secret.as_raw_fd(), verdict.as_raw_fd()])?;
    text.strip_prefix("ok ")
        .and_then(|pid| pid.trim().parse().ok())
        .ok_or_else(|| io::Error::other(format!("the broker answered {text}")))
}

pub fn open_as(uid: u32, base: Option<&OwnedFd>, path: &Path, flags: i32) -> io::Result<OwnedFd> {
    use std::os::unix::ffi::OsStrExt;
    let hex: String = path
        .as_os_str()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let fds: Vec<RawFd> = base.map(AsRawFd::as_raw_fd).into_iter().collect();
    let (text, fd) = exchange(&format!("open-as {uid} {flags:x} {hex}"), &fds)?;
    match (text.trim(), fd) {
        ("ok", Some(fd)) => Ok(fd),
        _ => Err(io::Error::other(format!("the broker answered {text}"))),
    }
}

fn unhex(word: &str) -> Option<Vec<u8>> {
    if word == "-" || !word.len().is_multiple_of(2) {
        return None;
    }
    (0..word.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(word.get(at..at + 2)?, 16).ok())
        .collect()
}

pub fn portal(pid: i32, start_ticks: u64) -> io::Result<[Option<Vec<u8>>; 6]> {
    let (text, _) = exchange(&format!("portal {pid} {start_ticks}"), &[])?;
    let words: Vec<&str> = text
        .trim()
        .strip_prefix("ok ")
        .ok_or_else(|| io::Error::other(format!("the broker answered {text}")))?
        .split(' ')
        .collect();
    let [exe, status, stat, zero, one, two] = words.as_slice() else {
        return Err(io::Error::other(format!("the broker answered {text}")));
    };
    Ok([exe, status, stat, zero, one, two].map(|word| unhex(word)))
}

pub fn join_cgroup(pid: i32, start_ticks: u64, cgroup: &Path) -> io::Result<()> {
    exchange(
        &format!("cgroup-join {pid} {start_ticks} {}", cgroup.display()),
        &[],
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_broker_socket_is_held_with_close_on_exec() {
        let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        assert!(fd >= 0);
        let kept = held(fd);
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        unsafe { libc::close(fd) };
        assert_eq!(kept, Some(fd));
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        assert_eq!(held(-1), None);
    }

    #[test]
    fn a_request_longer_than_the_broker_reads_is_refused_before_it_is_sent() {
        let long = "a".repeat(REQUEST_BYTES + 1);
        let refused = exchange(&long, &[]);
        assert!(refused.is_err_and(|error| error.to_string().contains("is longer than")));
    }
}
