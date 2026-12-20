mod child;
mod conf;
mod crash;
mod facts;
mod relay;
mod say;
mod screen;
mod stop;
mod system;
mod text;

use std::ffi::{CStr, CString};

use child::{Placement, Prepared, Wiring};
use conf::{Failure, Settings};
use say::say;
use screen::{Mode, Outcome, Screen};
use stop::Ending;

#[global_allocator]
static ALLOCATOR: crash::Sealable = crash::Sealable;

const PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const RESTART_FIRST_MS: u64 = 1000;
const RESTART_LAST_MS: u64 = 60_000;
const GETTY_STEADY_MS: u64 = 10_000;
const SCREEN_HOLD_MS: u64 = 5000;
const WATCHDOG_LIMIT_MS: u64 = 30_000;
const CRASH_WINDOW_MS: u64 = 300_000;
const CRASHES: usize = 3;
const SCREEN_TICK_MS: u64 = 100;
const JOBD: &str = "jobd: ";
const OUTPUT_PIPE_BYTES: libc::c_int = 1 << 20;
const OUTPUT_READ: usize = 4096;
const OUTPUT_READS_PER_WAKE: usize = 16;
const OUTPUT_READS_AT_END: usize = 256;

struct Options {
    system: bool,
    directory: String,
    ignored: Vec<String>,
}

fn options() -> Options {
    let mut found = Options {
        system: true,
        directory: "/etc/job".to_owned(),
        ignored: Vec::new(),
    };
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--no-system" => found.system = false,
            "--config" => match arguments.next() {
                Some(directory) => found.directory = directory,
                None => found.ignored.push(argument),
            },
            _ => found.ignored.push(argument),
        }
    }
    found
}

fn now_ms() -> u64 {
    // SAFETY: timespec holds only numbers, for which all zero bytes are a valid value.
    let mut time: libc::timespec = unsafe { core::mem::zeroed() };
    // SAFETY: time is a timespec the call fills.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
    let seconds = u64::try_from(time.tv_sec).unwrap_or(0);
    let nanos = u64::try_from(time.tv_nsec).unwrap_or(0);
    seconds
        .saturating_mul(1000)
        .saturating_add(nanos / 1_000_000)
}

fn signal_fd() -> libc::c_int {
    // SAFETY: sigset_t holds only numbers, for which all zero bytes are a valid value.
    let mut set: libc::sigset_t = unsafe { core::mem::zeroed() };
    // SAFETY: set is a signal set that sigfillset fills.
    unsafe { libc::sigfillset(&mut set) };
    for fault in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE] {
        // SAFETY: set is a filled signal set, and fault is a valid signal number.
        unsafe { libc::sigdelset(&mut set, fault) };
    }
    // SAFETY: set is a filled signal set, and a null old set asks for nothing back.
    unsafe { libc::sigprocmask(libc::SIG_SETMASK, &set, core::ptr::null_mut()) };
    // SAFETY: set is a filled signal set that lives until the call returns.
    unsafe { libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) }
}

fn nonblocking(fd: libc::c_int) {
    // SAFETY: F_GETFL takes numbers only.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 {
        // SAFETY: F_SETFL takes numbers only.
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
}

enum Event {
    Child,
    End(Ending),
    Other(u32),
}

fn read_signals(fd: libc::c_int, mut each: impl FnMut(Event)) {
    loop {
        // SAFETY: signalfd_siginfo holds only numbers, for which all zero bytes are a valid value.
        let mut info: libc::signalfd_siginfo = unsafe { core::mem::zeroed() };
        let size = core::mem::size_of::<libc::signalfd_siginfo>();
        // SAFETY: info is a writable signalfd_siginfo of size bytes that lives until the call returns.
        let got = unsafe { libc::read(fd, (&raw mut info).cast(), size) };
        if usize::try_from(got).ok() != Some(size) {
            return;
        }
        let signal = i32::try_from(info.ssi_signo).unwrap_or(0);
        each(match signal {
            libc::SIGCHLD => Event::Child,
            libc::SIGINT | libc::SIGTERM => Event::End(Ending::Reboot),
            libc::SIGPWR | libc::SIGUSR2 => Event::End(Ending::Poweroff),
            libc::SIGUSR1 => Event::End(Ending::Halt),
            _ => Event::Other(info.ssi_signo),
        });
    }
}

const JOBD_SHUTDOWN_MS: u64 = 30_000;

fn reap(mut each: impl FnMut(libc::pid_t, libc::c_int)) -> bool {
    loop {
        match job_sys::process::wait(-1, libc::WNOHANG) {
            Ok((0, _)) => return false,
            Ok((pid, status)) => each(pid, status),
            Err(_) => return true,
        }
    }
}

fn poll_ready<const N: usize>(fds: [libc::c_int; N], timeout_ms: i32) -> [bool; N] {
    let mut polled = fds.map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    if !job_sys::process::poll(&mut polled, timeout_ms).is_ok_and(|count| count > 0) {
        return [false; N];
    }
    polled.map(|entry| entry.revents != 0)
}

fn relay_some(read: libc::c_int, relay: &mut relay::Relay, most_reads: usize) {
    if read < 0 {
        return;
    }
    let mut block = say::Block::new();
    let mut buffer = [0u8; OUTPUT_READ];
    for _ in 0..most_reads {
        // SAFETY: buffer is a writable buffer of buffer.len() bytes that lives until the call returns.
        let got = unsafe { libc::read(read, buffer.as_mut_ptr().cast(), buffer.len()) };
        let count = usize::try_from(got).unwrap_or(0);
        let bytes = buffer.get(..count).unwrap_or(&[]);
        relay.feed(bytes, |text, end| block.line(JOBD, text, end));
        if count < buffer.len() {
            break;
        }
    }
    block.flush();
}

fn relay_to_end(read: libc::c_int, relay: &mut relay::Relay) {
    relay_some(read, relay, OUTPUT_READS_AT_END);
    let mut block = say::Block::new();
    relay.finish(|text, end| block.line(JOBD, text, end));
    block.flush();
}

