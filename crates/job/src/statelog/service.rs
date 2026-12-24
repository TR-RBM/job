use std::collections::{BTreeMap, VecDeque};
use std::fmt::Debug;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::archive::Meta;
use super::disk::Directory;
use super::frame::BLOCK;
use super::log::{Hooks, Kind, Loaded, Log, Opened, Pending, Places, Replayed, Settings};
use super::writer::Waiter;
use crate::durability::idempotency::{AUTOMATIC_KEPT, automatic};
use crate::model::{Env, Job, State};

pub const SEGMENT_VARIABLE: &str = "JOB_STATE_LOG_SEGMENT";

pub const CHECK_VARIABLE: &str = "JOB_STATE_LOG_CHECK";

pub const RECORDS_FAILPOINT: &str = "state-records";

pub const RECORDS_DIRECTORY: &str = "failpoint-records";

pub(super) type Live = BTreeMap<u64, (Value, Keys)>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Keys {
    pub(super) env: Option<String>,
    pub(super) submitted: Option<String>,
}

impl Keys {
    pub(super) fn of(kept: &Value) -> Keys {
        Keys {
            env: kept["env"].as_str().map(str::to_owned),
            submitted: kept["submitted"].as_str().map(str::to_owned),
        }
    }

    fn each(&self) -> impl Iterator<Item = &String> {
        self.env.iter().chain(self.submitted.iter())
    }
}

pub(super) fn envelope(job: &Value, keys: &Keys) -> Value {
    json!({"job": job, "env": keys.env, "submitted": keys.submitted})
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reserved {
    pub digest: String,
    pub version: Option<u32>,
    pub id: u64,
}

pub(super) type Reservations = BTreeMap<(u32, String), Reserved>;

pub(super) enum Snapshot {
    Absent,
    Unreadable,
    Read(Value),
}

static NOTHING: Value = Value::Null;

impl Snapshot {
    pub(super) fn of(opened: &Opened) -> Snapshot {
        match opened.snapshot.as_deref() {
            None => Snapshot::Absent,
            Some(body) => serde_json::from_slice(body).map_or(Snapshot::Unreadable, Snapshot::Read),
        }
    }

    fn value(&self) -> &Value {
        match self {
            Snapshot::Read(kept) => kept,
            Snapshot::Absent | Snapshot::Unreadable => &NOTHING,
        }
    }
}

fn parsed(entry: &Replayed, wanted: &[Kind]) -> Option<Value> {
    if !wanted.contains(&entry.kind) {
        return None;
    }
    serde_json::from_slice(&entry.body).ok()
}

/// The Jobs whose removal is in these entries.
pub(super) fn removals(entries: &[Replayed]) -> std::collections::BTreeSet<u64> {
    entries
        .iter()
        .filter_map(|entry| parsed(entry, &[Kind::Removed])?["id"].as_u64())
        .collect()
}

/// When the service learned of the ends that were long past by then.
fn learned(snapshot: &Snapshot, entries: &[Replayed]) -> BTreeMap<u64, u64> {
    let mut found: BTreeMap<u64, u64> = snapshot.value()["learned"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, at)| Some((id.parse().ok()?, at.as_u64()?)))
        .collect();
    for entry in entries {
        let Some(body) = parsed(entry, &[Kind::Ended, Kind::Removed]) else {
            continue;
        };
        let Some(id) = body["id"].as_u64() else {
            continue;
        };
        if let Some(at) = body["learned"].as_u64() {
            found.insert(id, at);
        } else if entry.kind == Kind::Removed {
            found.remove(&id);
        }
    }
    found
}

pub(super) fn reservations(snapshot: &Snapshot, entries: &[Replayed]) -> Reservations {
    let mut found = Reservations::new();
    for held in snapshot.value()["idempotency"]
        .as_array()
        .into_iter()
        .flatten()
    {
        reserved(&mut found, held);
    }
    for entry in entries {
        let Some(body) = parsed(entry, &[Kind::Idempotency, Kind::Removed]) else {
            continue;
        };
        match entry.kind {
            Kind::Idempotency => reserved(&mut found, &body),
            Kind::Removed => {
                if let Some(id) = body["id"].as_u64() {
                    found.retain(|_, reserved| reserved.id != id);
                }
            }
            _ => {}
        }
    }
    found
}

fn reserved(found: &mut Reservations, body: &Value) {
    let (Some(owner), Some(key)) = (
        body["owner"]
            .as_u64()
            .and_then(|owner| u32::try_from(owner).ok()),
        body["key"].as_str(),
    ) else {
        return;
    };
    let place = (owner, key.to_owned());
    match (body["id"].as_u64(), body["digest"].as_str()) {
        (Some(id), Some(digest)) => {
            found.insert(
                place,
                Reserved {
                    digest: digest.to_owned(),
                    version: body["version"]
                        .as_u64()
                        .and_then(|version| u32::try_from(version).ok()),
                    id,
                },
            );
        }
        _ => {
            found.remove(&place);
        }
    }
}

struct Held {
    reservations: Reservations,
    fading: VecDeque<Fading>,
    log: Log<Arc<Directory>>,
    newest: u64,
    since_snapshot: u64,
    trim: u64,
    ends: Vec<(Meta, Vec<u8>)>,
    /// When the archive is tried again after it refused the ended Jobs.
    archive_again: Option<Instant>,
    /// The Jobs whose removal is in the state log and whose records are still in the archive, with the
    /// stored environments they let go.
    gone: Vec<(u64, Vec<String>)>,
    /// When the service learned of an end that was long past by then.
    learned: BTreeMap<u64, u64>,
    live: Live,
    next_id: u64,
    stage: Stage,
}

struct Fading {
    since: Instant,
    place: (u32, String),
    id: u64,
}

enum Stage {
    Ready,
    Pending(Pending<Arc<Directory>>),
    Loading,
    Failed(String),
}

const LOAD_WAIT: Duration = Duration::from_secs(120);

/// Chosen: a full disk is noticed again soon, and requests in between do not pay for the try.
const ARCHIVE_AGAIN: Duration = Duration::from_secs(1);

/// Segments of entries after which a running service writes a snapshot.
/// Chosen: a start after a crash then replays at most about three segments
/// (two plus the one being filled), and a snapshot, which holds the lock of
/// the state log through two syncs, comes about once an hour at a rate
/// of 64 MiB of entries in 26 minutes, measured on a busy desktop.
const TRIM_SEGMENTS: u64 = 2;

static HELD: Mutex<Option<Held>> = Mutex::new(None);

static LOADED: Condvar = Condvar::new();

type Guard = MutexGuard<'static, Option<Held>>;

