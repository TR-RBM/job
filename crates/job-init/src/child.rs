use std::ffi::CStr;

use crate::conf::Program;

pub struct Prepared {
    _owned: Vec<std::ffi::CString>,
    pointers: Vec<*const libc::c_char>,
    environment: Vec<*const libc::c_char>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Placement {
    #[default]
    Stay,
    Cgroup(&'static CStr),
}

#[derive(Clone, Copy, Debug)]
pub struct Wiring {
    pub ready_write: Option<libc::c_int>,
    pub output: Option<libc::c_int>,
    pub placement: Placement,
    pub new_session: bool,
    pub terminal: Option<*const libc::c_char>,
}

impl Default for Wiring {
    fn default() -> Wiring {
        Wiring {
            ready_write: None,
            output: None,
            placement: Placement::Stay,
            new_session: false,
            terminal: None,
        }
    }
}

impl Prepared {
    pub fn new(program: &Program, environment: &[std::ffi::CString]) -> Prepared {
        let owned: Vec<std::ffi::CString> = program
            .argv
            .iter()
            .chain(environment.iter())
            .cloned()
            .collect();
        let (arguments, variables) = owned.split_at(program.argv.len());
        let mut pointers: Vec<*const libc::c_char> =
            arguments.iter().map(|arg| arg.as_ptr()).collect();
        pointers.push(core::ptr::null());
        let mut env: Vec<*const libc::c_char> =
            variables.iter().map(|entry| entry.as_ptr()).collect();
        env.push(core::ptr::null());
        Prepared {
            pointers,
            environment: env,
            _owned: owned,
        }
    }

    pub fn spawn(&self, wiring: Wiring) -> libc::pid_t {
        let path = self.pointers.first().copied().unwrap_or(core::ptr::null());
        // SAFETY: process 1 runs one thread, so no lock in the child's copy of memory is held by another thread.
        let pid = unsafe { libc::fork() };
        if pid != 0 {
            return pid;
        }
        let _ = job_sys::process::unblock_signals();
        for signal in 1..32 {
            if signal != libc::SIGKILL && signal != libc::SIGSTOP {
                // SAFETY: SIG_DFL installs no handler of this program.
                unsafe { libc::signal(signal, libc::SIG_DFL) };
            }
        }
        if wiring.new_session || wiring.terminal.is_some() {
            let _ = job_sys::process::new_session();
        }
        if let Some(path) = wiring.terminal {
            // SAFETY: path points at a NUL-terminated string the caller holds while spawn runs, and the child has its own copy of it.
            let fd = unsafe { libc::open(path, libc::O_RDWR | libc::O_NOCTTY) };
            if fd >= 0 {
                // SAFETY: TIOCSCTTY takes a number, and fd is the terminal opened above.
                unsafe { libc::ioctl(fd, libc::TIOCSCTTY, 0) };
                for standard in 0..3 {
                    moved(fd, standard);
                }
                if fd > 2 {
                    // SAFETY: fd was opened above, is owned here, and is not used after this.
                    unsafe { libc::close(fd) };
                }
            }
        }
        if let Placement::Cgroup(procs) = wiring.placement {
            // SAFETY: procs is a NUL-terminated string that lives in this frame.
            let fd = unsafe { libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
            if fd >= 0 {
                // SAFETY: the byte string is one byte long and static.
                unsafe { libc::write(fd, c"0".as_ptr().cast(), 1) };
                // SAFETY: fd was opened above, is owned here, and is not used after this.
                unsafe { libc::close(fd) };
            }
        }
        let ready = wiring.ready_write.map(above_three);
        if wiring.terminal.is_none()
            && let Some(output) = wiring.output.map(above_three)
        {
            moved(output, 1);
            moved(output, 2);
        }
        if let Some(ready) = ready {
            moved(ready, 3);
        }
        if !path.is_null() {
            // SAFETY: path and the two arrays point at NUL-terminated strings the Prepared owns, and both arrays end with a null pointer.
            unsafe { libc::execve(path, self.pointers.as_ptr(), self.environment.as_ptr()) };
        }
        job_sys::process::exit_now(127)
    }
}

fn moved(from: libc::c_int, to: libc::c_int) {
    // SAFETY: the child hands over to, so whatever was open there may be closed by dup2.
    unsafe { libc::dup2(from, to) };
}

fn above_three(fd: libc::c_int) -> libc::c_int {
    if fd > 3 {
        fd
    } else {
        // SAFETY: F_DUPFD_CLOEXEC takes numbers only and leaves fd as it is.
        unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 4) }
    }
}

pub fn signal(pid: libc::pid_t, signal: libc::c_int) {
    if pid > 0 {
        let _ = job_sys::process::kill(pid, signal);
    }
}
