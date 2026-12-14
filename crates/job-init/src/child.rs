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
        let pid = unsafe { libc::fork() };
        if pid != 0 {
            return pid;
        }
        unsafe {
            let mut all: libc::sigset_t = core::mem::zeroed();
            libc::sigemptyset(&mut all);
            libc::sigprocmask(libc::SIG_SETMASK, &all, core::ptr::null_mut());
            for signal in 1..32 {
                if signal != libc::SIGKILL && signal != libc::SIGSTOP {
                    libc::signal(signal, libc::SIG_DFL);
                }
            }
            if wiring.new_session || wiring.terminal.is_some() {
                libc::setsid();
            }
            if let Some(path) = wiring.terminal {
                let fd = libc::open(path, libc::O_RDWR | libc::O_NOCTTY);
                if fd >= 0 {
                    libc::ioctl(fd, libc::TIOCSCTTY, 0);
                    libc::dup2(fd, 0);
                    libc::dup2(fd, 1);
                    libc::dup2(fd, 2);
                    if fd > 2 {
                        libc::close(fd);
                    }
                }
            }
            if let Placement::Cgroup(procs) = wiring.placement {
                let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd >= 0 {
                    libc::write(fd, c"0".as_ptr().cast(), 1);
                    libc::close(fd);
                }
            }
            let ready = wiring.ready_write.map(above_three);
            if wiring.terminal.is_none()
                && let Some(output) = wiring.output.map(above_three)
            {
                libc::dup2(output, 1);
                libc::dup2(output, 2);
            }
            if let Some(ready) = ready {
                libc::dup2(ready, 3);
            }
            if !path.is_null() {
                libc::execve(path, self.pointers.as_ptr(), self.environment.as_ptr());
            }
            libc::_exit(127)
        }
    }
}

fn above_three(fd: libc::c_int) -> libc::c_int {
    if fd > 3 {
        fd
    } else {
        unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 4) }
    }
}

pub fn signal(pid: libc::pid_t, signal: libc::c_int) {
    if pid > 0 {
        unsafe { libc::kill(pid, signal) };
    }
}
