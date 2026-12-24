use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub const DRAIN: Duration = Duration::from_secs(5);

static STOPPING: AtomicBool = AtomicBool::new(false);
static INFLIGHT: Mutex<usize> = Mutex::new(0);
static SETTLED: Condvar = Condvar::new();

const HANDLED: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

pub fn stopping() -> bool {
    STOPPING.load(Ordering::Acquire)
}

pub fn begin() {
    STOPPING.store(true, Ordering::Release);
}

pub struct Inflight(());

pub fn inflight() -> Inflight {
    *INFLIGHT.lock().unwrap_or_else(|p| p.into_inner()) += 1;
    Inflight(())
}

impl Drop for Inflight {
    fn drop(&mut self) {
        let mut count = INFLIGHT.lock().unwrap_or_else(|p| p.into_inner());
        *count = count.saturating_sub(1);
        SETTLED.notify_all();
    }
}

pub fn drain(deadline: Instant) -> usize {
    let mut count = INFLIGHT.lock().unwrap_or_else(|p| p.into_inner());
    while *count > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        count = SETTLED
            .wait_timeout(count, left)
            .map(|(guard, _)| guard)
            .unwrap_or_else(|p| p.into_inner().0);
    }
    *count
}

static WAKE: AtomicI32 = AtomicI32::new(-1);
static OWNER: AtomicU32 = AtomicU32::new(0);

static ASKED: AtomicI32 = AtomicI32::new(0);
static FORCED: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

extern "C" fn noted(signal: libc::c_int) {
    // SAFETY: __errno_location returns the address of this thread's errno, which lives as long as the thread.
    let errno = unsafe { libc::__errno_location() };
    // SAFETY: errno is the valid, aligned address of this thread's errno.
    let saved = unsafe { errno.read() };
    let fd = WAKE.load(Ordering::Relaxed);
    if fd >= 0 && std::process::id() == OWNER.load(Ordering::Relaxed) {
        if signal != libc::SIGHUP && ASKED.fetch_add(1, Ordering::Relaxed) > 0 {
            let line = FORCED.get().map_or(&[][..], Vec::as_slice);
            // SAFETY: line is a readable buffer of line.len() bytes set once before the handler was installed.
            unsafe { libc::write(2, line.as_ptr().cast(), line.len()) };
            job_sys::process::exit_now(128 + signal);
        }
        if signal != libc::SIGHUP {
            crate::statelog::reserve::leave();
        }
        let byte = signal as u8;
        // SAFETY: byte is a readable buffer of one byte that lives until the call returns.
        unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
    }
    // SAFETY: errno is the valid, aligned address of this thread's errno.
    unsafe { errno.write(saved) };
}

pub fn signals() -> io::Result<OwnedFd> {
    let mut ends = [0 as libc::c_int; 2];
    // SAFETY: ends is room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 returned ends[0] as a new descriptor that nothing else owns.
    let reader = unsafe { OwnedFd::from_raw_fd(ends[0]) };
    let _ = FORCED.set(
        format!(
            "error job daemon: {}\n",
            super::message(
                "a second signal ended the service at once; nothing was flushed and no index of unfinished Jobs was written, so the next start reads every Job record",
                &[],
            )
        )
        .into_bytes(),
    );
    OWNER.store(std::process::id(), Ordering::Relaxed);
    WAKE.store(ends[1], Ordering::Relaxed);
    for signal in HANDLED {
        // SAFETY: sigaction holds numbers, a mask and a handler address, for which all zero bytes are a valid value.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = noted as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        // SAFETY: sa_mask is a signal set inside action, which sigemptyset fills.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        // SAFETY: action names noted, an extern "C" fn that only stores, writes and exits, and a null old action asks for nothing back.
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(reader)
}

pub fn received(signals: &OwnedFd) -> Vec<libc::c_int> {
    let mut found = Vec::new();
    loop {
        let mut bytes = [0u8; 16];
        // SAFETY: bytes is a writable buffer of bytes.len() bytes that lives until the call returns.
        let read =
            unsafe { libc::read(signals.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        if read <= 0 {
            return found;
        }
        found.extend(
            bytes[..read as usize]
                .iter()
                .map(|byte| libc::c_int::from(*byte)),
        );
    }
}

pub fn name(signal: libc::c_int) -> &'static str {
    match signal {
        libc::SIGTERM => "SIGTERM",
        libc::SIGINT => "SIGINT",
        libc::SIGHUP => "SIGHUP",
        _ => "signal",
    }
}

pub fn wait_within(
    listener: &impl AsRawFd,
    signals: &OwnedFd,
    timeout: Option<Duration>,
) -> (bool, bool) {
    let mut fds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: signals.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let millis = timeout.map_or(-1, |timeout| {
        timeout.as_millis().min(i32::MAX as u128) as i32
    });
    if !job_sys::process::poll(&mut fds, millis).is_ok_and(|ready| ready > 0) {
        return (false, false);
    }
    (fds[0].revents != 0, fds[1].revents != 0)
}
