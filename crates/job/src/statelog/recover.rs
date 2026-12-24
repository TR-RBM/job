use super::disk::Disk;
use super::frame::{self, BLOCK, Fault};
use super::segment::{self, Active};
use super::snapshot;

const CHUNK: usize = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    pub lsn: u64,
    pub kind: u8,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovered {
    pub snapshot: Option<(u64, Vec<u8>)>,
    pub entries: Vec<Recorded>,
    pub next_lsn: u64,
    pub active: Option<Active>,
}

#[derive(Debug)]
pub enum Refusal {
    Segment(segment::Refusal),
    Snapshot(snapshot::Refusal),
    Gap { segment: u64, expected: u64 },
    Behind { snapshot: u64, next_lsn: u64 },
    Torn { segment: u64, lsn: u64, offset: u64 },
    Corrupt { segment: u64, lsn: u64, offset: u64 },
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

impl From<std::io::Error> for Refusal {
    fn from(error: std::io::Error) -> Refusal {
        Refusal::Segment(segment::Refusal::Disk(error))
    }
}

fn cleared(disk: &impl Disk, first_lsn: u64, from: u64, length: usize) -> Result<(), Refusal> {
    let name = segment::name(first_lsn);
    let zeros = vec![0u8; CHUNK.min(length)];
    let mut done = 0;
    while done < length {
        let part = (length - done).min(zeros.len());
        super::reserve::used_for(|| disk.write(&name, from + done as u64, &zeros[..part]))?;
        done += part;
    }
    disk.sync(&name)?;
    Ok(())
}

pub fn recover(disk: &impl Disk) -> Result<Recovered, Refusal> {
    segment::clear_unfinished(disk)?;
    let snapshot = snapshot::latest(disk)?;
    let covered = snapshot.as_ref().map_or(0, |(lsn, _)| *lsn);
    let all = segment::listed(disk)?;
    let needed = all
        .iter()
        .rposition(|first_lsn| *first_lsn <= covered.saturating_add(1))
        .unwrap_or(0);
    let segments = &all[needed.min(all.len())..];
    if let Some(first_lsn) = segments.first()
        && *first_lsn > covered.saturating_add(1)
    {
        return Err(Refusal::Gap {
            segment: *first_lsn,
            expected: covered.saturating_add(1),
        });
    }
    let mut entries = Vec::new();
    let mut next_lsn = segments
        .first()
        .copied()
        .unwrap_or(covered.saturating_add(1));
    let mut active = None;
    for (at, first_lsn) in segments.iter().copied().enumerate() {
        let last = at + 1 == segments.len();
        if first_lsn != next_lsn {
            return Err(Refusal::Gap {
                segment: first_lsn,
                expected: next_lsn,
            });
        }
        let (header, body) = segment::read(disk, first_lsn)?;
        let read = frame::decode(header.salt, first_lsn, &body, |entry| {
            if entry.lsn > covered {
                entries.push(Recorded {
                    lsn: entry.lsn,
                    kind: entry.kind,
                    body: entry.body.to_vec(),
                });
            }
        });
        let (end, next) = match read {
            Ok(end) => end,
            Err(Fault::Torn { offset, lsn }) if last => (offset, lsn),
            Err(Fault::Torn { offset, lsn }) => {
                return Err(Refusal::Torn {
                    segment: first_lsn,
                    lsn,
                    offset: (BLOCK + offset) as u64,
                });
            }
            Err(Fault::Corrupt { offset, lsn }) => {
                return Err(Refusal::Corrupt {
                    segment: first_lsn,
                    lsn,
                    offset: (BLOCK + offset) as u64,
                });
            }
        };
        let rest = body.get(end..).unwrap_or_default();
        if !frame::zero(rest) {
            if !last || frame::following(header.salt, &body, end).is_some() {
                return Err(Refusal::Corrupt {
                    segment: first_lsn,
                    lsn: next,
                    offset: (BLOCK + end) as u64,
                });
            }
            let written = rest
                .iter()
                .rposition(|byte| *byte != 0)
                .map_or(0, |at| at + 1);
            cleared(disk, first_lsn, (BLOCK + end) as u64, written)?;
        }
        next_lsn = next;
        active = Some(Active {
            header,
            offset: (BLOCK + end) as u64,
            size: (BLOCK + body.len()) as u64,
        });
    }
    if next_lsn <= covered {
        return Err(Refusal::Behind {
            snapshot: covered,
            next_lsn,
        });
    }
    Ok(Recovered {
        snapshot,
        entries,
        next_lsn,
        active,
    })
}
