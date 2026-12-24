use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::disk::testing::Limited;
use super::disk::{Crash, Disk, Simulated};
use super::frame::{self, BLOCK, Segment};
use super::recover::{Recovered, Refusal, recover};
use super::segment;
use super::snapshot;
use super::writer::{Hooks, Settings, Stopped, Writer};

const MODES: [Crash; 4] = [
    Crash::Unsynced,
    Crash::Prefix,
    Crash::Subset,
    Crash::Entries,
];
const KIND: u8 = 3;
/// Of the first segment and of the spare one, each with its directory.
const SYNCS_OF_A_START: u32 = 4;

type Aborts = Arc<Mutex<Vec<String>>>;

fn hooks(aborts: &Aborts) -> Hooks {
    let aborts = Arc::clone(aborts);
    let salts = AtomicU64::new(0x1000);
    Hooks {
        abort: Arc::new(move |reason| aborts.lock().unwrap().push(reason.to_owned())),
        salt: Box::new(move || salts.fetch_add(1, Ordering::Relaxed)),
        relief: Arc::new(|_| false),
    }
}

fn settings(blocks: u64) -> Settings {
    Settings {
        segment: blocks * BLOCK as u64,
        ..Settings::default()
    }
}

fn body(number: usize) -> Vec<u8> {
    format!("entry {number}").into_bytes()
}

struct Run {
    disk: Arc<Simulated>,
    acknowledged: usize,
    steps: u32,
    aborts: Vec<String>,
}

fn run(appends: usize, allowed: u32, syncs_only: bool) -> Run {
    let disk = Arc::new(Simulated::default());
    let limited = Arc::new(Limited::new(&disk, allowed, syncs_only));
    let aborts = Aborts::default();
    let mut acknowledged = 0;
    if let Ok(writer) = Writer::start(Arc::clone(&limited), None, 1, settings(4), hooks(&aborts)) {
        for number in 0..appends {
            let ticket = writer.append(KIND, body(number)).unwrap();
            if writer.wait(ticket).is_err() {
                break;
            }
            acknowledged += 1;
        }
        writer.stop();
    }
    let steps = allowed - limited.left.load(Ordering::SeqCst);
    let aborts = aborts.lock().unwrap().clone();
    Run {
        disk,
        acknowledged,
        steps,
        aborts,
    }
}

fn bodies(recovered: &Recovered) -> Vec<Vec<u8>> {
    recovered
        .entries
        .iter()
        .enumerate()
        .map(|(at, entry)| {
            assert_eq!((entry.lsn, entry.kind), (at as u64 + 1, KIND));
            entry.body.clone()
        })
        .collect()
}

#[test]
fn a_log_written_without_a_fault_is_recovered_whole_across_its_segments() {
    let done = run(10, 1_000_000, false);
    assert_eq!((done.acknowledged, done.aborts.len()), (10, 0));
    assert_eq!(segment::listed(&done.disk).unwrap(), [1, 4, 7, 10]);
    let recovered = recover(&done.disk).unwrap();
    assert_eq!(bodies(&recovered), (0..10).map(body).collect::<Vec<_>>());
    assert_eq!(recovered.next_lsn, 11);
    let active = recovered.active.unwrap();
    assert_eq!((active.header.first_lsn, active.header.number), (10, 3));
    assert_eq!(active.offset, 2 * BLOCK as u64);
}

