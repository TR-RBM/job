use std::io;

use super::disk::{self, Disk};
use super::frame::{BLOCK, HeaderFault, Segment};

pub const SEGMENT: u64 = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Active {
    pub header: Segment,
    pub offset: u64,
    pub size: u64,
}

pub fn name(first_lsn: u64) -> String {
    format!("seg-{first_lsn:020}.log")
}

fn unfinished(first_lsn: u64) -> String {
    format!("new-{first_lsn:020}.tmp")
}

fn numbered(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("seg-")?.strip_suffix(".log")?;
    if digits.len() != 20 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[derive(Debug)]
pub enum Refusal {
    Disk(io::Error),
    Size(u64),
    Name(String),
    Length { name: String, length: usize },
    Header { name: String, fault: HeaderFault },
    Mismatch { name: String, first_lsn: u64 },
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Refusal {
        Refusal::Disk(error)
    }
}

/// Leaves nothing behind when it fails, so that it can be tried again.
///
pub fn create(disk: &impl Disk, header: Segment, size: u64) -> Result<String, Refusal> {
    if size < 2 * BLOCK as u64 || !size.is_multiple_of(BLOCK as u64) {
        return Err(Refusal::Size(size));
    }
    let name = name(header.first_lsn);
    let unfinished = unfinished(header.first_lsn);
    disk::finished(disk, &unfinished, &name, || {
        disk.write(&unfinished, 0, &header.encode())?;
        disk.fill(&unfinished, BLOCK as u64, size)
    })?;
    if let Err(error) = disk.sync_directory() {
        let _ = disk.remove(&name);
        return Err(error.into());
    }
    Ok(name)
}

/// A segment without a header, ready for the time when the disk is full.
///
pub const SPARE: &str = "spare";

const UNFINISHED_SPARE: &str = "new-spare.tmp";

/// True when a spare segment of this size is there, made now or before.
///
pub fn spare(disk: &impl Disk, size: u64) -> io::Result<bool> {
    let last = size.saturating_sub(BLOCK as u64);
    match disk.read_at(SPARE, last, 2 * BLOCK) {
        Ok(end) if end.len() == BLOCK => return Ok(true),
        Ok(_) => disk.remove(SPARE)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    disk::finished(disk, UNFINISHED_SPARE, SPARE, || {
        disk.fill(UNFINISHED_SPARE, 0, size)
    })?;
    disk.sync_directory()?;
    Ok(true)
}

/// Makes the spare segment the next one. When that fails it can be done again, from whichever of its
/// two names the segment has by then.
///
pub fn from_spare(disk: &impl Disk, header: Segment) -> Result<String, Refusal> {
    let name = name(header.first_lsn);
    match disk.write(SPARE, 0, &header.encode()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            disk.write(&name, 0, &header.encode())?;
            disk.sync(&name)?;
        }
        Err(error) => return Err(error.into()),
        Ok(()) => {
            disk.sync(SPARE)?;
            disk.rename(SPARE, &name)?;
        }
    }
    disk.sync_directory()?;
    Ok(name)
}

pub fn clear_unfinished(disk: &impl Disk) -> Result<usize, Refusal> {
    let mut removed = 0;
    for name in disk.list()? {
        if name.starts_with("new-") && name.ends_with(".tmp") {
            disk.remove(&name)?;
            removed += 1;
        }
    }
    if removed > 0 {
        disk.sync_directory()?;
    }
    Ok(removed)
}

pub fn listed(disk: &impl Disk) -> Result<Vec<u64>, Refusal> {
    let mut found = Vec::new();
    for name in disk.list()? {
        match numbered(&name) {
            Some(first_lsn) => found.push(first_lsn),
            None if name.starts_with("seg-") => return Err(Refusal::Name(name)),
            None => {}
        }
    }
    found.sort_unstable();
    Ok(found)
}

fn checked(name: String, first_lsn: u64, block: &[u8]) -> Result<Segment, Refusal> {
    let header = match Segment::decode(block) {
        Ok(header) => header,
        Err(fault) => return Err(Refusal::Header { name, fault }),
    };
    if header.first_lsn != first_lsn {
        return Err(Refusal::Mismatch {
            name,
            first_lsn: header.first_lsn,
        });
    }
    Ok(header)
}

pub fn header(disk: &impl Disk, first_lsn: u64) -> Result<Segment, Refusal> {
    let name = name(first_lsn);
    let block = disk.read_at(&name, 0, BLOCK)?;
    checked(name, first_lsn, &block)
}

pub fn read(disk: &impl Disk, first_lsn: u64) -> Result<(Segment, Vec<u8>), Refusal> {
    let name = name(first_lsn);
    let mut bytes = disk.read(&name)?;
    if bytes.len() < 2 * BLOCK || !bytes.len().is_multiple_of(BLOCK) {
        return Err(Refusal::Length {
            name,
            length: bytes.len(),
        });
    }
    let header = checked(name, first_lsn, &bytes)?;
    bytes.drain(..BLOCK);
    Ok((header, bytes))
}

pub fn open(disk: &impl Disk) -> Result<Vec<Segment>, Refusal> {
    listed(disk)?
        .into_iter()
        .map(|first_lsn| header(disk, first_lsn))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use super::super::disk::testing::Limited;
    use super::super::disk::{Crash, Directory, Simulated};
    use super::*;

    const SMALL: u64 = 4 * BLOCK as u64;

    fn header_of(first_lsn: u64) -> Segment {
        Segment {
            number: first_lsn / 100,
            salt: 0xfeed_0000 + first_lsn,
            first_lsn,
        }
    }

    #[test]
    fn a_segment_is_named_by_twenty_digits_of_its_first_lsn() {
        assert_eq!(name(42), "seg-00000000000000000042.log");
        assert_eq!(numbered(&name(u64::MAX)), Some(u64::MAX));
        assert_eq!(numbered("seg-42.log"), None);
        assert_eq!(numbered("seg-0000000000000000004x.log"), None);
    }

    #[test]
    fn a_created_segment_holds_its_header_and_zeros_to_its_size() {
        let disk = Simulated::default();
        create(&disk, header_of(500), SMALL).unwrap();
        let (found, body) = read(&disk, 500).unwrap();
        assert_eq!(found, header_of(500));
        assert_eq!(body, vec![0u8; SMALL as usize - BLOCK]);
    }

    #[test]
    fn a_created_segment_survives_a_crash_only_whole() {
        let counting = Limited::new(&Arc::default(), 1_000, false);
        create(&counting, header_of(500), SMALL).unwrap();
        let steps = 1_000 - counting.left.load(Ordering::Relaxed);
        for stopped_after in 0..=steps {
            for mode in [
                Crash::Unsynced,
                Crash::Prefix,
                Crash::Subset,
                Crash::Entries,
            ] {
                for seed in 1..20 {
                    let disk = Arc::new(Simulated::default());
                    let limited = Limited::new(&disk, stopped_after, false);
                    let created = create(&limited, header_of(500), SMALL).is_ok();
                    let after = disk.crash(mode, seed);
                    clear_unfinished(&after).unwrap();
                    let found = open(&after).unwrap();
                    let said =
                        format!("stopped after {stopped_after} steps, {mode:?}, seed {seed}");
                    assert_eq!(created, stopped_after == steps, "{said}");
                    assert!(found.is_empty() || found == [header_of(500)], "{said}");
                    assert!(!created || found == [header_of(500)], "{said}");
                    if !found.is_empty() {
                        let (_, body) = read(&after, 500).unwrap();
                        assert_eq!(body, vec![0u8; SMALL as usize - BLOCK], "{said}");
                    }
                    if mode != Crash::Entries && stopped_after < steps {
                        assert!(found.is_empty(), "{said}");
                    }
                }
            }
        }
    }

    #[test]
    fn segments_open_in_the_order_of_their_first_lsn_and_other_files_are_left_alone() {
        let disk = Simulated::default();
        for first_lsn in [900, 100, 500] {
            create(&disk, header_of(first_lsn), SMALL).unwrap();
        }
        disk.create("snap-00000000000000000100.json").unwrap();
        let found: Vec<u64> = open(&disk).unwrap().iter().map(|s| s.first_lsn).collect();
        assert_eq!(found, [100, 500, 900]);
    }

    #[test]
    fn a_header_that_disagrees_with_its_name_is_refused() {
        let disk = Simulated::default();
        create(&disk, header_of(500), SMALL).unwrap();
        disk.rename(&name(500), &name(600)).unwrap();
        assert!(matches!(
            open(&disk),
            Err(Refusal::Mismatch { first_lsn: 500, .. })
        ));
    }

    #[test]
    fn a_damaged_header_a_wrong_length_and_a_malformed_name_are_refused() {
        let disk = Simulated::default();
        create(&disk, header_of(500), SMALL).unwrap();
        disk.write(&name(500), 20, &[0xFF]).unwrap();
        assert!(matches!(open(&disk), Err(Refusal::Header { .. })));
        let disk = Simulated::default();
        create(&disk, header_of(500), SMALL).unwrap();
        disk.write(&name(500), SMALL, &[0]).unwrap();
        assert!(matches!(read(&disk, 500), Err(Refusal::Length { .. })));
        let disk = Simulated::default();
        disk.create("seg-5.log").unwrap();
        assert!(matches!(open(&disk), Err(Refusal::Name(_))));
        assert!(matches!(
            create(&disk, header_of(1), BLOCK as u64 + 1),
            Err(Refusal::Size(_))
        ));
    }

    #[test]
    fn a_segment_is_not_created_over_an_existing_one() {
        let disk = Simulated::default();
        create(&disk, header_of(500), SMALL).unwrap();
        assert!(matches!(
            create(&disk, header_of(500), SMALL),
            Err(Refusal::Disk(_))
        ));
    }

    #[test]
    fn a_link_in_place_of_a_segment_is_refused_on_the_real_disk() {
        let place =
            std::env::temp_dir().join(format!("job-statelog-{}-segment-link", std::process::id()));
        std::fs::create_dir(&place).unwrap();
        let disk = Directory::open(&place).unwrap();
        create(&disk, header_of(500), SMALL).unwrap();
        assert_eq!(open(&disk).unwrap(), [header_of(500)]);
        std::os::unix::fs::symlink(name(500), place.join(name(600))).unwrap();
        let soft = matches!(open(&disk), Err(Refusal::Disk(_)));
        std::fs::remove_file(place.join(name(600))).unwrap();
        std::fs::hard_link(place.join(name(500)), place.join("other-name")).unwrap();
        let hard = matches!(open(&disk), Err(Refusal::Disk(_)));
        for entry in std::fs::read_dir(&place).unwrap().flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
        let _ = std::fs::remove_dir(&place);
        assert!(soft && hard);
    }
}
