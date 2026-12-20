use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{log, message, startlock};

pub const LOOK: Duration = Duration::from_millis(250);

static OPEN: AtomicUsize = AtomicUsize::new(0);
static STORE: Mutex<Vec<fs::File>> = Mutex::new(Vec::new());

pub fn hold_store(lock: fs::File) {
    STORE.lock().unwrap_or_else(|p| p.into_inner()).push(lock);
}

pub fn release_store() {
    for lock in STORE.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
        startlock::unlock(&lock);
    }
}
static LISTENING: AtomicBool = AtomicBool::new(false);
static LAUNCHED: Mutex<bool> = Mutex::new(false);
static LAUNCH: Condvar = Condvar::new();

pub struct Open(());

impl Open {
    pub fn new() -> Self {
        OPEN.fetch_add(1, Ordering::Relaxed);
        Open(())
    }
}

impl Default for Open {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn open() -> usize {
    OPEN.load(Ordering::Relaxed)
}

pub fn listening() {
    LISTENING.store(true, Ordering::Release);
}

pub fn launched() {
    if !LISTENING.load(Ordering::Acquire) {
        crate::durability::failpoint("spawn-before-listen");
    }
    *LAUNCHED.lock().unwrap_or_else(|p| p.into_inner()) = true;
    LAUNCH.notify_all();
}

pub fn await_first_launch() {
    if !crate::durability::failpoint::hit("await-launch") {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut done = LAUNCHED.lock().unwrap_or_else(|p| p.into_inner());
    while !*done {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        done = LAUNCH
            .wait_timeout(done, left)
            .map(|(guard, _)| guard)
            .unwrap_or_else(|p| p.into_inner().0);
    }
}

pub fn rotate_log(state: &Path) {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let Some(stat) = job_sys::fs::status(2)
        .ok()
        .filter(|stat| (stat.st_size as u64) > crate::ondemand::LOG_ROTATE_BYTES)
    else {
        return;
    };
    let log = state.join(crate::ondemand::LOG);
    if fs::metadata(&log).map_or(true, |meta| meta.ino() != stat.st_ino) {
        return;
    }
    if fs::rename(&log, state.join(format!("{}.1", crate::ondemand::LOG))).is_err() {
        return;
    }
    let Ok(fresh) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&log)
    else {
        return;
    };
    let _ = job_sys::fs::duplicate_onto(fresh.as_raw_fd(), 1);
    let _ = job_sys::fs::duplicate_onto(fresh.as_raw_fd(), 2);
}

#[derive(Default)]
pub struct Quiet {
    since: Option<Instant>,
}

impl Quiet {
    pub fn due(&mut self, idle: bool, period: Duration) -> bool {
        if !idle {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        since.elapsed() >= period
    }
}

fn received(signals: &OwnedFd) -> Option<libc::c_int> {
    super::stop::received(signals)
        .into_iter()
        .find(|signal| *signal != libc::SIGHUP)
}

pub fn waited_for_start(state: &Path, signals: &OwnedFd) -> io::Result<fs::File> {
    let mut file = startlock::open(state)?;
    if !startlock::try_lock(&file)? {
        log::info(&format!(
            "job daemon: {}",
            message(
                "waiting for the start lock, which {holder} holds",
                &[(
                    "holder",
                    startlock::holder(state).unwrap_or_else(|| message("an unnamed process", &[]))
                )],
            )
        ));
        let (done, told) = job_sys::fs::pipe(0)?;
        let waiting = file.try_clone()?;
        std::thread::spawn(move || {
            let _ = startlock::lock(&waiting);
            let _ = job_sys::fs::write_to(told.as_raw_fd(), &[1]);
        });
        loop {
            let mut fds = [
                libc::pollfd {
                    fd: signals.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: done.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            if job_sys::process::poll(&mut fds, -1).is_err() {
                continue;
            }
            if fds[0].revents != 0
                && let Some(signal) = received(signals)
            {
                log::info(&format!(
                    "job daemon: {}",
                    message(
                        "{signal} before the service started; it ends without touching the state directory",
                        &[("signal", super::stop::name(signal).to_owned())],
                    )
                ));
                std::process::exit(0);
            }
            if fds[1].revents != 0 {
                break;
            }
        }
    }
    startlock::note(
        &mut file,
        &format!("jobd (pid {}) starting", std::process::id()),
    );
    Ok(file)
}