fn say_jobd_ended(read: libc::c_int, relay: &mut relay::Relay, status: libc::c_int, delay_ms: u64) {
    relay_to_end(read, relay);
    let (kind, value) = describe(status);
    say!("jobd ended ({kind} {value}); it is started again in {delay_ms} ms");
}

fn hold_standard_fds() -> [bool; 3] {
    let mut held = [false; 3];
    for (fd, slot) in (0..3).zip(held.iter_mut()) {
        // SAFETY: F_GETFD takes numbers only.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            // SAFETY: the path is a static NUL-terminated string.
            *slot = unsafe { libc::open(c"/".as_ptr(), libc::O_PATH) } == fd;
        }
    }
    held
}

fn standard_fds_to_null(held: [bool; 3]) {
    if !held.contains(&true) {
        return;
    }
    // SAFETY: the path is a static NUL-terminated string.
    let null = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if null < 0 {
        return;
    }
    for (fd, _) in (0..3).zip(held).filter(|(_, held)| *held) {
        // SAFETY: fd is a standard descriptor hold_standard_fds filled with a placeholder, which dup2 replaces.
        unsafe { libc::dup2(null, fd) };
    }
    if null > 2 {
        // SAFETY: null was opened above, is owned here, and is not used after this.
        unsafe { libc::close(null) };
    }
}

