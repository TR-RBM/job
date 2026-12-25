pub mod deliver;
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

    /// Children that are killed and reaped when the test ends, also when it fails.
    struct Sleepers(Vec<std::process::Child>);

    impl Sleepers {
        fn start(count: usize) -> Self {
            Sleepers(
                (0..count)
                    .map(|_| Command::new("sleep").arg("10").spawn().unwrap())
                    .collect(),
            )
        }

        fn stat(&self, index: usize) -> crate::procs::Stat {
            crate::procs::stat_of(self.0[index].id() as i32).unwrap()
        }
    }

    impl Drop for Sleepers {
        fn drop(&mut self) {
            for child in &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn own_cgroup() -> std::path::PathBuf {
        let text = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        let own = text
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .unwrap();
        std::path::Path::new("/sys/fs/cgroup").join(own.trim().trim_start_matches('/'))
    }

    #[test]
    fn a_refused_process_does_not_keep_the_signal_from_the_others() {
        let init_uid = std::fs::read_to_string("/proc/1/status")
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix("Uid:"))
                    .and_then(|uids| uids.split_whitespace().next())
                    .and_then(|uid| uid.parse::<u32>().ok())
            });
        if job_sys::ids::euid() == 0 || init_uid != Some(0) {
            return;
        }
        let sleepers = Sleepers::start(1);
        let init = crate::procs::stat_of(1).unwrap();
        let delivery = deliver::to_processes(&[init, sleepers.stat(0)], None, libc::SIGCONT);
        assert_eq!(delivery.refused, vec![1]);
        assert_eq!(delivery.delivered, 1);
        assert!(delivery.failed.is_empty());
        let refused = deliver::to_processes(&[init], None, libc::SIGCONT);
        assert_eq!(refused.settled(true).unwrap(), 0);
        let probe = deliver::to_processes(&[init], None, 0);
        assert_eq!(probe.delivered, 1);
        assert!(probe.refused.is_empty());
        let refused = deliver::to_processes(&[init], None, libc::SIGCONT);
        assert_eq!(
            refused.settled(false).unwrap_err().raw_os_error(),
            Some(libc::EPERM)
        );
    }

    #[test]
    fn a_refusal_is_logged_only_where_the_cgroup_ends_it_and_not_for_kill_or_probe() {
        let refused = |signal, by_cgroup| deliver::Delivery {
            refused: vec![1],
            signal,
            by_cgroup,
            ..deliver::Delivery::default()
        };
        assert!(refused(libc::SIGTERM, true).refusal().is_some());
        assert!(refused(libc::SIGTERM, false).refusal().is_none());
        assert!(refused(libc::SIGKILL, true).refusal().is_none());
        assert!(refused(0, true).refusal().is_none());
    }

    #[test]
    fn a_process_forked_during_the_walk_is_signalled_by_the_next_walk() {
        let sleepers = Sleepers::start(2);
        let (first, forked) = (sleepers.stat(0), sleepers.stat(1));
        let mut walks = 0;
        let delivery = deliver::until_settled(
            || {
                walks += 1;
                if walks == 1 {
                    vec![first]
                } else {
                    vec![first, forked]
                }
            },
            None,
            0,
        );
        assert_eq!(delivery.delivered, 2);
        assert_eq!(walks, 3);
    }

    #[test]
    fn a_process_outside_the_named_cgroup_is_not_signalled() {
        let sleepers = Sleepers::start(1);
        let own = own_cgroup();
        let pid = sleepers.0[0].id() as i32;
        assert!(deliver::within(pid, &own));
        assert!(deliver::within(pid, own.parent().unwrap()));
        assert!(!deliver::within(pid, &own.join("below")));
        let inside = deliver::to_processes(&[sleepers.stat(0)], Some(&own), 0);
        assert_eq!(inside.delivered, 1);
        let outside = deliver::to_processes(&[sleepers.stat(0)], Some(&own.join("below")), 0);
        assert_eq!(outside.delivered, 0);
        assert!(outside.refused.is_empty() && outside.failed.is_empty());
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
