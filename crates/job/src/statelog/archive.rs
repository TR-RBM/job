use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;

use super::disk::{self, Disk};
use super::frame::{self, BLOCK, ENTRY_HEADER, Fault, GROUP_HEADER, Reader, Segment};
use super::segment;

const RECORD: u8 = 1;
const TOMBSTONE: u8 = 2;
const TOMBSTONES_PER_GROUP: usize = 4096;
const GROUP_BUDGET: usize = frame::MAX_GROUP / 8;
const GONE: u8 = 0xFF;
const META: usize = 45;
const HINT_MAGIC: [u8; 8] = *b"jobhint\0";
const HINT_VERSION: u32 = 1;
const HINT_HEADER: usize = 32;
const HINT_ENTRY: usize = 61;
const GROUP_ENTRIES: usize = 256;

pub const ARCHIVE_SEGMENT: u64 = 64 << 20;

/// Every request that needs the state log waits while a segment is written anew, so one step moves at
/// most this much.
const MOVED_PER_STEP: u64 = 4 << 20;

/// About what a tombstone takes in its segment, to weigh it against the records.
const TOMBSTONE_LENGTH: u64 = 32;

/// A segment is small below this part of a full one, and more than so many small ones are merged.
const SMALL: u64 = 64;
const SMALL_MOST: usize = 16;

#[derive(Default)]
struct Holders {
    /// The first segment with a copy of the record.
    record: Option<u32>,
    several: bool,
    /// The last segment with a mark of its removal.
    removal: Option<u32>,
}

pub type Salt = Box<dyn FnMut() -> u64 + Send>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub id: u64,
    pub attempt: u32,
    pub submitted_ms: u64,
    pub finished_ms: u64,
    pub state: u8,
    pub queue: u32,
    pub owner: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Located {
    pub meta: Meta,
    pub ordinal: u64,
    pub segment: u32,
    pub offset: u64,
    pub length: u32,
}

#[derive(Debug)]
pub enum Refusal {
    Disk(io::Error),
    Segment(segment::Refusal),
    Known { id: u64, attempt: u32 },
    Long { id: u64, length: usize },
    Header { segment: u32 },
    Entry { segment: u32, offset: u64 },
    Torn { segment: u32, offset: u64 },
    Corrupt { segment: u32, offset: u64 },
    Orphan { segment: u32 },
    Open { segment: u32 },
    Absent { id: u64, attempt: u32 },
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Refusal {
        Refusal::Disk(error)
    }
}