fn whole(mut guard: Guard) -> io::Result<Guard> {
    let began = Instant::now();
    let mut said = false;
    loop {
        let Some(held) = guard.as_mut() else {
            return Ok(guard);
        };
        match std::mem::replace(&mut held.stage, Stage::Loading) {
            Stage::Ready => {
                held.stage = Stage::Ready;
                if said {
                    crate::service::log::info(&format!(
                        "job daemon: the index of ended Jobs is loaded; the request waited {} ms for it",
                        began.elapsed().as_millis()
                    ));
                }
                return Ok(guard);
            }
            Stage::Failed(reason) => {
                held.stage = Stage::Failed(reason.clone());
                return Err(io::Error::other(reason));
            }
            Stage::Pending(pending) => {
                drop(guard);
                let loaded = pending.load();
                guard = self::held();
                if let Some(held) = guard.as_mut() {
                    match loaded {
                        Ok(loaded) => held.installed(loaded),
                        Err(refusal) => {
                            held.stage = Stage::Failed(format!(
                                "the archive of ended Jobs cannot be opened: {refusal:?}"
                            ));
                        }
                    }
                }
                LOADED.notify_all();
            }
            Stage::Loading => {
                if !said {
                    crate::service::log::info(
                        "job daemon: a request needs an ended Job and waits for the index of ended Jobs, which is still being loaded",
                    );
                    said = true;
                }
                let Some(left) = LOAD_WAIT.checked_sub(began.elapsed()) else {
                    return Err(io::Error::other(format!(
                        "the index of ended Jobs was not loaded within {} s",
                        LOAD_WAIT.as_secs()
                    )));
                };
                guard = LOADED
                    .wait_timeout(guard, left)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
        }
    }
}

static CLAIMED: AtomicBool = AtomicBool::new(false);

pub fn claim() {
    CLAIMED.store(true, Ordering::Release);
}

pub fn claimed() -> bool {
    CLAIMED.load(Ordering::Acquire)
}

/// Loads the index of the archive; false when it cannot be opened, which the log then says.
///
pub fn warm() -> bool {
    whole(held())
        .inspect_err(|error| crate::service::log::error(&format!("job daemon: {error}")))
        .is_ok()
}

fn held() -> MutexGuard<'static, Option<Held>> {
    HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn refused(what: impl Debug) -> io::Error {
    io::Error::other(format!("the state log refused: {what:?}"))
}

fn refused_or_full(refusal: super::log::Refusal) -> io::Error {
    if refusal.full() {
        io::Error::new(
            io::ErrorKind::StorageFull,
            format!("the state log refused: {refusal:?}"),
        )
    } else {
        refused(refusal)
    }
}

fn place(root: &Path, name: &str) -> io::Result<Arc<Directory>> {
    let path = root.join(name);
    match std::fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    Ok(Arc::new(Directory::open(&path)?))
}

fn segment_asked() -> Option<u64> {
    std::env::var(SEGMENT_VARIABLE)
        .ok()
        .and_then(|text| text.parse::<u64>().ok())
        .filter(|size| *size >= 2 * BLOCK as u64 && size.is_multiple_of(BLOCK as u64))
}

pub fn keep_space(root: &Path) {
    super::reserve::open(root, segment_asked().unwrap_or(super::segment::SEGMENT));
}

fn settings() -> Settings {
    let mut settings = Settings::default();
    if let Some(size) = segment_asked() {
        settings.writer.segment = size;
        settings.archive = size;
        crate::service::log::info(&format!(
            "job daemon: {SEGMENT_VARIABLE} is set: new segments of the state log and of its archive hold {size} bytes"
        ));
    }
    settings
}

pub(super) fn attempt_of(job: &Value) -> u64 {
    job["attempt"].as_u64().unwrap_or(0)
}

pub(super) fn revision_of(job: &Value) -> u64 {
    job["revision"].as_u64().unwrap_or(0)
}

fn ended_state(job: &Value) -> bool {
    matches!(
        job["state"].as_str(),
        Some("Succeeded" | "Failed" | "Cancelled" | "Lost" | "Finished")
    )
}

#[derive(Default, serde::Deserialize)]
struct Head {
    id: Option<u64>,
    attempt: Option<u64>,
    next: Option<u64>,
    env: Option<String>,
    submitted: Option<String>,
    job: Option<JobHead>,
}

#[derive(Default, serde::Deserialize)]
struct JobHead {
    id: Option<u64>,
    attempt: Option<u64>,
}

impl Head {
    /// Reads only the fields a replay decides by, skipping the rest of the
    /// body without building it; a body the typed read refuses is read as a
    /// whole value with the same meaning.
    fn of(body: &[u8]) -> Option<Head> {
        if let Ok(head) = serde_json::from_slice(body) {
            return Some(head);
        }
        let whole: Value = serde_json::from_slice(body).ok()?;
        let text = |key: &str| whole[key].as_str().map(str::to_owned);
        Some(Head {
            id: whole["id"].as_u64(),
            attempt: whole["attempt"].as_u64(),
            next: whole["next"].as_u64(),
            env: text("env"),
            submitted: text("submitted"),
            job: whole.get("job").map(|job| JobHead {
                id: job["id"].as_u64(),
                attempt: job["attempt"].as_u64(),
            }),
        })
    }
}

enum Source {
    Held(Value),
    Entry(usize),
}

pub(super) fn replayed(snapshot: &mut Snapshot, entries: &[Replayed]) -> (Live, u64) {
    let mut next_id = snapshot.value()["next_id"].as_u64().unwrap_or(0);
    let mut found: BTreeMap<u64, (Source, u64, Keys)> = BTreeMap::new();
    let held = match snapshot {
        Snapshot::Read(kept) => kept.get_mut("live").map(Value::take),
        Snapshot::Absent | Snapshot::Unreadable => None,
    };
    if let Some(Value::Array(held)) = held {
        for mut held in held {
            let keys = Keys::of(&held);
            let job = held.get_mut("job").map(Value::take).unwrap_or_default();
            if let Some(id) = job["id"].as_u64() {
                let attempt = attempt_of(&job);
                found.insert(id, (Source::Held(job), attempt, keys));
            }
        }
    }
    for (at, entry) in entries.iter().enumerate() {
        if !matches!(
            entry.kind,
            Kind::Job | Kind::Ended | Kind::Removed | Kind::NextId
        ) {
            continue;
        }
        let Some(head) = Head::of(&entry.body) else {
            continue;
        };
        match entry.kind {
            Kind::Job => {
                let Some(job) = head.job else {
                    continue;
                };
                let Some(id) = job.id else {
                    continue;
                };
                let earlier = found
                    .get(&id)
                    .map(|(_, _, keys)| keys.clone())
                    .unwrap_or_default();
                let keys = match head.env {
                    Some(env) => Keys {
                        env: Some(env),
                        submitted: head.submitted.or(earlier.submitted),
                    },
                    None => earlier,
                };
                found.insert(id, (Source::Entry(at), job.attempt.unwrap_or(0), keys));
            }
            Kind::Ended => {
                if let Some(id) = head.id
                    && found
                        .get(&id)
                        .is_some_and(|(_, attempt, _)| Some(*attempt) == head.attempt)
                {
                    found.remove(&id);
                }
            }
            Kind::Removed => {
                if let Some(id) = head.id {
                    found.remove(&id);
                }
            }
            Kind::NextId => next_id = head.next.unwrap_or(next_id),
            _ => {}
        }
    }
    let live = found
        .into_iter()
        .map(|(id, (source, _, keys))| {
            let job = match source {
                Source::Held(job) => job,
                Source::Entry(at) => serde_json::from_slice::<Value>(&entries[at].body)
                    .ok()
                    .and_then(|mut body| body.get_mut("job").map(Value::take))
                    .unwrap_or_default(),
            };
            (id, (job, keys))
        })
        .collect();
    (live, next_id)
}

fn on_files(root: &Path) -> io::Result<BTreeMap<u64, Value>> {
    let mut found = BTreeMap::new();
    let entries = match std::fs::read_dir(root.join("jobs")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(found),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let Some(id): Option<u64> = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        if let Some(job) = std::fs::read(root.join("jobs").join(id.to_string()).join("job.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        {
            found.insert(id, job);
        }
    }
    Ok(found)
}

type Counts = BTreeMap<String, u64>;

fn hex(key: &[u8; 32]) -> String {
    key.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    let mut key = [0u8; 32];
    if text.len() != 64 {
        return None;
    }
    for (at, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    Some(key)
}

fn counted(snapshot: &Snapshot, entries: &[Replayed]) -> Option<Counts> {
    let Snapshot::Read(kept) = snapshot else {
        return None;
    };
    let mut counts: Counts = kept["blobs"]
        .as_object()?
        .iter()
        .filter_map(|(key, count)| Some((key.clone(), count.as_u64()?)))
        .collect();
    for entry in entries {
        let Some(body) = parsed(entry, &[Kind::Job, Kind::Removed]) else {
            continue;
        };
        match entry.kind {
            Kind::Job => {
                for key in body["released"].as_array().into_iter().flatten() {
                    if let Some(count) = key.as_str().and_then(|key| counts.get_mut(key)) {
                        *count = count.saturating_sub(1);
                    }
                }
                let held: Vec<&Value> = match &body["held"] {
                    Value::Array(keys) => keys.iter().collect(),
                    Value::Null => Vec::new(),
                    key => vec![key],
                };
                for key in held.into_iter().filter_map(Value::as_str) {
                    *counts.entry(key.to_owned()).or_default() += 1;
                }
            }
            Kind::Removed => {
                for key in body["released"].as_array().into_iter().flatten() {
                    if let Some(count) = key.as_str().and_then(|key| counts.get_mut(key)) {
                        *count = count.saturating_sub(1);
                    }
                }
            }
            _ => {}
        }
    }
    counts.retain(|_, count| *count > 0);
    Some(counts)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    Clean(Vec<u64>),
    Absent,
    Changed,
    Unreadable,
}

pub(super) fn stopped(snapshot: &Snapshot, entries: &[Replayed], mark: Option<&Value>) -> Stop {
    let kept = match snapshot {
        Snapshot::Absent => return Stop::Absent,
        Snapshot::Unreadable => return Stop::Unreadable,
        Snapshot::Read(kept) => kept,
    };
    let stop = &kept["stop"];
    if stop.is_null() || !entries.is_empty() {
        return Stop::Absent;
    }
    let Some(jobs) = stop["jobs"].as_array() else {
        return Stop::Unreadable;
    };
    if mark.is_some_and(|mark| stop["mark"] != *mark) {
        return Stop::Changed;
    }
    Stop::Clean(jobs.iter().filter_map(Value::as_u64).collect())
}

pub fn attach(root: &Path, mark: &Value, files: bool) -> io::Result<Stop> {
    let places = Places {
        root: Arc::new(Directory::open(root)?),
        log: place(root, "log")?,
        archive: place(root, "archive")?,
        blobs: place(root, "blobs")?,
    };
    let settings = settings();
    let trim = TRIM_SEGMENTS * settings.writer.segment;
    let (log, opened, pending) = Log::start(places, settings, Hooks::default()).map_err(refused)?;
    let fresh = opened.snapshot.is_none()
        && opened.entries.is_empty()
        && pending.untouched().map_err(refused)?;
    let mut snapshot = Snapshot::of(&opened);
    let reservations = reservations(&snapshot, &opened.entries);
    let learned = learned(&snapshot, &opened.entries);
    let stop = stopped(&snapshot, &opened.entries, Some(mark));
    let counts = counted(&snapshot, &opened.entries);
    let (live, next_id) = replayed(&mut snapshot, &opened.entries);
    let clean = matches!(stop, Stop::Clean(_)) && counts.is_some();
    let mut held = Held {
        reservations,
        fading: VecDeque::new(),
        log,
        newest: 0,
        since_snapshot: 0,
        trim,
        ends: Vec::new(),
        archive_again: None,
        gone: Vec::new(),
        learned,
        live,
        next_id,
        stage: Stage::Loading,
    };
    let given = crate::durability::failpoint::configured(RECORDS_FAILPOINT);
    if fresh || !clean || given {
        held.installed(pending.load().map_err(refused)?);
    } else {
        held.stage = Stage::Pending(pending);
    }
    if fresh {
        if files {
            held.imported(root)?;
        }
        held.snapshotted(None)?;
    } else {
        if matches!(held.stage, Stage::Ready) {
            held.removed_before(&opened.entries)?;
        }
        held.recounted(counts)?;
    }
    if clean {
        held.appended(Kind::Boot, &json!({"started_ms": crate::shim::now_ms()}))?;
        let waiter = held.log.waiter();
        waiter
            .wait(held.newest)
            .map_err(|_| io::Error::other("the state log has stopped"))?;
    }
    if given {
        held.given(root)?;
        crate::durability::failpoint("after-state-records");
    }
    held.fading = held.automatic();
    *self::held() = Some(held);
    Ok(stop)
}

pub fn unfinished() -> Option<std::collections::BTreeSet<u64>> {
    held()
        .as_ref()
        .filter(|held| matches!(held.stage, Stage::Ready))
        .map(|held| held.live.keys().copied().collect())
}

pub fn detach(stop: Option<Value>) -> io::Result<()> {
    let mut guard = held();
    if guard
        .as_ref()
        .is_some_and(|held| !held.ends.is_empty() || matches!(held.stage, Stage::Loading))
    {
        guard = whole(guard)?;
    }
    let Some(mut held) = guard.take() else {
        return Ok(());
    };
    drop(guard);
    while let Err(error) = held.ended() {
        if !super::disk::full(&error) || !super::reserve::given(1) {
            return Err(error);
        }
    }
    held.snapshotted(stop)
}

pub fn attached() -> bool {
    held().is_some()
}

fn code(state: &State) -> u8 {
    match state {
        State::Held => 0,
        State::Queued => 1,
        State::Starting => 2,
        State::Running => 3,
        State::Suspended => 4,
        State::Stopping => 5,
        State::Succeeded => 6,
        State::Failed => 7,
        State::Cancelled => 8,
        State::Lost => 9,
        State::Finished => 10,
    }
}

/// The state a record was archived with. None for `Finished`, whose outcome only the record tells,
/// and for a code no ended Job has.
fn ended_as(code: u8) -> Option<State> {
    [
        State::Succeeded,
        State::Failed,
        State::Cancelled,
        State::Lost,
    ]
    .into_iter()
    .find(|state| self::code(state) == code)
}

fn meta(job: &Job) -> Meta {
    Meta {
        id: job.id,
        attempt: u32::try_from(job.attempt).unwrap_or(u32::MAX),
        submitted_ms: job.submitted_ms,
        finished_ms: job.finished_ms.unwrap_or(0),
        state: code(&job.state),
        queue: job
            .queue_id
            .and_then(|queue| u32::try_from(queue).ok())
            .unwrap_or(0),
        owner: job.owner.unwrap_or(u32::MAX),
    }
}

impl Held {
    fn automatic(&self) -> VecDeque<Fading> {
        let since = Instant::now();
        self.reservations
            .iter()
            .filter(|((_, key), _)| automatic(key))
            .map(|(place, reserved)| Fading {
                since,
                place: place.clone(),
                id: reserved.id,
            })
            .collect()
    }

    fn faded(&mut self) {
        while let Some(fading) = self
            .fading
            .pop_front_if(|fading| fading.since.elapsed() >= AUTOMATIC_KEPT)
        {
            if self
                .reservations
                .get(&fading.place)
                .is_some_and(|reserved| reserved.id == fading.id)
            {
                self.reservations.remove(&fading.place);
            }
        }
    }

    /// A snapshot replaces the entries before it, so it is written only when no ended Job waits for the
    /// archive, and no removed one is still in it.
    fn snapshotted(&mut self, stop: Option<Value>) -> io::Result<()> {
        self.ended()?;
        if !self.gone.is_empty() {
            self.log
                .waiter()
                .wait(self.newest)
                .map_err(|_| io::Error::other("the state log has stopped"))?;
            self.entombed()?;
        }
        self.faded();
        let live: Vec<Value> = self
            .live
            .values()
            .map(|(job, keys)| envelope(job, keys))
            .collect();
        let blobs: Counts = self
            .log
            .blobs()
            .counts()
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(key, count)| (hex(&key), count))
            .collect();
        let idempotency: Vec<Value> = self
            .reservations
            .iter()
            .map(|((owner, key), reserved)| {
                json!({
                    "owner": owner,
                    "key": key,
                    "digest": reserved.digest,
                    "version": reserved.version,
                    "id": reserved.id,
                })
            })
            .collect();
        let body = serde_json::to_vec(&json!({
            "live": live,
            "next_id": self.next_id,
            "blobs": blobs,
            "idempotency": idempotency,
            "learned": self.learned,
            "stop": stop,
        }))?;
        self.appended(Kind::Checkpoint, &json!({"stop": !body.is_empty()}))?;
        self.log.snapshot(&body).map_err(refused)?;
        self.since_snapshot = 0;
        Ok(())
    }

    /// Takes the records of the removed Jobs out of the archive. Their removal has to be durable in the
    /// state log before, because only it tells which stored environments they let go.
    ///
    fn entombed(&mut self) -> io::Result<()> {
        if self.gone.is_empty() {
            return Ok(());
        }
        let ids: Vec<u64> = self.gone.iter().map(|(id, _)| *id).collect();
        super::reserve::used_for(|| self.log.remove_jobs(&ids).map_err(refused_or_full))?;
        let keys: Vec<_> = std::mem::take(&mut self.gone)
            .iter()
            .flat_map(|(_, keys)| keys)
            .filter_map(|key| unhex(key))
            .collect();
        self.log.blobs().release_all(&keys).map_err(refused)?;
        Ok(())
    }

    /// Finishes the removals that are in the entries read at the start. The counts of the stored
    /// environments are read from the same entries.
    fn removed_before(&mut self, entries: &[Replayed]) -> io::Result<()> {
        for id in removals(entries) {
            if !self.log.attempts(id).map_err(refused)?.is_empty() {
                self.gone.push((id, Vec::new()));
            }
        }
        self.entombed()
    }

    fn references(&mut self) -> io::Result<(Counts, bool)> {
        let mut complete = true;
        let mut keys: BTreeMap<(u64, u64), Keys> = self
            .live
            .iter()
            .map(|(id, (job, keys))| ((*id, attempt_of(job)), keys.clone()))
            .collect();
        for (meta, record) in &self.ends {
            let found = serde_json::from_slice::<Value>(record)
                .map(|kept| Keys::of(&kept))
                .unwrap_or_default();
            keys.entry((meta.id, u64::from(meta.attempt)))
                .or_insert(found);
        }
        for id in self.log.archived_ids() {
            for attempt in self.log.attempts(id).map_err(refused)? {
                if keys.contains_key(&(id, u64::from(attempt))) {
                    continue;
                }
                match self.archived_keys(id, attempt) {
                    Some(found) => {
                        keys.insert((id, u64::from(attempt)), found);
                    }
                    None => complete = false,
                }
            }
        }
        let mut counts = Counts::new();
        for found in keys.values() {
            for key in found.each() {
                *counts.entry(key.clone()).or_default() += 1;
            }
        }
        Ok((counts, complete))
    }

    fn archived_keys(&self, id: u64, attempt: u32) -> Option<Keys> {
        let record = self.log.record(id, attempt).ok()??;
        let kept = serde_json::from_slice::<Value>(&record).ok()?;
        Some(Keys::of(&kept))
    }

    fn recounted(&mut self, kept: Option<Counts>) -> io::Result<()> {
        let loaded = self.log.loaded();
        let counts = match kept {
            Some(kept) => {
                if loaded && std::env::var_os(CHECK_VARIABLE).is_some() {
                    let (whole, complete) = self.references()?;
                    if complete && whole != kept {
                        return Err(io::Error::other(format!(
                            "the state log counts the stored environments differently from its records: {kept:?} against {whole:?}"
                        )));
                    }
                }
                kept
            }
            None if loaded => {
                let (whole, complete) = self.references()?;
                if !complete {
                    return Ok(());
                }
                whole
            }
            None => return Ok(()),
        };
        let blobs = self.log.blobs();
        for (key, _) in blobs.counts() {
            blobs.count(&key, counts.get(&hex(&key)).copied().unwrap_or(0));
        }
        blobs.sweep().map_err(refused)?;
        Ok(())
    }

    fn keys_of(&mut self, id: u64, attempt: u64) -> io::Result<Option<Keys>> {
        if let Some((job, keys)) = self.live.get(&id)
            && attempt_of(job) == attempt
        {
            return Ok(Some(keys.clone()));
        }
        let short = u32::try_from(attempt).unwrap_or(u32::MAX);
        if let Some((_, record)) = self
            .ends
            .iter()
            .rev()
            .find(|(meta, _)| (meta.id, meta.attempt) == (id, short))
        {
            let kept: Value = serde_json::from_slice(record)?;
            return Ok(Some(Keys::of(&kept)));
        }
        if !self.log.loaded() {
            return Ok(None);
        }
        Ok(self.archived_keys(id, short))
    }

    fn released(&mut self, id: u64) -> io::Result<Vec<String>> {
        let mut keys: BTreeMap<u64, Keys> = BTreeMap::new();
        if let Some((job, found)) = self.live.get(&id) {
            keys.insert(attempt_of(job), found.clone());
        }
        for attempt in self.log.attempts(id).map_err(refused)? {
            if keys.contains_key(&u64::from(attempt)) {
                continue;
            }
            let found = self.archived_keys(id, attempt).unwrap_or_default();
            keys.insert(u64::from(attempt), found);
        }
        Ok(keys
            .values()
            .flat_map(|found| found.each().cloned())
            .collect())
    }

    fn installed(&mut self, loaded: Loaded<Arc<Directory>>) {
        self.log.install(loaded);
        let log = &self.log;
        self.live.retain(|id, (job, _)| {
            let attempt = u32::try_from(attempt_of(job)).unwrap_or(u32::MAX);
            !log.archived(*id, attempt)
                || log
                    .record(*id, attempt)
                    .ok()
                    .flatten()
                    .and_then(|record| serde_json::from_slice::<Value>(&record).ok())
                    .is_some_and(|kept| revision_of(job) > revision_of(&kept["job"]))
        });
        let ended: Vec<u64> = self
            .live
            .iter()
            .filter(|(_, (job, _))| ended_state(job))
            .map(|(id, _)| *id)
            .collect();
        for id in ended {
            let Some((value, keys)) = self.live.remove(&id) else {
                continue;
            };
            match serde_json::from_value::<Job>(value.clone()) {
                Ok(job) => {
                    self.learns(&meta(&job));
                    let record = envelope(&value, &keys);
                    self.ends
                        .push((meta(&job), serde_json::to_vec(&record).unwrap_or_default()));
                }
                Err(_) => {
                    self.live.insert(id, (value, keys));
                }
            }
        }
        self.stage = Stage::Ready;
    }

    /// Remembers when an end that is long past becomes known, so that the Job is kept from then on.
    ///
    fn learns(&mut self, meta: &Meta) {
        let now = crate::shim::now_ms();
        if now.saturating_sub(meta.finished_ms) >= crate::retention::SPARED_MS {
            self.learned.insert(meta.id, now);
        }
    }

    fn end(&self, meta: &Meta) -> Value {
        match self.learned.get(&meta.id) {
            Some(at) => json!({"id": meta.id, "attempt": meta.attempt, "learned": at}),
            None => json!({"id": meta.id, "attempt": meta.attempt}),
        }
    }

    fn imported(&mut self, root: &Path) -> io::Result<()> {
        let files = on_files(root)?;
        if files.is_empty() {
            return Ok(());
        }
        for (id, value) in files {
            self.attempts_taken(root, id)?;
            self.adopted(root, id, value)?;
        }
        self.reservations_taken(root)?;
        if let Ok(text) = std::fs::read_to_string(root.join("next-id"))
            && let Ok(next) = text.trim().parse::<u64>()
        {
            self.appended(Kind::NextId, &json!({"next": next}))?;
            self.next_id = next;
        }
        self.waited()
    }

    fn reservations_taken(&mut self, root: &Path) -> io::Result<()> {
        let Ok(entries) = std::fs::read_dir(root.join("idempotency")) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let Some(found) = std::fs::read(entry.path())
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            else {
                continue;
            };
            let Some(id) = found["id"].as_u64() else {
                continue;
            };
            let owner = found["owner"].as_u64().or_else(|| {
                self.live
                    .get(&id)
                    .and_then(|(job, _)| job["owner"].as_u64())
                    .or_else(|| {
                        self.ends
                            .iter()
                            .rev()
                            .find(|(meta, _)| meta.id == id)
                            .and_then(|(_, record)| {
                                serde_json::from_slice::<Value>(record)
                                    .ok()
                                    .and_then(|kept| kept["job"]["owner"].as_u64())
                            })
                    })
            });
            let Some(owner) = owner else {
                continue;
            };
            let body = json!({
                "owner": owner,
                "key": found["key"],
                "digest": found["digest"],
                "version": found["digest_version"],
                "id": id,
            });
            self.appended(Kind::Idempotency, &body)?;
            reserved(&mut self.reservations, &body);
        }
        Ok(())
    }

    fn attempts_taken(&mut self, root: &Path, id: u64) -> io::Result<()> {
        let attempts = root.join("jobs").join(id.to_string()).join("attempts");
        let Ok(entries) = std::fs::read_dir(&attempts) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let directory = entry.path();
            let Some(value) = std::fs::read(directory.join("job.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            else {
                continue;
            };
            let Ok(job) = serde_json::from_value::<Job>(value.clone()) else {
                continue;
            };
            if job.id != id || !job.state.terminal() {
                continue;
            }
            let keys = self.files_kept(&job, &directory)?;
            let record = serde_json::to_vec(&envelope(&value, &keys))?;
            self.ends.push((meta(&job), record));
        }
        Ok(())
    }

    fn waited(&mut self) -> io::Result<()> {
        let (waiter, ticket) = self.settled();
        waiter
            .wait(ticket)
            .map_err(|_| io::Error::other("the state log has stopped"))
    }

    fn adopted(&mut self, root: &Path, id: u64, mut value: Value) -> io::Result<()> {
        let Ok(mut job) = serde_json::from_value::<Job>(value.clone()) else {
            return Ok(());
        };
        let directory = root.join("jobs").join(id.to_string());
        if crate::netsecret::settle_record(&mut job, &directory).map_err(io::Error::other)? {
            value = serde_json::to_value(&job)?;
            crate::store::write_json(&directory.join("job.json"), &value)?;
        }
        let keys = match self.live.remove(&id) {
            Some((_, keys)) => keys,
            None => self.files_kept(&job, &directory)?,
        };
        if job.state.terminal() {
            let record = serde_json::to_vec(&envelope(&value, &keys))?;
            self.ends.push((meta(&job), record));
            return Ok(());
        }
        self.appended(Kind::Job, &envelope(&value, &keys))?;
        self.live.insert(id, (value, keys));
        Ok(())
    }

    fn files_kept(&mut self, job: &Job, directory: &Path) -> io::Result<Keys> {
        let mut keys = Keys::default();
        if let Ok(bytes) = std::fs::read(directory.join("env.json")) {
            keys.env = Some(self.kept(job, &bytes)?);
        }
        if let Ok(bytes) = std::fs::read(directory.join("submitted-env.json")) {
            keys.submitted = Some(self.kept(job, &bytes)?);
        }
        Ok(keys)
    }

    fn kept(&mut self, job: &Job, env: &[u8]) -> io::Result<String> {
        let owner = job.owner.unwrap_or_else(job_sys::ids::euid);
        let key = self.log.blobs().put(owner, env).map_err(refused)?;
        Ok(hex(&key))
    }

    fn appended(&mut self, kind: Kind, body: &serde_json::Value) -> io::Result<u64> {
        let bytes = serde_json::to_vec(body)?;
        self.since_snapshot = self
            .since_snapshot
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        let ticket = self.log.append(kind, bytes).map_err(refused)?;
        self.newest = ticket;
        Ok(ticket)
    }

    /// Writes a snapshot once the entries since the last one fill `trim`
    /// bytes, so that the segments before it are removed while the service
    /// runs and not only at a clean stop.
    fn trimmed(&mut self) {
        if self.since_snapshot < self.trim || !matches!(self.stage, Stage::Ready) {
            return;
        }
        if let Err(error) = self.snapshotted(None) {
            crate::service::log::warning(&format!(
                "job daemon: the state log could not be trimmed and grows until the next try: {error}"
            ));
            self.since_snapshot = 0;
        }
    }

    /// Moves the ended Jobs into the archive. If that fails they stay in `ends`, where they are read and
    /// tried again.
    ///
    fn ended(&mut self) -> io::Result<()> {
        if self.ends.is_empty() {
            return Ok(());
        }
        let ends = std::mem::take(&mut self.ends);
        let done = self.archive(&ends);
        if done.is_err() {
            self.ends = ends;
        }
        done
    }

    /// Tries the archive for a request that does not depend on it, and says whether nothing waits any more.
    ///
    fn tried(&mut self) -> bool {
        if self.archive_again.is_some_and(|at| Instant::now() < at) {
            return self.ends.is_empty();
        }
        match self.ended() {
            Ok(()) => {
                self.archive_again = None;
                true
            }
            Err(error) => {
                if self.archive_again.is_none() {
                    crate::service::log::warning(&format!(
                        "job daemon: ended Jobs cannot be archived; they are kept in the state log and tried again: {error}"
                    ));
                }
                self.archive_again = Some(Instant::now() + ARCHIVE_AGAIN);
                false
            }
        }
    }

    fn archive(&mut self, ends: &[(Meta, Vec<u8>)]) -> io::Result<()> {
        let mut fresh: Vec<(Meta, &[u8])> = Vec::new();
        let mut rewritten: Vec<Meta> = Vec::new();
        for (meta, record) in ends {
            let meta = *meta;
            if self.log.archived(meta.id, meta.attempt) {
                let mut merged = None;
                let mut new: Value = serde_json::from_slice(record)?;
                if (new["env"].is_null() || new["submitted"].is_null())
                    && let Some(old) = self.log.record(meta.id, meta.attempt).map_err(refused)?
                    && let Ok(old) = serde_json::from_slice::<Value>(&old)
                {
                    for name in ["env", "submitted"] {
                        if new[name].is_null() && !old[name].is_null() {
                            new[name] = old[name].clone();
                        }
                    }
                    merged = Some(serde_json::to_vec(&new)?);
                }
                self.log
                    .rewrite(meta, merged.as_deref().unwrap_or(record))
                    .map_err(refused_or_full)?;
                rewritten.push(meta);
            } else if let Some(earlier) = fresh
                .iter_mut()
                .find(|(other, _)| (other.id, other.attempt) == (meta.id, meta.attempt))
            {
                *earlier = (meta, record);
            } else {
                fresh.push((meta, record));
            }
        }
        for meta in &rewritten {
            let end = self.end(meta);
            self.appended(Kind::Ended, &end)?;
        }
        if fresh.is_empty() {
            return Ok(());
        }
        self.log.archive_all(&fresh).map_err(refused_or_full)?;
        crate::durability::failpoint("end-after-archive");
        for (meta, _) in &fresh {
            let end = self.end(meta);
            self.appended(Kind::Ended, &end)?;
        }
        Ok(())
    }

    fn settled(&mut self) -> (Waiter, u64) {
        self.tried();
        (self.log.waiter(), self.newest)
    }
}

fn waited(found: io::Result<Option<(Waiter, u64)>>) -> io::Result<()> {
    match found? {
        Some((waiter, ticket)) => {
            if !waiter.reached(ticket) {
                crate::pacing::charge(1);
            }
            waiter
                .wait(ticket)
                .map_err(|_| io::Error::other("the state log has stopped"))
        }
        None => Ok(()),
    }
}

fn with(ended: bool, work: impl FnOnce(&mut Held) -> io::Result<bool>) -> io::Result<()> {
    let found = {
        let mut guard = held();
        if ended || guard.as_ref().is_some_and(|held| !held.ends.is_empty()) {
            guard = whole(guard)?;
        }
        match guard.as_mut() {
            Some(held) => {
                let done = match work(held) {
                    Ok(true) => Ok(Some(held.settled())),
                    Ok(false) => Ok(None),
                    Err(error) => Err(error),
                };
                if done.is_ok() {
                    held.trimmed();
                }
                done
            }
            None => Ok(None),
        }
    };
    waited(found)
}

pub fn record(job: &Job, synced: bool) -> io::Result<()> {
    with(job.state.terminal(), |held| {
        if job.state.terminal() {
            let meta = meta(job);
            if held.live.contains_key(&job.id) {
                held.learns(&meta);
            }
            let keys = held
                .live
                .remove(&job.id)
                .map(|(_, keys)| keys)
                .or_else(|| held.waiting(meta.id, meta.attempt))
                .unwrap_or_default();
            let record = envelope(&serde_json::to_value(job)?, &keys);
            if !synced {
                held.appended(Kind::Job, &record)?;
            }
            held.ends.push((meta, serde_json::to_vec(&record)?));
            if synced && !held.tried() {
                held.appended(Kind::Job, &record)?;
            }
        } else {
            let value = serde_json::to_value(job)?;
            held.appended(Kind::Job, &json!({"job": value}))?;
            if job.state == State::Starting {
                crate::durability::failpoint("launch-before-sync");
            }
            let keys = held
                .live
                .get(&job.id)
                .map(|(_, keys)| keys.clone())
                .unwrap_or_default();
            held.live.insert(job.id, (value, keys));
        }
        Ok(synced)
    })
}

pub fn reverted(before: &[Job]) -> io::Result<()> {
    with(false, |held| {
        for job in before {
            let short = u32::try_from(job.attempt).unwrap_or(u32::MAX);
            let mut keys = held.live.get(&job.id).map(|(_, keys)| keys.clone());
            held.ends.retain(|(meta, record)| {
                if (meta.id, meta.attempt) != (job.id, short) {
                    return true;
                }
                if keys.is_none() {
                    keys = serde_json::from_slice::<Value>(record)
                        .ok()
                        .map(|kept| Keys::of(&kept));
                }
                false
            });
            let keys = keys.unwrap_or_default();
            let value = serde_json::to_value(job)?;
            held.appended(Kind::Job, &envelope(&value, &keys))?;
            held.live.insert(job.id, (value, keys));
        }
        Ok(false)
    })
}

pub fn submitted(job: &Job, env: &Env) -> io::Result<()> {
    with(job.attempt > 1, |held| {
        let same = held.keys_of(job.id, job.attempt)?;
        let earlier = match (&same, job.attempt.checked_sub(1)) {
            (None, Some(previous)) if previous > 0 => held.keys_of(job.id, previous)?,
            _ => None,
        };
        let bytes = serde_json::to_vec(env)?;
        let key = held.kept(job, &bytes)?;
        let mut taken = vec![key.clone()];
        let replaced: Vec<String> = same
            .as_ref()
            .and_then(|keys| keys.env.clone())
            .into_iter()
            .collect();
        let submitted = match (same, earlier) {
            (Some(keys), _) => keys.submitted,
            (None, Some(keys)) => match keys.submitted.as_deref().and_then(unhex) {
                Some(carried) => {
                    held.log.blobs().hold(&carried).map_err(refused)?;
                    taken.push(hex(&carried));
                    Some(hex(&carried))
                }
                None => None,
            },
            (None, None) => {
                let first = held.kept(job, &bytes)?;
                taken.push(first.clone());
                Some(first)
            }
        };
        crate::durability::failpoint("submit-after-environment");
        let value = serde_json::to_value(job)?;
        let keys = Keys {
            env: Some(key),
            submitted,
        };
        let mut body = envelope(&value, &keys);
        body["held"] = json!(taken);
        body["released"] = json!(replaced);
        held.appended(Kind::Job, &body)?;
        held.live.insert(job.id, (value, keys));
        for old in replaced.iter().filter_map(|old| unhex(old)) {
            match held.log.blobs().release(&old) {
                Ok(_) | Err(super::blobs::Refusal::Unknown) => {}
                Err(refusal) => return Err(refused(refusal)),
            }
        }
        Ok(true)
    })
}

pub fn settle() -> io::Result<()> {
    with(false, |_| Ok(true))
}

pub fn next_id(next: u64) -> io::Result<()> {
    with(false, |held| {
        held.appended(Kind::NextId, &json!({"next": next}))?;
        held.next_id = next;
        Ok(false)
    })
}

pub fn idempotency(
    owner: u32,
    key: &str,
    digest: &str,
    version: Option<u32>,
    id: Option<u64>,
) -> io::Result<()> {
    with(false, |held| {
        let body =
            json!({"owner": owner, "key": key, "digest": digest, "version": version, "id": id});
        held.appended(Kind::Idempotency, &body)?;
        reserved(&mut held.reservations, &body);
        held.faded();
        let automatic = automatic(key);
        if let Some(id) = id.filter(|_| automatic) {
            held.fading.push_back(Fading {
                since: Instant::now(),
                place: (owner, key.to_owned()),
                id,
            });
        }
        Ok(id.is_some() && !automatic)
    })
}

pub fn reservation(owner: u32, key: &str) -> Option<Option<Reserved>> {
    held()
        .as_ref()
        .map(|held| held.reservations.get(&(owner, key.to_owned())).cloned())
}

pub fn removed(ids: &[u64]) -> io::Result<()> {
    with(true, |held| {
        super::reserve::used_for(|| held.ended())?;
        for id in ids {
            if held.gone.iter().any(|(gone, _)| gone == id) {
                continue;
            }
            let keys = held.released(*id)?;
            held.appended(Kind::Removed, &json!({"id": id, "released": keys}))?;
            held.live.remove(id);
            held.learned.remove(id);
            held.gone.push((*id, keys));
        }
        let removed: std::collections::BTreeSet<u64> = ids.iter().copied().collect();
        held.reservations
            .retain(|_, reserved| !removed.contains(&reserved.id));
        Ok(true)
    })?;
    crate::durability::failpoint("removal-after-release");
    with(true, |held| {
        held.entombed()?;
        Ok(false)
    })
}

/// Writes one segment of the archive anew in which removed records take more room than kept ones. False
/// when there is none.
///
pub fn compacted() -> io::Result<bool> {
    let mut found = false;
    with(true, |held| {
        found = held.log.compact().map_err(refused_or_full)?;
        Ok(false)
    })?;
    Ok(found)
}

fn read<T>(unfinished: Option<u64>, work: impl FnOnce(&mut Held) -> T) -> Option<T> {
    let mut guard = held();
    let live = |held: &Held| unfinished.is_some_and(|id| held.live.contains_key(&id));
    if guard.as_ref().is_some_and(|held| !live(held)) {
        guard = whole(guard)
            .inspect_err(|error| crate::service::log::error(&format!("job daemon: {error}")))
            .ok()?;
    }
    guard.as_mut().map(work)
}

/// How many given ended records are archived at once: the search for an earlier record of the same
/// attempt goes through the whole group.
const GIVEN_PER_GROUP: usize = 1024;

impl Held {
    fn given(&mut self, root: &Path) -> io::Result<()> {
        let directory = root.join(RECORDS_DIRECTORY);
        let mut names: Vec<std::path::PathBuf> = match std::fs::read_dir(&directory) {
            Ok(entries) => entries.flatten().map(|entry| entry.path()).collect(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        names.sort();
        for path in names {
            let bytes = std::fs::read(&path)?;
            if path.file_name().is_some_and(|name| name == "next-id") {
                let next: u64 = String::from_utf8_lossy(&bytes)
                    .trim()
                    .parse()
                    .map_err(io::Error::other)?;
                self.appended(Kind::NextId, &json!({"next": next}))?;
                self.next_id = next;
                std::fs::remove_file(&path)?;
                continue;
            }
            let named: Option<u64> = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse().ok());
            let record = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|value| {
                    Some((serde_json::from_value::<Job>(value.clone()).ok()?, value))
                });
            match (record, named) {
                (Some((mut job, mut value)), _) => {
                    let directory = root.join("jobs").join(job.id.to_string());
                    if directory.is_dir()
                        && crate::netsecret::settle_record(&mut job, &directory)
                            .map_err(io::Error::other)?
                    {
                        value = serde_json::to_value(&job)?;
                    }
                    if job.state.terminal() {
                        let keys = self
                            .live
                            .remove(&job.id)
                            .map(|(_, keys)| keys)
                            .unwrap_or_default();
                        let record = serde_json::to_vec(&envelope(&value, &keys))?;
                        self.ends.push((meta(&job), record));
                        if self.ends.len() >= GIVEN_PER_GROUP {
                            self.ended()?;
                        }
                    } else {
                        let short = u32::try_from(job.attempt).unwrap_or(u32::MAX);
                        if let Some(archived) = self
                            .log
                            .record(job.id, short)
                            .ok()
                            .flatten()
                            .and_then(|record| serde_json::from_slice::<Value>(&record).ok())
                        {
                            let newer = revision_of(&archived["job"]).max(revision_of(&value)) + 1;
                            value["revision"] = json!(newer);
                        }
                        let keys = match self.kept_record(job.id)? {
                            Some(kept) => Keys::of(&kept),
                            None => Keys::default(),
                        };
                        self.appended(Kind::Job, &envelope(&value, &keys))?;
                        self.live.insert(job.id, (value, keys));
                    }
                }
                (None, Some(id)) => {
                    self.ended()?;
                    if self.live.contains_key(&id) || !self.log.spoil(id).map_err(refused)? {
                        return Err(io::Error::other(format!(
                            "{}: only the archived record of an ended Job can be damaged; Job {id} has none",
                            path.display()
                        )));
                    }
                }
                (None, None) => {
                    return Err(io::Error::other(format!(
                        "{} is neither a Job record nor named by a Job ID",
                        path.display()
                    )));
                }
            }
            std::fs::remove_file(&path)?;
        }
        std::fs::remove_dir(&directory)?;
        let (waiter, ticket) = self.settled();
        waiter
            .wait(ticket)
            .map_err(|_| io::Error::other("the state log has stopped"))
    }

    fn waiting(&self, id: u64, attempt: u32) -> Option<Keys> {
        let (_, record) = self
            .ends
            .iter()
            .rev()
            .find(|(meta, _)| (meta.id, meta.attempt) == (id, attempt))?;
        serde_json::from_slice(record)
            .ok()
            .map(|kept: Value| Keys::of(&kept))
    }

    fn kept_record(&mut self, id: u64) -> io::Result<Option<Value>> {
        if let Some((job, keys)) = self.live.get(&id) {
            return Ok(Some(envelope(job, keys)));
        }
        if let Some((_, record)) = self.ends.iter().rev().find(|(meta, _)| meta.id == id) {
            return Ok(Some(serde_json::from_slice(record)?));
        }
        match self.log.latest(id).map_err(refused)? {
            Some(record) => Ok(Some(serde_json::from_slice(&record)?)),
            None => Ok(None),
        }
    }
}

pub fn patched(id: u64, attempt: u64, change: impl Fn(&mut Value)) -> io::Result<()> {
    with(true, |held| {
        if let Some((job, keys)) = held.live.get(&id).cloned()
            && attempt_of(&job) == attempt
        {
            let mut job = job;
            change(&mut job);
            held.appended(Kind::Job, &json!({"job": job}))?;
            held.live.insert(id, (job, keys));
            return Ok(false);
        }
        let short = u32::try_from(attempt).unwrap_or(u32::MAX);
        if let Some((_, record)) = held
            .ends
            .iter_mut()
            .rev()
            .find(|(meta, _)| (meta.id, meta.attempt) == (id, short))
        {
            let mut kept: Value = serde_json::from_slice(record)?;
            change(&mut kept["job"]);
            *record = serde_json::to_vec(&kept)?;
            return Ok(false);
        }
        if let Some(record) = held.log.record(id, short).map_err(refused)? {
            let mut kept: Value = serde_json::from_slice(&record)?;
            change(&mut kept["job"]);
            let job: Job = serde_json::from_value(kept["job"].clone())?;
            held.log
                .rewrite(meta(&job), &serde_json::to_vec(&kept)?)
                .map_err(refused)?;
        }
        Ok(false)
    })
}

pub fn recorded(id: u64) -> Option<crate::store::Recorded> {
    use crate::store::Recorded;
    read(Some(id), |held| {
        if held.live.contains_key(&id) || held.ends.iter().any(|(meta, _)| meta.id == id) {
            return Recorded::Readable;
        }
        match held.log.latest(id) {
            Ok(Some(_)) => Recorded::Readable,
            Ok(None) => Recorded::Absent,
            Err(_) => Recorded::Unreadable,
        }
    })
}

/// What the archive's index in memory tells about an ended Job without reading its record.
///
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    pub id: u64,
    pub attempt: u64,
    pub finished_ms: u64,
    pub state: State,
}

