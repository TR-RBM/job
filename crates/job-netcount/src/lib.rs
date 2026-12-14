use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub mod program;
mod sys;

use program::Direction;

pub const BPF_FS: &str = "/sys/fs/bpf";
pub const ENTRIES: u32 = 16384;

const BPF_FS_MAGIC: i64 = 0xcafe_4a11;
const CGROUP2_MAGIC: i64 = 0x6367_7270;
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
    let name: String = tree
        .to_string_lossy()
        .trim_matches('/')
        .chars()
        .map(|letter| {
            if letter.is_ascii_alphanumeric() {
                letter
            } else {
                '_'
            }
        })
        .collect();
    Path::new(BPF_FS).join("job-netcount").join(name)
}

pub struct Counts {
    map: OwnedFd,
}

impl Counts {
    pub fn open(tree: &Path) -> io::Result<Self> {
        sys::open_read_only(&pins(&fs::canonicalize(tree)?).join(COUNTS)).map(|map| Self { map })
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

pub fn level(cgroup: &Path) -> io::Result<u32> {
    let mut depth = 0;
    let mut at = cgroup;
    loop {
        if sys::file_system(at)? != CGROUP2_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not in a cgroup v2 file system", at.display()),
            ));
        }
        let device = fs::metadata(at)?.dev();
        match at.parent() {
            Some(parent) if fs::metadata(parent)?.dev() == device => {
                depth += 1;
                at = parent;
            }
            _ => return Ok(depth),
        }
    }
}

fn attach_into(jobs: &Path, pins: &Path, owner: u32) -> io::Result<()> {
    let job_level = level(jobs)? + 1;
    let cgroup = OwnedFd::from(fs::File::open(jobs)?);
    let map = sys::create_map(ENTRIES)?;
    for direction in DIRECTIONS {
        use std::os::fd::AsRawFd;
        let (program, _) = program::build(map.as_raw_fd(), job_level, direction);
        let loaded = sys::load(&program, direction)?;
        let link = sys::link(&loaded, &cgroup, direction)?;
        sys::pin(&link, &pins.join(direction.name()))?;
    }
    let counts = pins.join(COUNTS);
    sys::pin(&map, &counts)?;
    std::os::unix::fs::chown(&counts, Some(owner), None)
}

pub fn attach(tree: &Path, owner: u32) -> io::Result<bool> {
    let tree = fs::canonicalize(tree)?;
    let jobs = tree.join("jobs");
    let bpf = Path::new(BPF_FS);
    if sys::file_system(bpf)? != BPF_FS_MAGIC {
        sys::mount_bpf(bpf)?;
    }
    let pins = pins(&tree);
    if pins.join(COUNTS).exists() {
        return Ok(false);
    }
    fs::create_dir_all(&pins)?;
    fs::set_permissions(&pins, fs::Permissions::from_mode(0o755))?;
    if let Some(parent) = pins.parent() {
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
    }
    attach_into(&jobs, &pins, owner).inspect_err(|_| {
        let _ = detach(&tree);
    })?;
    Ok(true)
}

pub fn detach(tree: &Path) -> io::Result<bool> {
    let pins = pins(&fs::canonicalize(tree)?);
    let mut found = false;
    for name in [Direction::Received.name(), Direction::Sent.name(), COUNTS] {
        match fs::remove_file(pins.join(name)) {
            Ok(()) => found = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    match fs::remove_dir(&pins) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(found),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pins_of_a_tree_lie_under_its_own_name() {
        assert_eq!(
            pins(Path::new("/sys/fs/cgroup/job")),
            Path::new("/sys/fs/bpf/job-netcount/sys_fs_cgroup_job")
        );
    }

    #[test]
    fn a_name_in_the_bpf_file_system_holds_no_dot() {
        let name = pins(Path::new("/sys/fs/cgroup/user.slice/job"));
        assert!(!name.to_string_lossy().contains('.'));
    }

    #[test]
    fn a_path_outside_a_cgroup_file_system_has_no_level() {
        assert!(level(Path::new("/proc")).is_err());
    }
}
