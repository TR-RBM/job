use std::io;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

pub const NAMES: [&str; 43] = [
    "launch-confirm-delay",
    "audit-partial-write",
    "audit-before-end",
    "liveness-unknown",
    "submit-after-index",
    "submit-after-publish",
    "launch-after-starting",
    "launch-after-spawn",
    "launch-identity-save",
    "launch-after-identity",
    "finalize-save",
    "shim-after-exit-record",
    "shim-before-result",
    "shim-result-save",
    "cancel-batch-after-publish",
    "cancel-batch-sync",
    "cancel-batch-before-settle",
    "starter-panic",
    "ticker-panic",
    "request-panic",
    "request-pause",
    "command-panic",
    "stop-after-drain",
    "capture-late",
    "recorder-finish-delay",
    "after-service-record",
    "spawn-before-listen",
    "await-launch",
    "idle-before-unlink",
    "idle-after-unlink",
    "idle-after-drain",
    "recovery-hold",
    "state-hold",
    "request-crash",
    "removal-after-release",
    "removal-after-move",
    "removal-after-templates",
    "state-records",
    "submit-after-environment",
    "record-refused",
    "after-state-records",
    "launch-before-sync",
    "end-after-archive",
];

struct Point {
    name: String,
    hit: Option<u64>,
    seen: AtomicU64,
}

static POINTS: OnceLock<Vec<Point>> = OnceLock::new();

fn parse(text: &str) -> Vec<Point> {
    text.split(',')
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .map(|word| {
            let (name, hit) = match word.split_once('@') {
                Some((name, hit)) => (name, hit.parse().ok()),
                None => (word, None),
            };
            Point {
                name: name.to_owned(),
                hit,
                seen: AtomicU64::new(0),
            }
        })
        .collect()
}

fn points() -> &'static [Point] {
    POINTS.get_or_init(|| {
        std::env::var("JOB_FAILPOINT")
            .map(|text| parse(&text))
            .unwrap_or_default()
    })
}

fn armed(name: &str) -> bool {
    points().iter().any(|point| {
        point.name == name && {
            let count = point.seen.fetch_add(1, Ordering::Relaxed) + 1;
            point.hit.is_none_or(|hit| hit == count)
        }
    })
}

pub fn configured(name: &str) -> bool {
    points().iter().any(|point| point.name == name)
}

pub fn check() -> Result<(), String> {
    match points()
        .iter()
        .find(|point| !NAMES.contains(&point.name.as_str()))
    {
        Some(point) => Err(format!(
            "{}: {}",
            super::message("unknown failpoint in JOB_FAILPOINT"),
            point.name
        )),
        None => Ok(()),
    }
}

pub fn hold(name: &str, place: &std::path::Path) {
    if !armed(name) {
        return;
    }
    let release = place.join(format!("failpoint-{name}"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !release.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

pub fn refuses_record(root: &std::path::Path, id: u64) -> io::Result<()> {
    if configured("record-refused") && root.join("failpoint-refused").join(id.to_string()).exists()
    {
        return Err(io::Error::other(format!(
            "failpoint record-refused: the record of Job {id} is refused"
        )));
    }
    Ok(())
}

pub fn hit(name: &str) -> bool {
    armed(name)
}

pub fn failpoint(name: &str) {
    if armed(name) {
        if let Ok(pid) = libc::pid_t::try_from(std::process::id()) {
            let _ = job_sys::process::kill(pid, libc::SIGKILL);
        }
        job_sys::process::exit_now(137);
    }
}

pub fn fails(name: &str) -> io::Result<()> {
    if armed(name) {
        Err(io::Error::other(format!(
            "{}: {name}",
            super::message("injected failure at failpoint")
        )))
    } else {
        Ok(())
    }
}

#[expect(
    clippy::panic,
    reason = "a failpoint armed by a test makes the service panic at this place"
)]
pub fn panics(name: &str) {
    if armed(name) {
        panic!(
            "{}: {name}",
            super::message("injected failure at failpoint")
        );
    }
}

pub fn pause(name: &str) {
    delay(name, std::time::Duration::from_millis(1500));
}

pub fn delay(name: &str, duration: std::time::Duration) {
    if armed(name) {
        std::thread::sleep(duration);
    }
}