#[test]
fn a_crash_at_every_step_keeps_every_acknowledged_entry_and_only_a_prefix() {
    let appends = 10;
    let whole = run(appends, 1_000_000, false).steps;
    assert!(whole > 40, "{whole}");
    for allowed in 0..=whole {
        for mode in MODES {
            for seed in [1, 7, 31] {
                let stopped = run(appends, allowed, false);
                let said = format!("{allowed} steps, {mode:?}, seed {seed}");
                assert!(stopped.aborts.len() <= 1, "{said}");
                assert!(allowed < whole || stopped.acknowledged == appends, "{said}");
                let all = stopped.acknowledged == appends;
                assert!(!all || stopped.aborts.is_empty(), "{said}");
                assert!(
                    all || stopped.acknowledged == 0 || stopped.aborts.len() == 1,
                    "{said}"
                );
                let after = stopped.disk.crash(mode, seed);
                let first = recover(&after).unwrap_or_else(|refusal| panic!("{said}: {refusal:?}"));
                let found = bodies(&first);
                assert!(found.len() >= stopped.acknowledged, "{said}");
                assert!(found.len() <= appends, "{said}");
                assert_eq!(
                    found,
                    (0..found.len()).map(body).collect::<Vec<_>>(),
                    "{said}"
                );
                assert_eq!(first.next_lsn, found.len() as u64 + 1, "{said}");
                let second = recover(&after).unwrap();
                assert_eq!(first, second, "{said}");
                let again = after.crash(Crash::Unsynced, seed);
                assert_eq!(recover(&again).unwrap(), first, "{said}");
            }
        }
    }
}

#[test]
fn a_writer_goes_on_after_every_recovery() {
    let whole = run(10, 1_000_000, false).steps;
    for allowed in (0..=whole).step_by(3) {
        for mode in MODES {
            let stopped = run(10, allowed, false);
            let after = Arc::new(stopped.disk.crash(mode, 5));
            let first = recover(&*after).unwrap();
            let aborts = Aborts::default();
            let writer = Writer::start(
                Arc::clone(&after),
                first.active,
                first.next_lsn,
                settings(4),
                hooks(&aborts),
            )
            .unwrap();
            for number in 0..4 {
                let ticket = writer.append(KIND, body(100 + number)).unwrap();
                assert_eq!(writer.wait(ticket), Ok(()));
            }
            writer.stop();
            let second = recover(&after.crash(Crash::Unsynced, 1)).unwrap();
            let mut expected = bodies(&first);
            expected.extend((0..4).map(|number| body(100 + number)));
            assert_eq!(bodies(&second), expected, "{allowed} steps, {mode:?}");
        }
    }
}

#[test]
fn a_failed_sync_reaches_the_abort_hook_and_nothing_is_acknowledged_after_it() {
    let failed = run(10, SYNCS_OF_A_START + 2, true);
    assert_eq!(failed.acknowledged, 2);
    assert_eq!(failed.aborts.len(), 1);
    assert!(
        failed.aborts[0].contains("cannot sync"),
        "{:?}",
        failed.aborts
    );
    let recovered = recover(&failed.disk.crash(Crash::Unsynced, 1)).unwrap();
    assert_eq!(bodies(&recovered), [body(0), body(1)]);
}

#[test]
fn after_the_abort_every_wait_is_refused_and_the_durable_lsn_stands_still() {
    let disk = Arc::new(Simulated::default());
    let limited = Limited::new(&disk, SYNCS_OF_A_START + 1, true);
    let aborts = Aborts::default();
    let writer = Writer::start(limited, None, 1, settings(4), hooks(&aborts)).unwrap();
    let first = writer.append(KIND, body(0)).unwrap();
    assert_eq!(writer.wait(first), Ok(()));
    let second = writer.append(KIND, body(1)).unwrap();
    assert_eq!(writer.wait(second), Err(Stopped));
    let third = writer.append(KIND, body(2)).unwrap();
    assert_eq!(writer.wait(third), Err(Stopped));
    assert_eq!(writer.wait(first), Ok(()));
    assert_eq!(writer.durable(), 1);
    assert_eq!(aborts.lock().unwrap().len(), 1);
}

/// A disk that refuses every change for want of space, from one step on and for a number of steps.
struct Full {
    under: Arc<Simulated>,
    step: AtomicU64,
    refused: std::ops::Range<u64>,
}

impl Full {
    fn new(refused: std::ops::Range<u64>) -> Arc<Full> {
        Arc::new(Full {
            under: Arc::new(Simulated::default()),
            step: AtomicU64::new(0),
            refused,
        })
    }

    fn room(&self) -> io::Result<()> {
        let step = self.step.fetch_add(1, Ordering::Relaxed);
        if self.refused.contains(&step) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    }
}

