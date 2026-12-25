use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::message;
use crate::service::{level, record, startlock};

pub const FIRST_DELAY: Duration = Duration::from_secs(1);

pub const DELAY_CAP: Duration = Duration::from_secs(60);

pub enum Outcome {
    Serving,
    Stopped,
    Started,
    Failed(String),
}

pub struct Watch {
    stop: OwnedFd,
    notes: Arc<Mutex<Vec<String>>>,
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    job_sys::fs::pipe(libc::O_NONBLOCK)
}

fn changes(state: &Path) -> Option<OwnedFd> {
    // SAFETY: inotify_init1 takes flags only and touches no memory.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if fd < 0 {
        return None;
    }
    // SAFETY: inotify_init1 returned a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let path = std::ffi::CString::new(state.as_os_str().as_encoded_bytes()).ok()?;
    let mask = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_CLOSE_WRITE;
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    (unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), mask) } >= 0).then_some(fd)
}

fn relevant(fd: RawFd) -> bool {
    let mut bytes = [0u8; 4096];
    let mut found = false;
    loop {
        let read = job_sys::fs::read_from(fd, &mut bytes).unwrap_or(0);
        if read == 0 {
            return found;
        }
        let mut at = 0usize;
        let end = read;
        let header = std::mem::size_of::<libc::inotify_event>();
        while at + header <= end {
            let length = u32::from_ne_bytes([
                bytes[at + 12],
                bytes[at + 13],
                bytes[at + 14],
                bytes[at + 15],
            ]) as usize;
            let name = &bytes[(at + header).min(end)..(at + header + length).min(end)];
            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
            if name == record::FILE.as_bytes() {
                found = true;
            }
            at += header + length;
        }
    }
}

fn until_changed(
    stopped: RawFd,
    changed: RawFd,
    ended: Option<RawFd>,
    timeout: Option<Duration>,
) -> bool {
    let deadline = timeout.map(|timeout| std::time::Instant::now() + timeout);
    loop {
        let left =
            deadline.map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            return true;
        }
        let mut fds = vec![stopped, changed];
        fds.extend(ended);
        let woken = wait(&fds, left);
        if woken[0] {
            return false;
        }
        if woken.get(2).copied().unwrap_or(false) {
            return true;
        }
        if woken[1] && relevant(changed) {
            return true;
        }
    }
}

fn wait(fds: &[RawFd], timeout: Option<Duration>) -> Vec<bool> {
    let mut polled: Vec<libc::pollfd> = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let millis = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
    if !job_sys::process::poll(&mut polled, millis).is_ok_and(|ready| ready > 0) {
        return vec![false; fds.len()];
    }
    polled.iter().map(|p| p.revents != 0).collect()
}

pub fn watch(state: &Path, id: u64) -> io::Result<Watch> {
    let (stopped, stop) = pipe()?;
    let notes = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&notes);
    let state = state.to_path_buf();
    std::thread::Builder::new()
        .name("watch".to_owned())
        .spawn(move || {
            crate::service::access::enter_service();
            watching(&state, id, &stopped, &kept)
        })?;
    Ok(Watch { stop, notes })
}

