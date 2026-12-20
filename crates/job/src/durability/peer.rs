use std::cell::Cell;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    pub uid: u32,
    pub pid: i32,
}

thread_local! {
    static CURRENT: Cell<Option<Peer>> = const { Cell::new(None) };
}

pub fn of(stream: &UnixStream) -> Option<Peer> {
    let credentials = job_sys::socket::peer(stream.as_fd()).ok()?;
    Some(Peer {
        uid: credentials.uid,
        pid: credentials.pid,
    })
}

fn pidfd(stream: &UnixStream) -> Option<OwnedFd> {
    job_sys::socket::peer_pidfd(stream.as_fd()).ok()
}

fn pid_of(pidfd: &OwnedFd) -> Option<i32> {
    std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("Pid:"))?
        .trim()
        .parse()
        .ok()
}

fn alive(pidfd: &OwnedFd) -> bool {
    match job_sys::process::signal_pidfd(pidfd.as_raw_fd(), 0) {
        Ok(()) => true,
        Err(error) => error.raw_os_error() == Some(libc::EPERM),
    }
}

pub struct Bound(OwnedFd);

pub fn bind(stream: &UnixStream, pid: i32) -> Result<Bound, String> {
    if pid <= 0 {
        return Err(
            "the caller is not visible in the service's pid namespace, so it cannot be held"
                .to_owned(),
        );
    }
    let pidfd = pidfd(stream).ok_or_else(|| {
        format!("process {pid} cannot be held by a pidfd; the kernel must offer SO_PEERPIDFD")
    })?;
    if pid_of(&pidfd) != Some(pid) || !alive(&pidfd) {
        return Err(format!("process {pid} ended before its request was read"));
    }
    Ok(Bound(pidfd))
}

impl Bound {
    pub fn still(&self, pid: i32) -> Result<(), String> {
        if pid_of(&self.0) == Some(pid) && alive(&self.0) {
            Ok(())
        } else {
            Err(format!(
                "process {pid} ended while its request was checked; its number may belong to another process now"
            ))
        }
    }
}

pub fn enter(peer: Option<Peer>) {
    CURRENT.with(|current| current.set(peer));
}

pub fn current() -> Option<Peer> {
    CURRENT.with(Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_peer_is_bound_to_its_process() {
        let (one, _other) = UnixStream::pair().unwrap();
        let own = std::process::id() as i32;
        let bound = bind(&one, own).unwrap();
        assert!(bound.still(own).is_ok());
    }

    #[test]
    fn a_live_process_of_another_user_counts_as_alive() {
        let pidfd = job_sys::process::pidfd(1).unwrap();
        if job_sys::ids::euid() != 0 {
            assert!(alive(&pidfd));
        }
    }

    #[test]
    fn a_peer_the_service_cannot_see_is_refused_as_such() {
        let (one, _other) = UnixStream::pair().unwrap();
        let refused = bind(&one, 0).err().unwrap_or_default();
        assert!(
            refused.contains("not visible in the service's pid namespace"),
            "{refused}"
        );
    }

    #[test]
    fn a_peer_of_another_number_is_not_bound() {
        let (one, _other) = UnixStream::pair().unwrap();
        assert!(bind(&one, std::process::id() as i32 + 1).is_err());
    }

    #[test]
    fn a_peer_that_ended_is_not_bound() {
        let directory = std::env::temp_dir().join(format!("job-peer-{}", std::process::id()));
        let _ = std::fs::remove_file(&directory);
        let listener = std::os::unix::net::UnixListener::bind(&directory).unwrap();
        // SAFETY: glibc keeps its allocator usable in a forked child, and the child only connects and exits, taking no other lock.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let connected = UnixStream::connect(&directory).is_ok();
            job_sys::process::exit_now(i32::from(!connected));
        }
        let (stream, _) = listener.accept().unwrap();
        let _ = job_sys::process::wait(pid, 0);
        let _ = std::fs::remove_file(&directory);
        assert!(bind(&stream, pid).is_err());
    }
}
