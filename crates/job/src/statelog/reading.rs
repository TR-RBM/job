use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::archive::{ARCHIVE_SEGMENT, Archive};
use super::blobs::{self, Blobs};
use super::disk::{Directory, Frozen};
use super::log::{Kind, Opened, Replayed};
use super::recover::recover;
use super::service::{
    Live, Reservations, Snapshot, Stop, attempt_of, envelope, removals, replayed, reservations,
    revision_of, stopped,
};
use crate::model::{Env, Job};

type Place = Arc<Frozen<Directory>>;

const ATTEMPTS: usize = 3;

const FRESH: Duration = Duration::from_millis(200);

pub struct Reading {
    root: PathBuf,
    live: Live,
    archive: Archive<Place>,
    stop: Stop,
    next_id: u64,
    reservations: Reservations,
}

fn refused(what: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("the state log cannot be read: {what:?}"))
}

fn place(path: &Path) -> io::Result<Place> {
    Ok(Arc::new(Frozen::over(Directory::open(path)?)))
}

fn read(root: &Path) -> io::Result<Reading> {
    let recovered = recover(&place(&root.join("log"))?).map_err(refused)?;
    let opened = Opened {
        snapshot: recovered.snapshot.map(|(_, body)| body),
        entries: recovered
            .entries
            .into_iter()
            .filter_map(|found| {
                Some(Replayed {
                    lsn: found.lsn,
                    kind: Kind::of(found.kind)?,
                    body: found.body,
                })
            })
            .collect(),
    };
    let mut snapshot = Snapshot::of(&opened);
    let reservations = reservations(&snapshot, &opened.entries);
    let stop = stopped(&snapshot, &opened.entries, None);
    let (mut live, next_id) = replayed(&mut snapshot, &opened.entries);
    let mut archive = Archive::open(
        place(&root.join("archive"))?,
        ARCHIVE_SEGMENT,
        Box::new(|| 0),
    )
    .map_err(refused)?;
    for id in removals(&opened.entries) {
        archive.hidden(id);
    }
    live.retain(|id, (job, _)| {
        let Some(located) = archive.found(*id, u32::try_from(attempt_of(job)).unwrap_or(u32::MAX))
        else {
            return true;
        };
        archive
            .read(&located)
            .ok()
            .and_then(|record| serde_json::from_slice::<Value>(&record).ok())
            .is_some_and(|kept| revision_of(job) > revision_of(&kept["job"]))
    });
    Ok(Reading {
        root: root.to_owned(),
        live,
        archive,
        stop,
        next_id,
        reservations,
    })
}

pub fn open(root: &Path) -> io::Result<Option<Reading>> {
    if !root.join("log").is_dir() {
        return Ok(None);
    }
    let mut last = None;
    for _ in 0..ATTEMPTS {
        match read(root) {
            Ok(reading) => return Ok(Some(reading)),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("the state log cannot be read")))
}

impl Reading {
    fn record(&self, id: u64) -> Option<Value> {
        if let Some((job, keys)) = self.live.get(&id) {
            return Some(envelope(job, keys));
        }
        let attempt = *self.archive.attempts(id).last()?;
        let located = self.archive.found(id, attempt)?;
        serde_json::from_slice(&self.archive.read(&located).ok()?).ok()
    }

    pub fn job(&self, id: u64) -> Option<Job> {
        serde_json::from_value(self.record(id)?["job"].take()).ok()
    }

    pub fn attempt(&self, id: u64, attempt: u64) -> Option<Job> {
        let located = self.archive.found(id, u32::try_from(attempt).ok()?)?;
        let mut kept: Value = serde_json::from_slice(&self.archive.read(&located).ok()?).ok()?;
        serde_json::from_value(kept["job"].take()).ok()
    }

    pub fn env(&self, id: u64) -> Option<Env> {
        let record = self.record(id)?;
        let mut blobs = self.blobs()?;
        serde_json::from_slice(&stored(&mut blobs, record["env"].as_str()?)?).ok()
    }

    /// Why a stored environment is damaged, whichever Job it belongs to.
    ///
    pub fn damaged_environment(&self) -> Option<String> {
        self.blobs()?.damage().map(str::to_owned)
    }