impl Disk for Full {
    fn create(&self, name: &str) -> io::Result<()> {
        self.room().and_then(|()| self.under.create(name))
    }
    fn write(&self, name: &str, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.room()
            .and_then(|()| self.under.write(name, offset, bytes))
    }
    fn sync(&self, name: &str) -> io::Result<()> {
        self.room().and_then(|()| self.under.sync(name))
    }
    fn sync_directory(&self) -> io::Result<()> {
        self.room().and_then(|()| self.under.sync_directory())
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.room().and_then(|()| self.under.rename(from, to))
    }
    fn remove(&self, name: &str) -> io::Result<()> {
        self.under.remove(name)
    }
    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.under.read(name)
    }
    fn read_at(&self, name: &str, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        self.under.read_at(name, offset, length)
    }
    fn list(&self) -> io::Result<Vec<String>> {
        self.under.list()
    }
}

/// The steps the disk took before the writer wrote its first entry.
fn steps_of_a_start() -> u64 {
    let disk = Full::new(0..0);
    let aborts = Aborts::default();
    Writer::start(Arc::clone(&disk), None, 1, settings(3), hooks(&aborts))
        .unwrap()
        .stop();
    disk.step.load(Ordering::Relaxed)
}

#[test]
fn a_disk_that_is_full_at_any_step_loses_no_entry_once_space_was_freed() {
    let first = steps_of_a_start();
    let mut last = first + 1;
    let mut at = first;
    while at < last {
        for steps in 1..=3 {
            let disk = Full::new(at..at + steps);
            let aborts = Aborts::default();
            let mut hooks = hooks(&aborts);
            hooks.relief = Arc::new(|_| true);
            let writer = Writer::start(Arc::clone(&disk), None, 1, settings(3), hooks).unwrap();
            for number in 0..8 {
                writer
                    .wait(writer.append(KIND, vec![number; 1500]).unwrap())
                    .unwrap();
            }
            writer.stop();
            assert_eq!(*aborts.lock().unwrap(), Vec::<String>::new());
            last = disk.step.load(Ordering::Relaxed);
            for mode in MODES {
                let recovered = recover(&disk.under.crash(mode, at)).unwrap();
                let expected: Vec<Vec<u8>> = (0..8).map(|number| vec![number; 1500]).collect();
                assert_eq!(
                    bodies(&recovered),
                    expected,
                    "full at step {at} for {steps}"
                );
            }
        }
        at += 1;
    }
    assert!(last > first + 16, "no segment was created: {last}");
}

#[test]
fn a_full_disk_without_a_reserve_is_waited_for() {
    let first = steps_of_a_start();
    let disk = Full::new(first..first + 2);
    let aborts = Aborts::default();
    let writer = Writer::start(Arc::clone(&disk), None, 1, settings(3), hooks(&aborts)).unwrap();
    writer.wait(writer.append(KIND, body(1)).unwrap()).unwrap();
    writer.stop();
    assert!(aborts.lock().unwrap().is_empty());
    assert_eq!(bodies(&recover(&*disk.under).unwrap()), [body(1)]);
}

