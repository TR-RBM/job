use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub fn runtime(place: &Path, uid: u32, gid: u32) -> Result<(), String> {
    let fail = |error: std::io::Error| format!("{}: {error}", place.display());
    match std::fs::DirBuilder::new().mode(0o755).create(place) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(fail(error)),
    }
    let found = std::fs::symlink_metadata(place).map_err(fail)?;
    if !found.is_dir() {
        return Err(format!("{} is not a directory", place.display()));
    }
    owned(place, uid, gid, found.dev())?;
    std::fs::set_permissions(place, std::fs::Permissions::from_mode(0o755)).map_err(fail)
}

pub fn prepare(place: &Path, uid: u32, gid: u32) -> Result<(), String> {
    let fail = |error: std::io::Error| format!("{}: {error}", place.display());
    match std::fs::DirBuilder::new().mode(0o700).create(place) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(fail(error)),
    }
    let found = std::fs::symlink_metadata(place).map_err(fail)?;
    if !found.is_dir() {
        return Err(format!("{} is not a directory", place.display()));
    }
    owned(place, uid, gid, found.dev())
}

fn owned(place: &Path, uid: u32, gid: u32, device: u64) -> Result<(), String> {
    let fail = |error: std::io::Error| format!("{}: {error}", place.display());
    let found = std::fs::symlink_metadata(place).map_err(fail)?;
    if found.dev() != device {
        return Ok(());
    }
    if found.uid() != uid || found.gid() != gid {
        std::os::unix::fs::lchown(place, Some(uid), Some(gid)).map_err(fail)?;
    }
    if found.is_dir() {
        for entry in std::fs::read_dir(place).map_err(fail)? {
            owned(&entry.map_err(fail)?.path(), uid, gid, device)?;
        }
    }
    Ok(())
}

pub const PRIVATE: &str = "private";

pub fn private_place(declared: &Path) -> Option<PathBuf> {
    let name = declared.file_name()?;
    if name == PRIVATE {
        return None;
    }
    Some(declared.parent()?.join(PRIVATE).join(name))
}

fn a_directory(place: &Path, mode: u32) -> Result<std::fs::Metadata, String> {
    let fail = |error: std::io::Error| format!("{}: {error}", place.display());
    match std::fs::DirBuilder::new().mode(mode).create(place) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(fail(error)),
    }
    let found = std::fs::symlink_metadata(place).map_err(fail)?;
    if !found.is_dir() {
        return Err(format!("{} is not a directory", place.display()));
    }
    Ok(found)
}

pub fn prepare_private(declared: &Path, uid: u32, gid: u32) -> Result<PathBuf, String> {
    let fail = |place: &Path, error: std::io::Error| format!("{}: {error}", place.display());
    let real = private_place(declared)
        .ok_or_else(|| format!("{} names no state directory", declared.display()))?;
    let private = real.parent().unwrap_or(Path::new("/"));
    let owner = unsafe { libc::geteuid() };
    let found = a_directory(private, 0o700)?;
    if found.uid() != owner {
        return Err(format!(
            "{} belongs to uid {}, not to the service",
            private.display(),
            found.uid()
        ));
    }
    if found.mode() & 0o777 != 0o700 {
        std::fs::set_permissions(private, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| fail(private, error))?;
    }
    let moved = std::fs::symlink_metadata(&real).is_err()
        && std::fs::symlink_metadata(declared).is_ok_and(|old| old.is_dir())
        && std::fs::read_dir(declared).is_ok_and(|mut entries| entries.next().is_some());
    if moved {
        std::fs::rename(declared, &real).map_err(|error| fail(declared, error))?;
    }
    prepare(&real, uid, gid)?;
    let point = a_directory(declared, 0o755)?;
    if point.uid() != owner || point.gid() != unsafe { libc::getegid() } {
        std::os::unix::fs::lchown(declared, Some(owner), Some(unsafe { libc::getegid() }))
            .map_err(|error| fail(declared, error))?;
    }
    Ok(real)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_state_lies_under_a_private_parent_and_its_old_contents_move_there() {
        let base = std::env::temp_dir().join(format!("job-state-private-{}", std::process::id()));
        let declared = base.join("service");
        std::fs::create_dir_all(&declared).unwrap();
        std::fs::write(declared.join("kept"), "old").unwrap();
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        let real = prepare_private(&declared, uid, gid).unwrap();
        assert_eq!(real, base.join("private/service"));
        assert_eq!(std::fs::read_to_string(real.join("kept")).unwrap(), "old");
        assert!(std::fs::read_dir(&declared).unwrap().next().is_none());
        let parent = std::fs::metadata(base.join("private")).unwrap();
        assert_eq!(parent.mode() & 0o777, 0o700);
        std::fs::set_permissions(base.join("private"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        assert_eq!(prepare_private(&declared, uid, gid).unwrap(), real);
        let parent = std::fs::metadata(base.join("private")).unwrap();
        assert_eq!(parent.mode() & 0o777, 0o700);
        std::fs::remove_file(real.join("kept")).unwrap();
        std::fs::remove_dir(&real).unwrap();
        std::fs::remove_dir(base.join("private")).unwrap();
        std::fs::remove_dir(&declared).unwrap();
        assert!(prepare_private(&base.join("private"), uid, gid).is_err());
        std::os::unix::fs::symlink("/etc", base.join("private")).unwrap();
        assert!(prepare_private(&declared, uid, gid).is_err());
        std::fs::remove_file(base.join("private")).unwrap();
        std::fs::remove_dir(&declared).ok();
        std::fs::remove_dir(&base).unwrap();
    }

    #[test]
    fn a_state_directory_is_made_private_and_its_tree_owned() {
        let base = std::env::temp_dir().join(format!("job-state-{}", std::process::id()));
        let place = base.join("service");
        std::fs::create_dir_all(&base).unwrap();
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        prepare(&place, uid, gid).unwrap();
        std::fs::create_dir_all(place.join("deep")).unwrap();
        std::fs::write(place.join("deep/file"), "x").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", place.join("link")).unwrap();
        prepare(&place, uid, gid).unwrap();
        let mode = std::fs::metadata(&place).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);
        std::fs::remove_file(place.join("link")).unwrap();
        std::fs::write(base.join("plain"), "").unwrap();
        assert!(prepare(&base.join("plain"), uid, gid).is_err());
        std::fs::remove_file(place.join("deep/file")).unwrap();
        std::fs::remove_dir(place.join("deep")).unwrap();
        std::fs::remove_dir(&place).unwrap();
        std::fs::remove_file(base.join("plain")).unwrap();
        std::fs::remove_dir(&base).unwrap();
    }
}