/// The Jobs whose newest attempt is in the archive and whose state its index tells.
///
pub fn ended() -> Option<Vec<Ended>> {
    read(None, |held| {
        let kept: std::collections::BTreeSet<u64> =
            held.ends.iter().map(|(meta, _)| meta.id).collect();
        held.log
            .newest()
            .into_iter()
            .filter(|meta| !held.live.contains_key(&meta.id) && !kept.contains(&meta.id))
            .filter_map(|meta| {
                Some(Ended {
                    id: meta.id,
                    attempt: u64::from(meta.attempt),
                    finished_ms: meta.finished_ms,
                    state: ended_as(meta.state)?,
                })
            })
            .collect()
    })
}

/// The ended Jobs in the archive with what decides how long they are kept.
///
pub fn aging() -> Option<Vec<crate::retention::Aging>> {
    read(None, |held| {
        held.log
            .newest()
            .into_iter()
            .filter(|meta| !held.live.contains_key(&meta.id))
            .map(|meta| crate::retention::Aging {
                id: meta.id,
                attempt: u64::from(meta.attempt),
                ended_ms: held
                    .learned
                    .get(&meta.id)
                    .map_or(meta.finished_ms, |learned| meta.finished_ms.max(*learned)),
                succeeded: ended_as(meta.state) == Some(State::Succeeded),
            })
            .collect()
    })
}

