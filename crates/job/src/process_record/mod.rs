use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use job_proctrace::{Report, Reports, Step};
use serde_json::{Value, json};

use crate::daemon::Shared;
use crate::daemon::client_service;
use crate::store::Store;

pub mod entries;
pub mod show;

use entries::Record;

const WAIT_MS: i32 = 250;
const ATTACHED_EVERY: Duration = Duration::from_secs(5);
pub const LIMIT_BYTES: u64 = 64 << 20;
const STATE: &str = "process-record.json";

/// How long a request waits for the record it asked for. The recorder looks every `WAIT_MS`.
const BEGIN_WAIT: Duration = Duration::from_secs(2);

type Attempt = (u64, u64);

/// The attempts whose record a request asked for and that the recorder has not begun yet.
struct Asked {
    reports: bool,
    attempts: BTreeSet<Attempt>,
}

static ASKED: Mutex<Asked> = Mutex::new(Asked {
    reports: false,
    attempts: BTreeSet::new(),
});
static BEGUN: Condvar = Condvar::new();

fn asked() -> MutexGuard<'static, Asked> {
    ASKED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Has the recorder begin the record of a running attempt that has none, and waits for it.
fn begin(store: &Store, id: u64, attempt: u64) {
    let runs = store
        .read_job(id)
        .is_some_and(|job| job.attempt == attempt && job.state.active());
    if !runs || store.job_dir(id).join(entries::FILE).exists() {
        return;
    }
    let mut waiting = asked();
    if !waiting.reports {
        return;
    }
    waiting.attempts.insert((id, attempt));
    let _ = BEGUN.wait_timeout_while(waiting, BEGIN_WAIT, |asked| {
        asked.reports && asked.attempts.contains(&(id, attempt))
    });
}

struct Recorder {
    store: Store,
    boot: String,
    unix_ms_at_boot: u64,
    pin: u64,
    lost: u64,
    last_ns: u64,
    learned_ns: u64,
    cgroups: HashMap<u64, Attempt>,
    running: BTreeMap<Attempt, Option<u32>>,
    records: BTreeMap<Attempt, Record>,
    chosen: BTreeMap<Attempt, bool>,
    touched: BTreeSet<Attempt>,
    outside: HashMap<(u32, u64), Report>,
}

fn clock_ns(which: libc::clockid_t) -> u64 {
    job_sys::process::clock(which)
        .map_or(0, |time| u64::try_from(time.as_nanos()).unwrap_or(u64::MAX))
}

fn below(directory: &Path, found: &mut Vec<u64>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if let Ok(metadata) = entry.metadata()
            && metadata.is_dir()
        {
            found.push(metadata.ino());
            below(&entry.path(), found);
        }
    }
}

fn members(directory: &Path, found: &mut Vec<entries::Living>) {
    let pids = fs::read_to_string(directory.join("cgroup.procs")).unwrap_or_default();
    found.extend(
        pids.lines()
            .filter_map(|pid| pid.parse().ok())
            .filter_map(entries::Living::of),
    );
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            members(&entry.path(), found);
        }
    }
}

