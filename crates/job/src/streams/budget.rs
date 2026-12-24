use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

use crate::model::Job;
use crate::store::Store;

const RUNNING_EVERY_MS: u64 = 1_000;
const VERIFY_EVERY_MS: u64 = 10_000;
const LOOKED_UP_PER_LOCK: usize = 4096;

fn recorded(name: &str) -> bool {
    matches!(name, "output.log" | "output.tail0" | "output.tail1")
        || (name.starts_with("streams-") && name.ends_with(".bin"))
}

fn files(directory: &Path) -> Vec<(PathBuf, u64)> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(recorded))
        .filter_map(|entry| {
            let metadata = fs::symlink_metadata(entry.path()).ok()?;
            metadata.is_file().then(|| (entry.path(), metadata.len()))
        })
        .collect()
}

fn sum(files: &[(PathBuf, u64)]) -> u64 {
    files.iter().map(|(_, bytes)| bytes).sum()
}

fn mark(directory: &Path, bytes: u64) {
    let streams = directory.join("streams.json");
    let held = if directory
        .file_name()
        .is_some_and(|name| name == crate::store::RUN)
    {
        directory.parent().unwrap_or(directory)
    } else {
        directory
    };
    if let Ok(mut meta) = super::read_metadata(&streams) {
        meta.trimmed_bytes = Some(meta.trimmed_bytes.unwrap_or(0).saturating_add(bytes));
        meta.segments.clear();
        let _ = crate::store::write_json(&streams, &meta);
    }
    let number = |path: &Path| -> Option<u64> { path.file_name()?.to_str()?.parse().ok() };
    let (id, attempt) = match held.parent() {
        Some(parent) if parent.file_name().is_some_and(|name| name == "attempts") => {
            (parent.parent().and_then(number), number(held))
        }
        _ => (number(held), None),
    };
    let Some(id) = id else {
        return;
    };
    let Some(attempt) = attempt.or_else(|| {
        crate::statelog::service::job(id)
            .flatten()
            .map(|job| job.attempt)
    }) else {
        return;
    };
    crate::store::shadowed(crate::statelog::service::patched(id, attempt, |job| {
        trimmed(job, bytes);
    }));
}

fn trimmed(job: &mut serde_json::Value, bytes: u64) -> bool {
    let Some(result) = job.get_mut("result").filter(|result| result.is_object()) else {
        return false;
    };
    if !result
        .get("output_retention")
        .is_some_and(|retention| retention.is_object())
    {
        result["output_retention"] = serde_json::json!({});
    }
    let before = result["output_retention"]["trimmed_bytes"]
        .as_u64()
        .unwrap_or(0);
    result["output_retention"]["trimmed_bytes"] = before.saturating_add(bytes).into();
    true
}

fn whole(directory: &Path) -> u64 {
    let own = sum(&files(directory));
    let archived: u64 = fs::read_dir(directory.join("attempts"))
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| sum(&files(&entry.path())))
                .sum()
        })
        .unwrap_or(0);
    own.saturating_add(archived)
}

/// Whether no attempt of the Job has recorded output left, told by its folders alone. Asked only
/// of a Job whose record or index entry was read, so an unreadable record is still found.
fn bare(store: &Store, id: u64) -> bool {
    files(&store.supervised(id)).is_empty()
        && fs::read_dir(store.job_dir(id).join("attempts")).map_or_else(
            |error| error.kind() == std::io::ErrorKind::NotFound,
            |entries| {
                entries
                    .flatten()
                    .all(|entry| files(&entry.path()).is_empty())
            },
        )
}

struct Recording {
    directory: PathBuf,
    files: Vec<(PathBuf, u64)>,
    bytes: u64,
}

#[derive(Default)]
struct Account {
    trimmable: Vec<Recording>,
    kept: u64,
    unreadable: bool,
}

#[derive(Clone, Copy, Default)]
struct Sums {
    trimmable: u64,
    kept: u64,
    unreadable: bool,
}

