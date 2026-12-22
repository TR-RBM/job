use std::io;
use std::mem::MaybeUninit;

fn checked(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn kill(pid: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: kill takes two numbers and touches no memory of this process.
    checked(unsafe { libc::kill(pid, signal) })
}

pub fn exit_now(code: libc::c_int) -> ! {
    // SAFETY: _exit takes a number and ends the process without running destructors or exit handlers.
    unsafe { libc::_exit(code) }
}

pub fn unblock_signals() -> io::Result<()> {
    let mut none = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: none is room for one sigset_t, which sigemptyset fills.
    checked(unsafe { libc::sigemptyset(none.as_mut_ptr()) })?;
    // SAFETY: sigemptyset returned 0, so it filled none.
    let none = unsafe { none.assume_init() };
    // SAFETY: none is a filled signal set, and a null old set asks for nothing back.
    checked(unsafe { libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut()) })
}

pub fn become_user(uid: libc::uid_t, gid: libc::gid_t, groups: &[libc::gid_t]) -> io::Result<()> {
    // SAFETY: groups is a slice of groups.len() ids that lives until the call returns.
    checked(unsafe { libc::setgroups(groups.len(), groups.as_ptr()) })?;
    // SAFETY: setresgid takes numbers only.
    checked(unsafe { libc::setresgid(gid, gid, gid) })?;
    // SAFETY: setresuid takes numbers only.
    checked(unsafe { libc::setresuid(uid, uid, uid) })
}

pub fn no_new_privileges() -> io::Result<()> {
    // SAFETY: PR_SET_NO_NEW_PRIVS takes numbers only.
    checked(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) })
}

pub fn new_session() -> io::Result<()> {
    // SAFETY: setsid takes nothing and touches no memory.
    if unsafe { libc::setsid() } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn wait(pid: libc::pid_t, flags: libc::c_int) -> io::Result<(libc::pid_t, libc::c_int)> {
    let mut status = 0;
    // SAFETY: status is an int that lives until the call returns, which the call fills.
    let found = unsafe { libc::waitpid(pid, &mut status, flags) };
    if found < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((found, status))
}

pub fn poll(watched: &mut [libc::pollfd], limit_ms: libc::c_int) -> io::Result<usize> {
    let count = libc::nfds_t::try_from(watched.len()).map_err(io::Error::other)?;
    // SAFETY: watched is a writable slice of count pollfd entries that lives until the call returns.
    let ready = unsafe { libc::poll(watched.as_mut_ptr(), count, limit_ms) };
    usize::try_from(ready).map_err(|_| io::Error::last_os_error())
}

pub fn pidfd(pid: libc::pid_t) -> io::Result<std::os::fd::OwnedFd> {
    // SAFETY: pidfd_open takes a pid and flags and touches no memory.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
    let fd = libc::c_int::try_from(fd).map_err(io::Error::other)?;
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pidfd_open returned a new descriptor that nothing else owns.
    Ok(unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) })
}

#[cfg(target_env = "gnu")]
pub type Resource = libc::__rlimit_resource_t;
#[cfg(not(target_env = "gnu"))]
pub type Resource = libc::c_int;

pub fn limit(resource: Resource) -> io::Result<libc::rlimit> {
    let mut found = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: found is an rlimit that lives until the call returns, which the call fills.
    checked(unsafe { libc::getrlimit(resource, &mut found) })?;
    Ok(found)
}

pub fn set_limit(resource: Resource, wanted: &libc::rlimit) -> io::Result<()> {
    // SAFETY: wanted is an rlimit that lives until the call returns.
    checked(unsafe { libc::setrlimit(resource, wanted) })
}

static OPEN_FILES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

/// Raises the soft limit of open files to the hard limit and keeps the soft
/// limit it found, for `restore_open_files`. Returns the limit before and
/// after. A service holds descriptors for every running Job and client, and
/// the soft limit of 1024 that most sessions start with is soon reached.
pub fn raise_open_files() -> io::Result<(u64, u64)> {
    let found = limit(libc::RLIMIT_NOFILE)?;
    if found.rlim_cur >= found.rlim_max {
        return Ok((found.rlim_cur, found.rlim_cur));
    }
    OPEN_FILES.store(found.rlim_cur, std::sync::atomic::Ordering::Relaxed);
    let raised = libc::rlimit {
        rlim_cur: found.rlim_max,
        rlim_max: found.rlim_max,
    };
    set_limit(libc::RLIMIT_NOFILE, &raised)?;
    Ok((found.rlim_cur, found.rlim_max))
}

/// The soft limit of open files that children get back, when
/// `raise_open_files` raised it for this process.
pub fn kept_open_files() -> Option<u64> {
    let kept = OPEN_FILES.load(std::sync::atomic::Ordering::Relaxed);
    (kept != u64::MAX).then_some(kept)
}

/// Gives a child back the soft limit of open files that `raise_open_files`
/// found, so that programs started for a Job see the limit of the session
/// and never a descriptor above it, which select(2) cannot take. Makes only
/// system calls, so it may run between fork and exec.
pub fn restore_open_files() -> io::Result<()> {
    let kept = OPEN_FILES.load(std::sync::atomic::Ordering::Relaxed);
    if kept == u64::MAX {
        return Ok(());
    }
    let mut now = limit(libc::RLIMIT_NOFILE)?;
    now.rlim_cur = kept.min(now.rlim_max);
    set_limit(libc::RLIMIT_NOFILE, &now)
}