#[test]
fn a_stop_does_not_wait_for_space() {
    let first = steps_of_a_start();
    let disk = Full::new(first..u64::MAX);
    let aborts = Aborts::default();
    let writer = Writer::start(Arc::clone(&disk), None, 1, settings(3), hooks(&aborts)).unwrap();
    writer.append(KIND, body(1)).unwrap();
    let before = std::time::Instant::now();
    writer.stop();
    assert!(before.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(aborts.lock().unwrap().len(), 1);
}

#[test]
fn a_panic_of_the_writer_reaches_the_abort_hook() {
    let disk = Arc::new(Simulated::default());
    let aborts = Aborts::default();
    let mut hooks = hooks(&aborts);
    let mut salts = 0;
    hooks.salt = Box::new(move || {
        salts += 1;
        assert!(salts < 2, "no second salt in this test");
        7
    });
    let writer = Writer::start(Arc::clone(&disk), None, 1, settings(2), hooks).unwrap();
    let first = writer.append(KIND, body(0)).unwrap();
    assert_eq!(writer.wait(first), Ok(()));
    let second = writer.append(KIND, body(1)).unwrap();
    assert_eq!(writer.wait(second), Err(Stopped));
    assert!(aborts.lock().unwrap()[0].contains("panicked"));
}

#[test]
fn an_entry_over_the_bound_is_refused_when_it_is_appended() {
    let disk = Arc::new(Simulated::default());
    let writer = Writer::start(disk, None, 1, settings(4), hooks(&Aborts::default())).unwrap();
    assert!(
        writer
            .append(KIND, vec![0u8; frame::MAX_ENTRY + 1])
            .is_err()
    );
    assert_eq!(writer.append(KIND, body(0)), Ok(1));
}

#[test]
fn waiting_for_what_is_durable_returns_at_once() {
    let disk = Arc::new(Simulated::default());
    let writer = Writer::start(disk, None, 1, settings(4), hooks(&Aborts::default())).unwrap();
    assert_eq!(writer.wait(0), Ok(()));
    let ticket = writer.append(KIND, body(0)).unwrap();
    assert_eq!(writer.wait(ticket), Ok(()));
    assert_eq!(writer.wait(ticket), Ok(()));
}

#[test]
fn several_threads_get_dense_lsns_and_each_its_own_order() {
    let disk = Arc::new(Simulated::default());
    let aborts = Aborts::default();
    let writer =
        Arc::new(Writer::start(Arc::clone(&disk), None, 1, settings(16), hooks(&aborts)).unwrap());
    let threads: Vec<_> = (0..4u8)
        .map(|thread| {
            let writer = Arc::clone(&writer);
            std::thread::spawn(move || {
                for number in 0..50u8 {
                    let ticket = writer.append(thread, vec![number]).unwrap();
                    assert_eq!(writer.wait(ticket), Ok(()));
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    drop(writer);
    assert!(aborts.lock().unwrap().is_empty());
    let recovered = recover(&*disk).unwrap();
    assert_eq!(recovered.entries.len(), 200);
    let mut seen = [0u8; 4];
    for (at, entry) in recovered.entries.iter().enumerate() {
        assert_eq!(entry.lsn, at as u64 + 1);
        let next = &mut seen[entry.kind as usize];
        assert_eq!(entry.body, [*next]);
        *next += 1;
    }
    assert_eq!(seen, [50; 4]);
}

fn segment_with(disk: &Simulated, number: u64, first_lsn: u64, groups: &[&[&[u8]]]) -> u64 {
    let header = Segment {
        number,
        salt: 0x77 + number,
        first_lsn,
    };
    let name = segment::create(disk, header, 8 * BLOCK as u64).unwrap();
    let mut lsn = first_lsn;
    let mut offset = BLOCK as u64;
    for group in groups {
        let entries: Vec<(u8, &[u8])> = group.iter().map(|body| (KIND, *body)).collect();
        let mut bytes = Vec::new();
        lsn = frame::encode(header.salt, lsn, &entries, &mut bytes).unwrap();
        disk.write(&name, offset, &bytes).unwrap();
        offset += bytes.len() as u64;
    }
    disk.sync(&name).unwrap();
    lsn
}

#[test]
fn an_empty_directory_recovers_to_the_first_lsn_and_no_segment() {
    let recovered = recover(&Simulated::default()).unwrap();
    assert_eq!((recovered.next_lsn, recovered.active), (1, None));
    assert!(recovered.entries.is_empty());
}

#[test]
fn a_torn_tail_of_the_last_segment_is_cut_and_zeroed() {
    let disk = Simulated::default();
    segment_with(&disk, 0, 1, &[&[b"a"], &[b"b"]]);
    let name = segment::name(1);
    disk.write(&name, 2 * BLOCK as u64 + 40, &[0xFF]).unwrap();
    let recovered = recover(&disk).unwrap();
    assert_eq!(bodies(&recovered), [b"a".to_vec()]);
    assert_eq!(recovered.next_lsn, 2);
    assert_eq!(recovered.active.unwrap().offset, 2 * BLOCK as u64);
    let after = disk.crash(Crash::Unsynced, 1).read(&name).unwrap();
    assert!(after[2 * BLOCK..].iter().all(|byte| *byte == 0));
    assert_eq!(after.len(), 8 * BLOCK);
}

#[test]
fn a_torn_group_in_a_segment_that_is_not_the_last_is_refused() {
    let disk = Simulated::default();
    let next = segment_with(&disk, 0, 1, &[&[b"a"], &[b"b"]]);
    segment_with(&disk, 1, next, &[&[b"c"]]);
    disk.write(&segment::name(1), 2 * BLOCK as u64 + 40, &[0xFF])
        .unwrap();
    assert!(matches!(
        recover(&disk),
        Err(Refusal::Torn {
            segment: 1,
            lsn: 2,
            ..
        })
    ));
}

#[test]
fn a_damaged_group_before_a_valid_one_is_refused_as_corrupt() {
    let disk = Simulated::default();
    segment_with(&disk, 0, 1, &[&[b"a"], &[b"b"], &[b"c"]]);
    disk.write(&segment::name(1), 2 * BLOCK as u64 + 40, &[0xFF])
        .unwrap();
    assert!(matches!(
        recover(&disk),
        Err(Refusal::Corrupt {
            segment: 1,
            lsn: 2,
            ..
        })
    ));
}

#[test]
fn a_valid_group_beyond_the_end_of_the_log_is_refused_as_corrupt() {
    let disk = Simulated::default();
    segment_with(&disk, 0, 1, &[&[b"a"], &[b"b"], &[b"c"]]);
    disk.write(&segment::name(1), 2 * BLOCK as u64, &[0u8; BLOCK])
        .unwrap();
    assert!(matches!(
        recover(&disk),
        Err(Refusal::Corrupt { lsn: 2, .. })
    ));
}

#[test]
fn a_segment_that_does_not_continue_the_one_before_is_refused() {
    let disk = Simulated::default();
    segment_with(&disk, 0, 1, &[&[b"a"]]);
    segment_with(&disk, 1, 5, &[&[b"e"]]);
    assert!(matches!(
        recover(&disk),
        Err(Refusal::Gap {
            segment: 5,
            expected: 2
        })
    ));
}

#[test]
fn an_unfinished_segment_file_is_removed_by_recovery() {
    let disk = Simulated::default();
    segment_with(&disk, 0, 1, &[&[b"a"]]);
    disk.create("new-00000000000000000002.tmp").unwrap();
    disk.sync_directory().unwrap();
    let recovered = recover(&disk).unwrap();
    assert_eq!(recovered.next_lsn, 2);
    assert_eq!(disk.list().unwrap(), [segment::name(1)]);
}

#[test]
fn an_old_segment_is_filled_to_its_own_end_and_a_new_one_has_the_new_size() {
    let done = run(4, 1_000_000, false);
    let first = recover(&done.disk).unwrap();
    assert_eq!(first.active.unwrap().size, 4 * BLOCK as u64);
    let writer = Writer::start(
        Arc::clone(&done.disk),
        first.active,
        first.next_lsn,
        settings(8),
        hooks(&Aborts::default()),
    )
    .unwrap();
    for number in 4..9 {
        let ticket = writer.append(KIND, body(number)).unwrap();
        assert_eq!(writer.wait(ticket), Ok(()));
    }
    writer.stop();
    assert_eq!(segment::listed(&done.disk).unwrap(), [1, 4, 7]);
    let length = |first_lsn| done.disk.read(&segment::name(first_lsn)).unwrap().len();
    assert_eq!((length(4), length(7)), (4 * BLOCK, 8 * BLOCK));
    let second = recover(&done.disk).unwrap();
    assert_eq!(bodies(&second), (0..9).map(body).collect::<Vec<_>>());
    assert_eq!(second.active.unwrap().size, 8 * BLOCK as u64);
}

struct Crowd {
    disk: Arc<Simulated>,
    appended: Vec<Vec<u8>>,
    acknowledged: u64,
    steps: u32,
}

fn crowd(allowed: u32) -> Crowd {
    let disk = Arc::new(Simulated::default());
    let limited = Arc::new(Limited::new(&disk, allowed, false));
    let mut appended = vec![Vec::new(); 24];
    let mut acknowledged = 0;
    let most = Settings {
        entries: 5,
        ..settings(4)
    };
    if let Ok(writer) = Writer::start(
        Arc::clone(&limited),
        None,
        1,
        most,
        hooks(&Aborts::default()),
    ) {
        let writer = Arc::new(writer);
        let held = limited.gate.lock().unwrap();
        let threads: Vec<_> = (0..3u8)
            .map(|thread| {
                let writer = Arc::clone(&writer);
                std::thread::spawn(move || {
                    (0..8u8)
                        .map(|number| {
                            let body = vec![thread, number];
                            (writer.append(KIND, body.clone()).unwrap(), body)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut tickets = Vec::new();
        for thread in threads {
            for (ticket, body) in thread.join().unwrap() {
                appended[ticket as usize - 1] = body;
                tickets.push(ticket);
            }
        }
        drop(held);
        tickets.sort_unstable();
        for ticket in tickets {
            if writer.wait(ticket).is_err() {
                break;
            }
            acknowledged = ticket;
        }
    }
    let steps = allowed - limited.left.load(Ordering::SeqCst);
    Crowd {
        disk,
        appended,
        acknowledged,
        steps,
    }
}

#[test]
fn a_crash_at_every_step_of_groups_of_several_entries_keeps_what_was_acknowledged() {
    let whole = crowd(1_000_000);
    assert_eq!(whole.acknowledged, 24);
    assert!(whole.steps < 6 + 24 * 2, "{}", whole.steps);
    for allowed in 0..=whole.steps {
        for mode in MODES {
            for seed in [3, 11] {
                let stopped = crowd(allowed);
                let said = format!("{allowed} steps, {mode:?}, seed {seed}");
                let recovered = recover(&stopped.disk.crash(mode, seed))
                    .unwrap_or_else(|refusal| panic!("{said}: {refusal:?}"));
                let found = bodies(&recovered);
                assert!(found.len() as u64 >= stopped.acknowledged, "{said}");
                assert_eq!(found, stopped.appended[..found.len()], "{said}");
            }
        }
    }
}

fn state(recovered: &Recovered) -> Vec<Vec<u8>> {
    let mut state: Vec<Vec<u8>> = match &recovered.snapshot {
        Some((_, body)) => body
            .split(|byte| *byte == b'\n')
            .map(<[u8]>::to_vec)
            .collect(),
        None => Vec::new(),
    };
    let covered = recovered.snapshot.as_ref().map_or(0, |(lsn, _)| *lsn);
    assert_eq!(state.len() as u64, covered);
    for (at, entry) in recovered.entries.iter().enumerate() {
        assert_eq!(entry.lsn, covered + at as u64 + 1);
        state.push(entry.body.clone());
    }
    assert_eq!(recovered.next_lsn, state.len() as u64 + 1);
    state
}

fn summary(upto: usize) -> Vec<u8> {
    (0..upto).map(body).collect::<Vec<_>>().join(&b'\n')
}

#[test]
fn a_crash_at_every_step_of_a_snapshot_recovers_to_the_same_state() {
    let written = run(10, 1_000_000, false).disk;
    let expected: Vec<Vec<u8>> = (0..10).map(body).collect();
    let count = Arc::new(written.crash(Crash::Unsynced, 1));
    let counting = Limited::new(&count, 1_000_000, false);
    snapshot::write(&counting, 8, &summary(8)).unwrap();
    let whole = 1_000_000 - counting.left.load(Ordering::SeqCst);
    assert!(whole >= 8, "{whole}");
    for allowed in 0..=whole {
        for mode in MODES {
            for seed in [1, 9, 77] {
                let disk = Arc::new(written.crash(Crash::Unsynced, 1));
                let limited = Limited::new(&disk, allowed, false);
                let done = snapshot::write(&limited, 8, &summary(8)).is_ok();
                let said = format!("{allowed} steps, {mode:?}, seed {seed}");
                assert_eq!(done, allowed == whole, "{said}");
                let after = disk.crash(mode, seed);
                let recovered =
                    recover(&after).unwrap_or_else(|refusal| panic!("{said}: {refusal:?}"));
                assert_eq!(state(&recovered), expected, "{said}");
                assert_eq!(state(&recover(&after).unwrap()), expected, "{said}");
                if done {
                    assert_eq!(recovered.snapshot.as_ref().map(|(lsn, _)| *lsn), Some(8));
                    assert_eq!(recovered.entries.len(), 2, "{said}");
                }
            }
        }
    }
}

#[test]
fn segments_a_snapshot_covers_are_removed_and_not_needed_again() {
    let disk = run(10, 1_000_000, false).disk;
    snapshot::write(&*disk, 8, &summary(8)).unwrap();
    assert_eq!(segment::listed(&*disk).unwrap(), [7, 10]);
    let after = disk.crash(Crash::Unsynced, 1);
    let recovered = recover(&after).unwrap();
    assert_eq!(state(&recovered), (0..10).map(body).collect::<Vec<_>>());
    assert_eq!(recovered.active.unwrap().header.first_lsn, 10);
}

#[test]
fn a_writer_goes_on_after_a_snapshot_and_a_later_snapshot_replaces_it() {
    let disk = run(10, 1_000_000, false).disk;
    snapshot::write(&*disk, 8, &summary(8)).unwrap();
    let first = recover(&*disk).unwrap();
    let writer = Writer::start(
        Arc::clone(&disk),
        first.active,
        first.next_lsn,
        settings(4),
        hooks(&Aborts::default()),
    )
    .unwrap();
    for number in 10..14 {
        let ticket = writer.append(KIND, body(number)).unwrap();
        assert_eq!(writer.wait(ticket), Ok(()));
    }
    writer.stop();
    snapshot::write(&*disk, 13, &summary(13)).unwrap();
    assert_eq!(snapshot::listed(&*disk).unwrap(), [13]);
    let second = recover(&disk.crash(Crash::Unsynced, 1)).unwrap();
    assert_eq!(state(&second), (0..14).map(body).collect::<Vec<_>>());
    assert_eq!(second.entries.len(), 1);
}

#[test]
fn a_damaged_newest_snapshot_falls_back_while_the_older_one_and_its_segments_exist() {
    let disk = run(10, 1_000_000, false).disk;
    snapshot::write(&*disk, 2, &summary(2)).unwrap();
    let limited = Limited::new(&disk, 5, false);
    assert!(snapshot::write(&limited, 8, &summary(8)).is_err());
    assert_eq!(snapshot::listed(&*disk).unwrap(), [2, 8]);
    disk.write(&snapshot::name(8), 40, &[0xFF]).unwrap();
    let recovered = recover(&*disk).unwrap();
    assert_eq!(recovered.snapshot.as_ref().map(|(lsn, _)| *lsn), Some(2));
    assert_eq!(state(&recovered), (0..10).map(body).collect::<Vec<_>>());
}

#[test]
fn a_damaged_only_snapshot_whose_segments_are_gone_refuses_the_start() {
    let disk = run(10, 1_000_000, false).disk;
    snapshot::write(&*disk, 8, &summary(8)).unwrap();
    disk.write(&snapshot::name(8), 40, &[0xFF]).unwrap();
    assert!(matches!(
        recover(&*disk),
        Err(Refusal::Snapshot(snapshot::Refusal::Missing {
            first_segment: 7
        }))
    ));
}

#[test]
fn an_older_snapshot_whose_later_segments_are_gone_refuses_the_start() {
    let disk = run(10, 1_000_000, false).disk;
    snapshot::write(&*disk, 2, &summary(2)).unwrap();
    disk.remove(&segment::name(4)).unwrap();
    assert!(matches!(
        recover(&*disk),
        Err(Refusal::Gap {
            segment: 7,
            expected: 4
        })
    ));
    disk.remove(&segment::name(1)).unwrap();
    assert!(matches!(
        recover(&*disk),
        Err(Refusal::Gap {
            segment: 7,
            expected: 3
        })
    ));
}
