use std::ffi::{CStr, CString};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd, RawFd};

pub fn status(fd: RawFd) -> io::Result<libc::stat> {
    let mut found = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: found is room for one stat, which the call fills; a descriptor that is not open only makes it fail.
    if unsafe { libc::fstat(fd, found.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstat returned 0, so it filled found.
    Ok(unsafe { found.assume_init() })
}

pub fn names(directory: OwnedFd) -> io::Result<Vec<CString>> {
    let raw = directory.into_raw_fd();
    // SAFETY: raw is an open descriptor this function owns, which the stream takes over once the call succeeds.
    let stream = unsafe { libc::fdopendir(raw) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: fdopendir failed, so raw is still owned here, and it is not used after this.
        unsafe { libc::close(raw) };
        return Err(error);
    }
    let mut names = Vec::new();
    loop {
        // SAFETY: stream is the open directory stream made above.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: readdir returned a pointer to its own entry, not null, valid until the next call on stream.
        let entry = unsafe { &*entry };
        // SAFETY: d_name is a NUL-terminated name inside the entry, copied before the next readdir.
        let name = unsafe { CStr::from_ptr(entry.d_name.as_ptr()) };
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
    // SAFETY: stream is the open directory stream made above, not used after this.
    unsafe { libc::closedir(stream) };
    Ok(names)
}

pub fn write(path: &CStr, bytes: &[u8]) -> io::Result<()> {
    let file = open(path, libc::O_WRONLY, 0)?;
    if write_to(std::os::fd::AsRawFd::as_raw_fd(&file), bytes)? == bytes.len() {
        Ok(())
    } else {
        Err(io::Error::from(io::ErrorKind::WriteZero))
    }
}

fn checked(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn pointer(text: Option<&CStr>) -> *const libc::c_char {
    text.map_or(std::ptr::null(), CStr::as_ptr)
}

pub fn mount(
    source: Option<&CStr>,
    target: &CStr,
    kind: Option<&CStr>,
    flags: libc::c_ulong,
    data: Option<&CStr>,
) -> io::Result<()> {
    // SAFETY: every pointer is null or a NUL-terminated string that lives until the call returns.
    checked(unsafe {
        libc::mount(
            pointer(source),
            target.as_ptr(),
            pointer(kind),
            flags,
            pointer(data).cast(),
        )
    })
}

pub fn unmount(target: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: target is a NUL-terminated string that lives until the call returns.
    checked(unsafe { libc::umount2(target.as_ptr(), flags) })
}

pub fn make_directory(path: &CStr, mode: libc::mode_t) -> io::Result<()> {
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    checked(unsafe { libc::mkdir(path.as_ptr(), mode) })
}

pub fn open(path: &CStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<OwnedFd> {
    open_at(libc::AT_FDCWD, path, flags, mode)
}

pub fn open_at(
    directory: RawFd,
    path: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> io::Result<OwnedFd> {
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    let fd = unsafe { libc::openat(directory, path.as_ptr(), flags | libc::O_CLOEXEC, mode) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: open returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn create(path: &CStr, mode: libc::mode_t) -> io::Result<()> {
    open(path, libc::O_WRONLY | libc::O_CREAT, mode).map(drop)
}

pub fn memory_file(name: &CStr, flags: libc::c_uint) -> io::Result<OwnedFd> {
    // SAFETY: name is a NUL-terminated string that lives until the call returns.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), flags | libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn write_to(fd: RawFd, bytes: &[u8]) -> io::Result<usize> {
    // SAFETY: bytes is a readable buffer of bytes.len() bytes that lives until the call returns.
    let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    usize::try_from(written).map_err(|_| io::Error::last_os_error())
}

pub fn read_from(fd: RawFd, bytes: &mut [u8]) -> io::Result<usize> {
    // SAFETY: bytes is a writable buffer of bytes.len() bytes that lives until the call returns.
    let read = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
    usize::try_from(read).map_err(|_| io::Error::last_os_error())
}

pub fn duplicate_onto(from: RawFd, to: RawFd) -> io::Result<()> {
    // SAFETY: dup2 takes two numbers and touches no memory; a bad descriptor is an error.
    if unsafe { libc::dup2(from, to) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn inherit(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl with F_SETFD takes numbers only and touches no memory.
    checked(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) })
}

pub fn pipe(flags: libc::c_int) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0; 2];
    // SAFETY: ends is room for the two descriptors pipe2 writes.
    checked(unsafe { libc::pipe2(ends.as_mut_ptr(), flags | libc::O_CLOEXEC) })?;
    let [read, write] = ends;
    // SAFETY: pipe2 returned 0, so read is a new descriptor that nothing else owns.
    let read = unsafe { OwnedFd::from_raw_fd(read) };
    // SAFETY: pipe2 returned 0, so write is a new descriptor that nothing else owns.
    let write = unsafe { OwnedFd::from_raw_fd(write) };
    Ok((read, write))
}

fn control(fd: RawFd, command: libc::c_int, argument: libc::c_int) -> io::Result<libc::c_int> {
    // SAFETY: every command passed here takes an int argument or none and touches no memory.
    let result = unsafe { libc::fcntl(fd, command, argument) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

pub fn is_open(fd: RawFd) -> bool {
    control(fd, libc::F_GETFD, 0).is_ok()
}

pub fn close_on_exec(fd: RawFd) -> io::Result<()> {
    let flags = control(fd, libc::F_GETFD, 0)?;
    control(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC).map(drop)
}

pub fn nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = control(fd, libc::F_GETFL, 0)?;
    control(fd, libc::F_SETFL, flags | libc::O_NONBLOCK).map(drop)
}

pub fn status_flags(fd: RawFd) -> io::Result<libc::c_int> {
    control(fd, libc::F_GETFL, 0)
}

pub fn seals(fd: RawFd) -> io::Result<libc::c_int> {
    control(fd, libc::F_GET_SEALS, 0)
}

pub fn add_seals(fd: RawFd, seals: libc::c_int) -> io::Result<()> {
    control(fd, libc::F_ADD_SEALS, seals).map(drop)
}

pub fn pipe_size(fd: RawFd) -> io::Result<usize> {
    control(fd, libc::F_GETPIPE_SZ, 0)
        .and_then(|size| usize::try_from(size).map_err(io::Error::other))
}

pub fn duplicate_above(fd: RawFd, floor: RawFd) -> io::Result<OwnedFd> {
    let copy = control(fd, libc::F_DUPFD_CLOEXEC, floor)?;
    // SAFETY: F_DUPFD_CLOEXEC returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

pub fn lock(fd: RawFd, operation: libc::c_int) -> io::Result<()> {
    // SAFETY: flock takes numbers only and touches no memory.
    checked(unsafe { libc::flock(fd, operation) })
}

pub fn accessible(path: &CStr, mode: libc::c_int) -> bool {
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    unsafe { libc::access(path.as_ptr(), mode) == 0 }
}

pub fn is_btrfs(fd: RawFd) -> io::Result<bool> {
    let mut found = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: found is room for one statfs, which the call fills; a descriptor that is not open only makes it fail.
    checked(unsafe { libc::fstatfs(fd, found.as_mut_ptr()) })?;
    // SAFETY: fstatfs returned 0, so it filled found.
    Ok(unsafe { found.assume_init() }.f_type == libc::BTRFS_SUPER_MAGIC)
}

/// The bytes this process can still write to the file system of this file. Root may use the blocks
/// that some file systems keep back for it; btrfs keeps none, and its other figure counts space that
/// data cannot use.
///
pub fn free(fd: RawFd) -> io::Result<u64> {
    let mut found = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: found is room for one statvfs, which the call fills; a descriptor that is not open only makes it fail.
    checked(unsafe { libc::fstatvfs(fd, found.as_mut_ptr()) })?;
    // SAFETY: fstatvfs returned 0, so it filled found.
    let found = unsafe { found.assume_init() };
    // SAFETY: geteuid takes nothing and cannot fail.
    let all = unsafe { libc::geteuid() } == 0 && !is_btrfs(fd)?;
    let blocks = if all { found.f_bfree } else { found.f_bavail };
    Ok(blocks.saturating_mul(found.f_frsize))
}

#[repr(C)]
struct SubvolumeName {
    fd: i64,
    name: [u8; 4088],
}

const SUBVOLUME_CREATE: libc::Ioctl = libc::_IOW::<SubvolumeName>(0x94, 14);

/// Makes an empty btrfs subvolume in this directory. Any user may who may make a directory there.
///
pub fn make_subvolume(directory: RawFd, name: &str) -> io::Result<()> {
    let mut asked = SubvolumeName {
        fd: 0,
        name: [0; 4088],
    };
    if name.is_empty() || name.contains(['/', '\0']) || name.len() >= asked.name.len() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    asked.name[..name.len()].copy_from_slice(name.as_bytes());
    // SAFETY: asked is a btrfs_ioctl_vol_args with a NUL-terminated name, which the call only reads.
    checked(unsafe { libc::ioctl(directory, SUBVOLUME_CREATE, &raw const asked) })
}

pub fn allocate(fd: RawFd, size: u64) -> io::Result<()> {
    let size =
        libc::off_t::try_from(size).map_err(|_| io::Error::from_raw_os_error(libc::EFBIG))?;
    // SAFETY: fallocate takes numbers and touches no memory of this program.
    checked(unsafe { libc::fallocate(fd, 0, 0, size) })
}

pub fn sync_filesystem(fd: RawFd) -> io::Result<()> {
    // SAFETY: syncfs takes a descriptor and touches no memory.
    checked(unsafe { libc::syncfs(fd) })
}

pub fn change_directory(path: &CStr) -> io::Result<()> {
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    checked(unsafe { libc::chdir(path.as_ptr()) })
}

pub fn pivot_root(new: &CStr, old: &CStr) -> io::Result<()> {
    // SAFETY: new and old are NUL-terminated strings that live until the call returns.
    let result = unsafe { libc::syscall(libc::SYS_pivot_root, new.as_ptr(), old.as_ptr()) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn an_opened_file_is_closed_on_exec_until_it_is_inherited_and_duplicated() {
        let file = open(c"/dev/null", libc::O_RDONLY, 0).unwrap();
        let flags = |fd| {
            // SAFETY: fcntl with F_GETFD takes numbers only and touches no memory.
            unsafe { libc::fcntl(fd, libc::F_GETFD) }
        };
        assert_eq!(flags(file.as_raw_fd()), libc::FD_CLOEXEC);
        inherit(file.as_raw_fd()).unwrap();
        assert_eq!(flags(file.as_raw_fd()), 0);
        let spare = memory_file(c"job-sys", libc::MFD_ALLOW_SEALING).unwrap();
        add_seals(spare.as_raw_fd(), libc::F_SEAL_GROW).unwrap();
        assert_eq!(seals(spare.as_raw_fd()).unwrap(), libc::F_SEAL_GROW);
        duplicate_onto(file.as_raw_fd(), spare.as_raw_fd()).unwrap();
        assert_eq!(flags(spare.as_raw_fd()), 0);
        assert!(duplicate_onto(-1, spare.as_raw_fd()).is_err());
        assert!(open(c"/nonexistent/job-sys", libc::O_RDONLY, 0).is_err());
        let root = open(c"/proc/self", libc::O_PATH | libc::O_DIRECTORY, 0).unwrap();
        assert!(open_at(root.as_raw_fd(), c"status", libc::O_RDONLY, 0).is_ok());
        assert!(open_at(root.as_raw_fd(), c"no-such-entry", libc::O_RDONLY, 0).is_err());
    }

    #[test]
    fn a_pipe_is_closed_on_exec_and_can_be_made_nonblocking_sealed_never() {
        let (read, write) = pipe(0).unwrap();
        assert!(is_open(read.as_raw_fd()));
        assert_eq!(
            status_flags(read.as_raw_fd()).unwrap() & libc::O_NONBLOCK,
            0
        );
        nonblocking(read.as_raw_fd()).unwrap();
        assert_ne!(
            status_flags(read.as_raw_fd()).unwrap() & libc::O_NONBLOCK,
            0
        );
        assert!(pipe_size(write.as_raw_fd()).unwrap() > 0);
        assert_eq!(write_to(write.as_raw_fd(), b"ab").unwrap(), 2);
        let mut got = [0u8; 4];
        assert_eq!(read_from(read.as_raw_fd(), &mut got).unwrap(), 2);
        assert_eq!(&got[..2], b"ab");
        assert_eq!(
            read_from(read.as_raw_fd(), &mut got)
                .map_err(|error| error.kind())
                .err(),
            Some(io::ErrorKind::WouldBlock)
        );
        assert!(seals(read.as_raw_fd()).is_err());
        let copy = duplicate_above(write.as_raw_fd(), 100).unwrap();
        assert!(copy.as_raw_fd() >= 100);
        inherit(copy.as_raw_fd()).unwrap();
        close_on_exec(copy.as_raw_fd()).unwrap();
        assert!(!is_open(-1));
        sync_filesystem(read.as_raw_fd()).unwrap();
        assert!(sync_filesystem(-1).is_err());
        assert!(accessible(c"/proc/self/exe", libc::R_OK));
        assert!(!accessible(c"/nonexistent/job-sys", libc::F_OK));
    }

    #[test]
    fn a_second_exclusive_lock_on_the_same_file_is_refused() {
        let first = open(c"/proc/self/exe", libc::O_RDONLY, 0).unwrap();
        let second = open(c"/proc/self/exe", libc::O_RDONLY, 0).unwrap();
        lock(first.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let refused = lock(second.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB);
        assert_eq!(
            refused.map_err(|error| error.raw_os_error()).err(),
            Some(Some(libc::EWOULDBLOCK))
        );
        lock(first.as_raw_fd(), libc::LOCK_UN).unwrap();
        lock(second.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB).unwrap();
    }

    #[test]
    fn the_status_of_an_open_file_is_read_and_a_closed_one_is_an_error() {
        let file = std::fs::File::open("/dev/null").unwrap();
        let found = status(file.as_raw_fd()).unwrap();
        assert_eq!(found.st_mode & libc::S_IFMT, libc::S_IFCHR);
        assert_eq!(
            status(-1).map_err(|error| error.raw_os_error()).err(),
            Some(Some(libc::EBADF))
        );
    }

    #[test]
    fn bytes_are_written_to_a_file_that_exists_and_a_missing_one_is_an_error() {
        let place = std::env::temp_dir().join(format!("job-sys-write-{}", std::process::id()));
        std::fs::write(&place, b"old").unwrap();
        let name = CString::new(place.as_os_str().as_encoded_bytes()).unwrap();
        write(&name, b"new").unwrap();
        let text = std::fs::read(&place).unwrap();
        std::fs::remove_file(&place).unwrap();
        assert_eq!(text, b"new");
        assert_eq!(
            write(&name, b"x")
                .map_err(|error| error.raw_os_error())
                .err(),
            Some(Some(libc::ENOENT))
        );
    }

    #[test]
    fn a_directory_and_a_file_are_made_where_they_are_missing() {
        let place = std::env::temp_dir().join(format!("job-sys-make-{}", std::process::id()));
        let directory = CString::new(place.as_os_str().as_encoded_bytes()).unwrap();
        let file = CString::new(place.join("file").as_os_str().as_encoded_bytes()).unwrap();
        make_directory(&directory, 0o755).unwrap();
        let again = make_directory(&directory, 0o755).map_err(|error| error.raw_os_error());
        create(&file, 0o644).unwrap();
        let made = place.join("file").is_file();
        std::fs::remove_dir_all(&place).unwrap();
        assert_eq!(again, Err(Some(libc::EEXIST)));
        assert!(made);
    }

    #[test]
    fn a_mount_on_a_missing_target_is_an_error() {
        let refused = mount(None, c"/nonexistent/job-sys", None, libc::MS_BIND, None);
        assert!(refused.is_err());
        assert!(unmount(c"/nonexistent/job-sys", 0).is_err());
    }

    #[test]
    fn the_names_in_a_directory_are_listed_without_the_dots() {
        let place = std::env::temp_dir().join(format!("job-sys-names-{}", std::process::id()));
        std::fs::create_dir_all(place.join("inner")).unwrap();
        std::fs::write(place.join("file"), b"").unwrap();
        let mut found = names(std::fs::File::open(&place).unwrap().into()).unwrap();
        found.sort();
        std::fs::remove_dir_all(&place).unwrap();
        assert_eq!(found, [c"file".to_owned(), c"inner".to_owned()]);
    }
}