fn regular(path: &Path, append: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    if append {
        options.append(true).create(true).mode(0o600);
    } else {
        options.read(true);
    }
    let file = options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

fn text(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    regular(path, false)?.read_to_string(&mut text)?;
    Ok(text)
}

fn place(store: &Store, id: u64, attempt: u64, current: Option<u64>) -> Option<PathBuf> {
    let current = current?;
    if current == attempt {
        Some(store.job_dir(id))
    } else if current > attempt {
        Some(store.job_dir(id).join("attempts").join(attempt.to_string()))
    } else {
        None
    }
}

fn current(store: &Store, id: u64) -> Option<u64> {
    store.read_job(id).map(|job| job.attempt)
}

pub fn answer(store: &Store, id: u64, attempt: Option<u64>) -> crate::model::Response {
    let failed = |message: String| crate::model::Response::Error { message };
    let Some(current) = current(store, id) else {
        return failed("no such Job".to_owned());
    };
    let attempt = attempt.unwrap_or(current);
    begin(store, id, attempt);
    let Some(text) = place(store, id, attempt, self::current(store, id))
        .and_then(|directory| text(&directory.join(entries::FILE)).ok())
    else {
        return failed(format!(
            "attempt {attempt} of job {id} has no record of its processes; it is kept from the start with --history, and otherwise from the first job history while the Job runs, where job-proctrace reports the processes of the service"
        ));
    };
    crate::model::Response::History {
        schema_version: 1,
        entries: text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect(),
    }
}

pub struct Piece {
    pub attempt: u64,
    pub entries: Vec<Value>,
    pub position: u64,
    pub more: bool,
}

pub enum Absent {
    Job,
    Record,
    Position,
    Damaged,
}

pub fn piece(
    store: &Store,
    id: u64,
    attempt: Option<u64>,
    position: u64,
    most: u64,
) -> Result<Piece, Absent> {
    let current = current(store, id).ok_or(Absent::Job)?;
    let attempt = attempt.unwrap_or(current);
    begin(store, id, attempt);
    let path = place(store, id, attempt, self::current(store, id))
        .ok_or(Absent::Record)?
        .join(entries::FILE);
    let mut file = regular(&path, false).map_err(|_| Absent::Record)?;
    let length = file.metadata().map_err(|_| Absent::Record)?.len();
    if position > length {
        return Err(Absent::Position);
    }
    if position > 0 {
        let mut before = [0u8; 1];
        file.seek(SeekFrom::Start(position - 1))
            .and_then(|_| file.read_exact(&mut before))
            .map_err(|_| Absent::Record)?;
        if before[0] != b'\n' {
            return Err(Absent::Position);
        }
    }
    let mut bytes = Vec::new();
    file.take(most)
        .read_to_end(&mut bytes)
        .map_err(|_| Absent::Record)?;
    let whole = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |last| last + 1);
    if whole == 0 && bytes.len() as u64 == most {
        return Err(Absent::Damaged);
    }
    let entries = bytes[..whole]
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    let position = position + whole as u64;
    Ok(Piece {
        attempt,
        entries,
        position,
        more: whole > 0 && position < length,
    })
}

impl Recorder {
    fn learn(&mut self, shared: &Shared, deep: bool) {
        let at_ns = clock_ns(libc::CLOCK_BOOTTIME);
        let running = client_service::seen(shared, |seen| seen.running());
        self.learned_ns = at_ns;
        self.running = running
            .iter()
            .map(|subject| {
                (
                    (subject.id, subject.attempt),
                    subject.supervisor.map(|pid| pid as u32),
                )
            })
            .collect();
        for subject in &running {
            let attempt = (subject.id, subject.attempt);
            let store = &self.store;
            self.chosen.entry(attempt).or_insert_with(|| {
                subject.history || store.job_dir(subject.id).join(entries::FILE).exists()
            });
            let Some(cgroup) = &subject.cgroup else {
                continue;
            };
            let Ok(metadata) = fs::metadata(cgroup) else {
                continue;
            };
            self.cgroups.insert(metadata.ino(), attempt);
            if deep {
                let mut inner = Vec::new();
                below(cgroup, &mut inner);
                for id in inner {
                    self.cgroups.insert(id, attempt);
                }
            }
        }
    }

    fn recorded(&self, attempt: Attempt) -> bool {
        self.chosen.get(&attempt).copied().unwrap_or(false)
    }

    /// Begins the records that were asked for, with the processes that live now.
    ///
    fn begin(&mut self, shared: &Shared) {
        let attempts = asked().attempts.clone();
        if attempts.is_empty() {
            return;
        }
        let subjects = client_service::seen(shared, |seen| seen.running());
        self.learn(shared, true);
        for subject in subjects {
            let attempt = (subject.id, subject.attempt);
            if !attempts.contains(&attempt) || self.recorded(attempt) {
                continue;
            }
            self.chosen.insert(attempt, true);
            let at_ns = clock_ns(libc::CLOCK_BOOTTIME);
            let mut living = Vec::new();
            if let Some(cgroup) = &subject.cgroup {
                members(cgroup, &mut living);
            }
            self.record(attempt).found(at_ns, &living);
        }
        self.write(shared);
        asked()
            .attempts
            .retain(|attempt| !attempts.contains(attempt));
        BEGUN.notify_all();
    }

