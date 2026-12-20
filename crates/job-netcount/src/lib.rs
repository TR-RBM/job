use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use job_bpf::{sys, tree};

pub mod program;

use program::Direction;

pub const ENTRIES: u32 = 16384;

const PROGRAM: &str = "job-netcount";
const LICENSE: &str = "Apache-2.0";
const COUNTS: &str = "counts";
const DIRECTIONS: [Direction; 2] = [Direction::Received, Direction::Sent];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    pub received_bytes: u64,
    pub received_packets: u64,
    pub sent_bytes: u64,
    pub sent_packets: u64,
}

pub fn pins(tree: &Path) -> PathBuf {
    tree::pins(PROGRAM, tree)
}

pub struct Counts {
    map: sys::Map,
}

impl Counts {
    pub fn open(tree: &Path) -> io::Result<Self> {
        sys::open_map(&pins(&fs::canonicalize(tree)?).join(COUNTS), sys::READ_ONLY)
            .map(|map| Self { map })
    }

    pub fn of(&self, cgroup: &Path) -> io::Result<Traffic> {
        let id = fs::metadata(cgroup)?.ino();
        let value = sys::lookup(&self.map, id)?.unwrap_or_default();
        Ok(Traffic {
            received_bytes: value[0],
            received_packets: value[1],
            sent_bytes: value[2],
            sent_packets: value[3],
        })
    }
}

fn attach_into(jobs: &Path, pins: &Path, owner: u32) -> io::Result<()> {
    let job_level = tree::level(jobs)? + 1;
    let cgroup = OwnedFd::from(fs::File::open(jobs)?);
    let map = sys::create_map(program::KEY_SIZE, program::VALUE_SIZE, ENTRIES)?;
    for direction in DIRECTIONS {
        use std::os::fd::AsRawFd;
        let (program, _) = program::build(map.as_raw_fd(), job_level, direction);
        let loaded = sys::load(
            &program,
            &sys::Kind {
                program_type: sys::PROG_TYPE_CGROUP_SKB,
                attach_type: direction.attach_type(),
                attach_type_id: 0,
                license: LICENSE,
            },
        )?;
        let link = sys::link(&loaded, &cgroup, direction.attach_type())?;
        sys::pin(&link, &pins.join(direction.name()))?;
    }
    let counts = pins.join(COUNTS);
    sys::pin(&map, &counts)?;
    std::os::unix::fs::chown(&counts, Some(owner), None)
}

pub fn attach(tree: &Path, owner: u32) -> io::Result<bool> {
    let tree = fs::canonicalize(tree)?;
    let jobs = tree.join("jobs");
    let pins = pins(&tree);
    if pins.join(COUNTS).exists() {
        return Ok(false);
    }
    tree::prepare(&pins)?;
    attach_into(&jobs, &pins, owner).inspect_err(|_| {
        let _ = detach(&tree);
    })?;
    Ok(true)
}

pub fn detach(tree: &Path) -> io::Result<bool> {
    tree::remove(
        &pins(&fs::canonicalize(tree)?),
        &[Direction::Received.name(), Direction::Sent.name(), COUNTS],
    )
}
