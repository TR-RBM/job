use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::store::Store;

const FILE: &str = "unfinished.json";
const VERSION: u32 = 1;
const WAIT: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Mark {
    audit: Option<(u64, u64, u64)>,
    events: Option<(u64, u64, u64)>,
    next_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Index {
    version: u32,
    written_ms: u64,
    mark: Mark,
    jobs: Vec<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Absent,
    Changed,
    Unreadable,
    Unconfigured,
}

impl Reason {
    pub fn describe(self) -> &'static str {
        match self {
            Reason::Absent => "the service did not stop cleanly last time",
            Reason::Changed => "the state changed after the last clean stop",
            Reason::Unreadable => "the index of unfinished Jobs could not be read",
            Reason::Unconfigured => "no configuration file names the service profile",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    All(Reason),
    Unfinished(BTreeSet<u64>),
    Logged(BTreeSet<u64>),
}

impl Selection {
    pub fn ids(&self, store: &Store) -> Vec<u64> {
        match self {
            Selection::All(_) => store.job_ids(),
            Selection::Unfinished(ids) | Selection::Logged(ids) => ids.iter().copied().collect(),
        }
    }

    pub fn named(&self) -> Option<&BTreeSet<u64>> {
        match self {
            Selection::All(_) => None,
            Selection::Unfinished(ids) | Selection::Logged(ids) => Some(ids),
        }
    }

    pub fn whole(&self) -> bool {
        matches!(self, Selection::All(_))
    }
}

fn identity(path: &std::path::Path) -> Option<(u64, u64, u64)> {
    fs::symlink_metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino(), meta.len()))
}

fn mark(store: &Store) -> Mark {
    Mark {
        audit: identity(&store.root.join("audit/current.jsonl")),
        events: identity(&store.root.join("events/current.jsonl")),
        next_id: fs::read_to_string(store.root.join("next-id"))
            .ok()
            .map(|text| text.trim().to_owned()),
    }
}

pub fn take(store: &Store) -> io::Result<Selection> {
    use crate::statelog::service::Stop;
    let mark = serde_json::to_value(mark(store))?;
    match fs::remove_file(store.root.join(FILE)) {
        Ok(()) => fs::File::open(&store.root)?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(
        match crate::statelog::service::attach(&store.root, &mark, false)? {
            Stop::Clean(jobs) => Selection::Unfinished(jobs.into_iter().collect()),
            Stop::Absent => match crate::statelog::service::unfinished() {
                Some(ids) => Selection::Logged(ids),
                None => Selection::All(Reason::Absent),
            },
            Stop::Changed => Selection::All(Reason::Changed),
            Stop::Unreadable => Selection::All(Reason::Unreadable),
        },
    )
}

pub fn write(store: &Store, jobs: impl IntoIterator<Item = u64>) -> io::Result<()> {
    let index = Index {
        version: VERSION,
        written_ms: crate::shim::now_ms(),
        mark: mark(store),
        jobs: jobs.into_iter().collect(),
    };
    let index = serde_json::to_value(index)?;
    if !crate::statelog::service::attached() {
        crate::statelog::service::attach(&store.root, &index["mark"], true)?;
    }
    crate::statelog::service::detach(Some(index))
}

enum Phase {
    Complete,
    Pending(BTreeSet<u64>),
    Reading,
}

static PHASE: Mutex<Phase> = Mutex::new(Phase::Complete);
static READ: Condvar = Condvar::new();
/// One more than the last change before the ended Jobs were read; 0 when no client could have
/// taken a snapshot before that.
static READ_AT: AtomicU64 = AtomicU64::new(0);

pub fn defer(read_at_start: BTreeSet<u64>) {
    *PHASE.lock().unwrap_or_else(|p| p.into_inner()) = Phase::Pending(read_at_start);
}

pub fn claim() -> Option<BTreeSet<u64>> {
    let mut phase = PHASE.lock().unwrap_or_else(|p| p.into_inner());
    loop {
        match std::mem::replace(&mut *phase, Phase::Reading) {
            Phase::Pending(read) => return Some(read),
            Phase::Complete => {
                *phase = Phase::Complete;
                return None;
            }
            Phase::Reading => {
                phase = READ.wait(phase).unwrap_or_else(|p| p.into_inner());
            }
        }
    }
}

pub fn complete() {
    if crate::clientif::changes::wanted() {
        READ_AT.store(crate::clientif::changes::last() + 1, Ordering::Release);
    }
    *PHASE.lock().unwrap_or_else(|p| p.into_inner()) = Phase::Complete;
    READ.notify_all();
}

/// Whether a client that has seen the changes up to `seq` may hold a snapshot taken before the
/// ended Jobs were read.
///
pub fn seen_before(seq: u64) -> bool {
    !ended_read() || seq < READ_AT.load(Ordering::Acquire)
}

pub fn ended_read() -> bool {
    matches!(
        *PHASE.lock().unwrap_or_else(|p| p.into_inner()),
        Phase::Complete
    )
}

pub fn awaited() {
    let began = Instant::now();
    let mut phase = PHASE.lock().unwrap_or_else(|p| p.into_inner());
    while !matches!(*phase, Phase::Complete) {
        let Some(left) = WAIT.checked_sub(began.elapsed()) else {
            return;
        };
        phase = READ
            .wait_timeout(phase, left)
            .unwrap_or_else(|p| p.into_inner())
            .0;
    }
}