    fn record(&mut self, attempt: Attempt) -> &mut Record {
        let store = &self.store;
        self.records.entry(attempt).or_insert_with(|| {
            place(store, attempt.0, attempt.1, current(store, attempt.0))
                .and_then(|directory| text(&directory.join(entries::FILE)).ok())
                .map(|text| Record::resume(&text))
                .unwrap_or_default()
        })
    }

    fn take(&mut self, shared: &Shared, batch: &[Report]) {
        for report in batch {
            self.last_ns = self.last_ns.max(report.at_ns);
            if report.cgroup == 0 {
                self.outside.insert((report.pid, report.start_ns), *report);
                continue;
            }
            let outside = self.outside.remove(&(report.pid, report.start_ns));
            if outside.is_some() {
                self.learn(shared, false);
            }
            if !self.cgroups.contains_key(&report.cgroup) && report.at_ns > self.learned_ns {
                self.learn(shared, true);
            }
            let Some(&attempt) = self.cgroups.get(&report.cgroup) else {
                continue;
            };
            if !self.recorded(attempt) {
                continue;
            }
            let supervisor = self.running.get(&attempt).copied().flatten();
            self.touched.insert(attempt);
            self.record(attempt)
                .take(report, outside.as_ref(), supervisor);
        }
    }

    fn remembered(&self) -> u64 {
        let Ok(text) = text(&self.store.root.join(STATE)) else {
            return 0;
        };
        let Ok(state) = serde_json::from_str::<Value>(&text) else {
            return 0;
        };
        if state["boot"].as_str() == Some(&self.boot) && state["pin"].as_u64() == Some(self.pin) {
            state["lost"].as_u64().unwrap_or(0)
        } else {
            0
        }
    }

    fn remember(&self) {
        let _ = crate::store::write_json(
            &self.store.root.join(STATE),
            &json!({"boot": self.boot, "pin": self.pin, "lost": self.lost}),
        );
    }

    fn gaps(&mut self, lost: u64) {
        if lost == self.lost {
            return;
        }
        if lost > self.lost {
            let missing = lost - self.lost;
            let at_ns = if self.last_ns == 0 {
                clock_ns(libc::CLOCK_BOOTTIME)
            } else {
                self.last_ns
            };
            let running: Vec<Attempt> = self
                .running
                .keys()
                .copied()
                .filter(|attempt| self.recorded(*attempt))
                .collect();
            for attempt in running {
                self.record(attempt);
            }
            for (attempt, record) in &mut self.records {
                if self.running.contains_key(attempt) || !record.idle() {
                    record.gap(at_ns, missing);
                }
            }
        }
        self.lost = lost;
        self.remember();
    }

    fn write(&mut self, shared: &Shared) {
        let pending: Vec<Attempt> = self
            .records
            .iter()
            .filter(|(_, record)| record.pending())
            .map(|(&attempt, _)| attempt)
            .collect();
        if pending.is_empty() {
            return;
        }
        let known: Vec<Option<u64>> = client_service::seen(shared, |seen| {
            pending
                .iter()
                .map(|(id, _)| seen.jobs.get(id).map(|job| job.attempt))
                .collect()
        });
        for (&(id, attempt), known) in pending.iter().zip(known) {
            let known = known.or_else(|| current(&self.store, id));
            let Some(directory) =
                place(&self.store, id, attempt, known).filter(|directory| directory.is_dir())
            else {
                self.records.remove(&(id, attempt));
                continue;
            };
            let store = &self.store;
            let Some(record) = self.records.get_mut(&(id, attempt)) else {
                continue;
            };
            let lines = record.written();
            let (boot, unix_ms_at_boot, at_ns) = (&self.boot, self.unix_ms_at_boot, self.last_ns);
            let written = (|| -> io::Result<bool> {
                let mut file = regular(&directory.join(entries::FILE), true)?;
                let size = file.metadata()?.len();
                if size == 0
                    && place(store, id, attempt, current(store, id)).as_ref() != Some(&directory)
                {
                    // A retry moved the files of this attempt after the directory was looked up.
                    fs::remove_file(directory.join(entries::FILE))?;
                    return Err(io::ErrorKind::NotFound.into());
                }
                let head = if size == 0 {
                    entries::head(boot, unix_ms_at_boot, id, attempt)
                } else {
                    String::new()
                };
                if size + lines.len() as u64 > LIMIT_BYTES {
                    file.write_all(format!("{head}{}", entries::full(at_ns)).as_bytes())?;
                    return Ok(true);
                }
                file.write_all(format!("{head}{lines}").as_bytes())?;
                Ok(false)
            })();
            match written {
                Ok(true) => record.fill(),
                Ok(false) => {}
                Err(_) if (lines.len() as u64) < LIMIT_BYTES => record.unwritten(lines),
                Err(_) => {}
            }
        }
    }

