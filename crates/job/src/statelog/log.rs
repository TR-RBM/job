use std::sync::Arc;

use super::archive::{self, Archive, Located, Meta};
use super::blobs::{self, Aside, Blobs, Notice};
use super::disk::Disk;
use super::frame::Refused;
use super::index::{Entry, Index};
use super::recover::{self, recover};
use super::segment;
use super::snapshot;
use super::writer::{self, Stopped, Waiter, Writer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Job = 1,
    Ended = 2,
    Removed = 3,
    Object = 4,
    Ledger = 5,
    Preset = 6,
    Idempotency = 7,
    Link = 8,
    Integration = 9,
    Boot = 10,
    NextId = 11,
    Checkpoint = 12,
}

impl Kind {
    pub const ALL: [Kind; 12] = [
        Kind::Job,
        Kind::Ended,
        Kind::Removed,
        Kind::Object,
        Kind::Ledger,
        Kind::Preset,
        Kind::Idempotency,
        Kind::Link,
        Kind::Integration,
        Kind::Boot,
        Kind::NextId,
        Kind::Checkpoint,
    ];

    pub fn byte(self) -> u8 {
        self as u8
    }

    pub fn of(byte: u8) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| kind.byte() == byte)
    }
}

#[derive(Clone)]
pub struct Places<D> {
    pub root: D,
    pub log: D,
    pub archive: D,
    pub blobs: D,
}

impl<D: Clone> Places<D> {
    pub fn one(disk: D) -> Places<D> {
        Places {
            root: disk.clone(),
            log: disk.clone(),
            archive: disk.clone(),
            blobs: disk,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub writer: writer::Settings,
    pub archive: u64,
    pub blobs: blobs::Settings,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            writer: writer::Settings::default(),
            archive: archive::ARCHIVE_SEGMENT,
            blobs: blobs::Settings::default(),
        }
    }
}

#[derive(Clone)]
pub struct Hooks {
    pub abort: Arc<dyn Fn(&str) + Send + Sync>,
    pub random: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub relief: Arc<dyn Fn(u64) -> bool + Send + Sync>,
}

impl Default for Hooks {
    fn default() -> Hooks {
        let writer::Hooks { abort, relief, .. } = writer::Hooks::default();
        Hooks {
            abort,
            relief,
            random: Arc::new(writer::random),
        }
    }
}

#[derive(Debug)]
pub enum Refusal {
    Recover(recover::Refusal),
    Segment(segment::Refusal),
    Snapshot(snapshot::Refusal),
    Archive(archive::Refusal),
    Blobs(blobs::Refusal),
    Kind { lsn: u64, byte: u8 },
    Index { id: u64, attempt: u32 },
    Stopped,
    Unloaded,
}

impl Refusal {
    /// The disk had no room for it.
    ///
    pub fn full(&self) -> bool {
        match self {
            Refusal::Archive(
                archive::Refusal::Disk(error)
                | archive::Refusal::Segment(segment::Refusal::Disk(error)),
            )
            | Refusal::Segment(segment::Refusal::Disk(error))
            | Refusal::Snapshot(
                snapshot::Refusal::Disk(error)
                | snapshot::Refusal::Segment(segment::Refusal::Disk(error)),
            ) => super::disk::full(error),
            _ => false,
        }
    }
}

impl From<recover::Refusal> for Refusal {
    fn from(refusal: recover::Refusal) -> Refusal {
        Refusal::Recover(refusal)
    }
}

impl From<segment::Refusal> for Refusal {
    fn from(refusal: segment::Refusal) -> Refusal {
        Refusal::Segment(refusal)
    }
}

impl From<snapshot::Refusal> for Refusal {
    fn from(refusal: snapshot::Refusal) -> Refusal {
        Refusal::Snapshot(refusal)
    }
}

impl From<archive::Refusal> for Refusal {
    fn from(refusal: archive::Refusal) -> Refusal {
        Refusal::Archive(refusal)
    }
}

