//! Which Job a file system below its floor loses: the one that is seen to fill it, and no other.

use std::collections::{BTreeMap, HashMap};

/// The device number of a file system. All mounts of one btrfs have the same.
pub type FileSystem = (u32, u32);

/// A Job is judged once the free space has fallen by this part of the floor since the shortage began.
/// Chosen: at most nine such steps lie between the floor and a full file system.
const STEP: u64 = 10;

pub struct Writer {
    pub id: u64,
    pub written: u64,
    /// A Job that is to run on for good is never chosen.
    pub lasting: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Filler {
    pub id: u64,
    pub wrote: u64,
    pub fell: u64,
}

struct Shortage {
    free: u64,
    written: BTreeMap<u64, u64>,
}

#[derive(Default)]
pub struct Shortages(HashMap<FileSystem, Shortage>);

impl Shortages {
    /// True when the shortage of this file system begins with this look.
    pub fn begins(&self, file_system: FileSystem) -> bool {
        !self.0.contains_key(&file_system)
    }

    pub fn ended(&mut self, still_short: &[FileSystem]) {
        self.0.retain(|known, _| still_short.contains(known));
    }

    /// The Job that wrote at least half of what the file system lost since the shortage began, or since
    /// the last Job was chosen. What was written before does not count: it says nothing about who fills
    /// the file system now.
    ///
    pub fn filler(
        &mut self,
        file_system: FileSystem,
        free: u64,
        floor: u64,
        writers: &[Writer],
    ) -> Option<Filler> {
        let now = || Shortage {
            free,
            written: writers.iter().map(|w| (w.id, w.written)).collect(),
        };
        let shortage = self.0.entry(file_system).or_insert_with(now);
        if free > shortage.free {
            *shortage = now();
        }
        let mut most: Option<(u64, u64)> = None;
        for writer in writers {
            let before = *shortage.written.entry(writer.id).or_insert(writer.written);
            let wrote = writer.written.saturating_sub(before);
            if !writer.lasting && most.is_none_or(|(_, other)| wrote > other) {
                most = Some((writer.id, wrote));
            }
        }
        let fell = shortage.free - free;
        if fell == 0 || fell < floor / STEP {
            return None;
        }
        let (id, wrote) = most.filter(|&(_, wrote)| wrote >= fell.div_ceil(2))?;
        *shortage = now();
        Some(Filler { id, wrote, fell })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISK: FileSystem = (0, 30);
    const GIB: u64 = 1 << 30;

    fn writer(id: u64, written: u64) -> Writer {
        Writer {
            id,
            written,
            lasting: false,
        }
    }

    #[test]
    fn a_full_file_system_that_nobody_fills_stops_no_job() {
        let mut shortages = Shortages::default();
        for _ in 0..100 {
            let writers = [writer(1, 0), writer(2, 900 * GIB)];
            assert_eq!(shortages.filler(DISK, 5 * GIB, 10 * GIB, &writers), None);
        }
    }

    #[test]
    fn the_job_that_fills_it_is_chosen_and_not_the_one_that_wrote_the_most_before() {
        let mut shortages = Shortages::default();
        let writers = |filling| [writer(1, 900 * GIB), writer(2, filling)];
        assert_eq!(shortages.filler(DISK, 9 * GIB, 10 * GIB, &writers(0)), None);
        assert_eq!(
            shortages.filler(DISK, 8 * GIB, 10 * GIB, &writers(GIB)),
            Some(Filler {
                id: 2,
                wrote: GIB,
                fell: GIB
            })
        );
    }

    #[test]
    fn a_small_loss_is_not_judged_yet() {
        let mut shortages = Shortages::default();
        shortages.filler(DISK, 9 * GIB, 10 * GIB, &[writer(1, 0)]);
        let little = GIB - 1;
        let writers = [writer(1, little)];
        assert_eq!(
            shortages.filler(DISK, 9 * GIB - little, 10 * GIB, &writers),
            None
        );
    }

    #[test]
    fn a_loss_that_no_job_explains_stops_no_job() {
        let mut shortages = Shortages::default();
        shortages.filler(DISK, 9 * GIB, 10 * GIB, &[writer(1, 0)]);
        let writers = [writer(1, GIB)];
        assert_eq!(shortages.filler(DISK, 6 * GIB, 10 * GIB, &writers), None);
    }

    #[test]
    fn a_lasting_job_is_never_chosen() {
        let mut shortages = Shortages::default();
        let lasting = |written| {
            [Writer {
                lasting: true,
                ..writer(1, written)
            }]
        };
        shortages.filler(DISK, 9 * GIB, 10 * GIB, &lasting(0));
        assert_eq!(
            shortages.filler(DISK, GIB, 10 * GIB, &lasting(8 * GIB)),
            None
        );
    }

    #[test]
    fn after_one_choice_the_next_needs_a_new_loss() {
        let mut shortages = Shortages::default();
        shortages.filler(DISK, 9 * GIB, 10 * GIB, &[writer(1, 0), writer(2, 0)]);
        let both = [writer(1, 2 * GIB), writer(2, 2 * GIB)];
        assert!(shortages.filler(DISK, 5 * GIB, 10 * GIB, &both).is_some());
        assert_eq!(shortages.filler(DISK, 5 * GIB, 10 * GIB, &both), None);
    }

    #[test]
    fn space_that_was_freed_starts_the_count_again() {
        let mut shortages = Shortages::default();
        shortages.filler(DISK, 5 * GIB, 10 * GIB, &[writer(1, 0)]);
        let half = [writer(1, GIB / 2)];
        shortages.filler(DISK, 8 * GIB, 10 * GIB, &half);
        let writers = [writer(1, GIB)];
        assert_eq!(
            shortages.filler(DISK, 8 * GIB - GIB / 2, 10 * GIB, &writers),
            None
        );
    }

    #[test]
    fn a_shortage_begins_again_after_it_has_ended() {
        let mut shortages = Shortages::default();
        assert!(shortages.begins(DISK));
        shortages.filler(DISK, 5 * GIB, 10 * GIB, &[]);
        assert!(!shortages.begins(DISK));
        shortages.ended(&[]);
        assert!(shortages.begins(DISK));
    }
}