fn output_pipe() -> Option<(libc::c_int, libc::c_int)> {
    let mut pipe = [0; 2];
    // SAFETY: pipe is room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    let [read, write] = pipe;
    nonblocking(read);
    // SAFETY: F_SETPIPE_SZ takes numbers only.
    unsafe { libc::fcntl(write, libc::F_SETPIPE_SZ, OUTPUT_PIPE_BYTES) };
    Some((read, write))
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn describe(status: libc::c_int) -> (&'static str, i32) {
    if libc::WIFEXITED(status) {
        ("exit", libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        ("signal", libc::WTERMSIG(status))
    } else {
        ("status", status)
    }
}

fn outcome(status: libc::c_int) -> Outcome {
    match describe(status) {
        ("exit", code) => Outcome::Exit(code),
        (_, value) => Outcome::Signal(value),
    }
}

struct Login {
    prepared: Prepared,
    pid: libc::pid_t,
    delay_ms: u64,
    started_ms: u64,
    due_ms: Option<u64>,
    stage: usize,
}

impl Login {
    fn new(prepared: Prepared, stage: usize) -> Login {
        Login {
            prepared,
            pid: 0,
            delay_ms: RESTART_FIRST_MS,
            started_ms: 0,
            due_ms: None,
            stage,
        }
    }
}

fn silence(silent_ms: u64, elapsed_ms: u64, asked_ms: u64) -> u64 {
    silent_ms.saturating_add(elapsed_ms.min(asked_ms))
}

fn console_is_a_terminal_screen() -> bool {
    let mut buffer = [0u8; 256];
    let used = system::read_small(c"/sys/class/tty/console/active", &mut buffer).unwrap_or(0);
    let words = buffer.get(..used).unwrap_or(&[]);
    let last = words
        .split(|byte| byte.is_ascii_whitespace())
        .rfind(|word| !word.is_empty())
        .unwrap_or(&[]);
    last.strip_prefix(b"tty")
        .and_then(|rest| rest.first())
        .is_some_and(u8::is_ascii_digit)
}

struct Init {
    system: bool,
    signals: libc::c_int,
    ready_read: libc::c_int,
    ready_write: libc::c_int,
    output_read: libc::c_int,
    output_write: libc::c_int,
    relay: relay::Relay,
    grace_ms: u64,
    jobd_ready_ms: u64,
    jobd: Prepared,
    logins: Vec<Login>,
    emergency: Prepared,
    jobd_pid: libc::pid_t,
    jobd_delay_ms: u64,
    jobd_due_ms: Option<u64>,
    jobd_started_ms: u64,
    jobd_ready: bool,
    jobd_stage: usize,
    jobd_silent_ms: u64,
    watched_ms: u64,
    asked_ms: u64,
    watchdog_seen: bool,
    jobd_ends: [u64; CRASHES],
    rescue_pid: libc::pid_t,
    enter_fd: libc::c_int,
    enter_path: [u8; 64],
    rescue_armed: bool,
    screen: Box<Screen>,
    screen_due_ms: Option<u64>,
    ending: Option<Ending>,
    failpoint: Failpoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failpoint {
    None,
    Panic,
    Allocate,
}

#[expect(
    clippy::panic,
    reason = "the failpoint exists to make job-init panic in tests"
)]
fn fail() -> ! {
    panic!("the failpoint JOB_INIT_FAILPOINT=panic")
}

fn failpoint() -> Failpoint {
    match std::env::var("JOB_INIT_FAILPOINT").as_deref() {
        Ok("panic") => Failpoint::Panic,
        Ok("allocate") => Failpoint::Allocate,
        _ => Failpoint::None,
    }
}

impl Init {
    fn wait_for(&mut self, pid: libc::pid_t, limit_ms: Option<u64>) -> Option<libc::c_int> {
        let deadline = limit_ms.map(|limit| now_ms().saturating_add(limit));
        let mut result = None;
        loop {
            let remaining = deadline.map_or(-1, |at| {
                i32::try_from(at.saturating_sub(now_ms())).unwrap_or(i32::MAX)
            });
            if remaining == 0 {
                return None;
            }
            let remaining = if self.screen.active() {
                let tick = i32::try_from(SCREEN_TICK_MS).unwrap_or(100);
                if remaining < 0 {
                    tick
                } else {
                    remaining.min(tick)
                }
            } else {
                remaining
            };
            let [signalled, output] = poll_ready([self.signals, self.output_read], remaining);
            self.screen.tick(now_ms());
            if output {
                relay_some(self.output_read, &mut self.relay, OUTPUT_READS_PER_WAKE);
            }
            if !signalled {
                continue;
            }
            let mut child = false;
            let mut ending = None;
            read_signals(self.signals, |event| match event {
                Event::Child => child = true,
                Event::End(end) => ending = Some(end),
                Event::Other(number) => say!("signal {number} ignored"),
            });
            if let Some(end) = ending {
                self.ending.get_or_insert(end);
            }
            if child {
                reap(|reaped, status| {
                    if reaped == pid {
                        result = Some(status);
                    }
                });
            }
            if result.is_some() {
                return result;
            }
        }
    }

    fn emergency(&mut self, reason: &str) {
        say!("emergency shell: {reason}; the root password is asked");
        self.screen.set_mode(Mode::Emergency, now_ms());
        self.screen.pause(true);
        say::mute_console(false);
        let pid = self.emergency.spawn(Wiring {
            new_session: true,
            ..Wiring::default()
        });
        if pid <= 0 {
            say!(
                "the emergency program could not be started: errno {}",
                errno()
            );
            return;
        }
        match self.wait_for(pid, None) {
            Some(status) => {
                let (kind, value) = describe(status);
                say!("the emergency program ended ({kind} {value}); the boot goes on");
            }
            None => say!("the emergency program was left running; the boot goes on"),
        }
        self.screen.pause(false);
        self.screen.open();
        self.screen.set_mode(Mode::Booting, now_ms());
    }

    fn start_jobd(&mut self) {
        self.jobd_ready = false;
        self.jobd_started_ms = now_ms();
        let pid = self.jobd.spawn(Wiring {
            ready_write: Some(self.ready_write),
            output: (self.output_write >= 0).then_some(self.output_write),
            placement: if self.system {
                Placement::Cgroup(c"/sys/fs/cgroup/job/daemon/cgroup.procs")
            } else {
                Placement::Stay
            },
            new_session: true,
            terminal: None,
        });
        if pid <= 0 {
            self.jobd_pid = 0;
            let error = errno();
            self.screen
                .end(self.jobd_stage, Outcome::NotStarted(error), now_ms());
            say!(
                "jobd could not be started (fork: errno {error}); it is tried again in {} ms",
                self.jobd_delay_ms
            );
            self.jobd_due_ms = Some(now_ms().saturating_add(self.jobd_delay_ms));
            self.jobd_delay_ms = self.jobd_delay_ms.saturating_mul(2).min(RESTART_LAST_MS);
            return;
        }
        self.jobd_pid = pid;
        self.screen
            .start(self.jobd_stage, pid, self.jobd_started_ms);
        say!("jobd started (pid {pid})");
    }

    fn start_login(&mut self, index: usize) {
        let now = now_ms();
        let Some(login) = self.logins.get_mut(index) else {
            return;
        };
        login.due_ms = None;
        let pid = login.prepared.spawn(Wiring {
            new_session: true,
            ..Wiring::default()
        });
        login.started_ms = now;
        let stage = login.stage;
        if pid <= 0 {
            login.pid = 0;
            login.due_ms = Some(now.saturating_add(login.delay_ms));
            login.delay_ms = login.delay_ms.saturating_mul(2).min(RESTART_LAST_MS);
            let error = errno();
            self.screen.end(stage, Outcome::NotStarted(error), now);
            say!("a getty could not be started (fork: errno {error})");
            return;
        }
        login.pid = pid;
        self.screen.start(stage, pid, now);
    }

    fn wait_for_enter(&mut self) {
        let Some(path) = self.screen.path_c() else {
            return;
        };
        if self.enter_path.first() == Some(&0) {
            return;
        }
        // SAFETY: path is a NUL-terminated string that lives until the call returns.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            say!(
                "the screen's terminal cannot be read for Enter: errno {}",
                errno()
            );
            self.on_enter_done();
            return;
        }
        // SAFETY: tcflush takes numbers only.
        unsafe { libc::tcflush(fd, libc::TCIFLUSH) };
        self.enter_fd = fd;
    }

    fn on_enter(&mut self) {
        let mut buffer = [0u8; 256];
        // SAFETY: buffer is a writable buffer of buffer.len() bytes that lives until the call returns.
        let got = unsafe { libc::read(self.enter_fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        let bytes = buffer
            .get(..usize::try_from(got).unwrap_or(0))
            .unwrap_or(&[]);
        if got == 0 || bytes.iter().any(|byte| *byte == b'\n' || *byte == b'\r') {
            // SAFETY: enter_fd was opened by wait_for_enter, is owned here, and is set to -1 right after.
            unsafe { libc::close(self.enter_fd) };
            self.enter_fd = -1;
            self.on_enter_done();
        }
    }

    fn on_enter_done(&mut self) {
        let Ok(path) = CStr::from_bytes_until_nul(&self.enter_path) else {
            return;
        };
        if let Some(terminal) = self.screen.path_c() {
            // SAFETY: terminal is a NUL-terminated string that lives until the call returns.
            let fd = unsafe {
                libc::open(
                    terminal.as_ptr(),
                    libc::O_WRONLY | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd >= 0 {
                let back = b"\x1b[2A\r\x1b[J";
                // SAFETY: back is a static buffer of back.len() bytes.
                unsafe { libc::write(fd, back.as_ptr().cast(), back.len()) };
                // SAFETY: fd was opened above, is owned here, and is not used after this.
                unsafe { libc::close(fd) };
            }
        }
        if system::write_fresh(path, b"", 0o644, system::Keep::Volatile).is_ok() {
            say!("Enter on the screen's terminal: its login starts");
        }
    }

    fn rescue(&mut self, reason: &str) {
        if self.rescue_pid > 0 || !self.rescue_armed {
            return;
        }
        self.rescue_armed = false;
        let pid = self.emergency.spawn(Wiring {
            new_session: true,
            ..Wiring::default()
        });
        if pid <= 0 {
            say!(
                "{reason}; the rescue program could not be started: errno {}",
                errno()
            );
            return;
        }
        self.rescue_pid = pid;
        say!(
            "{reason}; the rescue program (pid {pid}) asks for the root password on the console, while jobd is started again"
        );
    }

    fn watch_jobd(&mut self, now: u64) {
        let elapsed = now.saturating_sub(self.watched_ms);
        self.watched_ms = now;
        if !self.watchdog_seen || !self.jobd_ready || self.jobd_pid <= 0 {
            self.jobd_silent_ms = 0;
            return;
        }
        self.jobd_silent_ms = silence(self.jobd_silent_ms, elapsed, self.asked_ms);
        if self.jobd_silent_ms <= WATCHDOG_LIMIT_MS {
            return;
        }
        say!(
            "jobd gave no watchdog sign for {} ms; it is killed and started again",
            self.jobd_silent_ms
        );
        self.rescue("jobd stopped answering");
        child::signal(self.jobd_pid, libc::SIGKILL);
        self.jobd_silent_ms = 0;
    }

    fn finish_screen(&mut self) {
        if !self.screen.active() {
            return;
        }
        let mode = if self.jobd_ready {
            Mode::Ready
        } else {
            Mode::Waiting
        };
        let now = now_ms();
        for login in &self.logins {
            if login.pid == 0 {
                self.screen.mark(login.stage, Outcome::Next, now);
            }
        }
        self.screen.finish(mode, now, self.system);
        self.wait_for_enter();
        say::mute_console(false);
        self.screen_due_ms = None;
        for index in 0..self.logins.len() {
            if self.logins.get(index).is_some_and(|login| login.pid == 0) {
                self.start_login(index);
            }
        }
    }

    fn on_child(&mut self) {
        let mut jobd_ended = None;
        let jobd = self.jobd_pid;
        let rescue = self.rescue_pid;
        let mut rescue_ended = false;
        let logins = &mut self.logins;
        let mut ended = [None; 4];
        reap(|pid, status| {
            if pid > 0 && pid == jobd {
                jobd_ended = Some(status);
            } else if pid > 0 && pid == rescue {
                rescue_ended = true;
            } else if let Some(index) = logins.iter().position(|login| pid > 0 && login.pid == pid)
                && let Some(slot) = ended.get_mut(index)
            {
                *slot = Some(status);
            }
        });
        let now = now_ms();
        if self.rescue_pid > 0 && rescue_ended {
            say!("the rescue program ended; job-init starts it again when jobd fails again");
            self.rescue_pid = 0;
        }
        if let Some(status) = jobd_ended {
            say_jobd_ended(
                self.output_read,
                &mut self.relay,
                status,
                self.jobd_delay_ms,
            );
            self.jobd_ends.rotate_left(1);
            if let Some(last) = self.jobd_ends.last_mut() {
                *last = now;
            }
            if self
                .jobd_ends
                .iter()
                .all(|at| *at > 0 && now.saturating_sub(*at) < CRASH_WINDOW_MS)
            {
                self.rescue("jobd ended three times within five minutes");
            }
            self.screen.end(self.jobd_stage, outcome(status), now);
            self.jobd_pid = 0;
            self.jobd_due_ms = Some(now.saturating_add(self.jobd_delay_ms));
            self.jobd_delay_ms = self.jobd_delay_ms.saturating_mul(2).min(RESTART_LAST_MS);
        }
        for (login, status) in self.logins.iter_mut().zip(ended) {
            let Some(status) = status else {
                continue;
            };
            let (kind, value) = describe(status);
            login.pid = 0;
            if now.saturating_sub(login.started_ms) >= GETTY_STEADY_MS {
                login.delay_ms = RESTART_FIRST_MS;
            }
            login.due_ms = Some(now.saturating_add(login.delay_ms));
            say!(
                "a getty ended ({kind} {value}); it is started again in {} ms",
                login.delay_ms
            );
            login.delay_ms = login.delay_ms.saturating_mul(2).min(RESTART_LAST_MS);
        }
    }

    fn on_ready(&mut self) {
        let mut buffer = [0u8; 64];
        // SAFETY: buffer is a writable buffer of buffer.len() bytes that lives until the call returns.
        let got = unsafe { libc::read(self.ready_read, buffer.as_mut_ptr().cast(), buffer.len()) };
        let bytes = buffer
            .get(..usize::try_from(got).unwrap_or(0))
            .unwrap_or(&[]);
        if bytes.windows(10).any(|window| window == b"WATCHDOG=1") {
            self.jobd_silent_ms = 0;
            self.watchdog_seen = true;
            self.rescue_armed = true;
        }
        if bytes.windows(7).any(|window| window == b"READY=1") {
            self.jobd_silent_ms = 0;
            self.jobd_ready = true;
            self.jobd_delay_ms = RESTART_FIRST_MS;
            let now = now_ms();
            say!(
                "jobd is ready after {} ms",
                now.saturating_sub(self.jobd_started_ms)
            );
            self.screen.mark(self.jobd_stage, Outcome::Ready, now);
            match self.failpoint {
                Failpoint::None => {}
                Failpoint::Panic => fail(),
                Failpoint::Allocate => {
                    let late: Vec<u8> = Vec::with_capacity(16);
                    say!("allocated {} bytes after the start", late.capacity());
                }
            }
        }
    }

    fn serve(&mut self) -> Ending {
        loop {
            if let Some(ending) = self.ending {
                return ending;
            }
            let now = now_ms();
            if self.jobd_due_ms.is_some_and(|at| at <= now) {
                self.jobd_due_ms = None;
                self.start_jobd();
            }
            self.watch_jobd(now);
            if self.screen.active() && self.jobd_ready {
                if !self.screen.settling() && self.screen.services_settled() {
                    self.finish_screen();
                } else if self.screen.settling() && self.screen.mode() != Mode::Network {
                    self.screen.set_mode(Mode::Network, now);
                } else if !self.screen.settling() && self.screen.mode() != Mode::Services {
                    self.screen.set_mode(Mode::Services, now);
                }
            }
            if self.screen_due_ms.is_some_and(|at| at <= now) {
                self.finish_screen();
            }
            for index in 0..self.logins.len() {
                let due = self
                    .logins
                    .get(index)
                    .and_then(|login| login.due_ms)
                    .is_some_and(|at| at <= now);
                if due && !self.screen.active() {
                    self.start_login(index);
                }
            }
            if !self.jobd_ready
                && self.jobd_pid > 0
                && now.saturating_sub(self.jobd_started_ms) > self.jobd_ready_ms
            {
                say!(
                    "jobd gave no readiness within {} ms; it is stopped and started again",
                    self.jobd_ready_ms
                );
                child::signal(self.jobd_pid, libc::SIGKILL);
                self.jobd_started_ms = now;
            }
            let tick = if self.screen.active() {
                SCREEN_TICK_MS
            } else {
                1000
            };
            let next = [self.jobd_due_ms, self.screen_due_ms]
                .into_iter()
                .chain(self.logins.iter().map(|login| login.due_ms))
                .flatten()
                .min()
                .map_or(tick, |at| at.saturating_sub(now).min(tick));
            self.asked_ms = next;
            let [signalled, ready, entered, output] = poll_ready(
                [
                    self.signals,
                    self.ready_read,
                    self.enter_fd,
                    self.output_read,
                ],
                i32::try_from(next).unwrap_or(1000),
            );
            self.screen.tick(now_ms());
            if output {
                relay_some(self.output_read, &mut self.relay, OUTPUT_READS_PER_WAKE);
            }
            if entered {
                self.on_enter();
            }
            if ready {
                self.on_ready();
            }
            if signalled {
                let mut child = false;
                let mut ending = None;
                read_signals(self.signals, |event| match event {
                    Event::Child => child = true,
                    Event::End(end) => ending = Some(end),
                    Event::Other(number) => say!("signal {number} ignored"),
                });
                if child {
                    self.on_child();
                }
                if let Some(end) = ending {
                    self.ending = Some(end);
                }
            }
        }
    }

    fn drain(&mut self, until_ms: u64, stop_when: impl Fn(&Init) -> bool) {
        while now_ms() < until_ms && !stop_when(self) {
            let remaining = i32::try_from(until_ms.saturating_sub(now_ms()))
                .unwrap_or(1000)
                .min(200);
            let [_, output] = poll_ready([self.signals, self.output_read], remaining);
            self.screen.tick(now_ms());
            if output {
                relay_some(self.output_read, &mut self.relay, OUTPUT_READS_PER_WAKE);
            }
            read_signals(self.signals, |_| {});
            let jobd = self.jobd_pid;
            let mut jobd_gone = false;
            let none_left = reap(|pid, _| {
                if pid == jobd {
                    jobd_gone = true;
                }
            });
            if jobd_gone {
                relay_to_end(self.output_read, &mut self.relay);
                self.jobd_pid = 0;
            }
            if none_left {
                return;
            }
        }
    }

    fn shut_down(&mut self, ending: Ending) -> ! {
        say!("{}: stopping jobd and every process", ending.name());
        if self.system {
            stop::announce(ending);
        }
        for login in &self.logins {
            child::signal(login.pid, libc::SIGTERM);
        }
        child::signal(self.jobd_pid, libc::SIGTERM);
        let screen = &mut self.screen;
        screen.finish(Mode::Stopping(ending.name()), now_ms(), false);
        screen.count = 0;
        let no: [&core::ffi::CStr; 0] = [];
        let grace = self.grace_ms;
        let jobd_limit = grace.max(JOBD_SHUTDOWN_MS);
        let jobd = screen.add("end Jobs", &no, Some(jobd_limit), "TERM all");
        let term = screen.add("TERM all", &no, Some(grace), "KILL all");
        let kill = screen.add("KILL all", &no, Some(1000), "");
        let unmount = screen.add("unmount", &no, None, "");
        let end = screen.add(ending.name(), &no, None, "");
        screen.reopen(Mode::Stopping(ending.name()), now_ms());
        say::mute_console(self.screen.active() && console_is_a_terminal_screen());
        self.screen.start(jobd, self.jobd_pid, now_ms());
        self.drain(now_ms().saturating_add(jobd_limit), |init| {
            init.jobd_pid == 0
        });
        let jobd_outcome = if self.jobd_pid == 0 {
            Outcome::Done
        } else {
            Outcome::TimedOut
        };
        self.screen.end(jobd, jobd_outcome, now_ms());
        stop::signal_everyone(libc::SIGTERM);
        self.screen.start(term, 0, now_ms());
        self.drain(now_ms().saturating_add(grace), |_| false);
        self.screen.end(term, Outcome::Done, now_ms());
        stop::signal_everyone(libc::SIGKILL);
        self.screen.start(kill, 0, now_ms());
        self.drain(now_ms().saturating_add(1000), |_| false);
        self.screen.end(kill, Outcome::Done, now_ms());
        if self.system {
            system::renew_seed();
            self.screen.start(unmount, 0, now_ms());
            stop::swap_off();
            say!("the log and its mirror end here: their file systems are unmounted next");
            crate::say::close_log();
            crate::say::close_mirror();
            stop::unmount_all();
            stop::detach_devices();
            self.screen.end(unmount, Outcome::Done, now_ms());
        }
        self.screen.start(end, 0, now_ms());
        stop::finish(ending, self.system)
    }
}

fn environment(system: bool) -> Vec<CString> {
    if system {
        [PATH, "TERM=linux", "HOME=/"]
            .into_iter()
            .filter_map(|entry| CString::new(entry).ok())
            .collect()
    } else {
        std::env::vars()
            .filter_map(|(key, value)| CString::new(format!("{key}={value}")).ok())
            .collect()
    }
}

fn with_ready_fd(program: &conf::Program) -> conf::Program {
    let mut argv = program.argv.clone();
    argv.extend([CString::from(c"--ready-fd"), CString::from(c"3")]);
    conf::Program { argv }
}

fn read_text(path: &str) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("{path}: {error}")),
    }
}