impl Account {
    fn sums(&self) -> Sums {
        Sums {
            trimmable: self.trimmable.iter().map(|recording| recording.bytes).sum(),
            kept: self.kept,
            unreadable: self.unreadable,
        }
    }
}

fn account(store: &Store, id: u64, live: bool) -> Account {
    let mut found = Account::default();
    match crate::attempts::list(store, id) {
        Ok(attempts) => {
            let current = attempts.last().map(|job| job.attempt);
            for job in attempts {
                let Some(directory) = job.log.parent().map(Path::to_owned) else {
                    continue;
                };
                let files = files(&directory);
                let bytes = sum(&files);
                if job.state.terminal() && bytes > 0 {
                    found.trimmable.push(Recording {
                        directory,
                        files,
                        bytes,
                    });
                } else if !(live && Some(job.attempt) == current) {
                    found.kept = found.kept.saturating_add(bytes);
                }
            }
        }
        Err(_) if !crate::statelog::service::attached() => {
            let directory = store.supervised(id);
            let files: Vec<_> = files(&directory)
                .into_iter()
                .filter(|(path, _)| path.ends_with("output.log"))
                .collect();
            let bytes = sum(&files);
            if bytes > 0 {
                found.trimmable.push(Recording {
                    directory,
                    files,
                    bytes,
                });
            }
        }
        Err(_) => {
            let directory = store.supervised(id);
            let running = if live { sum(&files(&directory)) } else { 0 };
            found.kept = whole(&directory).saturating_sub(running);
            found.unreadable = true;
        }
    }
    found
}

#[derive(Default)]
pub struct Ledger {
    trimmable: BTreeMap<u64, u64>,
    kept: BTreeMap<u64, u64>,
    trimmable_total: u64,
    kept_total: u64,
    unreadable: BTreeSet<u64>,
    running: u64,
    running_ms: Option<u64>,
    known: bool,
    pending: bool,
    dirty: BTreeSet<u64>,
    verifying: Option<BTreeSet<u64>>,
    verify: bool,
    verified_ms: Option<u64>,
    decided: Option<u64>,
}

impl Ledger {
    fn total(&self) -> u64 {
        self.trimmable_total
            .saturating_add(self.kept_total)
            .saturating_add(self.running)
    }

    fn record(&mut self, id: u64, found: Sums) {
        if let Some(bytes) = self.trimmable.remove(&id) {
            self.trimmable_total = self.trimmable_total.saturating_sub(bytes);
        }
        if let Some(bytes) = self.kept.remove(&id) {
            self.kept_total = self.kept_total.saturating_sub(bytes);
        }
        let trimmable = found.trimmable;
        if trimmable > 0 {
            self.trimmable.insert(id, trimmable);
            self.trimmable_total = self.trimmable_total.saturating_add(trimmable);
        }
        if found.kept > 0 {
            self.kept.insert(id, found.kept);
            self.kept_total = self.kept_total.saturating_add(found.kept);
        }
        if found.unreadable {
            if self.unreadable.insert(id) {
                crate::service::log::warning(&format!(
                    "job daemon: {}",
                    super::text(
                        "the record of Job {id} cannot be read; its output is counted in the output budget and is never trimmed",
                        &[("id", id.to_string())],
                    )
                ));
            }
        } else {
            self.unreadable.remove(&id);
        }
    }

    fn forget(&mut self, id: u64) {
        self.record(id, Sums::default());
        self.dirty.remove(&id);
        self.touch(id);
    }

    fn touch(&mut self, id: u64) {
        if let Some(touched) = &mut self.verifying {
            touched.insert(id);
        }
    }

    fn settle(&mut self, store: &Store, live: &dyn Fn(u64) -> bool) {
        for id in std::mem::take(&mut self.dirty) {
            let found = account(store, id, live(id));
            self.record(id, found.sums());
        }
    }

    fn measure_running(&mut self, store: &Store, running: &[u64], now: u64) {
        self.running = running
            .iter()
            .map(|id| sum(&files(&store.supervised(*id))))
            .sum();
        self.running_ms = Some(now);
    }

