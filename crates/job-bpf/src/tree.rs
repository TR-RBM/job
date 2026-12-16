use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::sys;

pub const BPF_FS: &str = "/sys/fs/bpf";

const BPF_FS_MAGIC: i64 = 0xcafe_4a11;
const CGROUP2_MAGIC: i64 = 0x6367_7270;

pub fn pins(program: &str, tree: &Path) -> PathBuf {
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
    Path::new(BPF_FS).join(program).join(name)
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

pub fn prepare(pins: &Path) -> io::Result<()> {
    let bpf = Path::new(BPF_FS);
    if sys::file_system(bpf)? != BPF_FS_MAGIC {
        sys::mount_bpf(bpf)?;
    }
    fs::create_dir_all(pins)?;
    fs::set_permissions(pins, fs::Permissions::from_mode(0o755))?;
    if let Some(parent) = pins.parent() {
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

pub fn remove(pins: &Path, names: &[&str]) -> io::Result<bool> {
    let mut found = false;
    for name in names {
        match fs::remove_file(pins.join(name)) {
            Ok(()) => found = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    match fs::remove_dir(pins) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(found),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pins_of_a_tree_lie_under_the_program_and_the_tree() {
        assert_eq!(
            pins("job-netcount", Path::new("/sys/fs/cgroup/job")),
            Path::new("/sys/fs/bpf/job-netcount/sys_fs_cgroup_job")
        );
    }

    #[test]
    fn a_name_in_the_bpf_file_system_holds_no_dot() {
        let name = pins("job-netcount", Path::new("/sys/fs/cgroup/user.slice/job"));
        assert!(!name.to_string_lossy().contains('.'));
    }

    #[test]
    fn a_path_outside_a_cgroup_file_system_has_no_level() {
        assert!(level(Path::new("/proc")).is_err());
    }
}
