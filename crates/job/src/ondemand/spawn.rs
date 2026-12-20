use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub const KEPT: [&str; 17] = [
    "HOME",
    "PATH",
    "USER",
    "LOGNAME",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "SSH_AUTH_SOCK",
    "DISPLAY",
    "JOB_STATE_DIR",
    "JOB_RUNTIME_DIR",
    "JOB_CONFIG",
    "JOB_CACHE_DIR",
    "JOB_CGROUP_ROOT",
    "JOB_SYSTEM",
    "JOB_CLI_COMPAT",
];

const PLACES: [&str; 5] = [
    "JOB_STATE_DIR",
    "JOB_RUNTIME_DIR",
    "JOB_CONFIG",
    "JOB_CACHE_DIR",
    "JOB_CGROUP_ROOT",
];

pub struct Prepared {
    program: CString,
    _arguments: Vec<CString>,
    argv: Vec<*const libc::c_char>,
    _environment: Vec<CString>,
    envp: Vec<*const libc::c_char>,
    null: OwnedFd,
    log: OwnedFd,
    kept: Vec<RawFd>,
}

fn c_string(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(io::Error::other)
}

fn open(path: &Path, flags: libc::c_int) -> io::Result<OwnedFd> {
    job_sys::fs::open(&c_string(path.as_os_str().as_bytes())?, flags, 0o600)
}

impl Prepared {
    pub fn new(
        program: &Path,
        name: &str,
        arguments: &[String],
        log: &Path,
        kept: Vec<RawFd>,
        extra: &[&str],
    ) -> io::Result<Self> {
        let program = c_string(program.as_os_str().as_bytes())?;
        let arguments: Vec<CString> = std::iter::once(name.as_bytes())
            .chain(arguments.iter().map(|argument| argument.as_bytes()))
            .map(c_string)
            .collect::<io::Result<_>>()?;
        let mut argv: Vec<*const libc::c_char> = arguments.iter().map(|a| a.as_ptr()).collect();
        argv.push(std::ptr::null());
        let here = std::env::current_dir().ok();
        let environment: Vec<CString> = std::env::vars_os()
            .filter(|(key, _)| {
                let key = key.to_string_lossy();
                KEPT.contains(&key.as_ref())
                    || extra.contains(&key.as_ref())
                    || key.starts_with("LC_")
                    || key.starts_with("XDG_")
            })
            .map(|(key, value)| {
                let value = if PLACES.contains(&key.to_string_lossy().as_ref())
                    && !Path::new(&value).is_absolute()
                    && !value.is_empty()
                {
                    here.as_ref()
                        .map_or(value.clone(), |here| here.join(&value).into_os_string())
                } else {
                    value
                };
                (key, value)
            })
            .map(|(key, value)| {
                let mut entry = key.as_bytes().to_vec();
                entry.push(b'=');
                entry.extend_from_slice(value.as_bytes());
                c_string(&entry)
            })
            .collect::<io::Result<_>>()?;
        let mut envp: Vec<*const libc::c_char> = environment.iter().map(|e| e.as_ptr()).collect();
        envp.push(std::ptr::null());
        Ok(Self {
            program,
            _arguments: arguments,
            argv,
            _environment: environment,
            envp,
            null: open(Path::new("/dev/null"), libc::O_RDWR)?,
            log: open(
                log,
                libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_NOFOLLOW,
            )?,
            kept,
        })
    }

    fn become_service(&self) -> ! {
        use job_sys::fs::{change_directory, duplicate_onto, inherit};
        let _ = job_sys::process::new_session();
        let _ = change_directory(c"/");
        let _ = duplicate_onto(self.null.as_raw_fd(), 0);
        let _ = duplicate_onto(self.log.as_raw_fd(), 1);
        let _ = duplicate_onto(self.log.as_raw_fd(), 2);
        for fd in &self.kept {
            let _ = inherit(*fd);
        }
        // SAFETY: program is a NUL-terminated string, and argv and envp are null-terminated arrays of pointers into strings self keeps alive.
        unsafe {
            libc::execve(
                self.program.as_ptr(),
                self.argv.as_ptr(),
                self.envp.as_ptr(),
            )
        };
        job_sys::process::exit_now(127)
    }

    pub fn detached(&self) -> io::Result<()> {
        // SAFETY: the child forks once more and exits; the grandchild makes only system calls until execve, so a lock another thread held at the fork does not matter.
        let child = unsafe { libc::fork() };
        if child < 0 {
            return Err(io::Error::last_os_error());
        }
        if child == 0 {
            // SAFETY: the child runs one thread, the one that called fork.
            let grandchild = unsafe { libc::fork() };
            if grandchild == 0 {
                self.become_service();
            }
            job_sys::process::exit_now(i32::from(grandchild < 0));
        }
        let status = loop {
            match job_sys::process::wait(child, 0) {
                Ok((_, status)) => break status,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        };
        if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
            Ok(())
        } else {
            Err(io::Error::other("the service could not be forked"))
        }
    }

    pub fn beside_parent(&self) -> io::Result<i32> {
        // SAFETY: the child makes only system calls until execve, so a lock another thread held at the clone does not matter.
        let pid = unsafe { clone_parent() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            self.become_service();
        }
        Ok(pid as i32)
    }
}

const FLAGS: libc::c_ulong = (libc::CLONE_PARENT | libc::SIGCHLD) as libc::c_ulong;

#[cfg(target_arch = "x86_64")]
unsafe fn clone_parent() -> libc::c_long {
    let (stack, parent_tid, child_tid, tls) = (0usize, 0usize, 0usize, 0usize);
    // SAFETY: a null stack makes clone behave like fork, so the child copies the address space; with no tid or tls flags those pointers are unused.
    unsafe { libc::syscall(libc::SYS_clone, FLAGS, stack, parent_tid, child_tid, tls) }
}

#[cfg(target_arch = "aarch64")]
unsafe fn clone_parent() -> libc::c_long {
    let (stack, parent_tid, tls, child_tid) = (0usize, 0usize, 0usize, 0usize);
    // SAFETY: a null stack makes clone behave like fork, so the child copies the address space; with no tid or tls flags those pointers are unused.
    unsafe { libc::syscall(libc::SYS_clone, FLAGS, stack, parent_tid, tls, child_tid) }
}