    fn trim(&mut self, store: &Store, budget: u64, live: &dyn Fn(u64) -> bool) -> Vec<u64> {
        let mut removed = Vec::new();
        let mut passed = BTreeSet::new();
        while self.total() > budget {
            let Some(id) = self
                .trimmable
                .keys()
                .copied()
                .find(|id| !passed.contains(id))
            else {
                break;
            };
            passed.insert(id);
            self.touch(id);
            let found = account(store, id, live(id));
            self.record(id, found.sums());
            for recording in &found.trimmable {
                if self.total() <= budget {
                    break;
                }
                mark(&recording.directory, recording.bytes);
                for (path, _) in &recording.files {
                    let _ = fs::remove_file(path);
                }
                self.trimmable_total = self.trimmable_total.saturating_sub(recording.bytes);
                if let Some(bytes) = self.trimmable.get_mut(&id) {
                    *bytes = bytes.saturating_sub(recording.bytes);
                }
                removed.push(id);
            }
            if self.trimmable.get(&id) == Some(&0) {
                self.trimmable.remove(&id);
            }
        }
        removed
    }

    pub fn decide(
        &mut self,
        store: &Store,
        budget: u64,
        running: &[u64],
        live: &dyn Fn(u64) -> bool,
        now: u64,
    ) -> Vec<u64> {
        if !self.known {
            self.pending = true;
            return Vec::new();
        }
        self.settle(store, live);
        if self
            .running_ms
            .is_none_or(|at| now.saturating_sub(at) >= RUNNING_EVERY_MS)
        {
            self.measure_running(store, running, now);
        }
        if self.total() > budget && self.running_ms != Some(now) {
            self.measure_running(store, running, now);
        }
        let removed = self.trim(store, budget, live);
        self.pending = false;
        self.decided = Some(self.total());
        removed
    }

    #[cfg(test)]
    pub fn measured(store: &Store, ids: &[u64]) -> Ledger {
        let mut ledger = Ledger {
            known: true,
            ..Ledger::default()
        };
        for id in ids {
            let found = account(store, *id, false);
            ledger.record(*id, found.sums());
        }
        ledger
    }
}

static LEDGER: Mutex<Option<Ledger>> = Mutex::new(None);
static VERIFY: Condvar = Condvar::new();

fn with<T>(change: impl FnOnce(&mut Ledger) -> T) -> T {
    let mut ledger = LEDGER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    change(ledger.get_or_insert_with(Ledger::default))
}

pub fn touch(job: &Job) {
    with(|ledger| {
        ledger.touch(job.id);
        if job.state.terminal() && (job.started_ms.is_some() || job.attempt > 1) {
            ledger.dirty.insert(job.id);
        }
    });
}

pub fn removed(ids: impl IntoIterator<Item = u64>) {
    with(|ledger| {
        for id in ids {
            ledger.forget(id);
        }
    });
}

pub fn decide(
    store: &Store,
    budget: u64,
    running: &[u64],
    live: &dyn Fn(u64) -> bool,
    now: u64,
) -> Vec<u64> {
    let mut ledger = LEDGER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let ledger = ledger.get_or_insert_with(Ledger::default);
    let removed = ledger.decide(store, budget, running, live, now);
    if ledger.known
        && ledger
            .verified_ms
            .is_none_or(|at| now.saturating_sub(at) >= VERIFY_EVERY_MS)
    {
        ledger.verify = true;
        ledger.verified_ms = Some(now);
        VERIFY.notify_all();
    }
    removed
}

pub fn reverify() {
    with(|ledger| ledger.verified_ms = None);
}

pub fn begin() {
    with(|ledger| ledger.verifying = Some(BTreeSet::new()));
}