impl From<segment::Refusal> for Refusal {
    fn from(refusal: segment::Refusal) -> Refusal {
        Refusal::Segment(refusal)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hint {
    Record(Located),
    Tombstone { id: u64, attempt: u32 },
}

fn data(number: u32) -> String {
    format!("arc-{number:010}.seg")
}

fn hint(number: u32) -> String {
    format!("arc-{number:010}.hint")
}

fn numbered(name: &str, ending: &str) -> Option<u32> {
    let digits = name.strip_prefix("arc-")?.strip_suffix(ending)?;
    if digits.len() != 10 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn record_body(meta: &Meta, ordinal: u64, record: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(META + record.len());
    body.extend(meta.id.to_le_bytes());
    body.extend(meta.attempt.to_le_bytes());
    body.extend(ordinal.to_le_bytes());
    body.extend(meta.submitted_ms.to_le_bytes());
    body.extend(meta.finished_ms.to_le_bytes());
    body.push(meta.state);
    body.extend(meta.queue.to_le_bytes());
    body.extend(meta.owner.to_le_bytes());
    body.extend(record);
    body
}

fn record_meta(body: &[u8]) -> Option<(Meta, u64)> {
    let meta = Meta {
        id: u64_at(body, 0)?,
        attempt: u32_at(body, 8)?,
        submitted_ms: u64_at(body, 20)?,
        finished_ms: u64_at(body, 28)?,
        state: *body.get(36)?,
        queue: u32_at(body, 37)?,
        owner: u32_at(body, 41)?,
    };
    (meta.state != GONE).then_some((meta, u64_at(body, 12)?))
}

fn tombstone_body(id: u64, attempt: u32) -> Vec<u8> {
    let mut body = id.to_le_bytes().to_vec();
    body.extend(attempt.to_le_bytes());
    body
}

fn hint_bytes(number: u32, mark: u64, hints: &[Hint]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HINT_HEADER + hints.len() * HINT_ENTRY + 4);
    bytes.extend(HINT_MAGIC);
    bytes.extend(HINT_VERSION.to_le_bytes());
    bytes.extend(number.to_le_bytes());
    bytes.extend((hints.len() as u64).to_le_bytes());
    bytes.extend(mark.to_le_bytes());
    for hint in hints {
        let located = match hint {
            Hint::Record(located) => *located,
            Hint::Tombstone { id, attempt } => Located {
                meta: Meta {
                    id: *id,
                    attempt: *attempt,
                    submitted_ms: 0,
                    finished_ms: 0,
                    state: GONE,
                    queue: 0,
                    owner: 0,
                },
                ordinal: 0,
                segment: number,
                offset: 0,
                length: 0,
            },
        };
        bytes.extend(located.meta.id.to_le_bytes());
        bytes.extend(located.meta.attempt.to_le_bytes());
        bytes.extend(located.ordinal.to_le_bytes());
        bytes.extend(located.segment.to_le_bytes());
        bytes.extend(located.offset.to_le_bytes());
        bytes.extend(located.length.to_le_bytes());
        bytes.extend(located.meta.submitted_ms.to_le_bytes());
        bytes.extend(located.meta.finished_ms.to_le_bytes());
        bytes.push(located.meta.state);
        bytes.extend(located.meta.queue.to_le_bytes());
        bytes.extend(located.meta.owner.to_le_bytes());
    }
    let sum = crc32c::crc32c(&bytes);
    bytes.extend(sum.to_le_bytes());
    bytes
}

fn hints_of(number: u32, bytes: &[u8]) -> Option<(u64, Vec<Hint>)> {
    let summed = bytes.len().checked_sub(4)?;
    if bytes.get(..8)? != HINT_MAGIC
        || u32_at(bytes, 8)? != HINT_VERSION
        || u32_at(bytes, 12)? != number
        || u32_at(bytes, summed)? != crc32c::crc32c(&bytes[..summed])
    {
        return None;
    }
    let count = usize::try_from(u64_at(bytes, 16)?).ok()?;
    if count.checked_mul(HINT_ENTRY)?.checked_add(HINT_HEADER)? != summed {
        return None;
    }
    let mut hints = Vec::with_capacity(count);
    for entry in bytes[HINT_HEADER..summed].as_chunks::<HINT_ENTRY>().0 {
        let located = Located {
            meta: Meta {
                id: u64_at(entry, 0)?,
                attempt: u32_at(entry, 8)?,
                submitted_ms: u64_at(entry, 36)?,
                finished_ms: u64_at(entry, 44)?,
                state: entry[52],
                queue: u32_at(entry, 53)?,
                owner: u32_at(entry, 57)?,
            },
            ordinal: u64_at(entry, 12)?,
            segment: u32_at(entry, 20)?,
            offset: u64_at(entry, 24)?,
            length: u32_at(entry, 32)?,
        };
        if located.segment != number {
            return None;
        }
        hints.push(if located.meta.state == GONE {
            Hint::Tombstone {
                id: located.meta.id,
                attempt: located.meta.attempt,
            }
        } else {
            Hint::Record(located)
        });
    }
    Some((u64_at(bytes, 24)?, hints))
}

struct Scanned {
    salt: u64,
    hints: Vec<Hint>,
    end: u64,
    next: u64,
    length: u64,
    torn: bool,
}

fn scanned(disk: &impl Disk, number: u32) -> Result<Scanned, Refusal> {
    let bytes = disk.read(&data(number))?;
    let header = bytes
        .get(..BLOCK)
        .and_then(|block| Segment::decode(block).ok())
        .filter(|header| header.number == u64::from(number) && header.first_lsn == 1)
        .ok_or(Refusal::Header { segment: number })?;
    let body = &bytes[BLOCK..];
    let mut reader = Reader::new(header.salt, 1, body);
    let mut hints = Vec::new();
    let mut torn = false;
    loop {
        let start = BLOCK + reader.offset();
        let group = match reader.group() {
            Ok(Some(group)) => group,
            Ok(None) => break,
            Err(Fault::Torn { .. }) => {
                torn = true;
                break;
            }
            Err(Fault::Corrupt { offset, .. }) => {
                return Err(Refusal::Corrupt {
                    segment: number,
                    offset: (BLOCK + offset) as u64,
                });
            }
        };
        let mut at = start + GROUP_HEADER;
        for entry in group.entries() {
            let refused = Refusal::Entry {
                segment: number,
                offset: at as u64,
            };
            hints.push(match entry.kind {
                RECORD => {
                    let (meta, ordinal) = record_meta(entry.body).ok_or(refused)?;
                    Hint::Record(Located {
                        meta,
                        ordinal,
                        segment: number,
                        offset: at as u64,
                        length: entry.body.len() as u32,
                    })
                }
                TOMBSTONE if entry.body.len() == 12 => Hint::Tombstone {
                    id: u64_at(entry.body, 0).unwrap_or(0),
                    attempt: u32_at(entry.body, 8).unwrap_or(0),
                },
                _ => return Err(refused),
            });
            at += frame::entry_size(entry.body.len()).unwrap_or(0);
        }
    }
    let end = BLOCK + reader.offset();
    Ok(Scanned {
        salt: header.salt,
        hints,
        end: end as u64,
        next: reader.lsn(),
        length: bytes.len() as u64,
        torn: torn || !frame::zero(&bytes[end..]),
    })
}

fn placed(disk: &impl Disk, name: &str, bytes: &[u8]) -> io::Result<()> {
    let unfinished = format!("new-{name}.tmp");
    disk::finished(disk, &unfinished, name, || {
        disk.write(&unfinished, 0, bytes)
    })
}

struct Part {
    salt: u64,
    mark: u64,
    closed: bool,
    end: u64,
    next: u64,
    hints: Vec<Hint>,
}

pub struct Archive<D> {
    disk: D,
    size: u64,
    salt: Salt,
    parts: BTreeMap<u32, Part>,
    records: BTreeMap<(u64, u32), (Located, bool)>,
    next_ordinal: u64,
    unsynced: bool,
}

impl<D: Disk> Archive<D> {
    pub fn open(disk: D, size: u64, salt: Salt) -> Result<Archive<D>, Refusal> {
        segment::clear_unfinished(&disk)?;
        let names = disk.list()?;
        let segments: Vec<u32> = names.iter().filter_map(|n| numbered(n, ".seg")).collect();
        for number in names.iter().filter_map(|n| numbered(n, ".hint")) {
            if !segments.contains(&number) {
                return Err(Refusal::Orphan { segment: number });
            }
        }
        let mut archive = Archive {
            disk,
            size,
            salt,
            parts: BTreeMap::new(),
            records: BTreeMap::new(),
            next_ordinal: 0,
            unsynced: false,
        };
        for (at, number) in segments.iter().copied().enumerate() {
            let last = at + 1 == segments.len();
            let hinted = match names.contains(&hint(number)) {
                true => hints_of(number, &archive.disk.read(&hint(number))?),
                false => None,
            };
            let part = match hinted {
                Some((mark, hints)) => {
                    let header = archive.disk.read_at(&data(number), 0, BLOCK)?;
                    let salt = Segment::decode(&header)
                        .ok()
                        .filter(|header| header.number == u64::from(number))
                        .ok_or(Refusal::Header { segment: number })?
                        .salt;
                    Part {
                        salt,
                        mark,
                        closed: true,
                        end: 0,
                        next: 0,
                        hints,
                    }
                }
                None => {
                    if names.contains(&hint(number)) {
                        archive.disk.remove(&hint(number))?;
                        archive.disk.sync_directory()?;
                    }
                    let found = scanned(&archive.disk, number)?;
                    if found.torn && !last {
                        return Err(Refusal::Torn {
                            segment: number,
                            offset: found.end,
                        });
                    }
                    if found.torn {
                        let whole =
                            found.length.max(found.end).div_ceil(BLOCK as u64) * BLOCK as u64;
                        let zeros = vec![0u8; (whole - found.end) as usize];
                        archive.disk.write(&data(number), found.end, &zeros)?;
                        archive.disk.sync(&data(number))?;
                    }
                    Part {
                        salt: found.salt,
                        mark: 0,
                        closed: false,
                        end: found.end,
                        next: found.next,
                        hints: found.hints,
                    }
                }
            };
            archive.parts.insert(number, part);
        }
        archive.indexed();
        for number in segments.iter().rev().skip(1) {
            archive.closed(*number)?;
        }
        Ok(archive)
    }

    fn indexed(&mut self) {
        self.records.clear();
        let mut gone = Vec::new();
        for part in self.parts.values() {
            self.next_ordinal = self.next_ordinal.max(part.mark);
            for hint in &part.hints {
                match hint {
                    Hint::Record(located) => {
                        let key = (located.meta.id, located.meta.attempt);
                        self.records.insert(key, (*located, false));
                        self.next_ordinal = self.next_ordinal.max(located.ordinal + 1);
                    }
                    Hint::Tombstone { id, attempt } => gone.push((*id, *attempt)),
                }
            }
        }
        for key in gone {
            if let Some((_, removed)) = self.records.get_mut(&key) {
                *removed = true;
            }
        }
    }

    fn synced(&mut self) -> Result<(), Refusal> {
        if self.unsynced {
            self.disk.sync_directory()?;
            self.unsynced = false;
        }
        Ok(())
    }

    fn closed(&mut self, number: u32) -> Result<(), Refusal> {
        self.synced()?;
        let Some(part) = self.parts.get_mut(&number) else {
            return Ok(());
        };
        if part.closed {
            return Ok(());
        }
        part.mark = self.next_ordinal;
        let bytes = hint_bytes(number, part.mark, &part.hints);
        placed(&self.disk, &hint(number), &bytes)?;
        part.closed = true;
        self.unsynced = true;
        self.synced()
    }

    fn active(&mut self, needed: u64) -> Result<u32, Refusal> {
        self.synced()?;
        if let Some((number, part)) = self.parts.iter().next_back()
            && !part.closed
        {
            let number = *number;
            if part.end + needed <= self.size || part.next == 1 {
                return Ok(number);
            }
            self.closed(number)?;
        }
        let number = self.parts.keys().next_back().map_or(1, |last| last + 1);
        let salt = (self.salt)();
        let header = Segment {
            number: u64::from(number),
            salt,
            first_lsn: 1,
        };
        placed(&self.disk, &data(number), &header.encode())?;
        self.unsynced = true;
        self.parts.insert(
            number,
            Part {
                salt,
                mark: 0,
                closed: false,
                end: BLOCK as u64,
                next: 1,
                hints: Vec::new(),
            },
        );
        self.synced()?;
        Ok(number)
    }

    pub fn settle(&mut self) -> Result<(), Refusal> {
        match self.parts.iter().next_back() {
            Some((number, part)) if !part.closed && part.next > 1 => {
                let number = *number;
                self.closed(number)
            }
            _ => Ok(()),
        }
    }

    fn written(&mut self, entries: &[(u8, Vec<u8>)]) -> Result<Vec<(u32, u64)>, Refusal> {
        let long = || Refusal::Long { id: 0, length: 0 };
        let size =
            frame::group_size(entries.iter().map(|(_, body)| body.len())).ok_or_else(long)?;
        let number = self.active(size as u64)?;
        let part = self
            .parts
            .get_mut(&number)
            .ok_or(Refusal::Open { segment: number })?;
        let borrowed: Vec<(u8, &[u8])> = entries
            .iter()
            .map(|(kind, body)| (*kind, body.as_slice()))
            .collect();
        let mut bytes = Vec::new();
        let next =
            frame::encode(part.salt, part.next, &borrowed, &mut bytes).map_err(|_| long())?;
        self.disk.write(&data(number), part.end, &bytes)?;
        self.disk.sync(&data(number))?;
        let mut at = part.end + GROUP_HEADER as u64;
        let mut places = Vec::with_capacity(entries.len());
        for (_, body) in entries {
            places.push((number, at));
            at += frame::entry_size(body.len()).unwrap_or(0) as u64;
        }
        part.end += bytes.len() as u64;
        part.next = next;
        Ok(places)
    }

    pub fn append(&mut self, items: &[(Meta, &[u8])]) -> Result<Vec<Located>, Refusal> {
        let mut entries = Vec::with_capacity(items.len());
        for (at, (meta, record)) in items.iter().enumerate() {
            let key = (meta.id, meta.attempt);
            let twice = items[..at]
                .iter()
                .any(|(earlier, _)| (earlier.id, earlier.attempt) == key);
            if meta.state == GONE || self.records.contains_key(&key) || twice {
                return Err(Refusal::Known {
                    id: meta.id,
                    attempt: meta.attempt,
                });
            }
            if record.len() > frame::MAX_ENTRY - META {
                return Err(Refusal::Long {
                    id: meta.id,
                    length: record.len(),
                });
            }
            let ordinal = self.next_ordinal + at as u64;
            entries.push((RECORD, record_body(meta, ordinal, record)));
        }
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let base = self.next_ordinal;
        let mut located = Vec::with_capacity(items.len());
        let mut start = 0;
        while start < entries.len() {
            let mut end = start + 1;
            while end < entries.len()
                && frame::group_size(entries[start..=end].iter().map(|(_, body)| body.len()))
                    .is_some_and(|size| size <= GROUP_BUDGET)
            {
                end += 1;
            }
            let places = self.written(&entries[start..end])?;
            for (at, (segment, offset)) in (start..end).zip(places) {
                let meta = items[at].0;
                let found = Located {
                    meta,
                    ordinal: base + at as u64,
                    segment,
                    offset,
                    length: entries[at].1.len() as u32,
                };
                self.records.insert((meta.id, meta.attempt), (found, false));
                if let Some(part) = self.parts.get_mut(&segment) {
                    part.hints.push(Hint::Record(found));
                }
                located.push(found);
            }
            self.next_ordinal = base + end as u64;
            start = end;
        }
        Ok(located)
    }

    pub fn rewrite(&mut self, meta: &Meta, record: &[u8]) -> Result<Located, Refusal> {
        let key = (meta.id, meta.attempt);
        let ordinal = match self.records.get(&key) {
            Some((located, false)) if meta.state != GONE => located.ordinal,
            _ => {
                return Err(Refusal::Absent {
                    id: meta.id,
                    attempt: meta.attempt,
                });
            }
        };
        if record.len() > frame::MAX_ENTRY - META {
            return Err(Refusal::Long {
                id: meta.id,
                length: record.len(),
            });
        }
        let body = record_body(meta, ordinal, record);
        let length = body.len() as u32;
        let places = self.written(&[(RECORD, body)])?;
        let (segment, offset) = places
            .first()
            .copied()
            .ok_or(Refusal::Open { segment: 0 })?;
        let found = Located {
            meta: *meta,
            ordinal,
            segment,
            offset,
            length,
        };
        self.records.insert(key, (found, false));
        if let Some(part) = self.parts.get_mut(&segment) {
            part.hints.push(Hint::Record(found));
        }
        Ok(found)
    }

    pub fn remove(&mut self, id: u64, attempt: u32) -> Result<bool, Refusal> {
        if self
            .records
            .get(&(id, attempt))
            .is_none_or(|(_, removed)| *removed)
        {
            return Ok(false);
        }
        let places = self.written(&[(TOMBSTONE, tombstone_body(id, attempt))])?;
        if let Some((segment, _)) = places.first()
            && let Some(part) = self.parts.get_mut(segment)
        {
            part.hints.push(Hint::Tombstone { id, attempt });
        }
        if let Some((_, removed)) = self.records.get_mut(&(id, attempt)) {
            *removed = true;
        }
        Ok(true)
    }

    pub fn remove_all(&mut self, keys: &[(u64, u32)]) -> Result<usize, Refusal> {
        let mut fresh: Vec<(u64, u32)> = Vec::new();
        let mut seen = HashSet::new();
        for key in keys {
            let present = self.records.get(key).is_some_and(|(_, removed)| !*removed);
            if present && seen.insert(*key) {
                fresh.push(*key);
            }
        }
        for chunk in fresh.chunks(TOMBSTONES_PER_GROUP) {
            let entries: Vec<(u8, Vec<u8>)> = chunk
                .iter()
                .map(|(id, attempt)| (TOMBSTONE, tombstone_body(*id, *attempt)))
                .collect();
            let places = self.written(&entries)?;
            if let Some((segment, _)) = places.first()
                && let Some(part) = self.parts.get_mut(segment)
            {
                for (id, attempt) in chunk {
                    part.hints.push(Hint::Tombstone {
                        id: *id,
                        attempt: *attempt,
                    });
                }
            }
            for key in chunk {
                if let Some((_, removed)) = self.records.get_mut(key) {
                    *removed = true;
                }
            }
        }
        Ok(fresh.len())
    }

    pub fn close(&mut self) -> Result<(), Refusal> {
        match self.parts.keys().next_back().copied() {
            Some(number) => self.closed(number),
            None => Ok(()),
        }
    }

    pub fn found(&self, id: u64, attempt: u32) -> Option<Located> {
        self.records
            .get(&(id, attempt))
            .filter(|(_, removed)| !removed)
            .map(|(located, _)| *located)
    }

    pub fn spoil(&self, id: u64, attempt: u32) -> Result<bool, Refusal> {
        let Some(located) = self.found(id, attempt) else {
            return Ok(false);
        };
        let name = data(located.segment);
        let at = located.offset + (ENTRY_HEADER + META) as u64;
        let byte = self.disk.read_at(&name, at, 1)?;
        let turned: Vec<u8> = byte.iter().map(|byte| !byte).collect();
        self.disk.write(&name, at, &turned)?;
        self.disk.sync(&name)?;
        Ok(!turned.is_empty())
    }

    /// The newest attempt of every Job that was not removed, by Job ID.
    ///
    pub fn newest(&self) -> Vec<Meta> {
        let mut newest: Vec<Meta> = Vec::new();
        for (located, _) in self.records.values().filter(|(_, removed)| !removed) {
            match newest.last_mut() {
                Some(last) if last.id == located.meta.id => *last = located.meta,
                _ => newest.push(located.meta),
            }
        }
        newest
    }

    /// The Jobs with an attempt that was not removed, by Job ID.
    ///
    pub fn ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .records
            .iter()
            .filter(|(_, (_, removed))| !removed)
            .map(|((id, _), _)| *id)
            .collect();
        ids.dedup();
        ids
    }

    pub fn attempts(&self, id: u64) -> Vec<u32> {
        self.records
            .range((id, 0)..=(id, u32::MAX))
            .filter(|(_, (_, removed))| !removed)
            .map(|((_, attempt), _)| *attempt)
            .collect()
    }

    pub fn live(&self) -> Vec<Located> {
        let mut live: Vec<Located> = self
            .records
            .values()
            .filter(|(_, removed)| !removed)
            .map(|(located, _)| *located)
            .collect();
        live.sort_unstable_by_key(|located| located.ordinal);
        live
    }

    fn body(&self, located: &Located) -> Result<Vec<u8>, Refusal> {
        let refused = Refusal::Entry {
            segment: located.segment,
            offset: located.offset,
        };
        let Some(part) = self.parts.get(&located.segment) else {
            return Err(refused);
        };
        let bytes = self.disk.read_at(
            &data(located.segment),
            located.offset,
            ENTRY_HEADER + located.length as usize,
        )?;
        match frame::entry(part.salt, &bytes) {
            Some(entry)
                if entry.kind == RECORD
                    && record_meta(entry.body) == Some((located.meta, located.ordinal)) =>
            {
                Ok(entry.body.to_vec())
            }
            _ => Err(refused),
        }
    }

    pub fn read(&self, located: &Located) -> Result<Vec<u8>, Refusal> {
        let mut body = self.body(located)?;
        body.drain(..META);
        Ok(body)
    }

    fn here(&self, located: &Located) -> bool {
        let key = (located.meta.id, located.meta.attempt);
        self.records.get(&key) == Some(&(*located, false))
    }

    /// The closed segments worth a step: those in which removed records take more room than kept ones,
    /// the oldest first, and the oldest small one when there are too many of these.
    ///
    pub fn sparse(&self) -> Vec<u32> {
        let holders = self.holders();
        let mut found = Vec::new();
        let mut small = Vec::new();
        for (number, part) in self.parts.iter().filter(|(_, part)| part.closed) {
            let (mut all, mut live) = (0u64, 0u64);
            for hint in &part.hints {
                let length = match hint {
                    Hint::Record(located) => u64::from(located.length),
                    Hint::Tombstone { .. } => TOMBSTONE_LENGTH,
                };
                all += length;
                live += if self.needed(&holders, *number, hint) {
                    length
                } else {
                    0
                };
            }
            if live * 2 < all || all == 0 && self.marked(*number) {
                found.push(*number);
            } else if all > 0 && all <= self.size / SMALL {
                small.push(*number);
            }
        }
        if small.len() > SMALL_MOST {
            found.extend(small.first());
        }
        found
    }

    /// Where the copies of each record and the marks of its removal are.
    fn holders(&self) -> HashMap<(u64, u32), Holders> {
        let mut found: HashMap<(u64, u32), Holders> = HashMap::new();
        for (number, part) in &self.parts {
            for hint in &part.hints {
                match hint {
                    Hint::Record(located) => {
                        let holders = found
                            .entry((located.meta.id, located.meta.attempt))
                            .or_default();
                        let first = *holders.record.get_or_insert(*number);
                        holders.several |= first != *number;
                    }
                    Hint::Tombstone { id, attempt } => {
                        found.entry((*id, *attempt)).or_default().removal = Some(*number);
                    }
                }
            }
        }
        found
    }

    /// Whether an entry of this segment still says something that no other segment says: the newest copy
    /// of a record, or the last mark of a removal while another segment holds a copy of the record.
    fn needed(&self, holders: &HashMap<(u64, u32), Holders>, number: u32, hint: &Hint) -> bool {
        match hint {
            Hint::Record(located) => self.here(located),
            Hint::Tombstone { id, attempt } => {
                holders.get(&(*id, *attempt)).is_some_and(|holders| {
                    holders.removal == Some(number)
                        && (holders.several
                            || holders.record.is_some_and(|record| record != number))
                })
            }
        }
    }

    /// Whether another segment keeps the number of ordinals that were given.
    fn marked(&self, number: u32) -> bool {
        self.parts
            .iter()
            .any(|(other, part)| *other != number && part.closed && part.mark >= self.next_ordinal)
    }

    /// Moves everything that is needed out of a segment and removes it.
    ///
    #[cfg(test)]
    pub fn compact(&mut self, number: u32) -> Result<(), Refusal> {
        while !self.step(number)? {}
        Ok(())
    }

    /// Moves at most `MOVED_PER_STEP` of what is needed out of a segment, or removes the segment when
    /// nothing in it is needed. True once it is removed.
    ///
    pub fn step(&mut self, number: u32) -> Result<bool, Refusal> {
        self.closed(number)?;
        let part = self
            .parts
            .get(&number)
            .ok_or(Refusal::Open { segment: number })?;
        let holders = self.holders();
        let mut hints = Vec::new();
        let mut entries: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut length = 0;
        for hint in &part.hints {
            if !self.needed(&holders, number, hint) {
                continue;
            }
            let entry = match hint {
                Hint::Record(located) => (RECORD, self.body(located)?),
                Hint::Tombstone { id, attempt } => (TOMBSTONE, tombstone_body(*id, *attempt)),
            };
            length += entry.1.len() as u64;
            hints.push(*hint);
            entries.push(entry);
            if length >= MOVED_PER_STEP {
                break;
            }
        }
        if entries.is_empty() {
            self.dropped(number)?;
            return Ok(true);
        }
        let mut start = 0;
        while start < entries.len() {
            let mut end = start + 1;
            while end < entries.len()
                && end - start < GROUP_ENTRIES
                && frame::group_size(entries[start..=end].iter().map(|(_, body)| body.len()))
                    .is_some_and(|size| size <= GROUP_BUDGET)
            {
                end += 1;
            }
            let places = self.written(&entries[start..end])?;
            for (hint, (segment, offset)) in hints[start..end].iter().zip(places) {
                let moved = match hint {
                    Hint::Record(located) => {
                        let located = Located {
                            segment,
                            offset,
                            ..*located
                        };
                        self.records
                            .insert((located.meta.id, located.meta.attempt), (located, false));
                        Hint::Record(located)
                    }
                    tombstone => *tombstone,
                };
                if let Some(part) = self.parts.get_mut(&segment) {
                    part.hints.push(moved);
                }
            }
            start = end;
        }
        Ok(false)
    }

    fn dropped(&mut self, number: u32) -> Result<(), Refusal> {
        if !self.marked(number) {
            self.close()?;
        }
        if !self.marked(number) {
            let empty = self.active(0)?;
            self.closed(empty)?;
        }
        for name in [hint(number), data(number)] {
            match self.disk.remove(&name) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                _ => self.disk.sync_directory()?,
            }
        }
        self.parts.remove(&number);
        self.indexed();
        Ok(())
    }