/// Whether the state holds a record of the Job, without reading it.
///
pub fn holds(id: u64) -> Option<bool> {
    read(Some(id), |held| {
        held.live.contains_key(&id)
            || held.ends.iter().any(|(meta, _)| meta.id == id)
            || held.log.attempts(id).is_ok_and(|found| !found.is_empty())
    })
}

pub fn job(id: u64) -> Option<Option<Job>> {
    read(Some(id), |held| {
        let record = held.kept_record(id).ok()??;
        serde_json::from_value(record["job"].clone()).ok()
    })
}

pub fn env(id: u64) -> Option<Option<Env>> {
    read(Some(id), |held| {
        let record = held.kept_record(id).ok()??;
        let key = unhex(record["env"].as_str()?)?;
        let (_, bytes) = held.log.blobs().read(&key).ok()?;
        serde_json::from_slice(&bytes).ok()
    })
}

pub fn attempt(id: u64, attempt: u64) -> Option<Option<Job>> {
    read(None, |held| {
        let short = u32::try_from(attempt).ok()?;
        let record = match held
            .ends
            .iter()
            .rev()
            .find(|(meta, _)| (meta.id, meta.attempt) == (id, short))
        {
            Some((_, record)) => record.clone(),
            None => held.log.record(id, short).ok()??,
        };
        let kept: Value = serde_json::from_slice(&record).ok()?;
        serde_json::from_value(kept["job"].clone()).ok()
    })
}