pub fn await_verification() {
    let mut ledger = LEDGER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    loop {
        let state = ledger.get_or_insert_with(Ledger::default);
        if std::mem::take(&mut state.verify) {
            state.verifying = Some(BTreeSet::new());
            return;
        }
        ledger = VERIFY
            .wait(ledger)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

pub struct Measured {
    found: BTreeMap<u64, Sums>,
    vanished: Vec<u64>,
    whole: bool,
}

/// The Jobs whose recorded output may differ from the ledger, by Job ID.
fn changeable(
    ids: &[u64],
    known: &[u64],
    live: &BTreeSet<u64>,
    unreadable: &BTreeSet<u64>,
) -> Vec<u64> {
    let (mut wanted, others): (Vec<u64>, Vec<u64>) = ids
        .iter()
        .copied()
        .partition(|id| live.contains(id) || unreadable.contains(id));
    let unmeasured: Vec<u64> = others
        .into_iter()
        .filter(|id| known.binary_search(id).is_err())
        .collect();
    for part in unmeasured.chunks(LOOKED_UP_PER_LOCK) {
        wanted.extend(crate::operations::journal::unknown(part));
    }
    wanted.sort_unstable();
    wanted
}

pub fn measure(store: &Store, live: &BTreeSet<u64>, whole: bool) -> Measured {
    let (mut known, unreadable): (Vec<u64>, BTreeSet<u64>) = with(|ledger| {
        (
            ledger
                .trimmable
                .keys()
                .chain(ledger.kept.keys())
                .copied()
                .collect(),
            ledger.unreadable.clone(),
        )
    });
    known.sort_unstable();
    known.dedup();
    let mut listed = store.job_directories();
    listed.sort_unstable();
    let vanished = known
        .iter()
        .copied()
        .filter(|id| listed.binary_search(id).is_err())
        .filter(|id| {
            fs::symlink_metadata(store.job_dir(*id))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
        .collect();
    let mut found = BTreeMap::new();
    let mut ids = store.job_ids();
    if crate::statelog::service::attached() {
        ids.extend(listed);
        ids.sort_unstable();
        ids.dedup();
    }
    if !whole {
        ids = changeable(&ids, &known, live, &unreadable);
    }
    for id in ids {
        let settled = !live.contains(&id) && !unreadable.contains(&id);
        if whole
            && settled
            && crate::operations::journal::unknown(&[id]).is_empty()
            && bare(store, id)
        {
            continue;
        }
        let measured = account(store, id, live.contains(&id)).sums();
        if whole && measured.trimmable == 0 && measured.kept == 0 && !measured.unreadable {
            continue;
        }
        found.insert(id, measured);
    }
    Measured {
        found,
        vanished,
        whole,
    }
}

pub fn merge(measured: Measured) {
    with(|ledger| {
        let touched = ledger.verifying.take().unwrap_or_default();
        let stale: Vec<u64> = if measured.whole {
            ledger
                .trimmable
                .keys()
                .chain(ledger.kept.keys())
                .chain(ledger.unreadable.iter())
                .copied()
                .filter(|id| !measured.found.contains_key(id))
                .collect()
        } else {
            measured.vanished.clone()
        };
        for id in stale {
            if !touched.contains(&id) {
                ledger.record(id, Sums::default());
            }
        }
        for (id, found) in &measured.found {
            if !touched.contains(id) {
                ledger.record(*id, *found);
            }
        }
        ledger.known = true;
    });
}

pub fn pending() -> bool {
    with(|ledger| ledger.pending)
}

pub fn passed() -> Option<u64> {
    with(|ledger| ledger.decided)
}

pub fn unreadable() -> Vec<u64> {
    with(|ledger| {
        if ledger.decided.is_some() {
            ledger.unreadable.iter().copied().collect()
        } else {
            Vec::new()
        }
    })
}

pub fn describe(ids: &[u64]) -> Option<String> {
    (!ids.is_empty()).then(|| {
        super::text(
            "output budget: the records of Jobs {ids} cannot be read; their output is counted and never trimmed",
            &[(
                "ids",
                ids.iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            )],
        )
    })
}
