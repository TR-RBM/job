use std::io;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static LOCK: Mutex<()> = Mutex::new(());

static DESCRIPTOR: OnceLock<Option<OwnedFd>> = OnceLock::new();

pub const REQUEST_BYTES: usize = 2 * libc::PATH_MAX as usize + 64;

fn held(fd: RawFd) -> Option<OwnedFd> {
    if fd < 0 {
        return None;
    }
    // SAFETY: fcntl with F_SETFD takes a plain flag argument; an fd that is not open only makes it fail.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return None;
    }
    // SAFETY: job-broker handed this open descriptor to the process through JOB_BROKER_FD, and adopt takes it once, so nothing else owns it.
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn adopt() {
    let named = std::env::var("JOB_BROKER_FD").ok();
    if named.is_some() {
        // SAFETY: main calls adopt first, before any thread is spawned, so nothing reads the environment at the same time.
        unsafe { std::env::remove_var("JOB_BROKER_FD") };
    }
    let fd = named.and_then(|text| text.parse().ok()).and_then(held);
    let _ = DESCRIPTOR.set(fd);
}

fn descriptor() -> Option<BorrowedFd<'static>> {
    DESCRIPTOR.get()?.as_ref().map(AsFd::as_fd)
}

pub fn active() -> bool {
    descriptor().is_some()
}

fn exchange(text: &str, fds: &[BorrowedFd<'_>]) -> io::Result<(String, Option<OwnedFd>)> {
    if text.len() > REQUEST_BYTES {
        return Err(io::Error::other(format!(
            "a broker request of {} bytes is longer than the {REQUEST_BYTES} the broker reads",
            text.len()
        )));
    }
    let socket = descriptor().ok_or_else(|| io::Error::other("no broker"))?;
    let _held = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    job_sys::socket::send(socket, text.as_bytes(), fds)?;
    let mut buffer = [0u8; 4096];
    let (got, received) = job_sys::socket::receive(socket, &mut buffer, 1)
        .map_err(|error| io::Error::other(format!("the broker's answer: {error}")))?;
    if got == 0 {
        return Err(io::Error::other("the broker did not answer"));
    }
    let received = received.into_iter().next();
    let text = String::from_utf8_lossy(&buffer[..got]).into_owned();
    match text.strip_prefix("error ") {
        Some(message) => Err(io::Error::other(format!("the broker refused: {message}"))),
        None => Ok((text, received)),
    }
}

pub fn spawn(
    id: u64,
    cgroup: Option<&Path>,
    terminal: Option<&Path>,
    gate: &impl AsFd,
    errors: &impl AsFd,
    record: &impl AsFd,
) -> io::Result<(i32, OwnedFd)> {
    let path =
        |path: Option<&Path>| path.map_or_else(|| "-".to_owned(), |p| p.display().to_string());
    let group = crate::service::access::supervisor_arguments()
        .get(1)
        .cloned()
        .unwrap_or_else(|| "-".to_owned());
    let request = format!("spawn {id} {} {} {group}", path(cgroup), path(terminal));
    let (text, pidfd) = exchange(&request, &[gate.as_fd(), errors.as_fd(), record.as_fd()])?;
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
    secret: &impl AsFd,
    verdict: &impl AsFd,
) -> io::Result<i32> {
    let mut request = format!("auth {mode} {user}");
    for value in values {
        request.push(' ');
        request.push_str(value);
    }
    let (text, _) = exchange(&request, &[secret.as_fd(), verdict.as_fd()])?;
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
    let fds: Vec<BorrowedFd<'_>> = base.map(AsFd::as_fd).into_iter().collect();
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
        use std::os::fd::{AsRawFd, IntoRawFd};
        let fd = std::fs::File::open("/dev/null").unwrap().into_raw_fd();
        let kept = held(fd).unwrap();
        assert_eq!(kept.as_raw_fd(), fd);
        // SAFETY: kept owns the open descriptor fd, and F_GETFD takes no argument.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        assert!(held(-1).is_none());
    }

    #[test]
    fn a_request_longer_than_the_broker_reads_is_refused_before_it_is_sent() {
        let long = "a".repeat(REQUEST_BYTES + 1);
        let refused = exchange(&long, &[]);
        assert!(refused.is_err_and(|error| error.to_string().contains("is longer than")));
    }
}
