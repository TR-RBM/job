mod messages;
pub use messages::message;

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

pub struct Handle {
    fd: OwnedFd,
    pub pid: i32,
    pub start_ticks: u64,
}

impl Handle {
    pub fn open(pid: i32, expected_ticks: Option<u64>) -> io::Result<Self> {
        let fd = job_sys::process::pidfd(pid)?;
        let stat =
            crate::procs::stat_of(pid).ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))?;
        if expected_ticks.is_some_and(|expected| expected != stat.start_ticks) {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        Ok(Self {
            fd,
            pid,
            start_ticks: stat.start_ticks,
        })
    }

    pub fn adopt(fd: OwnedFd, pid: i32) -> io::Result<Self> {
        let stat =
            crate::procs::stat_of(pid).ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))?;
        Ok(Self {
            fd,
            pid,
            start_ticks: stat.start_ticks,
        })
    }

    pub fn signal(&self, signal: i32) -> io::Result<()> {
        match job_sys::process::signal_pidfd(self.fd.as_raw_fd(), signal) {
            Err(error) if error.raw_os_error() == Some(libc::EPERM) && crate::broker::active() => {
                crate::broker::signal(self.pid, self.start_ticks, signal)
            }
            other => other,
        }
    }

    pub fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.fd.as_raw_fd()
    }

    pub fn alive(&self) -> io::Result<bool> {
        let mut poll = [libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        loop {
            match job_sys::process::poll(&mut poll, 0) {
                Ok(ready) => return Ok(ready == 0),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

pub fn boot_id() -> io::Result<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let id = id.trim();
    if id.is_empty() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    Ok(id.to_owned())
}

pub fn boot_token() -> io::Result<[u8; 16]> {
    u128::from_str_radix(&boot_id()?.replace('-', ""), 16)
        .map(u128::to_be_bytes)
        .map_err(io::Error::other)
}

pub fn missing_boot_identity() -> String {
    message(
        "running legacy Jobs have no boot identity; drain them with the previous version before upgrading",
        &[],
    )
}

pub fn parse_signal(value: &str) -> Result<i32, String> {
    let name = value.strip_prefix("SIG").unwrap_or(value);
    let number = match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "KILL" => libc::SIGKILL,
        "TERM" => libc::SIGTERM,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "STOP" => libc::SIGSTOP,
        "CONT" => libc::SIGCONT,
        "TSTP" => libc::SIGTSTP,
        "WINCH" => libc::SIGWINCH,
        _ => name.parse().map_err(|_| message("invalid signal", &[]))?,
    };
    if (0..=libc::SIGRTMAX()).contains(&number) {
        Ok(number)
    } else {
        Err(message("invalid signal", &[]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn a_handle_detects_exit_and_cannot_signal_a_subsequent_process() {
        let mut child = Command::new("sleep").arg("10").spawn().unwrap();
        let handle = Handle::open(child.id() as i32, None).unwrap();
        assert!(handle.alive().unwrap());
        handle.signal(libc::SIGTERM).unwrap();
        child.wait().unwrap();
        assert!(!handle.alive().unwrap());
        for _ in 0..32 {
            assert!(Command::new("true").status().unwrap().success());
        }
        assert_eq!(
            handle.signal(libc::SIGTERM).unwrap_err().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    fn recovery_refuses_a_different_start_identity() {
        let mut child = Command::new("sleep").arg("10").spawn().unwrap();
        let handle = Handle::open(child.id() as i32, None).unwrap();
        let reopened = Handle::open(handle.pid, Some(handle.start_ticks));
        assert!(reopened.is_ok());
        assert!(Handle::open(handle.pid, Some(handle.start_ticks.wrapping_add(1))).is_err());
        handle.signal(libc::SIGTERM).unwrap();
        child.wait().unwrap();
    }
}