fn load_settings(directory: &str) -> Result<Settings, String> {
    conf::settings(&read_text(&format!("{directory}/init.toml"))?)
}

fn load_steps(directory: &str) -> Result<Vec<conf::Step>, String> {
    conf::steps(&read_text(&format!("{directory}/boot.toml"))?)
}

fn main() {
    let held = hold_standard_fds();
    let init_ms = now_ms();
    // SAFETY: the name is a static NUL-terminated string shorter than 16 bytes.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"job-init".as_ptr(), 0, 0, 0) };
    crash::install();
    let options = options();
    if options.system && std::process::id() != 1 {
        eprintln!(
            "job-init: runs as process 1, or with --no-system for a test inside a PID namespace"
        );
        std::process::exit(2);
    }
    let mut mount_failure: Option<&CStr> = None;
    if options.system {
        system::close_root();
        if let Err(target) = system::mount_api() {
            mount_failure = Some(target);
        }
        system::prepare_run();
        system::dev_links();
    }
    standard_fds_to_null(held);
    let signals = signal_fd();
    reap(|_, _| {});
    let mut console_shared = false;
    if options.system {
        // SAFETY: reboot takes a number only.
        unsafe { libc::reboot(libc::RB_DISABLE_CAD) };
        if !say::open_console() {
            console_shared = true;
            nonblocking(2);
        }
    }
    let mounted_ms = now_ms();
    let settings = load_settings(&options.directory);
    let boot_steps = load_steps(&options.directory);
    let log = settings
        .as_ref()
        .map(|s| s.log.clone())
        .unwrap_or_else(|_| CString::from(c"/run/job/boot.log"));
    say::open_sinks(Some(&log));
    if let Ok(Some(mirror)) = settings.as_ref().map(|s| s.mirror.as_ref()) {
        say::set_mirror(mirror, &log);
    }
    say!("starting (system mode {})", options.system);
    if console_shared {
        say!(
            "the console could not be opened a second time, so the one children inherit is non-blocking as well"
        );
    }
    for argument in &options.ignored {
        say!(
            "argument {argument} ignored: it is not one of --no-system and --config DIR (the kernel passes its unknown boot parameters on)"
        );
    }
    if options.system {
        for file in ["init.toml", "boot.toml"] {
            if conf::absent(&options.directory, file) {
                say!(
                    "no {file} was found in {}: {}",
                    options.directory,
                    if file == "init.toml" {
                        "the built-in defaults apply"
                    } else {
                        "no boot step runs"
                    }
                );
            }
        }
    }
    let (settings, settings_failure) = match conf::chosen(settings, options.system) {
        Ok(conf::Chosen {
            settings,
            refused: None,
            ..
        }) => (settings, None),
        Ok(conf::Chosen {
            settings,
            refused: Some(message),
            fatal: true,
        }) => {
            say!(
                "{message}; init.toml is not used, and in system mode no service starts with the built-in defaults"
            );
            (settings, Some(message))
        }
        Ok(conf::Chosen {
            settings,
            refused: Some(message),
            fatal: false,
        }) => {
            say!(
                "{message}; init.toml is not used, and outside system mode the built-in defaults apply"
            );
            (settings, None)
        }
        Err(_) => crash::act("the built-in defaults are invalid"),
    };
    let (boot_steps, boot_failure) = match boot_steps {
        Ok(steps) => (steps, None),
        Err(message) => {
            say!("{message}; boot.toml is not used, and no boot step runs");
            (Vec::new(), Some(message))
        }
    };
    crash::declare(settings.crash, settings.reboot_delay_s);
    if options.system {
        let needed = system::labels_named(
            boot_steps
                .iter()
                .flat_map(|step| step.program.argv.iter())
                .map(|word| word.to_bytes()),
        );
        system::partition_links(&needed, settings.label_wait_s);
    }
    let host_ms = now_ms();
    if options.system {
        system::loopback_up();
        system::prepare_cgroups();
    }
    let host_done_ms = now_ms();
    let screen_path = if options.system {
        settings.screen.as_c_str()
    } else {
        c""
    };
    let mut screen = Screen::new(screen_path, init_ms, settings.services.as_c_str());
    let _ = core::fmt::Write::write_fmt(
        screen.footer(),
        format_args!(
            "crash {} after {} s  emergency {}  log {}  screen kept in /run/job/boot.screen",
            match settings.crash {
                crash::Action::Reboot => "reboot",
                crash::Action::Freeze => "freeze",
            },
            settings.reboot_delay_s,
            settings
                .emergency
                .argv
                .first()
                .map_or("?".into(), |program| program.to_string_lossy()),
            settings.log.to_string_lossy()
        ),
    );
    if !settings.services.is_empty() || settings.screen_login.is_some() {
        let terminal = screen_path
            .to_bytes()
            .rsplit(|byte| *byte == b'/')
            .next()
            .unwrap_or(b"this terminal");
        let _ = core::fmt::Write::write_fmt(
            screen.prompt(),
            format_args!(
                "press Enter on {} to log in",
                String::from_utf8_lossy(terminal)
            ),
        );
    }
    let mut enter_path = [0u8; 64];
    if !screen.prompt().is_empty() {
        let terminal = screen_path
            .to_bytes()
            .rsplit(|byte| *byte == b'/')
            .next()
            .unwrap_or(b"");
        let mut path = b"/run/job/login-".to_vec();
        path.extend_from_slice(terminal);
        if path.len() < enter_path.len()
            && let Some(slot) = enter_path.get_mut(..path.len())
        {
            slot.copy_from_slice(&path);
        }
    }
    let no: [&CStr; 0] = [];
    let mounts = screen.add("api mounts", &no, None, "emergency");
    screen.start(mounts, 0, init_ms);
    screen.end(
        mounts,
        if mount_failure.is_some() {
            Outcome::Failed
        } else {
            Outcome::Done
        },
        mounted_ms,
    );
    let host = screen.add("loopback, cgroups", &no, None, "");
    screen.start(host, 0, host_ms);
    screen.end(host, Outcome::Done, host_done_ms);
    if let Some(message) = &settings_failure {
        let index = screen.add("init.toml", &no, None, "emergency");
        if let Some(stage) = screen.stages.get_mut(index) {
            stage.command.set(message.as_bytes());
        }
        screen.end(index, Outcome::Failed, host_done_ms);
    }
    if let Some(message) = &boot_failure {
        let index = screen.add("boot.toml", &no, None, "emergency");
        if let Some(stage) = screen.stages.get_mut(index) {
            stage.command.set(message.as_bytes());
        }
        screen.end(index, Outcome::Failed, host_done_ms);
    }
    let environment = environment(options.system);
    let skips: Vec<Option<CString>> = boot_steps.iter().map(|step| step.skip_if.clone()).collect();
    let needs: Vec<Option<CString>> = boot_steps.iter().map(|step| step.run_if.clone()).collect();
    let terminals: Vec<Option<CString>> = boot_steps
        .iter()
        .map(|step| step.terminal.clone())
        .collect();
    let steps: Vec<(String, Prepared, u64, Failure, usize)> = boot_steps
        .iter()
        .map(|step| {
            let limit_ms = u64::from(step.limit_s).saturating_mul(1000);
            let stage = screen.add(
                &step.name,
                &step.program.argv,
                Some(limit_ms),
                match step.failure {
                    Failure::Emergency => "emergency",
                    Failure::Continue => "continue",
                },
            );
            (
                step.name.clone(),
                Prepared::new(&step.program, &environment),
                limit_ms,
                step.failure,
                stage,
            )
        })
        .collect();
    let host_stage = options
        .system
        .then(|| screen.add("host name, random seed", &no, None, ""));
    let drop_after_boot = settings.drop_after_boot.clone();
    let jobd_program = with_ready_fd(&settings.jobd);
    let jobd_stage = screen.add(
        "jobd",
        &jobd_program.argv,
        Some(u64::from(settings.jobd_ready_s).saturating_mul(1000)),
        "restart",
    );
    let screen_on = !screen_path.is_empty();
    let console_on_screen = console_is_a_terminal_screen();
    let mut logins = Vec::new();
    if options.system {
        if let Some(getty) = &settings.getty {
            let stage = screen.add("login console", &getty.argv, None, "restart");
            logins.push(Login::new(Prepared::new(getty, &environment), stage));
        }
        if let Some(login) = settings
            .screen_login
            .as_ref()
            .filter(|_| screen_on && !console_on_screen)
        {
            let terminal = screen_path
                .to_bytes()
                .rsplit(|byte| *byte == b'/')
                .next()
                .unwrap_or(b"screen");
            let name = format!("login {}", String::from_utf8_lossy(terminal));
            let stage = screen.add(&name, &login.argv, None, "restart");
            logins.push(Login::new(Prepared::new(login, &environment), stage));
        }
    }
    screen.open();
    say::mute_console(screen.active() && console_on_screen);
    let mut pipe = [0; 2];
    // SAFETY: pipe is room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        crash::act("no readiness pipe for jobd");
    }
    let [ready_read, ready_write] = pipe;
    let (output_read, output_write) = output_pipe().unwrap_or((-1, -1));
    if output_read < 0 {
        say!(
            "no pipe for jobd's output (errno {}): its output goes to the console only",
            errno()
        );
    }
    let mut init = Init {
        system: options.system,
        signals,
        ready_read,
        ready_write,
        output_read,
        output_write,
        relay: relay::Relay::new(),
        grace_ms: u64::from(settings.grace_s).saturating_mul(1000),
        jobd_ready_ms: u64::from(settings.jobd_ready_s).saturating_mul(1000),
        jobd: Prepared::new(&jobd_program, &{
            let mut own = environment.clone();
            own.push(CString::from(c"JOB_INIT_WATCHDOG=1"));
            if !settings.services.is_empty() {
                let mut entry = b"JOB_SERVICES_DIR=".to_vec();
                entry.extend_from_slice(settings.services.as_bytes());
                if let Ok(variable) = CString::new(entry) {
                    own.push(variable);
                }
            }
            own
        }),
        logins,
        emergency: Prepared::new(&settings.emergency, &environment),
        jobd_pid: 0,
        jobd_delay_ms: RESTART_FIRST_MS,
        jobd_due_ms: None,
        jobd_started_ms: 0,
        jobd_ready: false,
        jobd_stage,
        jobd_silent_ms: 0,
        watched_ms: 0,
        asked_ms: 0,
        watchdog_seen: false,
        jobd_ends: [0; CRASHES],
        rescue_pid: 0,
        enter_fd: -1,
        enter_path,
        rescue_armed: true,
        screen,
        screen_due_ms: None,
        ending: None,
        failpoint: failpoint(),
    };
    crash::seal();
    if mount_failure.is_some() {
        init.emergency("an API file system could not be mounted");
    }
    if boot_failure.is_some() {
        init.emergency("boot.toml could not be used, so no boot step ran");
    }
    if settings_failure.is_some() {
        init.emergency("init.toml could not be used, so no boot step, service or jobd starts");
        crash::act(
            "init.toml could not be used; the machine does not start with built-in defaults",
        );
    }
    for ((((name, prepared, limit_ms, failure, stage), skip), need), terminal) in
        steps.iter().zip(&skips).zip(&needs).zip(&terminals)
    {
        if init.ending.is_some() {
            break;
        }
        if let Some(path) = skip
            && system::exists(path)
        {
            say!(
                "boot step {name} skipped: {} exists",
                core::str::from_utf8(path.to_bytes()).unwrap_or("its path")
            );
            init.screen.end(*stage, Outcome::Done, now_ms());
            continue;
        }
        if let Some(path) = need
            && !system::exists(path)
        {
            say!(
                "boot step {name} skipped: {} does not exist",
                core::str::from_utf8(path.to_bytes()).unwrap_or("its path")
            );
            init.screen.end(*stage, Outcome::Done, now_ms());
            continue;
        }
        say!("boot step {name} started");
        if terminal.is_some() {
            init.screen.set_mode(Mode::Input, now_ms());
            init.screen.pause(true);
            say::mute_console(false);
        }
        let pid = prepared.spawn(Wiring {
            terminal: terminal.as_ref().map(|path| path.as_ptr()),
            ..Wiring::default()
        });
        let failed = if pid <= 0 {
            let error = errno();
            say!("boot step {name} could not be started (fork: errno {error})");
            init.screen
                .end(*stage, Outcome::NotStarted(error), now_ms());
            true
        } else {
            init.screen.start(*stage, pid, now_ms());
            match init.wait_for(pid, Some(*limit_ms)) {
                Some(status) => {
                    let (kind, value) = describe(status);
                    say!("boot step {name} ended ({kind} {value})");
                    init.screen.end(*stage, outcome(status), now_ms());
                    !(kind == "exit" && value == 0)
                }
                None => {
                    child::signal(pid, libc::SIGKILL);
                    init.wait_for(pid, Some(1000));
                    say!("boot step {name} passed its time limit of {limit_ms} ms and was killed");
                    init.screen.end(*stage, Outcome::TimedOut, now_ms());
                    true
                }
            }
        };
        if terminal.is_some() {
            init.screen.pause(false);
            init.screen.open();
            init.screen.set_mode(Mode::Booting, now_ms());
        }
        if failed && *failure == Failure::Emergency {
            init.emergency("a boot step failed");
        }
    }
    if let Some(ending) = init.ending {
        init.shut_down(ending);
    }
    if let Some(stage) = host_stage {
        init.screen.start(stage, 0, now_ms());
        system::set_hostname();
        system::renew_seed();
        init.screen.end(stage, Outcome::Done, now_ms());
    }
    for capability in &drop_after_boot {
        // SAFETY: PR_CAPBSET_DROP takes numbers only.
        let dropped = unsafe {
            libc::prctl(
                libc::PR_CAPBSET_DROP,
                libc::c_ulong::from(*capability),
                0,
                0,
                0,
            )
        };
        if dropped == 0 {
            say!(
                "capability {capability} dropped from the bounding set: no process started from now on can gain it"
            );
        } else {
            say!(
                "capability {capability} could not be dropped from the bounding set: errno {}",
                errno()
            );
        }
    }
    init.start_jobd();
    if init.screen.active() {
        init.screen_due_ms = Some(now_ms().saturating_add(SCREEN_HOLD_MS));
    } else {
        for index in 0..init.logins.len() {
            init.start_login(index);
        }
    }
    let ending = init.serve();
    init.shut_down(ending)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_in_which_init_itself_did_not_run_is_not_jobd_s_silence() {
        let mut silent = 0;
        for _ in 0..30 {
            silent = silence(silent, 1000, 1000);
        }
        assert_eq!(silent, WATCHDOG_LIMIT_MS);
        assert_eq!(silence(0, 71_618, 1000), 1000);
        assert_eq!(silence(29_000, 3_600_000, 100), 29_100);
        assert_eq!(silence(5000, 40, 1000), 5040);
    }

    #[test]
    fn a_full_output_pipe_is_read_to_its_end_when_jobd_ends() {
        let pipe = output_pipe();
        assert!(pipe.is_some());
        let Some((read, write)) = pipe else {
            return;
        };
        // SAFETY: F_GETPIPE_SZ takes numbers only.
        let capacity = unsafe { libc::fcntl(write, libc::F_GETPIPE_SZ) };
        let filled = usize::try_from(capacity).unwrap_or(0);
        let mut written = vec![b'x'; filled];
        if let Some(last) = written.last_mut() {
            *last = b'\n';
        }
        nonblocking(write);
        // SAFETY: written is a readable buffer of written.len() bytes that lives until the call returns.
        let sent = unsafe { libc::write(write, written.as_ptr().cast(), written.len()) };
        relay_to_end(read, &mut relay::Relay::new());
        let mut left = [0u8; 1];
        // SAFETY: left is a writable buffer of one byte that lives until the call returns.
        let got = unsafe { libc::read(read, left.as_mut_ptr().cast(), left.len()) };
        // SAFETY: read came from output_pipe, is owned here, and is not used after this.
        unsafe { libc::close(read) };
        // SAFETY: write came from output_pipe, is owned here, and is not used after this.
        unsafe { libc::close(write) };
        assert_eq!(usize::try_from(sent).ok(), Some(filled));
        assert!(filled >= usize::try_from(OUTPUT_PIPE_BYTES).unwrap_or(usize::MAX));
        assert!(got <= 0);
    }

    #[test]
    fn a_jobd_that_never_becomes_ready_ends_three_times_within_the_crash_window() {
        let ready_ms = conf::settings("")
            .map(|settings| u64::from(settings.jobd_ready_s).saturating_mul(1000))
            .unwrap_or(u64::MAX);
        let idle_pass_ms = 1000;
        let between_ends = RESTART_LAST_MS
            .saturating_add(ready_ms)
            .saturating_add(idle_pass_ms);
        let gaps = u64::try_from(CRASHES.saturating_sub(1)).unwrap_or(u64::MAX);
        assert!(between_ends.saturating_mul(gaps) < CRASH_WINDOW_MS);
    }

    #[test]
    fn jobd_s_last_output_is_said_before_its_end() {
        let place = std::env::temp_dir().join(format!("job-init-{}-ending", std::process::id()));
        let log = CString::new(place.as_os_str().as_encoded_bytes()).unwrap_or_default();
        let pipe = output_pipe();
        assert!(pipe.is_some());
        let Some((read, write)) = pipe else {
            return;
        };
        let written = b"its last whole line\nthread 'main' panicked at";
        // SAFETY: written is a static buffer of written.len() bytes.
        unsafe { libc::write(write, written.as_ptr().cast(), written.len()) };
        say::open_log(&log);
        let mut relay = relay::Relay::new();
        say_jobd_ended(read, &mut relay, 70 << 8, 1000);
        say::close_log();
        // SAFETY: read came from output_pipe, is owned here, and is not used after this.
        unsafe { libc::close(read) };
        // SAFETY: write came from output_pipe, is owned here, and is not used after this.
        unsafe { libc::close(write) };
        let text = std::fs::read_to_string(&place).unwrap_or_default();
        let _ = std::fs::remove_file(&place);
        let ours: Vec<&str> = text
            .lines()
            .filter(|line| {
                line.contains("its last whole line")
                    || line.contains("panicked at")
                    || line.contains("jobd ended")
            })
            .collect();
        assert_eq!(
            ours,
            [
                "jobd: its last whole line",
                "jobd: thread 'main' panicked at [unended]",
                "job-init: jobd ended (exit 70); it is started again in 1000 ms"
            ]
        );
    }
}
