use super::{message, text};
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::OnceLock;

const INIT: i32 = 1;
const COMMAND: i32 = 2;
const EXITED: i32 = 3;
const RECORD: usize = 2 * std::mem::size_of::<i32>();
const FAULTS: [libc::c_int; 6] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGFPE,
    libc::SIGILL,
    libc::SIGTRAP,
    libc::SIGSYS,
];
const FAILED: libc::c_int = 70;
const CLOSE_FALLBACK: RawFd = 65536;
const PROBE_STEPS: [&str; 6] = [
    "create the user namespace",
    "write the user namespace identity maps",
    "create the requested namespaces",
    "start the init of the pid namespace",
    "make mounts private",
    "mount a fresh /proc",
];

fn send(fd: RawFd, tag: i32, value: i32) {
    let record = [tag, value];
    // SAFETY: record is a readable buffer of RECORD bytes that lives until the call returns.
    unsafe { libc::send(fd, record.as_ptr().cast(), RECORD, libc::MSG_NOSIGNAL) };
}

fn receive(fd: RawFd) -> Option<(i32, i32)> {
    let mut record = [0i32; 2];
    let mut filled = 0;
    while filled < RECORD {
        let at = record.as_mut_ptr().cast::<u8>().wrapping_add(filled);
        // SAFETY: at is filled bytes into record, and RECORD - filled bytes after it are still inside record.
        let read = unsafe { libc::read(fd, at.cast(), RECORD - filled) };
        if read > 0 {
            filled += read as usize;
        } else if read == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return None;
        }
    }
    Some((record[0], record[1]))
}

