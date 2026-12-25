//! Ends what a test's service started, also when the test fails half way.
//!
//! A test kills its service with SIGKILL. Supervisors, network holders and relays outlive it by design,
//! because a restarted service takes them over. Without this sweep they live on after the test, under
//! whatever process adopts orphans, and keep every descriptor they inherited.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::time::{Duration, Instant};

/// A process as found in /proc: its pid and the start time that tells it from a later one with the same pid.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Found {
    pub pid: i32,
    started: u64,
}

/// The test's own service `service` and every process with `state` as its JOB_STATE_DIR, with all their descendants.
/// The service hands JOB_STATE_DIR to its supervisors and holders, and a Job's environment is the submitting client's, which names it too.
pub fn of(state: &Path, service: Option<u32>) -> BTreeSet<Found> {
    let mut wanted = b"JOB_STATE_DIR=".to_vec();
    wanted.extend_from_slice(state.as_os_str().as_encoded_bytes());
    let own = std::process::id() as i32;
    let service = service.and_then(|pid| i32::try_from(pid).ok());
    let mut children: BTreeMap<i32, Vec<Found>> = BTreeMap::new();
    let mut roots = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let Some((parent, started)) = stat(pid) else {
            continue;
        };
        if pid == own {
            continue;
        }
        let found = Found { pid, started };
        children.entry(parent).or_default().push(found);
        if Some(pid) == service || names(pid, &wanted) {
            roots.push(found);
        }
    }
    let mut all = BTreeSet::new();
    while let Some(found) = roots.pop() {
        if all.insert(found) {
            roots.extend(children.get(&found.pid).into_iter().flatten());
        }
    }
    all
}

/// Stops every process of `state` so none can start another, then kills them all and waits until they are gone.
/// Each is signalled through a pidfd opened while its start time still matched, so a pid used again by another process is never hit.
pub fn end(state: &Path, service: Option<u32>) {
    let mut held: BTreeMap<Found, OwnedFd> = BTreeMap::new();
    for _ in 0..100 {
        let mut new = false;
        for found in of(state, service) {
            if held.contains_key(&found) {
                continue;
            }
            let Ok(pidfd) = job_sys::process::pidfd(found.pid) else {
                continue;
            };
            if stat(found.pid).map(|(_, started)| started) != Some(found.started) {
                continue;
            }
            let _ = job_sys::process::signal_pidfd(pidfd.as_raw_fd(), libc::SIGSTOP);
            held.insert(found, pidfd);
            new = true;
        }
        if !new {
            break;
        }
    }
    for pidfd in held.values() {
        let _ = job_sys::process::signal_pidfd(pidfd.as_raw_fd(), libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    for (found, pidfd) in &held {
        while running(found, pidfd) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Whether the process behind `pidfd` has not ended yet; an ended one leaves at most a zombie.
fn running(found: &Found, pidfd: &OwnedFd) -> bool {
    let mut watched = [libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    if job_sys::process::poll(&mut watched, 0).is_ok_and(|ready| ready > 0) {
        return false;
    }
    stat(found.pid).is_some_and(|(_, started)| started == found.started)
}

fn names(pid: i32, wanted: &[u8]) -> bool {
    std::fs::read(format!("/proc/{pid}/environ"))
        .unwrap_or_default()
        .split(|&byte| byte == 0)
        .any(|entry| entry == wanted)
}

/// The parent and the start time in clock ticks after boot, fields 4 and 22 of /proc/PID/stat.
fn stat(pid: i32) -> Option<(i32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = after.split_whitespace().collect();
    Some((fields.get(1)?.parse().ok()?, fields.get(19)?.parse().ok()?))
}