pub fn signal_pidfd(pidfd: std::os::fd::RawFd, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: a null siginfo asks the kernel to fill one in itself, so no memory of this process is read.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd,
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn clock(id: libc::clockid_t) -> io::Result<std::time::Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time is a timespec that lives until the call returns, which the call fills.
    checked(unsafe { libc::clock_gettime(id, &mut time) })?;
    let seconds = u64::try_from(time.tv_sec).map_err(io::Error::other)?;
    let nanos = u32::try_from(time.tv_nsec).map_err(io::Error::other)?;
    Ok(std::time::Duration::new(seconds, nanos))
}

fn configured(name: libc::c_int) -> Option<u64> {
    // SAFETY: sysconf takes a number and touches no memory.
    u64::try_from(unsafe { libc::sysconf(name) })
        .ok()
        .filter(|value| *value > 0)
}

pub fn page_size() -> Option<u64> {
    configured(libc::_SC_PAGESIZE)
}

pub fn clock_ticks() -> Option<u64> {
    configured(libc::_SC_CLK_TCK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signal_to_a_process_that_is_gone_is_an_error() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = libc::pid_t::try_from(child.id()).unwrap();
        child.wait().unwrap();
        assert_eq!(
            kill(pid, 0).map_err(|error| error.raw_os_error()),
            Err(Some(libc::ESRCH))
        );
        assert!(kill(libc::pid_t::try_from(std::process::id()).unwrap(), 0).is_ok());
    }

    #[test]
    #[expect(
        clippy::zombie_processes,
        reason = "the test waits for the child through wait, the function it checks"
    )]
    fn a_child_is_waited_for_and_gives_its_status() {
        let child = std::process::Command::new("sh")
            .args(["-c", "exit 3"])
            .spawn()
            .unwrap();
        let pid = libc::pid_t::try_from(child.id()).unwrap();
        let (found, status) = wait(pid, 0).unwrap();
        assert_eq!(found, pid);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 3);
        assert!(wait(pid, 0).is_err());
    }

    #[test]
    fn poll_tells_which_descriptor_is_ready() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let (reading, mut writing) = std::io::pipe().unwrap();
        let mut watched = [libc::pollfd {
            fd: reading.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        assert_eq!(poll(&mut watched, 0).unwrap(), 0);
        writing.write_all(b"x").unwrap();
        assert_eq!(poll(&mut watched, 0).unwrap(), 1);
        assert_ne!(watched[0].revents & libc::POLLIN, 0);
    }

    #[test]
    fn the_open_files_limit_is_raised_for_the_process_and_given_back_to_a_child() {
        let found = limit(libc::RLIMIT_NOFILE).unwrap();
        let lowered = libc::rlimit {
            rlim_cur: found.rlim_max.min(256),
            rlim_max: found.rlim_max,
        };
        set_limit(libc::RLIMIT_NOFILE, &lowered).unwrap();
        let (before, after) = raise_open_files().unwrap();
        assert_eq!((before, after), (lowered.rlim_cur, found.rlim_max));
        assert_eq!(kept_open_files(), Some(lowered.rlim_cur));
        assert_eq!(limit(libc::RLIMIT_NOFILE).unwrap().rlim_cur, found.rlim_max);
        let mut child = std::process::Command::new("sh");
        child.args(["-c", "ulimit -n"]);
        // SAFETY: restore_open_files makes system calls only and allocates nothing.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut child, restore_open_files);
        }
        let shown = String::from_utf8(child.output().unwrap().stdout).unwrap();
        assert_eq!(shown.trim(), lowered.rlim_cur.to_string());
        set_limit(libc::RLIMIT_NOFILE, &found).unwrap();
    }

    #[test]
    fn a_pidfd_is_opened_for_this_process_and_refused_for_none() {
        // SAFETY: getpid takes nothing and touches no memory.
        let own = unsafe { libc::getpid() };
        assert!(pidfd(own).is_ok());
        assert!(pidfd(-1).is_err());
        let own = pidfd(own).unwrap();
        signal_pidfd(std::os::fd::AsRawFd::as_raw_fd(&own), 0).unwrap();
        assert!(signal_pidfd(-1, 0).is_err());
        assert!(page_size().is_some_and(u64::is_power_of_two));
        assert!(clock_ticks().is_some());
        let before = clock(libc::CLOCK_MONOTONIC).unwrap();
        assert!(clock(libc::CLOCK_MONOTONIC).unwrap() >= before);
        assert!(clock(-1).is_err());
        let open_files = limit(libc::RLIMIT_NOFILE).unwrap();
        set_limit(libc::RLIMIT_NOFILE, &open_files).unwrap();
        let raised = libc::rlimit {
            rlim_cur: open_files.rlim_max,
            rlim_max: open_files.rlim_max,
        };
        set_limit(libc::RLIMIT_NOFILE, &raised).unwrap();
        assert_eq!(
            limit(libc::RLIMIT_NOFILE).unwrap().rlim_cur,
            open_files.rlim_max
        );
    }
}