    fn blobs(&self) -> Option<Blobs<Place>> {
        let root = place(&self.root).ok()?;
        let secret = blobs::secret(&*root, || [0u8; 32]).ok()?;
        Blobs::open(
            place(&self.root.join("blobs")).ok()?,
            secret,
            blobs::earlier(&*root).ok()?.secrets,
            blobs::Settings::default(),
        )
        .ok()
    }

    pub fn dump(&self, into: &Path) -> io::Result<usize> {
        let mut blobs = self.blobs();
        let mut written = 0;
        fs::write(into.join("next-id"), self.next_id.to_string())?;
        if !self.reservations.is_empty() {
            let index = into.join("idempotency");
            fs::DirBuilder::new().mode(0o700).create(&index)?;
            for ((owner, key), reserved) in &self.reservations {
                let entry = serde_json::json!({
                    "owner": owner,
                    "key": key,
                    "id": reserved.id,
                    "digest": reserved.digest,
                    "digest_version": reserved.version,
                });
                fs::write(
                    index.join(format!(
                        "{}.json",
                        crate::durability::idempotency::scoped(*owner, key)
                    )),
                    serde_json::to_vec(&entry)?,
                )?;
            }
        }
        for id in self.ids() {
            let directory = into.join("jobs").join(id.to_string());
            let mut records: Vec<(PathBuf, Value)> = Vec::new();
            let current = self.record(id);
            let current_attempt = current
                .as_ref()
                .and_then(|record| record["job"]["attempt"].as_u64());
            for attempt in self.archive.attempts(id) {
                if Some(u64::from(attempt)) == current_attempt {
                    continue;
                }
                let Some(located) = self.archive.found(id, attempt) else {
                    continue;
                };
                let Some(kept) = self
                    .archive
                    .read(&located)
                    .ok()
                    .and_then(|record| serde_json::from_slice::<Value>(&record).ok())
                else {
                    continue;
                };
                records.push((directory.join("attempts").join(attempt.to_string()), kept));
            }
            if let Some(kept) = current {
                records.push((directory.clone(), kept));
            }
            for (place, kept) in records {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&place)?;
                fs::write(
                    place.join("job.json"),
                    serde_json::to_vec_pretty(&kept["job"])?,
                )?;
                for (name, file) in [("env", "env.json"), ("submitted", "submitted-env.json")] {
                    let bytes = blobs
                        .as_mut()
                        .zip(kept[name].as_str())
                        .and_then(|(blobs, key)| stored(blobs, key));
                    if let Some(bytes) = bytes {
                        fs::write(place.join(file), bytes)?;
                    }
                }
                written += 1;
            }
        }
        Ok(written)
    }

    pub fn next_id(&self) -> u64 {
        self.next_id
    }

    pub fn stopped(&self) -> Vec<u64> {
        match &self.stop {
            Stop::Clean(jobs) => jobs.clone(),
            _ => Vec::new(),
        }
    }

    pub fn recorded(&self, id: u64) -> crate::store::Recorded {
        use crate::store::Recorded;
        if self.record(id).is_some() {
            return Recorded::Readable;
        }
        if self.archive.attempts(id).is_empty() {
            Recorded::Absent
        } else {
            Recorded::Unreadable
        }
    }

    pub fn unreadable(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .archive
            .live()
            .iter()
            .filter(|located| {
                self.archive
                    .read(located)
                    .ok()
                    .and_then(|record| serde_json::from_slice::<Value>(&record).ok())
                    .is_none()
            })
            .map(|located| located.meta.id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    pub fn ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .archive
            .live()
            .iter()
            .map(|located| located.meta.id)
            .chain(self.live.keys().copied())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

fn stored(blobs: &mut Blobs<Place>, text: &str) -> Option<Vec<u8>> {
    let mut key = [0u8; 32];
    if text.len() != 64 {
        return None;
    }
    for (at, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    blobs.read(&key).ok().map(|(_, bytes)| bytes)
}

static LAST: Mutex<Option<(Instant, Reading)>> = Mutex::new(None);

pub fn with<T>(root: &Path, work: impl FnOnce(&Reading) -> T) -> Option<T> {
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let kept = last
        .as_ref()
        .is_some_and(|(taken, reading)| reading.root == root && taken.elapsed() < FRESH);
    if !kept {
        *last = match open(root) {
            Ok(Some(reading)) => Some((Instant::now(), reading)),
            Ok(None) => None,
            Err(error) => {
                eprintln!("job: {error}");
                None
            }
        };
    }
    last.as_ref().map(|(_, reading)| work(reading))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::FileExt;

    use serde_json::json;

    use super::super::frame::BLOCK;
    use super::super::log::{Hooks, Log, Places, Settings};
    use super::super::segment;
    use super::*;

    fn bytes_under(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut found = BTreeMap::new();
        let mut open = vec![root.to_owned()];
        while let Some(directory) = open.pop() {
            for entry in std::fs::read_dir(&directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    open.push(path);
                } else {
                    found.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        found
    }

    fn places(root: &Path) -> Places<Arc<Directory>> {
        Places {
            root: Arc::new(Directory::open(root).unwrap()),
            log: Arc::new(Directory::open(&root.join("log")).unwrap()),
            archive: Arc::new(Directory::open(&root.join("archive")).unwrap()),
            blobs: Arc::new(Directory::open(&root.join("blobs")).unwrap()),
        }
    }

    fn written(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("job-reading-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for part in ["log", "archive", "blobs"] {
            std::fs::create_dir_all(root.join(part)).unwrap();
        }
        let (log, _) = Log::open(places(&root), Settings::default(), Hooks::default()).unwrap();
        for id in [1u64, 2] {
            let body = json!({"job": {"id": id, "attempt": 1, "state": "Queued"}});
            let ticket = log.append(Kind::Job, crate::json::bytes(&body)).unwrap();
            log.wait(ticket).unwrap();
        }
        drop(log);
        root
    }

    #[test]
    fn a_read_of_a_torn_tail_leaves_every_file_byte_as_it_was() {
        let root = written("torn");
        let segment = root.join("log").join(segment::name(1));
        std::fs::OpenOptions::new()
            .write(true)
            .open(&segment)
            .unwrap()
            .write_all_at(&[0xFF], 2 * BLOCK as u64 + 40)
            .unwrap();
        let before = bytes_under(&root);
        let reading = open(&root).unwrap().unwrap();
        assert_eq!(reading.ids(), [1]);
        assert_eq!(reading.record(1).unwrap()["job"]["state"], "Queued");
        assert!(reading.record(2).is_none());
        drop(reading);
        assert_eq!(bytes_under(&root), before);
        let (log, opened) =
            Log::open(places(&root), Settings::default(), Hooks::default()).unwrap();
        assert_eq!(opened.entries.len(), 1);
        drop(log);
        assert_ne!(bytes_under(&root), before);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_record_changed_after_it_was_archived_is_read_in_its_newer_form() {
        let root = written("newer");
        let (mut log, _) = Log::open(places(&root), Settings::default(), Hooks::default()).unwrap();
        let ended = |revision: u64| json!({"job": {"id": 1, "attempt": 1, "state": "Failed", "revision": revision}});
        let meta = super::super::archive::Meta {
            id: 1,
            attempt: 1,
            submitted_ms: 0,
            finished_ms: 1,
            state: 7,
            queue: 0,
            owner: 0,
        };
        log.archive(meta, &crate::json::bytes(&ended(3))).unwrap();
        let ticket = log
            .append(Kind::Job, crate::json::bytes(&ended(4)))
            .unwrap();
        log.wait(ticket).unwrap();
        drop(log);
        let reading = open(&root).unwrap().unwrap();
        assert_eq!(reading.record(1).unwrap()["job"]["revision"], 4);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_state_without_a_log_has_no_reading() {
        let root = std::env::temp_dir().join(format!("job-reading-{}-none", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(open(&root).unwrap().is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Replays the state directory named by JOB_REPLAY_STATE once, for
    /// measuring the cost of a replay outside the service with a profiler.
    #[test]
    #[ignore = "measures a state directory named by JOB_REPLAY_STATE"]
    fn replay_a_named_state() {
        let root = PathBuf::from(std::env::var_os("JOB_REPLAY_STATE").unwrap());
        let reading = open(&root).unwrap().unwrap();
        assert!(reading.next_id() > 0);
    }
}