pub fn next() -> Option<u64> {
    held().as_ref().map(|held| held.next_id)
}

pub fn ids() -> Option<Vec<u64>> {
    read(None, |held| {
        let mut ids = held.log.archived_ids();
        ids.extend(held.live.keys());
        ids.extend(held.ends.iter().map(|(meta, _)| meta.id));
        ids.sort_unstable();
        ids.dedup();
        ids
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stopped_in(opened: &Opened, mark: Option<&Value>) -> Stop {
        stopped(&Snapshot::of(opened), &opened.entries, mark)
    }

    fn counted_in(opened: &Opened) -> Option<Counts> {
        counted(&Snapshot::of(opened), &opened.entries)
    }

    fn opened(snapshot: Option<&str>, entries: usize) -> Opened {
        Opened {
            snapshot: snapshot.map(|text| text.as_bytes().to_vec()),
            entries: (0..entries)
                .map(|at| super::super::log::Replayed {
                    lsn: at as u64 + 1,
                    kind: Kind::Boot,
                    body: Vec::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn a_late_end_is_known_after_a_start_until_its_job_is_removed() {
        let mut later = opened(Some(r#"{"learned":{"1":10,"2":20}}"#), 0);
        for (kind, body) in [
            (Kind::Ended, json!({"id": 3, "attempt": 1, "learned": 30})),
            (Kind::Ended, json!({"id": 4, "attempt": 1})),
            (Kind::Removed, json!({"id": 1, "released": []})),
        ] {
            later.entries.push(super::super::log::Replayed {
                lsn: later.entries.len() as u64 + 1,
                kind,
                body: serde_json::to_vec(&body).unwrap(),
            });
        }
        let found = learned(&Snapshot::of(&later), &later.entries);
        assert_eq!(found, BTreeMap::from([(2, 20), (3, 30)]));
    }

    #[test]
    fn a_replay_keeps_the_last_record_of_each_job_until_its_attempt_ends() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let kept = format!(
            r#"{{"next_id":5,"live":[{{"job":{{"id":1,"attempt":0,"n":"held"}},"env":"{a}"}}]}}"#
        );
        let mut later = opened(Some(&kept), 0);
        for (kind, body) in [
            (
                Kind::Job,
                json!({"job": {"id": 1, "attempt": 1, "n": "again"}}),
            ),
            (Kind::Ended, json!({"id": 1, "attempt": 0})),
            (
                Kind::Job,
                json!({"job": {"id": 2, "n": "first"}, "env": b, "submitted": a}),
            ),
            (
                Kind::Job,
                json!({"job": {"id": 2, "n": "second"}, "env": a}),
            ),
            (Kind::Job, json!({"job": {"id": 3, "n": "gone"}})),
            (Kind::Ended, json!({"id": 3, "attempt": 0})),
            (Kind::Job, json!({"job": {"id": 4, "n": "removed"}})),
            (Kind::Removed, json!({"id": 4})),
            (Kind::Job, json!({"job": {"id": "6", "n": "no number"}})),
            (Kind::Job, json!({"job": {"id": 7, "id": 8, "n": "twice"}})),
            (Kind::NextId, json!({"next": 9})),
        ] {
            later.entries.push(super::super::log::Replayed {
                lsn: later.entries.len() as u64 + 1,
                kind,
                body: serde_json::to_vec(&body).unwrap(),
            });
        }
        later.entries.push(super::super::log::Replayed {
            lsn: 99,
            kind: Kind::Job,
            body: br#"{"job":{"id":7,"id":8,"n":"twice"}}"#.to_vec(),
        });
        let mut snapshot = Snapshot::of(&later);
        let (live, next_id) = replayed(&mut snapshot, &later.entries);
        assert_eq!(next_id, 9);
        let names: Vec<(u64, &str)> = live
            .iter()
            .map(|(id, (job, _))| (*id, job["n"].as_str().unwrap()))
            .collect();
        assert_eq!(names, [(1, "again"), (2, "second"), (8, "twice")]);
        assert_eq!(
            live[&1].1,
            Keys {
                env: Some(a.clone()),
                submitted: None
            }
        );
        assert_eq!(
            live[&2].1,
            Keys {
                env: Some(a.clone()),
                submitted: Some(a.clone())
            }
        );
    }

    #[test]
    fn the_counts_of_environments_are_the_snapshot_and_the_entries_after_it() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let kept = format!(r#"{{"live":[],"blobs":{{"{a}":2,"{b}":1}}}}"#);
        let mut later = opened(Some(&kept), 0);
        for body in [
            json!({"job": {"id": 9}, "env": a, "held": a}),
            json!({"job": {"id": 9}, "env": a}),
            json!({"id": 4, "released": [b, a]}),
        ] {
            later.entries.push(super::super::log::Replayed {
                lsn: later.entries.len() as u64 + 1,
                kind: if body.get("released").is_some() {
                    Kind::Removed
                } else {
                    Kind::Job
                },
                body: crate::json::bytes(&body),
            });
        }
        assert_eq!(
            counted_in(&later),
            Some([(a.clone(), 2)].into_iter().collect())
        );
        assert_eq!(counted_in(&opened(None, 0)), None);
        assert_eq!(counted_in(&opened(Some(r#"{"live":[]}"#), 0)), None);
    }

    #[test]
    fn the_index_is_trusted_while_nothing_follows_it_and_the_state_is_unchanged() {
        let mark = json!({"next_id": "4"});
        let kept = r#"{"live":[],"next_id":4,"stop":{"mark":{"next_id":"4"},"jobs":[3,7]}}"#;
        assert_eq!(stopped_in(&opened(None, 0), Some(&mark)), Stop::Absent);
        assert_eq!(
            stopped_in(&opened(Some(kept), 0), Some(&mark)),
            Stop::Clean(vec![3, 7])
        );
        assert_eq!(
            stopped_in(&opened(Some(kept), 1), Some(&mark)),
            Stop::Absent
        );
        assert_eq!(
            stopped_in(&opened(Some(kept), 0), Some(&json!({"next_id": "9"}))),
            Stop::Changed
        );
        assert_eq!(
            stopped_in(&opened(Some(kept), 0), None),
            Stop::Clean(vec![3, 7])
        );
        assert_eq!(
            stopped_in(&opened(Some(r#"{"live":[],"stop":null}"#), 0), Some(&mark)),
            Stop::Absent
        );
        assert_eq!(
            stopped_in(&opened(Some("garbage"), 0), Some(&mark)),
            Stop::Unreadable
        );
        assert_eq!(
            stopped_in(&opened(Some(r#"{"stop":{"mark":{}}}"#), 0), Some(&mark)),
            Stop::Unreadable
        );
    }

    #[test]
    fn every_state_has_its_own_code() {
        let states = [
            State::Held,
            State::Queued,
            State::Starting,
            State::Running,
            State::Suspended,
            State::Stopping,
            State::Succeeded,
            State::Failed,
            State::Cancelled,
            State::Lost,
            State::Finished,
        ];
        let codes: Vec<u8> = states.iter().map(code).collect();
        assert_eq!(codes, (0..=10).collect::<Vec<u8>>());
    }
}