impl From<blobs::Refusal> for Refusal {
    fn from(refusal: blobs::Refusal) -> Refusal {
        Refusal::Blobs(refusal)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replayed {
    pub lsn: u64,
    pub kind: Kind,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened {
    pub snapshot: Option<Vec<u8>>,
    pub entries: Vec<Replayed>,
}

pub struct Log<D> {
    disk: D,
    writer: Writer,
    blobs: Blobs<D>,
    back: Option<Back<D>>,
    empty: Index,
}

struct Back<D> {
    archive: Archive<D>,
    index: Index,
}

pub struct Pending<D> {
    disk: D,
    size: u64,
    salt: archive::Salt,
}

pub struct Loaded<D>(Back<D>);

impl<D: Disk> Pending<D> {
    pub fn untouched(&self) -> Result<bool, Refusal> {
        match self.disk.list() {
            Ok(names) => Ok(names.is_empty()),
            Err(error) => Err(Refusal::Archive(error.into())),
        }
    }

    pub fn load(self) -> Result<Loaded<D>, Refusal> {
        let archive = Archive::open(self.disk, self.size, self.salt)?;
        let mut index = Index::default();
        for located in archive.live() {
            index.push(entry(&located)).ok_or(Refusal::Index {
                id: located.meta.id,
                attempt: located.meta.attempt,
            })?;
        }
        Ok(Loaded(Back { archive, index }))
    }
}

fn told(text: &str, values: &[(&str, &str)]) {
    let text = values
        .iter()
        .fold(crate::migration::message(text), |text, (name, value)| {
            text.replace(&format!("{{{name}}}"), value)
        });
    crate::service::log::warning(&text);
}

fn replaced(blobs: &impl Disk, aside: Option<&Aside>) {
    let path = ("path", blobs::SECRET);
    match aside {
        Some(aside) => told(
            "{path} cannot be used: {error}. It was set aside as {aside}, and a new key takes its place",
            &[
                path,
                ("error", &aside.reason),
                ("aside", aside.to.as_deref().unwrap_or_default()),
            ],
        ),
        None if blobs
            .list()
            .is_ok_and(|names| names.iter().any(|name| blobs::stands_for(name).is_some())) =>
        {
            told(
                "{path} is missing though environments are stored, and a new key takes its place",
                &[path],
            );
        }
        None => {}
    }
}

fn noticed(notice: &Notice) {
    match notice {
        Notice::Aside(Aside { name, reason, to }) => match to {
            Ok(to) => told(
                "blobs/{name} cannot be used and was set aside as blobs/{aside}: {error}. A Job that needs this environment does not start; submit it again, or start it with job retry ID --current-env",
                &[("name", name), ("aside", to), ("error", reason)],
            ),
            Err(refused) => told(
                "blobs/{name} cannot be used and could not be renamed: {error}; {refused}. A Job that needs this environment does not start; submit it again, or start it with job retry ID --current-env",
                &[
                    ("name", name),
                    ("error", reason),
                    ("refused", &refused.to_string()),
                ],
            ),
        },
        Notice::Gone { name } => told(
            "blobs/{name} is gone. A Job that needs this environment does not start; submit it again, or start it with job retry ID --current-env",
            &[("name", name)],
        ),
        Notice::Back { name, from } => told(
            "blobs/{from} is whole and is used again as blobs/{name}",
            &[("from", from), ("name", name)],
        ),
    }
}

fn warn<D: Disk>(blobs: &mut Blobs<D>, new_secret: bool, replaced_before: bool) {
    for notice in blobs.told(noticed) {
        if !new_secret || !matches!(notice, Notice::Aside(Aside { to: Ok(_), .. })) {
            noticed(&notice);
        }
    }
    if blobs.lost() > 0 && (new_secret || replaced_before) {
        told(
            "{count} stored environments are set aside as blobs/damaged-…, and {path} was replaced at this start or before. If you have the old key, stop the service, leave {path} as it is, put the old key beside it as damaged-store.secret.old and start the service again; the environments that belong to it are then used again",
            &[
                ("count", &blobs.lost().to_string()),
                ("path", blobs::SECRET),
            ],
        );
    }
}

fn entry(located: &Located) -> Entry {
    Entry {
        id: located.meta.id,
        attempt: located.meta.attempt,
        finished_ms: located.meta.finished_ms,
        state: located.meta.state,
        queue: located.meta.queue,
        owner: located.meta.owner,
    }
}

impl<D: Disk + Clone + Send + 'static> Log<D> {
    pub fn open(
        places: Places<D>,
        settings: Settings,
        hooks: Hooks,
    ) -> Result<(Log<D>, Opened), Refusal> {
        let (mut log, opened, pending) = Log::start(places, settings, hooks)?;
        log.install(pending.load()?);
        Ok((log, opened))
    }

    pub fn install(&mut self, loaded: Loaded<D>) {
        self.back = Some(loaded.0);
    }

    pub fn loaded(&self) -> bool {
        self.back.is_some()
    }

    fn back(&self) -> Result<&Back<D>, Refusal> {
        self.back.as_ref().ok_or(Refusal::Unloaded)
    }

    fn back_mut(&mut self) -> Result<&mut Back<D>, Refusal> {
        self.back.as_mut().ok_or(Refusal::Unloaded)
    }

    pub fn start(
        places: Places<D>,
        settings: Settings,
        hooks: Hooks,
    ) -> Result<(Log<D>, Opened, Pending<D>), Refusal> {
        segment::clear_unfinished(&places.root)?;
        let recovered = recover(&places.log)?;
        let mut entries = Vec::with_capacity(recovered.entries.len());
        for found in recovered.entries {
            let kind = Kind::of(found.kind).ok_or(Refusal::Kind {
                lsn: found.lsn,
                byte: found.kind,
            })?;
            entries.push(Replayed {
                lsn: found.lsn,
                kind,
                body: found.body,
            });
        }
        let salt = |random: &Arc<dyn Fn() -> u64 + Send + Sync>| -> archive::Salt {
            let random = Arc::clone(random);
            Box::new(move || random())
        };
        let pending = Pending {
            disk: places.archive,
            size: settings.archive,
            salt: salt(&hooks.random),
        };
        let random = || {
            let mut secret = [0u8; 32];
            for part in secret.as_chunks_mut::<8>().0 {
                part.copy_from_slice(&(hooks.random)().to_le_bytes());
            }
            secret
        };
        let (secret, new) = blobs::settled_secret(&places.root, random, |aside| {
            replaced(&places.blobs, aside);
        })?;
        let earlier = blobs::earlier(&places.root)?;
        let mut blobs = Blobs::open(places.blobs, secret, earlier.secrets, settings.blobs)?;
        warn(&mut blobs, new, !earlier.names.is_empty());
        let writer = Writer::start(
            places.log.clone(),
            recovered.active,
            recovered.next_lsn,
            settings.writer,
            writer::Hooks {
                abort: Arc::clone(&hooks.abort),
                salt: salt(&hooks.random),
                relief: Arc::clone(&hooks.relief),
            },
        )?;
        let log = Log {
            disk: places.log,
            writer,
            blobs,
            back: None,
            empty: Index::default(),
        };
        let opened = Opened {
            snapshot: recovered.snapshot.map(|(_, body)| body),
            entries,
        };
        Ok((log, opened, pending))
    }

    pub fn append(&self, kind: Kind, body: Vec<u8>) -> Result<u64, Refused> {
        self.writer.append(kind.byte(), body)
    }

    pub fn wait(&self, ticket: u64) -> Result<(), Stopped> {
        self.writer.wait(ticket)
    }

    pub fn snapshot(&mut self, body: &[u8]) -> Result<u64, Refusal> {
        let lsn = self.writer.last();
        self.writer.wait(lsn).map_err(|Stopped| Refusal::Stopped)?;
        self.writer.roll().map_err(|Stopped| Refusal::Stopped)?;
        if let Some(back) = &mut self.back {
            back.archive.settle()?;
        }
        if !snapshot::listed(&self.disk)?.contains(&lsn) {
            loop {
                match snapshot::write(&self.disk, lsn, body).map_err(Refusal::from) {
                    Err(refusal) if refusal.full() && super::reserve::given(1) => {}
                    done => break done?,
                }
            }
        }
        Ok(lsn)
    }

    pub fn archive(&mut self, meta: Meta, record: &[u8]) -> Result<u32, Refusal> {
        let back = self.back_mut()?;
        let placed = back.archive.append(&[(meta, record)])?;
        let refused = Refusal::Index {
            id: meta.id,
            attempt: meta.attempt,
        };
        match placed.first() {
            Some(located) => back.index.push(entry(located)).ok_or(refused),
            None => Err(refused),
        }
    }

    pub fn archive_all(&mut self, items: &[(Meta, &[u8])]) -> Result<(), Refusal> {
        let back = self.back_mut()?;
        for located in back.archive.append(items)? {
            back.index.push(entry(&located)).ok_or(Refusal::Index {
                id: located.meta.id,
                attempt: located.meta.attempt,
            })?;
        }
        Ok(())
    }

    pub fn rewrite(&mut self, meta: Meta, record: &[u8]) -> Result<(), Refusal> {
        self.back_mut()?.archive.rewrite(&meta, record)?;
        Ok(())
    }

    pub fn archived(&self, id: u64, attempt: u32) -> bool {
        self.back
            .as_ref()
            .is_some_and(|back| back.archive.found(id, attempt).is_some())
    }

    pub fn remove_jobs(&mut self, ids: &[u64]) -> Result<usize, Refusal> {
        let back = self.back_mut()?;
        let keys: Vec<(u64, u32)> = ids
            .iter()
            .flat_map(|id| {
                back.archive
                    .attempts(*id)
                    .into_iter()
                    .map(move |attempt| (*id, attempt))
            })
            .collect();
        let removed = back.archive.remove_all(&keys)?;
        for (id, attempt) in &keys {
            back.index.remove(*id, *attempt);
        }
        Ok(removed)
    }

    pub fn waiter(&self) -> Waiter {
        self.writer.waiter()
    }

    pub fn remove(&mut self, id: u64, attempt: u32) -> Result<bool, Refusal> {
        let back = self.back_mut()?;
        let removed = back.archive.remove(id, attempt)?;
        back.index.remove(id, attempt);
        Ok(removed)
    }

    pub fn record(&self, id: u64, attempt: u32) -> Result<Option<Vec<u8>>, Refusal> {
        let back = self.back()?;
        match back.archive.found(id, attempt) {
            Some(located) => Ok(Some(back.archive.read(&located)?)),
            None => Ok(None),
        }
    }

    pub fn spoil(&self, id: u64) -> Result<bool, Refusal> {
        let back = self.back()?;
        match back.archive.attempts(id).last() {
            Some(attempt) => Ok(back.archive.spoil(id, *attempt)?),
            None => Ok(false),
        }
    }

    pub fn latest(&self, id: u64) -> Result<Option<Vec<u8>>, Refusal> {
        match self.back()?.archive.attempts(id).last() {
            Some(attempt) => self.record(id, *attempt),
            None => Ok(None),
        }
    }

    pub fn attempts(&self, id: u64) -> Result<Vec<u32>, Refusal> {
        Ok(self.back()?.archive.attempts(id))
    }

    pub fn archived_ids(&self) -> Vec<u64> {
        self.back
            .as_ref()
            .map(|back| back.archive.ids())
            .unwrap_or_default()
    }

    /// The newest archived attempt of every Job, from the index in memory, by Job ID.
    ///
    pub fn newest(&self) -> Vec<Meta> {
        self.back
            .as_ref()
            .map(|back| back.archive.newest())
            .unwrap_or_default()
    }

    pub fn index(&self) -> &Index {
        self.back.as_ref().map_or(&self.empty, |back| &back.index)
    }

    pub fn blobs(&mut self) -> &mut Blobs<D> {
        &mut self.blobs
    }

    /// Takes one step in clearing the archive of removed records. False when there is nothing to do. A
    /// segment that refuses, for example because a kept record in it is damaged, does not hold up the
    /// others.
    ///
    pub fn compact(&mut self) -> Result<bool, Refusal> {
        let back = self.back_mut()?;
        let mut refused = None;
        for segment in back.archive.sparse() {
            match back.archive.step(segment).map_err(Refusal::from) {
                Ok(_) => return Ok(true),
                Err(refusal) if refusal.full() => return Err(refusal),
                Err(refusal) => refused = refused.or(Some(refusal)),
            }
        }
        refused.map_or(Ok(false), Err)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::super::disk::testing::Limited;
    use super::super::disk::{Crash, Simulated};
    use super::super::frame::BLOCK;
    use super::super::index::Query;
    use super::*;

    const MODES: [Crash; 4] = [
        Crash::Unsynced,
        Crash::Prefix,
        Crash::Subset,
        Crash::Entries,
    ];

    fn settings() -> Settings {
        Settings {
            writer: writer::Settings {
                segment: 4 * BLOCK as u64,
                ..writer::Settings::default()
            },
            archive: 4 * BLOCK as u64,
            blobs: blobs::Settings::default(),
        }
    }

    fn hooks(aborts: &Arc<Mutex<Vec<String>>>) -> Hooks {
        let aborts = Arc::clone(aborts);
        let next = AtomicU64::new(0x9000);
        Hooks {
            abort: Arc::new(move |reason| aborts.lock().unwrap().push(reason.to_owned())),
            random: Arc::new(move || next.fetch_add(1, Ordering::Relaxed)),
            relief: Arc::new(|_| false),
        }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % bound
        }
    }

    type Entries = Vec<(Kind, Vec<u8>)>;

    fn packed(entries: &Entries) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (kind, body) in entries {
            bytes.push(kind.byte());
            bytes.extend((body.len() as u32).to_le_bytes());
            bytes.extend(body);
        }
        bytes
    }

    fn unpacked(mut bytes: &[u8]) -> Entries {
        let mut entries = Vec::new();
        while let [kind, a, b, c, d, rest @ ..] = bytes {
            let length = u32::from_le_bytes([*a, *b, *c, *d]) as usize;
            entries.push((Kind::of(*kind).unwrap(), rest[..length].to_vec()));
            bytes = &rest[length..];
        }
        entries
    }

    fn state(opened: &Opened) -> Entries {
        let mut entries = opened.snapshot.as_deref().map(unpacked).unwrap_or_default();
        let mut lsn = entries.len() as u64;
        for replayed in &opened.entries {
            lsn += 1;
            assert_eq!(replayed.lsn, lsn);
            entries.push((replayed.kind, replayed.body.clone()));
        }
        entries
    }

    fn meta(id: u64) -> Meta {
        Meta {
            id,
            attempt: 1,
            submitted_ms: id,
            finished_ms: id + 1,
            state: (id % 3) as u8,
            queue: (id % 2) as u32,
            owner: 1000,
        }
    }

    fn record(id: u64) -> Vec<u8> {
        format!("finished-job-{id:05}-").repeat(30).into_bytes()
    }

    #[derive(Default)]
    struct Model {
        appended: Entries,
        acknowledged: usize,
        archived: BTreeMap<u64, bool>,
        unsure: Vec<u64>,
        next_id: u64,
    }

    fn checked(log: &Log<Arc<Simulated>>, opened: &Opened, model: &mut Model, said: &str) {
        let found = state(opened);
        assert!(found.len() >= model.acknowledged, "{said}");
        assert!(found.len() <= model.appended.len(), "{said}");
        assert_eq!(found, model.appended[..found.len()], "{said}");
        model.appended.truncate(found.len());
        model.acknowledged = found.len();
        for id in std::mem::take(&mut model.unsure) {
            let there = log.record(id, 1).unwrap().is_some();
            model.archived.insert(id, there);
        }
        let mut listed = Vec::new();
        for (id, there) in &model.archived {
            let kept = log.record(*id, 1).unwrap();
            assert_eq!(kept, there.then(|| record(*id)), "{said}: record {id}");
            if *there {
                listed.push(*id);
            }
        }
        let query = Query {
            limit: 10_000,
            ..Query::default()
        };
        let mut indexed: Vec<u64> = log
            .index()
            .query(&query)
            .ordinals
            .iter()
            .map(|ordinal| log.index().entry(*ordinal).unwrap().id)
            .collect();
        indexed.sort_unstable();
        assert_eq!(indexed, listed, "{said}");
    }

    fn worked(
        log: &mut Log<Arc<Limited>>,
        model: &mut Model,
        random: &mut Random,
    ) -> Result<(), ()> {
        match random.below(10) {
            0..=3 => {
                let kind = Kind::ALL[random.below(12) as usize];
                let body = format!("change {}", model.appended.len()).into_bytes();
                let ticket = log.append(kind, body.clone()).map_err(drop)?;
                model.appended.push((kind, body));
                if random.below(3) > 0 {
                    log.wait(ticket).map_err(drop)?;
                    model.acknowledged = model.appended.len();
                }
            }
            4 => {
                let body = packed(&model.appended);
                let lsn = log.snapshot(&body).map_err(drop)?;
                assert_eq!(lsn, model.appended.len() as u64);
                model.acknowledged = model.appended.len();
            }
            5..=7 => {
                model.next_id += 1;
                let id = model.next_id;
                model.unsure.push(id);
                log.archive(meta(id), &record(id)).map_err(drop)?;
                model.unsure.pop();
                model.archived.insert(id, true);
            }
            8 => {
                let there: Vec<u64> = model
                    .archived
                    .iter()
                    .filter(|(_, there)| **there)
                    .map(|(id, _)| *id)
                    .collect();
                if !there.is_empty() {
                    let id = there[random.below(there.len() as u64) as usize];
                    model.archived.remove(&id);
                    model.unsure.push(id);
                    assert!(log.remove(id, 1).map_err(drop)?);
                    model.unsure.pop();
                    model.archived.insert(id, false);
                }
            }
            _ => {
                model.unsure.extend(
                    model
                        .archived
                        .iter()
                        .filter(|(_, there)| !**there)
                        .map(|(id, _)| *id),
                );
                let before = model.unsure.len();
                while log.compact().map_err(drop)? {}
                model.unsure.truncate(before);
            }
        }
        Ok(())
    }

    #[test]
    fn a_log_recovers_to_everything_acknowledged_after_random_work_and_crashes() {
        let (mut snapshots, mut records, mut removals, mut unacknowledged) = (0, 0, 0, 0);
        for seed in 1..=40u64 {
            let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mode = MODES[(seed % 4) as usize];
            let mut disk = Arc::new(Simulated::default());
            let mut model = Model::default();
            for round in 0..6 {
                let said = format!("seed {seed}, round {round}, {mode:?}");
                let aborts = Arc::new(Mutex::new(Vec::new()));
                let limited = Arc::new(Limited::new(&disk, random.below(70) as u32, false));
                if let Ok((mut log, opened)) = Log::open(
                    Places::one(Arc::clone(&limited)),
                    settings(),
                    hooks(&aborts),
                ) {
                    assert_eq!(
                        state(&opened),
                        model.appended[..state(&opened).len()],
                        "{said}"
                    );
                    for _ in 0..40 {
                        if worked(&mut log, &mut model, &mut random).is_err() {
                            break;
                        }
                    }
                }
                disk = Arc::new(disk.crash(mode, seed + round));
                let (log, opened) =
                    Log::open(Places::one(Arc::clone(&disk)), settings(), hooks(&aborts))
                        .unwrap_or_else(|refusal| panic!("{said}: {refusal:?}"));
                let acknowledged = model.acknowledged;
                checked(&log, &opened, &mut model, &said);
                snapshots += usize::from(opened.snapshot.is_some());
                records += model.archived.values().filter(|there| **there).count();
                removals += model.archived.values().filter(|there| !**there).count();
                unacknowledged += usize::from(model.acknowledged > acknowledged);
                drop(log);
                let (again, reopened) =
                    Log::open(Places::one(Arc::clone(&disk)), settings(), hooks(&aborts))
                        .unwrap_or_else(|refusal| panic!("{said}: {refusal:?}"));
                assert_eq!(reopened, opened, "{said}");
                drop(again);
            }
        }
        assert!(snapshots > 20, "{snapshots}");
        assert!(records > 100, "{records}");
        assert!(removals > 20, "{removals}");
        assert!(unacknowledged > 5, "{unacknowledged}");
    }

    #[test]
    fn every_kind_has_its_own_byte_and_reads_back_from_it() {
        let bytes: Vec<u8> = Kind::ALL.iter().map(|kind| kind.byte()).collect();
        assert_eq!(bytes, (1..=12).collect::<Vec<u8>>());
        for kind in Kind::ALL {
            assert_eq!(Kind::of(kind.byte()), Some(kind));
        }
        assert_eq!((Kind::of(0), Kind::of(13)), (None, None));
    }

    #[test]
    fn an_opened_log_gives_the_snapshot_and_what_came_after_it() {
        let disk = Arc::new(Simulated::default());
        let aborts = Arc::new(Mutex::new(Vec::new()));
        let (mut log, opened) =
            Log::open(Places::one(Arc::clone(&disk)), settings(), hooks(&aborts)).unwrap();
        assert_eq!((opened.snapshot, opened.entries.len()), (None, 0));
        let mut entries: Entries = Vec::new();
        for (at, kind) in [Kind::Job, Kind::Object, Kind::NextId]
            .into_iter()
            .enumerate()
        {
            let body = vec![at as u8; 5];
            log.wait(log.append(kind, body.clone()).unwrap()).unwrap();
            entries.push((kind, body));
        }
        assert_eq!(log.snapshot(&packed(&entries)).unwrap(), 3);
        assert_eq!(log.snapshot(b"no change since").unwrap(), 3);
        log.wait(log.append(Kind::Ended, b"four".to_vec()).unwrap())
            .unwrap();
        log.archive(meta(7), &record(7)).unwrap();
        drop(log);
        let (log, opened) =
            Log::open(Places::one(Arc::clone(&disk)), settings(), hooks(&aborts)).unwrap();
        assert_eq!(opened.snapshot, Some(packed(&entries)));
        assert_eq!(
            opened.entries,
            [Replayed {
                lsn: 4,
                kind: Kind::Ended,
                body: b"four".to_vec()
            }]
        );
        assert_eq!(log.record(7, 1).unwrap(), Some(record(7)));
        assert_eq!(log.index().ordinal(7, 1), Some(0));
        assert!(aborts.lock().unwrap().is_empty());
    }

    #[test]
    fn a_started_log_appends_at_once_and_reads_ended_jobs_after_the_load() {
        let disk = Arc::new(Simulated::default());
        let aborts = Arc::new(Mutex::new(Vec::new()));
        let (mut log, _) =
            Log::open(Places::one(Arc::clone(&disk)), settings(), hooks(&aborts)).unwrap();
        log.archive(meta(7), &record(7)).unwrap();
        drop(log);
        let (mut log, _, pending) =
            Log::start(Places::one(Arc::clone(&disk)), settings(), hooks(&aborts)).unwrap();
        assert!(!log.loaded());
        log.wait(log.append(Kind::Job, b"live".to_vec()).unwrap())
            .unwrap();
        assert!(matches!(log.record(7, 1), Err(Refusal::Unloaded)));
        assert!(matches!(
            log.archive(meta(8), &record(8)),
            Err(Refusal::Unloaded)
        ));
        assert!(!pending.untouched().unwrap());
        log.install(pending.load().unwrap());
        assert!(log.loaded());
        assert_eq!(log.record(7, 1).unwrap(), Some(record(7)));
        assert_eq!(log.index().ordinal(7, 1), Some(0));
        log.archive(meta(8), &record(8)).unwrap();
        assert_eq!(log.record(8, 1).unwrap(), Some(record(8)));
        assert!(aborts.lock().unwrap().is_empty());
    }

    #[test]
    fn a_snapshot_leaves_one_empty_segment_that_starts_after_it() {
        let disk = Arc::new(Simulated::default());
        let aborts = Arc::new(Mutex::new(Vec::new()));
        let (mut log, _) =
            Log::open(Places::one(Arc::clone(&disk)), settings(), hooks(&aborts)).unwrap();
        for at in 0..3u8 {
            log.wait(log.append(Kind::Job, vec![at; 5]).unwrap())
                .unwrap();
        }
        assert_eq!(segment::listed(&disk).unwrap(), [1]);
        assert_eq!(log.snapshot(b"three").unwrap(), 3);
        assert_eq!(segment::listed(&disk).unwrap(), [4]);
        assert_eq!(log.snapshot(b"three again").unwrap(), 3);
        assert_eq!(segment::listed(&disk).unwrap(), [4]);
        log.wait(log.append(Kind::Job, b"four".to_vec()).unwrap())
            .unwrap();
        drop(log);
        let (_, opened) =
            Log::open(Places::one(Arc::clone(&disk)), settings(), hooks(&aborts)).unwrap();
        assert_eq!(opened.snapshot, Some(b"three".to_vec()));
        assert_eq!(
            opened.entries,
            [Replayed {
                lsn: 4,
                kind: Kind::Job,
                body: b"four".to_vec()
            }]
        );
        assert!(aborts.lock().unwrap().is_empty());
    }

    #[test]
    fn an_entry_of_an_unknown_kind_refuses_the_start() {
        let disk = Arc::new(Simulated::default());
        let aborts = Arc::new(Mutex::new(Vec::new()));
        let writer = Writer::start(
            Arc::clone(&disk),
            None,
            1,
            settings().writer,
            writer::Hooks {
                abort: hooks(&aborts).abort,
                salt: Box::new(|| 5),
                relief: Arc::new(|_| false),
            },
        )
        .unwrap();
        writer
            .wait(writer.append(200, b"?".to_vec()).unwrap())
            .unwrap();
        writer.stop();
        assert!(matches!(
            Log::open(Places::one(disk), settings(), hooks(&aborts)),
            Err(Refusal::Kind { lsn: 1, byte: 200 })
        ));
    }
}