    fn refresh(&mut self, shared: &Shared) {
        self.learn(shared, false);
        let (running, touched) = (&self.running, &self.touched);
        self.records.retain(|attempt, record| {
            running.contains_key(attempt) || touched.contains(attempt) || record.pending()
        });
        let records = &self.records;
        self.chosen
            .retain(|attempt, _| running.contains_key(attempt) || records.contains_key(attempt));
        self.cgroups
            .retain(|_, attempt| running.contains_key(attempt) || records.contains_key(attempt));
        let supervisors: BTreeSet<u32> = running.values().flatten().copied().collect();
        let recent = self
            .last_ns
            .saturating_sub(ATTACHED_EVERY.as_nanos() as u64);
        self.outside.retain(|_, start| {
            start.at_ns >= recent
                || matches!(start.step, Step::Started { by_pid, .. } if supervisors.contains(&by_pid))
        });
        self.touched.clear();
    }
}

fn read(shared: &Shared, mut reports: Reports, store: Store) {
    let mut recorder = Recorder {
        store,
        boot: fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        unix_ms_at_boot: clock_ns(libc::CLOCK_REALTIME)
            .saturating_sub(clock_ns(libc::CLOCK_BOOTTIME))
            / 1_000_000,
        pin: reports.pin(),
        lost: 0,
        last_ns: 0,
        learned_ns: 0,
        cgroups: HashMap::new(),
        running: BTreeMap::new(),
        records: BTreeMap::new(),
        chosen: BTreeMap::new(),
        touched: BTreeSet::new(),
        outside: HashMap::new(),
    };
    recorder.lost = recorder.remembered();
    recorder.remember();
    recorder.learn(shared, true);
    let mut checked = Instant::now();
    let mut batch = Vec::new();
    loop {
        reports.wait(WAIT_MS);
        batch.clear();
        reports.drain(|report| batch.push(report));
        batch.sort_by_key(|report| report.at_ns);
        recorder.take(shared, &batch);
        let Ok(lost) = reports.lost() else {
            return;
        };
        recorder.gaps(lost);
        recorder.write(shared);
        recorder.begin(shared);
        if checked.elapsed() >= ATTACHED_EVERY {
            if !reports.attached() {
                return;
            }
            recorder.refresh(shared);
            checked = Instant::now();
        }
    }
}

/// Nobody waits for a record once no reports come, also when the recorder panicked.
struct Reporting;

impl Drop for Reporting {
    fn drop(&mut self) {
        let mut asked = asked();
        asked.reports = false;
        asked.attempts.clear();
        BEGUN.notify_all();
    }
}

pub fn run(shared: &Shared) {
    loop {
        let (store, tree) = client_service::seen(shared, |seen| {
            (seen.store.clone(), seen.tree.map(|tree| tree.root.clone()))
        });
        if let Some(reports) = tree.and_then(|tree| Reports::open(&tree).ok()) {
            asked().reports = true;
            let _reporting = Reporting;
            read(shared, reports, store);
        }
        std::thread::sleep(ATTACHED_EVERY);
    }
}