    /// Lets a removal count that the state log names and that is not marked here yet, without writing it.
    ///
    pub fn hidden(&mut self, id: u64) {
        for (_, (_, removed)) in self.records.range_mut((id, 0)..=(id, u32::MAX)) {
            *removed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use super::super::disk::testing::Limited;
    use super::super::disk::{Crash, Simulated};
    use super::*;

    const SIZE: u64 = 4 * BLOCK as u64;
    const MODES: [Crash; 4] = [
        Crash::Unsynced,
        Crash::Prefix,
        Crash::Subset,
        Crash::Entries,
    ];

    fn salts() -> Salt {
        let mut next = 0x4000u64;
        Box::new(move || {
            next += 1;
            next
        })
    }

    fn meta(id: u64) -> Meta {
        Meta {
            id,
            attempt: 1,
            submitted_ms: id * 10,
            finished_ms: id * 10 + 5,
            state: 2,
            queue: 7,
            owner: 1000 + (id % 2) as u32,
        }
    }

    fn record(id: u64) -> Vec<u8> {
        format!("record-of-job-{id:04}-").repeat(40).into_bytes()
    }

    fn opened<D: Disk>(disk: D) -> Archive<D> {
        Archive::open(disk, SIZE, salts()).unwrap()
    }

    fn filled(
        disk: &Arc<Simulated>,
        ids: std::ops::RangeInclusive<u64>,
    ) -> Archive<Arc<Simulated>> {
        let mut archive = opened(Arc::clone(disk));
        for id in ids {
            archive.append(&[(meta(id), &record(id))]).unwrap();
        }
        archive
    }

    fn contents<D: Disk>(archive: &Archive<D>) -> Vec<(u64, Vec<u8>)> {
        archive
            .live()
            .iter()
            .map(|located| (located.meta.id, archive.read(located).unwrap()))
            .collect()
    }

    fn expected(ids: impl Iterator<Item = u64>) -> Vec<(u64, Vec<u8>)> {
        ids.map(|id| (id, record(id))).collect()
    }

    fn holds(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    #[test]
    fn records_read_back_in_finish_order_across_segments() {
        let disk = Arc::new(Simulated::default());
        let archive = filled(&disk, 1..=8);
        assert_eq!(contents(&archive), expected(1..=8));
        let ordinals: Vec<u64> = archive.live().iter().map(|l| l.ordinal).collect();
        assert_eq!(ordinals, (0..8).collect::<Vec<_>>());
        assert_eq!(archive.found(4, 1).unwrap().meta, meta(4));
        assert_eq!(
            disk.list().unwrap(),
            [hint(1), data(1), hint(2), data(2), data(3)]
        );
    }

    #[test]
    fn an_archive_opens_again_with_the_same_records() {
        let disk = Arc::new(Simulated::default());
        filled(&disk, 1..=8);
        let again = opened(disk.crash(Crash::Unsynced, 1));
        assert_eq!(contents(&again), expected(1..=8));
        assert_eq!(again.live()[7].ordinal, 7);
    }

    #[test]
    fn a_closed_segment_is_indexed_from_its_hint_without_its_records() {
        let disk = Arc::new(Simulated::default());
        let place = filled(&disk, 1..=8).found(2, 1).unwrap();
        disk.write(
            &data(1),
            place.offset + (ENTRY_HEADER + META + 3) as u64,
            &[0],
        )
        .unwrap();
        let again = opened(Arc::clone(&disk));
        assert_eq!(again.live().len(), 8);
        assert!(matches!(again.read(&place), Err(Refusal::Entry { .. })));
        assert_eq!(again.read(&again.found(3, 1).unwrap()).unwrap(), record(3));
    }

    #[test]
    fn a_segment_without_a_hint_or_with_a_damaged_one_is_scanned() {
        let disk = Arc::new(Simulated::default());
        filled(&disk, 1..=8);
        disk.remove(&hint(1)).unwrap();
        disk.write(&hint(2), 30, &[0xFF]).unwrap();
        let again = opened(Arc::clone(&disk));
        assert_eq!(contents(&again), expected(1..=8));
        assert!(disk.list().unwrap().contains(&hint(1)));
        assert!(hints_of(2, &disk.read(&hint(2)).unwrap()).is_some());
    }

    #[test]
    fn records_larger_together_than_one_group_are_written_in_several() {
        let disk = Arc::new(Simulated::default());
        let real = |disk: Arc<Simulated>| Archive::open(disk, ARCHIVE_SEGMENT, salts()).unwrap();
        let mut archive = real(Arc::clone(&disk));
        let big: Vec<Vec<u8>> = (1..=5u8).map(|id| vec![id; 15 << 20]).collect();
        let items: Vec<(Meta, &[u8])> = big
            .iter()
            .enumerate()
            .map(|(at, body)| (meta(at as u64 + 1), body.as_slice()))
            .collect();
        let located = archive.append(&items).unwrap();
        assert_eq!(located.len(), 5);
        assert!((1..=5).all(|id| archive.found(id, 1).is_some()));
        let again = real(Arc::clone(&disk));
        for (at, body) in big.iter().enumerate() {
            let found = again.found(at as u64 + 1, 1).unwrap();
            assert_eq!(&again.read(&found).unwrap(), body);
        }
    }

    #[test]
    fn a_job_is_named_once_while_one_of_its_attempts_is_kept() {
        let disk = Arc::new(Simulated::default());
        let mut archive = filled(&disk, 1..=3);
        let second = Meta {
            attempt: 2,
            ..meta(2)
        };
        archive.append(&[(second, b"second attempt")]).unwrap();
        assert_eq!(archive.ids(), [1, 2, 3]);
        assert!(archive.remove(2, 1).unwrap());
        assert_eq!(archive.ids(), [1, 2, 3]);
        assert!(archive.remove(2, 2).unwrap());
        assert_eq!(archive.ids(), [1, 3]);
    }

    #[test]
    fn a_removed_record_stays_removed_through_scans_and_hints() {
        let disk = Arc::new(Simulated::default());
        let mut archive = filled(&disk, 1..=8);
        assert!(archive.remove(2, 1).unwrap());
        assert!(!archive.remove(2, 1).unwrap());
        assert!(!archive.remove(99, 1).unwrap());
        assert_eq!(archive.found(2, 1), None);
        let kept: Vec<u64> = [1, 3, 4, 5, 6, 7, 8].to_vec();
        assert_eq!(archive.ids(), kept);
        assert_eq!(
            contents(&opened(disk.crash(Crash::Unsynced, 1))),
            expected(kept.iter().copied())
        );
        archive.close().unwrap();
        assert_eq!(
            contents(&opened(disk.crash(Crash::Unsynced, 1))),
            expected(kept.iter().copied())
        );
    }

    #[test]
    fn a_record_of_a_known_job_attempt_is_not_archived_twice() {
        let disk = Arc::new(Simulated::default());
        let mut archive = filled(&disk, 1..=2);
        assert!(matches!(
            archive.append(&[(meta(2), &record(2))]),
            Err(Refusal::Known { id: 2, attempt: 1 })
        ));
        archive.remove(2, 1).unwrap();
        assert!(archive.append(&[(meta(2), &record(2))]).is_err());
    }

    #[test]
    fn a_hint_without_its_segment_refuses_the_start() {
        let disk = Arc::new(Simulated::default());
        filled(&disk, 1..=8);
        disk.remove(&data(1)).unwrap();
        assert!(matches!(
            Archive::open(Arc::clone(&disk), SIZE, salts()),
            Err(Refusal::Orphan { segment: 1 })
        ));
    }

    #[test]
    fn a_crash_at_every_step_of_appending_and_closing_keeps_every_archived_record() {
        let count = Arc::new(Simulated::default());
        let counting = Arc::new(Limited::new(&count, 1_000_000, false));
        let mut whole = opened(Arc::clone(&counting));
        for id in 1..=8 {
            whole.append(&[(meta(id), &record(id))]).unwrap();
        }
        whole.close().unwrap();
        let steps = 1_000_000 - counting.left.load(Ordering::Relaxed);
        assert!(steps > 30, "{steps}");
        for allowed in 0..=steps {
            for mode in MODES {
                for seed in [1, 13] {
                    let disk = Arc::new(Simulated::default());
                    let limited = Arc::new(Limited::new(&disk, allowed, false));
                    let mut archive = opened(Arc::clone(&limited));
                    let mut archived = 0;
                    for id in 1..=8 {
                        if archive.append(&[(meta(id), &record(id))]).is_err() {
                            break;
                        }
                        archived = id;
                    }
                    let closed = archived == 8 && archive.close().is_ok();
                    let said = format!("{allowed} steps, {mode:?}, seed {seed}");
                    assert_eq!(closed, allowed == steps, "{said}");
                    let after = Arc::new(disk.crash(mode, seed));
                    let again = Archive::open(Arc::clone(&after), SIZE, salts())
                        .unwrap_or_else(|refusal| panic!("{said}: {refusal:?}"));
                    let found = contents(&again);
                    assert!(found.len() as u64 >= archived, "{said}");
                    assert_eq!(found, expected(1..=found.len() as u64), "{said}");
                    assert_eq!(contents(&opened(Arc::clone(&after))), found, "{said}");
                }
            }
        }
    }

    fn sparse_archive() -> Arc<Simulated> {
        let disk = Arc::new(Simulated::default());
        let mut archive = filled(&disk, 1..=8);
        archive.remove(1, 1).unwrap();
        archive.remove(2, 1).unwrap();
        archive.close().unwrap();
        assert_eq!(archive.sparse(), [1]);
        disk
    }

    #[test]
    fn a_crash_at_every_step_of_compaction_keeps_the_live_records_and_the_removals() {
        let count = Arc::new(sparse_archive().crash(Crash::Unsynced, 1));
        let counting = Arc::new(Limited::new(&count, 1_000_000, false));
        opened(Arc::clone(&counting)).compact(1).unwrap();
        let steps = 1_000_000 - counting.left.load(Ordering::Relaxed);
        assert!(steps >= 10, "{steps}");
        let base = sparse_archive();
        for allowed in 0..=steps {
            for mode in MODES {
                for seed in [1, 13, 99] {
                    let disk = Arc::new(base.crash(Crash::Unsynced, 1));
                    let limited = Arc::new(Limited::new(&disk, allowed, false));
                    let done = opened(Arc::clone(&limited)).compact(1).is_ok();
                    let said = format!("{allowed} steps, {mode:?}, seed {seed}");
                    assert_eq!(done, allowed == steps, "{said}");
                    let after = Arc::new(disk.crash(mode, seed));
                    let again = Archive::open(Arc::clone(&after), SIZE, salts())
                        .unwrap_or_else(|refusal| panic!("{said}: {refusal:?}"));
                    assert_eq!(contents(&again), expected(3..=8), "{said}");
                    assert_eq!(again.found(1, 1), None, "{said}");
                    assert_eq!(
                        contents(&opened(Arc::clone(&after))),
                        expected(3..=8),
                        "{said}"
                    );
                }
            }
        }
    }

    #[test]
    fn after_compaction_the_bytes_of_a_removed_record_are_in_no_file() {
        let disk = sparse_archive();
        let mut archive = opened(Arc::clone(&disk));
        let before: Vec<u8> = disk.read(&data(1)).unwrap();
        assert!(holds(&before, &record(1)) && holds(&before, &record(2)));
        archive.compact(1).unwrap();
        while let Some(segment) = archive.sparse().first().copied() {
            archive.compact(segment).unwrap();
        }
        assert_eq!(contents(&archive), expected(3..=8));
        let mut kept = false;
        for name in disk.list().unwrap() {
            let bytes = disk.read(&name).unwrap();
            assert!(!holds(&bytes, &record(1)), "{name}");
            assert!(!holds(&bytes, &record(2)), "{name}");
            kept |= holds(&bytes, &record(3));
        }
        assert!(kept);
        assert!(!disk.list().unwrap().contains(&data(1)));
        assert_eq!(
            contents(&opened(disk.crash(Crash::Unsynced, 1))),
            expected(3..=8)
        );
    }

    #[test]
    fn a_tombstone_is_kept_while_its_record_lies_in_another_segment() {
        let disk = Arc::new(Simulated::default());
        let mut archive = filled(&disk, 1..=8);
        for id in [4, 7, 8] {
            archive.remove(id, 1).unwrap();
        }
        for id in 9..=11 {
            archive.append(&[(meta(id), &record(id))]).unwrap();
        }
        assert!(archive.sparse().contains(&3));
        archive.compact(3).unwrap();
        let again = opened(disk.crash(Crash::Unsynced, 1));
        assert_eq!(again.found(4, 1), None);
        let kept = [1, 2, 3, 5, 6, 9, 10, 11];
        assert_eq!(contents(&again), expected(kept.into_iter()));
    }

    #[test]
    fn an_ordinal_is_not_given_again_after_its_record_was_compacted_away() {
        let disk = Arc::new(Simulated::default());
        let mut archive = filled(&disk, 1..=8);
        assert_eq!(archive.found(8, 1).unwrap().ordinal, 7);
        archive.remove(7, 1).unwrap();
        archive.remove(8, 1).unwrap();
        archive.compact(3).unwrap();
        assert!(!disk.list().unwrap().contains(&data(3)));
        let mut again = opened(Arc::new(disk.crash(Crash::Unsynced, 1)));
        assert_eq!(contents(&again), expected(1..=6));
        let placed = again.append(&[(meta(9), &record(9))]).unwrap();
        assert_eq!(placed[0].ordinal, 8);
        again.close().unwrap();
        for segment in again.sparse() {
            again.compact(segment).unwrap();
        }
        let third = opened(Arc::clone(&again.disk));
        assert_eq!(third.found(9, 1).unwrap().ordinal, 8);
    }

    fn second(id: u64) -> Vec<u8> {
        format!("rewritten-record-{id:04}-").repeat(35).into_bytes()
    }

    #[test]
    fn a_removed_record_does_not_come_back_through_an_older_copy() {
        let disk = Arc::new(Simulated::default());
        let mut archive = filled(&disk, 1..=8);
        let old = archive.found(2, 1).unwrap().segment;
        archive.rewrite(&meta(2), &second(2)).unwrap();
        let new = archive.found(2, 1).unwrap().segment;
        assert_ne!(old, new);
        archive.remove(2, 1).unwrap();
        archive.compact(new).unwrap();
        let mut again = opened(Arc::new(disk.crash(Crash::Unsynced, 1)));
        assert_eq!(again.found(2, 1), None);
        again.compact(old).unwrap();
        assert_eq!(again.found(2, 1), None);
    }

    #[test]
    fn many_small_segments_become_few_and_keep_their_records() {
        let disk = Arc::new(Simulated::default());
        let open = |disk| Archive::open(disk, 1 << 20, salts()).unwrap();
        let mut archive = open(Arc::clone(&disk));
        for id in 1..=3 * SMALL_MOST as u64 {
            archive.append(&[(meta(id), &record(id))]).unwrap();
            archive.close().unwrap();
        }
        while let Some(segment) = archive.sparse().first().copied() {
            archive.compact(segment).unwrap();
        }
        assert!(archive.parts.len() <= SMALL_MOST + 1);
        let kept = expected(1..=3 * SMALL_MOST as u64);
        assert_eq!(contents(&archive), kept);
        let again = open(Arc::new(disk.crash(Crash::Unsynced, 1)));
        assert_eq!(contents(&again), kept);
    }

    #[test]
    fn nothing_is_left_of_an_archive_whose_records_were_all_removed() {
        let disk = Arc::new(Simulated::default());
        let mut archive = filled(&disk, 1..=8);
        let keys: Vec<(u64, u32)> = (1..=8).map(|id| (id, 1)).collect();
        archive.remove_all(&keys).unwrap();
        archive.close().unwrap();
        while let Some(segment) = archive.sparse().first().copied() {
            archive.compact(segment).unwrap();
        }
        assert!(archive.parts.values().all(|part| part.hints.is_empty()));
        assert_eq!(archive.parts.len(), 1);
        let mut again = opened(Arc::new(disk.crash(Crash::Unsynced, 1)));
        assert_eq!(
            again.append(&[(meta(9), &record(9))]).unwrap()[0].ordinal,
            8
        );
    }

    #[test]
    fn a_rewritten_record_keeps_its_ordinal_and_reads_back_new() {
        let disk = Arc::new(Simulated::default());
        let mut archive = filled(&disk, 1..=8);
        let before = archive.found(2, 1).unwrap();
        let after = archive.rewrite(&meta(2), &second(2)).unwrap();
        assert_eq!(after.ordinal, before.ordinal);
        assert_ne!(
            (after.segment, after.offset),
            (before.segment, before.offset)
        );
        assert_eq!(
            archive.read(&archive.found(2, 1).unwrap()).unwrap(),
            second(2)
        );
        let ids: Vec<u64> = archive.live().iter().map(|l| l.meta.id).collect();
        assert_eq!(ids, (1..=8).collect::<Vec<_>>());
        let again = opened(disk.crash(Crash::Unsynced, 1));
        assert_eq!(again.read(&again.found(2, 1).unwrap()).unwrap(), second(2));
        assert_eq!(again.live().len(), 8);
        assert!(matches!(
            archive.rewrite(&meta(99), b"none"),
            Err(Refusal::Absent { id: 99, attempt: 1 })
        ));
        archive.remove(3, 1).unwrap();
        assert!(archive.rewrite(&meta(3), b"gone").is_err());
    }

    #[test]
    fn a_crash_at_every_step_of_a_rewrite_leaves_the_new_record_or_the_old_one_whole() {
        let base = Arc::new(Simulated::default());
        filled(&base, 1..=8).close().unwrap();
        let count = Arc::new(base.crash(Crash::Unsynced, 1));
        let counting = Arc::new(Limited::new(&count, 1_000_000, false));
        opened(Arc::clone(&counting))
            .rewrite(&meta(2), &second(2))
            .unwrap();
        let steps = 1_000_000 - counting.left.load(Ordering::Relaxed);
        assert!(steps >= 5, "{steps}");
        for allowed in 0..=steps {
            for mode in MODES {
                for seed in [1, 13, 99] {
                    let disk = Arc::new(base.crash(Crash::Unsynced, 1));
                    let limited = Arc::new(Limited::new(&disk, allowed, false));
                    let done = opened(Arc::clone(&limited))
                        .rewrite(&meta(2), &second(2))
                        .is_ok();
                    let said = format!("{allowed} steps, {mode:?}, seed {seed}");
                    assert_eq!(done, allowed == steps, "{said}");
                    let again = opened(Arc::new(disk.crash(mode, seed)));
                    let found = again.read(&again.found(2, 1).unwrap()).unwrap();
                    assert!(found == second(2) || found == record(2), "{said}");
                    assert!(!done || found == second(2), "{said}");
                    let others: Vec<u64> = [1, 3, 4, 5, 6, 7, 8].to_vec();
                    for id in others {
                        let kept = again.read(&again.found(id, 1).unwrap()).unwrap();
                        assert_eq!(kept, record(id), "{said}: {id}");
                    }
                    assert_eq!(again.found(2, 1).unwrap().ordinal, 1, "{said}");
                }
            }
        }
    }

    #[test]
    fn the_older_copy_of_a_rewritten_record_goes_with_compaction() {
        let disk = Arc::new(Simulated::default());
        let mut archive = filled(&disk, 1..=8);
        for id in [1, 2] {
            archive.rewrite(&meta(id), &second(id)).unwrap();
        }
        assert_eq!(archive.sparse(), [1]);
        archive.compact(1).unwrap();
        for name in disk.list().unwrap() {
            let bytes = disk.read(&name).unwrap();
            assert!(
                !holds(&bytes, &record(1)) && !holds(&bytes, &record(2)),
                "{name}"
            );
        }
        let again = opened(disk.crash(Crash::Unsynced, 1));
        let ids: Vec<u64> = again.live().iter().map(|l| l.meta.id).collect();
        assert_eq!(ids, (1..=8).collect::<Vec<_>>());
        assert_eq!(again.read(&again.found(1, 1).unwrap()).unwrap(), second(1));
        assert_eq!(again.read(&again.found(3, 1).unwrap()).unwrap(), record(3));
    }

    #[test]
    fn every_flipped_byte_of_a_hint_file_is_refused() {
        let bytes = hint_bytes(
            3,
            12,
            &[
                Hint::Record(Located {
                    meta: meta(5),
                    ordinal: 9,
                    segment: 3,
                    offset: 4128,
                    length: 77,
                }),
                Hint::Tombstone { id: 2, attempt: 1 },
            ],
        );
        assert_eq!(bytes.len(), HINT_HEADER + 2 * HINT_ENTRY + 4);
        assert_eq!(
            hints_of(3, &bytes).map(|(mark, hints)| (mark, hints.len())),
            Some((12, 2))
        );
        assert!(hints_of(4, &bytes).is_none());
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0x01;
            assert!(hints_of(3, &damaged).is_none(), "byte {at}");
            assert!(hints_of(3, &bytes[..at]).is_none(), "length {at}");
        }
    }
}