pub(super) fn make_private(root: &CStr) -> io::Result<()> {
    // SAFETY: root is a NUL-terminated string that lives until the call returns, and the other pointers are null.
    if unsafe {
        libc::mount(
            std::ptr::null(),
            root.as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn mount_proc(target: &CStr) -> io::Result<()> {
    // SAFETY: the names and target are NUL-terminated strings that live until the call returns, and data is null.
    if unsafe {
        libc::mount(
            c"proc".as_ptr(),
            target.as_ptr(),
            c"proc".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            std::ptr::null(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn alone(proc: &CStr) -> io::Result<bool> {
    if std::process::id() != 1 {
        return Ok(false);
    }
    // SAFETY: proc is a NUL-terminated string that lives until the call returns.
    let fd = unsafe {
        libc::open(
            proc.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = [0u64; 512];
    let bytes = std::mem::size_of_val(&buffer);
    let mut alone = true;
    loop {
        // SAFETY: buffer is a writable buffer of bytes bytes that lives until the call returns.
        let read = unsafe { libc::syscall(libc::SYS_getdents64, fd, buffer.as_mut_ptr(), bytes) };
        if read < 0 {
            let error = io::Error::last_os_error();
            // SAFETY: fd was opened above, is owned here, and is not used after this.
            unsafe { libc::close(fd) };
            return Err(error);
        }
        if read == 0 {
            break;
        }
        // SAFETY: buffer holds bytes initialized bytes, and u8 needs no alignment.
        let view = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), bytes) };
        let read = usize::try_from(read).unwrap_or(0).min(bytes);
        let mut offset = 0usize;
        while offset + 19 < read {
            let length = view
                .get(offset + 16..offset + 18)
                .and_then(|field| field.try_into().ok())
                .map_or(0, u16::from_ne_bytes) as usize;
            let first = view.get(offset + 19).copied().unwrap_or(0);
            let second = view.get(offset + 20).copied().unwrap_or(0);
            if first.is_ascii_digit() && !(first == b'1' && second == 0) {
                alone = false;
            }
            if length == 0 {
                break;
            }
            offset += length;
        }
    }
    // SAFETY: fd was opened above, is owned here, and is not used after this.
    unsafe { libc::close(fd) };
    Ok(alone)
}

fn close_others(keep: RawFd) {
    let range = |first: RawFd, last: libc::c_uint| {
        // SAFETY: close_range takes numbers only, and this process keeps none of the descriptors it closes.
        unsafe { libc::syscall(libc::SYS_close_range, first as libc::c_uint, last, 0u32) }
    };
    let below = if keep > 0 {
        range(0, keep as libc::c_uint - 1)
    } else {
        0
    };
    if below == 0 && range(keep + 1, libc::c_uint::MAX) == 0 {
        return;
    }
    for fd in (0..CLOSE_FALLBACK).filter(|fd| *fd != keep) {
        // SAFETY: this process keeps no descriptor but keep, so nothing uses fd after this.
        unsafe { libc::close(fd) };
    }
}

fn serve(wire: RawFd, command: libc::pid_t, mask: &libc::sigset_t) -> ! {
    // SAFETY: the name is a static NUL-terminated string shorter than 16 bytes.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"job-init".as_ptr(), 0, 0, 0) };
    close_others(wire);
    send(wire, COMMAND, command);
    // SAFETY: mask is a filled signal set that lives until the call returns.
    let signals = unsafe { libc::signalfd(-1, mask, libc::SFD_CLOEXEC) };
    if signals < 0 {
        job_sys::process::exit_now(FAILED);
    }
    let mut done = false;
    loop {
        let mut watched = [
            libc::pollfd {
                fd: signals,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if done { wire } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if let Err(error) = job_sys::process::poll(&mut watched, -1) {
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            job_sys::process::exit_now(FAILED);
        }
        if watched[1].revents != 0 {
            job_sys::process::exit_now(0);
        }
        if watched[0].revents & libc::POLLIN != 0 {
            // SAFETY: signalfd_siginfo holds only numbers, for which all zero bytes are a valid value.
            let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::signalfd_siginfo>();
            // SAFETY: info is a writable signalfd_siginfo of size bytes that lives until the call returns.
            let read = unsafe { libc::read(signals, (&raw mut info).cast(), size) };
            let signal = info.ssi_signo as libc::c_int;
            if read == size as isize
                && signal != libc::SIGCHLD
                && !done
                && info.ssi_code <= 0
                && info.ssi_pid != 0
                && job_sys::process::kill(-command, signal).is_err()
            {
                let _ = job_sys::process::kill(command, signal);
            }
        }
        while let Ok((pid, status)) = job_sys::process::wait(-1, libc::WNOHANG) {
            if pid == 0 {
                break;
            }
            if pid == command && !done {
                done = true;
                send(wire, EXITED, status);
            }
        }
    }
}

pub(super) fn reap(pid: i32) -> io::Result<ExitStatus> {
    loop {
        match job_sys::process::wait(pid, 0) {
            Ok((found, status)) if found == pid => return Ok(ExitStatus::from_raw(status)),
            Ok(_) => return Err(io::Error::from_raw_os_error(libc::ECHILD)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Wire {
    far: RawFd,
}
impl Wire {
    pub(super) fn detach(self) -> io::Result<()> {
        // SAFETY: the child makes only system calls and takes no lock until it exits, so a lock another thread held at the fork does not matter.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid > 0 {
            send(self.far, INIT, pid);
            job_sys::process::exit_now(0);
        }
        let _ = job_sys::process::new_session();
        Ok(())
    }

    pub(super) fn supervise(self) -> io::Result<()> {
        // SAFETY: sigset_t holds only numbers, for which all zero bytes are a valid value.
        let mut all: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: sigset_t holds only numbers, for which all zero bytes are a valid value.
        let mut before: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: all is a signal set that sigfillset fills.
        unsafe { libc::sigfillset(&mut all) };
        for signal in FAULTS {
            // SAFETY: all is a filled signal set, and signal is a valid signal number.
            unsafe { libc::sigdelset(&mut all, signal) };
        }
        // SAFETY: all is a filled signal set, and before is a signal set the call fills.
        unsafe { libc::sigprocmask(libc::SIG_SETMASK, &all, &mut before) };
        // SAFETY: PR_GET_DUMPABLE takes numbers only.
        let dumpable = unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) } == 1;
        // SAFETY: PR_SET_DUMPABLE takes numbers only.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        // SAFETY: the child makes only system calls and takes no lock until it exits, so a lock another thread held at the fork does not matter.
        let pid = unsafe { libc::fork() };
        if pid > 0 {
            serve(self.far, pid, &all);
        }
        let error = io::Error::last_os_error();
        if dumpable {
            // SAFETY: PR_SET_DUMPABLE takes numbers only.
            unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) };
        }
        // SAFETY: before is the signal set saved above, and a null old set asks for nothing back.
        unsafe { libc::sigprocmask(libc::SIG_SETMASK, &before, std::ptr::null_mut()) };
        if pid < 0 { Err(error) } else { Ok(()) }
    }
}

pub struct Init {
    near: OwnedFd,
    far: Option<OwnedFd>,
    pid: Option<i32>,
    process: Option<crate::process::Handle>,
    pub command: Option<i32>,
    exited: Option<i32>,
}
impl Init {
    pub(super) fn pair() -> io::Result<(Wire, Self)> {
        let mut fds = [0; 2];
        // SAFETY: fds is room for the two descriptors socketpair writes.
        if unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: socketpair returned fds[0] as a new descriptor that nothing else owns.
        let near = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: socketpair returned fds[1] as a new descriptor that nothing else owns.
        let far = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        Ok((
            Wire {
                far: far.as_raw_fd(),
            },
            Self {
                near,
                far: Some(far),
                pid: None,
                process: None,
                command: None,
                exited: None,
            },
        ))
    }

    pub fn pid(&self) -> Option<i32> {
        self.pid
    }

    pub(super) fn adopt(&mut self) {
        drop(self.far.take());
        while self.pid.is_none() {
            match receive(self.near.as_raw_fd()) {
                Some((INIT, pid)) => {
                    self.pid = Some(pid);
                    self.process = crate::process::Handle::open(pid, None).ok();
                }
                Some((COMMAND, pid)) => self.command = Some(pid),
                Some((EXITED, status)) => self.exited = Some(status),
                Some(_) => {}
                None => break,
            }
        }
    }

    fn reap(&mut self) -> io::Result<ExitStatus> {
        let pid = self
            .pid
            .take()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ECHILD))?;
        self.process = None;
        reap(pid)
    }

    pub(super) fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.exited.take() {
            return Ok(ExitStatus::from_raw(status));
        }
        loop {
            match receive(self.near.as_raw_fd()) {
                Some((COMMAND, pid)) => self.command = Some(pid),
                Some((EXITED, status)) => return Ok(ExitStatus::from_raw(status)),
                Some(_) => {}
                None => return self.reap(),
            }
        }
    }

    pub(super) fn release(&mut self) {
        match (&self.process, self.pid) {
            (Some(process), _) => {
                let _ = process.signal(libc::SIGKILL);
            }
            (None, Some(pid)) => {
                let _ = job_sys::process::kill(pid, libc::SIGKILL);
            }
            (None, None) => {}
        }
        let _ = self.reap();
    }
}

fn attempt(privileged: bool) -> io::Result<Option<(i32, i32)>> {
    let uid = job_sys::ids::uid();
    let gid = job_sys::ids::gid();
    let uid_map = format!("{uid} {uid} 1").into_bytes();
    let gid_map = format!("{gid} {gid} 1").into_bytes();
    let (reader, writer) = std::io::pipe()?;
    let report = writer.as_raw_fd();
    let fail = |step: i32| -> ! {
        send_pipe(
            report,
            step,
            io::Error::last_os_error().raw_os_error().unwrap_or(0),
        );
        job_sys::process::exit_now(1)
    };
    // SAFETY: the child makes only system calls and takes no lock until it exits, so a lock another thread held at the fork does not matter.
    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(io::Error::last_os_error());
    }
    if child == 0 {
        // SAFETY: unshare takes flags only and touches no memory.
        if !privileged && unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
            fail(1);
        }
        if !privileged
            && (job_sys::fs::write(c"/proc/self/setgroups", b"deny").is_err()
                || job_sys::fs::write(c"/proc/self/uid_map", &uid_map).is_err()
                || job_sys::fs::write(c"/proc/self/gid_map", &gid_map).is_err())
        {
            fail(2);
        }
        // SAFETY: unshare takes flags only and touches no memory.
        if unsafe { libc::unshare(libc::CLONE_NEWPID | libc::CLONE_NEWNS) } != 0 {
            fail(3);
        }
        // SAFETY: this child runs one thread, so no lock in the copy is held by another thread.
        let inner = unsafe { libc::fork() };
        if inner < 0 {
            fail(4);
        }
        if inner == 0 {
            if make_private(c"/").is_err() {
                fail(5);
            }
            if mount_proc(c"/proc").is_err() {
                fail(6);
            }
            job_sys::process::exit_now(0);
        }
        let _ = job_sys::process::wait(inner, 0);
        job_sys::process::exit_now(0);
    }
    drop(writer);
    let found = receive(reader.as_raw_fd());
    let _ = job_sys::process::wait(child, 0);
    Ok(found)
}

fn send_pipe(fd: RawFd, tag: i32, value: i32) {
    let record = [tag, value];
    // SAFETY: record is a readable buffer of RECORD bytes that lives until the call returns.
    unsafe { libc::write(fd, record.as_ptr().cast(), RECORD) };
}

pub fn probe() -> Option<String> {
    static FOUND: OnceLock<Option<String>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let privileged = job_sys::ids::euid() == 0;
            if !privileged && !crate::host::user_namespaces() {
                return Some(message(
                    "this host does not let a user create namespaces, so it cannot run a job with --namespaces user",
                ));
            }
            let explain = |step: String, error: String| {
                text(
                    "isolation could not {step}: {error}",
                    &[("step", step), ("error", error)],
                )
            };
            match attempt(privileged) {
                Ok(None) => None,
                Ok(Some((step, errno))) => Some(explain(
                    message(
                        PROBE_STEPS
                            .get((step as usize).wrapping_sub(1))
                            .copied()
                            .unwrap_or(PROBE_STEPS[2]),
                    ),
                    io::Error::from_raw_os_error(errno).to_string(),
                )),
                Err(error) => Some(explain(message(PROBE_STEPS[2]), error.to_string())),
            }
        })
        .clone()
}

pub(super) fn proc_path() -> CString {
    c"/proc".to_owned()
}
