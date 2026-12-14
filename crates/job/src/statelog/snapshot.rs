use std::io;

use super::disk::Disk;
use super::segment;

const MAGIC: [u8; 8] = *b"jobsnap\0";
const VERSION: u32 = 1;
const HEADER: usize = 32;
const SUMMED: usize = 28;

#[derive(Debug)]
pub enum Refusal {
    Disk(io::Error),
    Segment(segment::Refusal),
    Damaged { lsn: u64 },
    Missing { first_segment: u64 },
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

pub fn name(lsn: u64) -> String {
    format!("snap-{lsn:020}.json")
}

fn unfinished(lsn: u64) -> String {
    format!("new-snap-{lsn:020}.tmp")
}

fn numbered(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("snap-")?.strip_suffix(".json")?;
    if digits.len() != 20 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn sum(head: &[u8], body: &[u8]) -> u32 {
    crc32c::crc32c_append(crc32c::crc32c(head), body)
}

fn framed(lsn: u64, body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HEADER + body.len());
    bytes.extend(MAGIC);
    bytes.extend(VERSION.to_le_bytes());
    bytes.extend(lsn.to_le_bytes());
    bytes.extend((body.len() as u64).to_le_bytes());
    let sum = sum(&bytes, body);
    bytes.extend(sum.to_le_bytes());
    bytes.extend(body);
    bytes
}

fn unframed(lsn: u64, mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    let head = bytes.get(..HEADER)?;
    let field = |at: usize| Some(u64::from_le_bytes(head.get(at..at + 8)?.try_into().ok()?));
    let version = u32::from_le_bytes(head.get(8..12)?.try_into().ok()?);
    let kept = u32::from_le_bytes(head.get(28..32)?.try_into().ok()?);
    let length = usize::try_from(field(20)?).ok()?;
    if head[..8] != MAGIC
        || version != VERSION
        || field(12)? != lsn
        || bytes.len().checked_sub(HEADER)? != length
        || kept != sum(&head[..SUMMED], &bytes[HEADER..])
    {
        return None;
    }
    bytes.drain(..HEADER);
    Some(bytes)
}

pub fn listed(disk: &impl Disk) -> Result<Vec<u64>, Refusal> {
    let mut found: Vec<u64> = disk
        .list()?
        .iter()
        .filter_map(|name| numbered(name))
        .collect();
    found.sort_unstable();
    Ok(found)
}

fn read(disk: &impl Disk, lsn: u64) -> Result<Option<Vec<u8>>, Refusal> {
    Ok(unframed(lsn, disk.read(&name(lsn))?))
}

pub fn write(disk: &impl Disk, lsn: u64, body: &[u8]) -> Result<(), Refusal> {
    let (unfinished, name) = (unfinished(lsn), name(lsn));
    disk.create(&unfinished)?;
    disk.write(&unfinished, 0, &framed(lsn, body))?;
    disk.sync(&unfinished)?;
    disk.rename(&unfinished, &name)?;
    disk.sync_directory()?;
    if read(disk, lsn)?.as_deref() != Some(body) {
        return Err(Refusal::Damaged { lsn });
    }
    for older in listed(disk)?.into_iter().filter(|older| *older < lsn) {
        disk.remove(&self::name(older))?;
    }
    let segments = segment::listed(disk)?;
    for pair in segments.windows(2) {
        if pair[1] <= lsn.saturating_add(1) {
            disk.remove(&segment::name(pair[0]))?;
        }
    }
    disk.sync_directory()?;
    Ok(())
}

pub fn latest(disk: &impl Disk) -> Result<Option<(u64, Vec<u8>)>, Refusal> {
    for lsn in listed(disk)?.into_iter().rev() {
        if let Some(body) = read(disk, lsn)? {
            return Ok(Some((lsn, body)));
        }
    }
    match segment::listed(disk)?.first() {
        Some(first_segment) if *first_segment > 1 => Err(Refusal::Missing {
            first_segment: *first_segment,
        }),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::super::disk::Simulated;
    use super::*;

    #[test]
    fn a_snapshot_reads_back_under_its_lsn_only() {
        let bytes = framed(8, b"state");
        assert_eq!(unframed(8, bytes.clone()), Some(b"state".to_vec()));
        assert_eq!(unframed(9, bytes), None);
        assert_eq!(unframed(8, framed(8, b"")), Some(Vec::new()));
    }

    #[test]
    fn every_flipped_byte_and_every_truncation_of_a_snapshot_is_refused() {
        let bytes = framed(8, b"a state of some length");
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0x01;
            assert_eq!(unframed(8, damaged), None, "byte {at}");
            assert_eq!(unframed(8, bytes[..at].to_vec()), None, "length {at}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(unframed(8, longer), None);
    }

    #[test]
    fn a_written_snapshot_is_the_latest_and_replaces_the_older_one() {
        let disk = Simulated::default();
        write(&disk, 4, b"four").unwrap();
        write(&disk, 8, b"eight").unwrap();
        assert_eq!(latest(&disk).unwrap(), Some((8, b"eight".to_vec())));
        assert_eq!(disk.list().unwrap(), [name(8)]);
    }

    #[test]
    fn a_snapshot_is_not_written_over_one_of_the_same_lsn() {
        let disk = Simulated::default();
        write(&disk, 4, b"four").unwrap();
        assert!(matches!(write(&disk, 4, b"again"), Err(Refusal::Disk(_))));
    }

    #[test]
    fn a_damaged_newest_snapshot_falls_back_to_the_one_before_it() {
        let disk = Simulated::default();
        for (lsn, body) in [(4u64, b"four".as_slice()), (8, b"eight")] {
            disk.create(&name(lsn)).unwrap();
            disk.write(&name(lsn), 0, &framed(lsn, body)).unwrap();
        }
        disk.write(&name(8), 40, &[0xFF]).unwrap();
        assert_eq!(latest(&disk).unwrap(), Some((4, b"four".to_vec())));
    }

    #[test]
    fn no_snapshot_and_no_segment_is_a_new_log() {
        assert_eq!(latest(&Simulated::default()).unwrap(), None);
    }
}