impl Watch {
    pub fn end(self) -> Vec<String> {
        let _ = job_sys::fs::write_to(self.stop.as_raw_fd(), &[1]);
        self.notes.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

fn watching(state: &Path, id: u64, stopped: &OwnedFd, notes: &Mutex<Vec<String>>) {
    let Some(changed) = changes(state) else {
        return;
    };
    let mut delay = FIRST_DELAY;
    let (stopped, changed) = (stopped.as_raw_fd(), changed.as_raw_fd());
    loop {
        let named = record::read(state);
        let handle = named.as_ref().and_then(|record| {
            crate::process::Handle::open(record.pid, Some(record.start_ticks))
                .ok()
                .filter(|handle| handle.alive().unwrap_or(false))
        });
        if handle.is_some() || named.is_none() {
            if !until_changed(
                stopped,
                changed,
                handle.as_ref().map(|h| h.as_raw_fd()),
                None,
            ) {
                return;
            }
            continue;
        }
        match restart(state, id) {
            Outcome::Started => delay = FIRST_DELAY,
            Outcome::Serving => {
                if !until_changed(stopped, changed, None, Some(FIRST_DELAY)) {
                    return;
                }
            }
            Outcome::Stopped => {
                if !until_changed(stopped, changed, None, None) {
                    return;
                }
            }
            Outcome::Failed(reason) => {
                notes
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(reason.clone());
                eprintln!("{reason}");
                if wait(&[stopped], Some(delay))[0] {
                    return;
                }
                delay = (delay * 2).min(DELAY_CAP);
            }
        }
    }
}

pub fn restart(state: &Path, id: u64) -> Outcome {
    let Ok(mut lock) = startlock::open(state) else {
        return Outcome::Failed(failure(id, &message("cannot open the start lock", &[])));
    };
    if startlock::lock(&lock).is_err() {
        return Outcome::Failed(failure(id, &message("cannot take the start lock", &[])));
    }
    match startlock::store_held(state) {
        Ok(true) => return Outcome::Serving,
        Ok(false) => {}
        Err(error) => return Outcome::Failed(failure(id, &error.to_string())),
    }
    let Some(named) = record::read(state) else {
        return Outcome::Stopped;
    };
    if !named.restarted_by_supervisors() {
        return Outcome::Stopped;
    }
    if !named.binary.exists() {
        return Outcome::Failed(failure(
            id,
            &message(
                "the program {path} that service.json names does not exist, so nothing is started",
                &[("path", named.binary.display().to_string())],
            ),
        ));
    }
    startlock::note(
        &mut lock,
        &format!(
            "job supervisor of Job {id} (pid {}) restarting the service",
            std::process::id()
        ),
    );
    match launch(state, &named.socket, &named.binary, lock) {
        Ok((ready, log, offset)) => match super::readiness(&ready, level::READY_WAIT) {
            Some(true) => Outcome::Started,
            Some(false) => Outcome::Failed(failure(id, &super::reason(&log, offset))),
            None => Outcome::Failed(failure(
                id,
                &message(
                    "it did not report readiness within {seconds} s",
                    &[("seconds", level::READY_WAIT.as_secs().to_string())],
                ),
            )),
        },
        Err(error) => Outcome::Failed(failure(id, &error.to_string())),
    }
}

fn failure(id: u64, reason: &str) -> String {
    message(
        "{time}: the supervisor of Job {id} could not restart the service that crashed: {reason}",
        &[
            ("time", crate::service::log::now()),
            ("id", id.to_string()),
            ("reason", reason.to_owned()),
        ],
    )
}

fn launch(
    state: &Path,
    socket: &Path,
    binary: &Path,
    lock: fs::File,
) -> io::Result<(OwnedFd, PathBuf, u64)> {
    let listener = super::bind(socket)?;
    let (ready, signal) = super::pipe()?;
    let log = super::log_file(state);
    let offset = fs::metadata(&log).map_or(0, |meta| meta.len());
    let prepared = super::spawn::Prepared::new(
        binary,
        "jobd",
        &super::arguments(listener.as_raw_fd(), signal.as_raw_fd(), lock.as_raw_fd()),
        &log,
        vec![listener.as_raw_fd(), signal.as_raw_fd(), lock.as_raw_fd()],
        &[],
    )?;
    prepared.beside_parent()?;
    drop(prepared);
    drop(signal);
    drop(listener);
    drop(lock);
    Ok((ready, log, offset))
}

pub fn done(store: &crate::store::Store, id: u64) {
    let request = crate::model::Request::Done { id };
    let told = |socket: &Path| crate::client::call_unbounded(socket, &request);
    let socket = store.socket();
    let first = told(&socket).or_else(|error| match record::read(&store.root) {
        Some(named) if named.socket != socket => told(&named.socket),
        _ => Err(error),
    });
    let Err(error) = first else {
        return;
    };
    if !matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ) {
        return;
    }
    match restart(&store.root, id) {
        Outcome::Started => {
            if let Some(named) = record::read(&store.root) {
                let _ = told(&named.socket);
            }
        }
        Outcome::Failed(reason) => eprintln!("{reason}"),
        Outcome::Serving | Outcome::Stopped => {}
    }
}
