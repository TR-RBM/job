use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use job_bpf::{btf::Btf, ring::Ring, sys, tree};

pub mod program;

use program::{EVENTS, Event};

pub const BUFFER_BYTES: u32 = 1 << 20;

const PROGRAM: &str = "job-proctrace";
const REPORTS: &str = "reports";
const COUNTS: &str = "counts";
const LICENSE: &str = "Dual MIT/GPL";

pub fn pins(tree: &Path) -> PathBuf {
    tree::pins(PROGRAM, tree)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Started { by_pid: u32, by_start_ns: u64 },
    Runs,
    Ended { status: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub at_ns: u64,
    pub cgroup: u64,
    pub pid: u32,
    pub start_ns: u64,
    pub name: [u8; program::NAME_SIZE],
    pub step: Step,
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at + 4)
        .and_then(|part| part.try_into().ok())
        .map(u32::from_le_bytes)
}

fn double(bytes: &[u8], at: usize) -> Option<u64> {
    bytes
        .get(at..at + 8)
        .and_then(|part| part.try_into().ok())
        .map(u64::from_le_bytes)
}

impl Report {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let other = word(bytes, program::OTHER)?;
        let step = match word(bytes, program::KIND)? {
            1 => Step::Started {
                by_pid: other,
                by_start_ns: double(bytes, program::STARTER_START)?,
            },
            2 => Step::Runs,
            3 => Step::Ended { status: other },
            _ => return None,
        };
        Some(Self {
            at_ns: double(bytes, program::AT)?,
            cgroup: double(bytes, program::CGROUP)?,
            pid: word(bytes, program::PID)?,
            start_ns: double(bytes, program::START)?,
            name: bytes
                .get(program::NAME..program::NAME + program::NAME_SIZE)?
                .try_into()
                .ok()?,
            step,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub sent: u64,
    pub lost: u64,
}

fn counts_of(map: &sys::Map) -> io::Result<[u64; 4]> {
    Ok(sys::lookup(map, 0)?.unwrap_or_default())
}

pub fn counts(tree: &Path) -> io::Result<Counts> {
    let map = sys::open_map(&pins(&fs::canonicalize(tree)?).join(COUNTS), sys::READ_ONLY)?;
    let found = counts_of(&map)?;
    Ok(Counts {
        sent: found[program::SENT],
        lost: found[program::LOST],
    })
}

pub struct Reports {
    ring: Ring,
    counts: sys::Map,
    pinned: PathBuf,
    pin: u64,
}

impl Reports {
    pub fn open(tree: &Path) -> io::Result<Self> {
        let pins = pins(&fs::canonicalize(tree)?);
        let pinned = pins.join(COUNTS);
        let counts = sys::open_map(&pinned, sys::READ_ONLY)?;
        let pin = fs::metadata(&pinned)?.ino();
        let bytes = counts_of(&counts)?[program::RING_BYTES] as usize;
        let ring = Ring::open(sys::open(&pins.join(REPORTS), 0)?, bytes)?;
        Ok(Self {
            ring,
            counts,
            pinned,
            pin,
        })
    }

    pub fn pin(&self) -> u64 {
        self.pin
    }

    pub fn attached(&self) -> bool {
        fs::metadata(&self.pinned).is_ok_and(|found| found.ino() == self.pin)
    }

    pub fn wait(&self, milliseconds: i32) -> bool {
        self.ring.wait(milliseconds)
    }

    pub fn drain(&mut self, mut each: impl FnMut(Report)) -> usize {
        self.ring.drain(|bytes| {
            if let Some(report) = Report::parse(bytes) {
                each(report);
            }
        })
    }

    pub fn lost(&self) -> io::Result<u64> {
        Ok(counts_of(&self.counts)?[program::LOST])
    }
}

fn attach_into(tree: &Path, pins: &Path, owner: u32) -> io::Result<()> {
    let jobs = tree.join("jobs");
    let types = Btf::read()?;
    let (_, exit_arguments) = types.tracepoint(Event::Exit.tracepoint())?;
    let fields = program::Fields {
        tgid: types.offset("task_struct", "tgid")?,
        exit_code: types.offset("task_struct", "exit_code")?,
        comm: types.offset("task_struct", "comm")?,
        start: types.offset("task_struct", "start_boottime")?,
        group_leader: types.offset("task_struct", "group_leader")?,
        exit_says_group_dead: exit_arguments >= 2,
    };
    let counts = sys::create_map(8, 32, 16)?;
    sys::update(&counts, 0, [0, 0, u64::from(BUFFER_BYTES), 0])?;
    let ring = sys::create_ring(BUFFER_BYTES)?;
    let place = program::Place {
        ring: ring.as_raw_fd(),
        counts: counts.as_raw_fd(),
        jobs_level: tree::level(&jobs)?,
        jobs_id: fs::metadata(&jobs)?.ino(),
        tree_id: fs::metadata(tree)?.ino(),
    };
    for event in EVENTS {
        let (id, _) = types.tracepoint(event.tracepoint())?;
        let loaded = sys::load(
            &program::build(&place, &fields, event),
            &sys::Kind {
                program_type: sys::PROG_TYPE_TRACING,
                attach_type: sys::TRACE_RAW_TP,
                attach_type_id: id,
                license: LICENSE,
            },
        )?;
        sys::pin(
            &sys::attach_tracepoint(&loaded)?,
            &pins.join(event.tracepoint()),
        )?;
    }
    for (name, map) in [(REPORTS, ring.as_raw_fd()), (COUNTS, counts.as_raw_fd())] {
        let pin = pins.join(name);
        sys::pin(&map, &pin)?;
        std::os::unix::fs::chown(&pin, Some(owner), None)?;
    }
    Ok(())
}

pub fn attach(tree: &Path, owner: u32) -> io::Result<bool> {
    let tree = fs::canonicalize(tree)?;
    let pins = pins(&tree);
    if pins.join(COUNTS).exists() {
        return Ok(false);
    }
    tree::prepare(&pins)?;
    attach_into(&tree, &pins, owner).inspect_err(|_| {
        let _ = detach(&tree);
    })?;
    Ok(true)
}

pub fn detach(tree: &Path) -> io::Result<bool> {
    let mut names: Vec<&str> = EVENTS.iter().map(|event| event.tracepoint()).collect();
    names.extend([REPORTS, COUNTS]);
    tree::remove(&pins(&fs::canonicalize(tree)?), &names)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(kind: u32) -> Vec<u8> {
        let mut report = vec![0u8; program::REPORT_SIZE];
        report[program::AT..program::AT + 8].copy_from_slice(&11u64.to_le_bytes());
        report[program::CGROUP..program::CGROUP + 8].copy_from_slice(&22u64.to_le_bytes());
        report[program::KIND..program::KIND + 4].copy_from_slice(&kind.to_le_bytes());
        report[program::PID..program::PID + 4].copy_from_slice(&33u32.to_le_bytes());
        report[program::OTHER..program::OTHER + 4].copy_from_slice(&44u32.to_le_bytes());
        report[program::NAME..program::NAME + 2].copy_from_slice(b"sh");
        report[program::START..program::START + 8].copy_from_slice(&55u64.to_le_bytes());
        report[program::STARTER_START..program::STARTER_START + 8]
            .copy_from_slice(&66u64.to_le_bytes());
        report
    }

    #[test]
    fn a_report_is_read_back_field_by_field() {
        let found = Report::parse(&bytes(1));
        let mut name = [0u8; program::NAME_SIZE];
        name[..2].copy_from_slice(b"sh");
        assert_eq!(
            found,
            Some(Report {
                at_ns: 11,
                cgroup: 22,
                pid: 33,
                start_ns: 55,
                name,
                step: Step::Started {
                    by_pid: 44,
                    by_start_ns: 66
                },
            })
        );
        assert_eq!(
            Report::parse(&bytes(3)).map(|report| report.step),
            Some(Step::Ended { status: 44 })
        );
    }

    #[test]
    fn a_report_that_is_short_or_of_no_known_kind_is_none() {
        assert_eq!(Report::parse(&bytes(2)[..40]), None);
        assert_eq!(Report::parse(&bytes(9)), None);
    }
}
