use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Mutex;

const SECTOR: u64 = 512;
const CHUNK: usize = 1 << 20;

pub trait Disk {
    fn create(&self, name: &str) -> io::Result<()>;
    fn write(&self, name: &str, offset: u64, bytes: &[u8]) -> io::Result<()>;
    fn sync(&self, name: &str) -> io::Result<()>;
    fn sync_directory(&self) -> io::Result<()>;
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    fn remove(&self, name: &str) -> io::Result<()>;
    fn read(&self, name: &str) -> io::Result<Vec<u8>>;
    fn read_at(&self, name: &str, offset: u64, length: usize) -> io::Result<Vec<u8>>;
    fn list(&self) -> io::Result<Vec<String>>;

    /// Extends a file with zeros to this size, on space that later writes to it can use.
    ///
    fn fill(&self, name: &str, from: u64, size: u64) -> io::Result<()> {
        let zeros = vec![0u8; CHUNK];
        let mut at = from;
        while at < size {
            let length = (size - at).min(CHUNK as u64) as usize;
            self.write(name, at, &zeros[..length])?;
            at += length as u64;
        }
        Ok(())
    }
}

impl<D: Disk> Disk for std::sync::Arc<D> {
    fn fill(&self, name: &str, from: u64, size: u64) -> io::Result<()> {
        (**self).fill(name, from, size)
    }
    fn create(&self, name: &str) -> io::Result<()> {
        (**self).create(name)
    }
    fn write(&self, name: &str, offset: u64, bytes: &[u8]) -> io::Result<()> {
        (**self).write(name, offset, bytes)
    }
    fn sync(&self, name: &str) -> io::Result<()> {
        (**self).sync(name)
    }
    fn sync_directory(&self) -> io::Result<()> {
        (**self).sync_directory()
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        (**self).rename(from, to)
    }
    fn remove(&self, name: &str) -> io::Result<()> {
        (**self).remove(name)
    }
    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        (**self).read(name)
    }
    fn read_at(&self, name: &str, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        (**self).read_at(name, offset, length)
    }
    fn list(&self) -> io::Result<Vec<String>> {
        (**self).list()
    }
}

/// Whether the error is about this moment and not about the file.
///
pub fn transient(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::EINTR)
    ) || matches!(
        error.kind(),
        io::ErrorKind::OutOfMemory | io::ErrorKind::Interrupted
    )
}

/// Writes a file under its unfinished name and renames it, without the sync of the directory.
///
pub fn finished(
    disk: &impl Disk,
    unfinished: &str,
    name: &str,
    fill: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    match disk.remove(unfinished) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let done = disk
        .create(unfinished)
        .and_then(|()| fill())
        .and_then(|()| disk.sync(unfinished))
        .and_then(|()| disk.rename(unfinished, name));
    if done.is_err() {
        let _ = disk.remove(unfinished);
    }
    done
}

pub fn full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

fn refused(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, text.to_owned())
}

fn plain(name: &str) -> io::Result<CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(refused(
            "a file of the state log is named by one path component",
        ));
    }
    CString::new(name).map_err(|_| refused("a NUL byte in a file name of the state log"))
}

pub fn ours(mode: u32, owner: u32, links: u64, uid: u32) -> bool {
    mode & libc::S_IFMT == libc::S_IFREG && owner == uid && links == 1
}

pub struct Directory {
    fd: OwnedFd,
    uid: u32,
}

impl Directory {
    pub fn open(path: &Path) -> io::Result<Directory> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: path is a NUL-terminated CString that lives until the call returns.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: open returned fd as a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let own = job_sys::ids::euid();
        let uid = if own == 0 {
            job_sys::fs::status(fd.as_raw_fd())?.st_uid
        } else {
            own
        };
        Ok(Directory { fd, uid })
    }

    fn beneath(&self, name: &CString, flags: libc::c_int, mode: u32) -> io::Result<File> {
        // SAFETY: open_how holds only numbers, for which all zero bytes are a valid value.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = (flags | libc::O_CLOEXEC | libc::O_NOCTTY) as u64;
        how.mode = u64::from(mode);
        how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;
        // SAFETY: name is a NUL-terminated CString and how an open_how of the size passed, both living until the call returns.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                self.fd.as_raw_fd(),
                name.as_ptr(),
                &how as *const libc::open_how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat2 returned fd as a new descriptor that nothing else owns.
        Ok(unsafe { File::from_raw_fd(fd as i32) })
    }

    fn file(&self, name: &str, flags: libc::c_int, mode: u32) -> io::Result<File> {
        let file = self.beneath(&plain(name)?, flags | libc::O_NOFOLLOW, mode)?;
        let status = job_sys::fs::status(file.as_raw_fd())?;
        if !ours(status.st_mode, status.st_uid, status.st_nlink, self.uid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{name} is not a regular file of the service with one name; the state log does not use it"
                ),
            ));
        }
        Ok(file)
    }

    fn itself(&self) -> io::Result<File> {
        self.beneath(&CString::from(c"."), libc::O_RDONLY | libc::O_DIRECTORY, 0)
    }
}

impl Disk for Directory {
    /// btrfs writes changed data to a new place, so on a full disk not even a file of zeros can be
    /// overwritten. Space that was allocated and never written is used in place.
    fn fill(&self, name: &str, from: u64, size: u64) -> io::Result<()> {
        let file = self.file(name, libc::O_WRONLY, 0)?;
        if job_sys::fs::is_btrfs(file.as_raw_fd())? {
            return job_sys::fs::allocate(file.as_raw_fd(), size);
        }
        if job_sys::fs::free(file.as_raw_fd())? < size.saturating_sub(from) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let zeros = vec![0u8; CHUNK];
        let mut at = from;
        while at < size {
            let length = (size - at).min(CHUNK as u64) as usize;
            file.write_all_at(&zeros[..length], at)?;
            at += length as u64;
        }
        Ok(())
    }

    fn create(&self, name: &str) -> io::Result<()> {
        self.file(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)
            .map(drop)
    }

    fn write(&self, name: &str, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.file(name, libc::O_WRONLY, 0)?
            .write_all_at(bytes, offset)
    }

    fn sync(&self, name: &str) -> io::Result<()> {
        if crate::pacing::deferred() {
            return Ok(());
        }
        crate::pacing::data(&self.file(name, libc::O_WRONLY, 0)?)
    }

    fn sync_directory(&self) -> io::Result<()> {
        if crate::pacing::deferred() {
            return Ok(());
        }
        crate::pacing::file(&self.itself()?)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (from, to) = (plain(from)?, plain(to)?);
        let fd = self.fd.as_raw_fd();
        // SAFETY: from and to are NUL-terminated CStrings that live until the call returns.
        let done = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                fd,
                from.as_ptr(),
                fd,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if done < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        let name = plain(name)?;
        // SAFETY: name is a NUL-terminated CString that lives until the call returns.
        if unsafe { libc::unlinkat(self.fd.as_raw_fd(), name.as_ptr(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.file(name, libc::O_RDONLY, 0)?
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn read_at(&self, name: &str, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        let file = self.file(name, libc::O_RDONLY, 0)?;
        let mut bytes = vec![0u8; length];
        let mut filled = 0;
        while filled < length {
            match file.read_at(&mut bytes[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        bytes.truncate(filled);
        Ok(bytes)
    }

    fn list(&self) -> io::Result<Vec<String>> {
        let mut names: Vec<String> = job_sys::fs::names(OwnedFd::from(self.itself()?))?
            .into_iter()
            .filter_map(|name| name.into_string().ok())
            .collect();
        names.sort();
        Ok(names)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crash {
    Unsynced,
    Prefix,
    Subset,
    Entries,
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn up_to(&mut self, most: u64) -> u64 {
        self.next() % (most + 1)
    }
}

struct Pending {
    file: u64,
    offset: u64,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct State {
    synced: BTreeMap<u64, Vec<u8>>,
    pending: Vec<Pending>,
    names: BTreeMap<String, u64>,
    durable: BTreeMap<String, u64>,
    files: u64,
}

fn placed(content: &mut Vec<u8>, offset: u64, bytes: &[u8]) {
    let start = offset as usize;
    if content.len() < start + bytes.len() {
        content.resize(start + bytes.len(), 0);
    }
    content[start..start + bytes.len()].copy_from_slice(bytes);
}

impl State {
    fn file(&self, name: &str) -> io::Result<u64> {
        self.names
            .get(name)
            .copied()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn content(&self, file: u64) -> Vec<u8> {
        let mut content = self.synced.get(&file).cloned().unwrap_or_default();
        for write in self.pending.iter().filter(|write| write.file == file) {
            placed(&mut content, write.offset, &write.bytes);
        }
        content
    }
}

#[derive(Default)]
pub struct Simulated(Mutex<State>);

impl Simulated {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn crash(&self, mode: Crash, seed: u64) -> Simulated {
        let state = self.state();
        let mut random = Random(seed | 1);
        let names = match mode {
            Crash::Entries => &state.names,
            _ => &state.durable,
        };
        let mut synced: BTreeMap<u64, Vec<u8>> = names
            .values()
            .map(|file| (*file, state.synced.get(file).cloned().unwrap_or_default()))
            .collect();
        let kept = match mode {
            Crash::Unsynced | Crash::Entries => 0,
            Crash::Prefix => random.up_to(state.pending.len() as u64) as usize,
            Crash::Subset => state.pending.len(),
        };
        for (at, write) in state.pending.iter().take(kept).enumerate() {
            let Some(content) = synced.get_mut(&write.file) else {
                continue;
            };
            let mut bytes = write.bytes.as_slice();
            if mode == Crash::Subset && random.up_to(1) == 0 {
                continue;
            }
            if mode == Crash::Prefix && at + 1 == kept {
                let end = write.offset + bytes.len() as u64;
                let first = write.offset.div_ceil(SECTOR);
                let last = end / SECTOR;
                let cut = if last < first {
                    write.offset
                } else {
                    (first + random.up_to(last - first)) * SECTOR
                };
                bytes = &bytes[..(cut - write.offset) as usize];
            }
            placed(content, write.offset, bytes);
        }
        Simulated(Mutex::new(State {
            synced,
            pending: Vec::new(),
            names: names.clone(),
            durable: names.clone(),
            files: state.files,
        }))
    }
}

impl Disk for Simulated {
    fn create(&self, name: &str) -> io::Result<()> {
        plain(name)?;
        let mut state = self.state();
        if state.names.contains_key(name) {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        state.files += 1;
        let file = state.files;
        state.names.insert(name.to_owned(), file);
        Ok(())
    }

    fn write(&self, name: &str, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let mut state = self.state();
        let file = state.file(name)?;
        state.pending.push(Pending {
            file,
            offset,
            bytes: bytes.to_vec(),
        });
        Ok(())
    }

    fn sync(&self, name: &str) -> io::Result<()> {
        let mut state = self.state();
        let file = state.file(name)?;
        let content = state.content(file);
        state.synced.insert(file, content);
        state.pending.retain(|write| write.file != file);
        Ok(())
    }

    fn sync_directory(&self) -> io::Result<()> {
        let mut state = self.state();
        state.durable = state.names.clone();
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        plain(to)?;
        let mut state = self.state();
        if state.names.contains_key(to) {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        let file = state.file(from)?;
        state.names.remove(from);
        state.names.insert(to.to_owned(), file);
        Ok(())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        let mut state = self.state();
        state.file(name)?;
        state.names.remove(name);
        Ok(())
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        let state = self.state();
        Ok(state.content(state.file(name)?))
    }

    fn read_at(&self, name: &str, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        let content = self.read(name)?;
        let start = (offset as usize).min(content.len());
        let end = start.saturating_add(length).min(content.len());
        Ok(content[start..end].to_vec())
    }

    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self.state().names.keys().cloned().collect())
    }
}

pub struct Frozen<D> {
    under: D,
    over: Mutex<BTreeMap<String, Option<Vec<u8>>>>,
}

impl<D: Disk> Frozen<D> {
    pub fn over(under: D) -> Frozen<D> {
        Frozen {
            under,
            over: Mutex::new(BTreeMap::new()),
        }
    }

    fn changes(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Option<Vec<u8>>>> {
        self.over
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn content(&self, name: &str) -> io::Result<Vec<u8>> {
        match self.changes().get(name) {
            Some(Some(content)) => Ok(content.clone()),
            Some(None) => Err(io::Error::from(io::ErrorKind::NotFound)),
            None => self.under.read(name),
        }
    }
}

impl<D: Disk> Disk for Frozen<D> {
    fn create(&self, name: &str) -> io::Result<()> {
        plain(name)?;
        self.changes().insert(name.to_owned(), Some(Vec::new()));
        Ok(())
    }

    fn write(&self, name: &str, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let mut content = self.content(name)?;
        let start = usize::try_from(offset).map_err(|_| refused("an offset too large"))?;
        let end = start
            .checked_add(bytes.len())
            .ok_or_else(|| refused("a write too large"))?;
        if content.len() < end {
            content.resize(end, 0);
        }
        content[start..end].copy_from_slice(bytes);
        self.changes().insert(name.to_owned(), Some(content));
        Ok(())
    }

    fn sync(&self, name: &str) -> io::Result<()> {
        self.content(name).map(|_| ())
    }

    fn sync_directory(&self) -> io::Result<()> {
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        plain(to)?;
        let content = self.content(from)?;
        let mut changes = self.changes();
        changes.insert(from.to_owned(), None);
        changes.insert(to.to_owned(), Some(content));
        Ok(())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.content(name)?;
        self.changes().insert(name.to_owned(), None);
        Ok(())
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.content(name)
    }

    fn read_at(&self, name: &str, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        match self.changes().get(name) {
            Some(Some(content)) => {
                let start = usize::try_from(offset)
                    .unwrap_or(usize::MAX)
                    .min(content.len());
                let end = start.saturating_add(length).min(content.len());
                return Ok(content[start..end].to_vec());
            }
            Some(None) => return Err(io::Error::from(io::ErrorKind::NotFound)),
            None => {}
        }
        self.under.read_at(name, offset, length)
    }

    fn list(&self) -> io::Result<Vec<String>> {
        let mut names: std::collections::BTreeSet<String> =
            self.under.list()?.into_iter().collect();
        for (name, change) in self.changes().iter() {
            match change {
                Some(_) => names.insert(name.clone()),
                None => names.remove(name),
            };
        }
        Ok(names.into_iter().collect())
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    pub struct Limited {
        pub disk: Arc<Simulated>,
        pub left: AtomicU32,
        pub syncs_only: bool,
        pub gate: Mutex<()>,
    }

    impl Limited {
        pub fn new(disk: &Arc<Simulated>, left: u32, syncs_only: bool) -> Limited {
            Limited {
                disk: Arc::clone(disk),
                left: AtomicU32::new(left),
                syncs_only,
                gate: Mutex::new(()),
            }
        }

        fn step(&self, sync: bool) -> io::Result<()> {
            drop(
                self.gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            if self.syncs_only && !sync {
                return Ok(());
            }
            self.left
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                    left.checked_sub(1)
                })
                .map(drop)
                .map_err(|_| io::Error::other("stopped"))
        }
    }

    impl Disk for Limited {
        fn create(&self, name: &str) -> io::Result<()> {
            self.step(false).and_then(|()| self.disk.create(name))
        }
        fn write(&self, name: &str, offset: u64, bytes: &[u8]) -> io::Result<()> {
            self.step(false)
                .and_then(|()| self.disk.write(name, offset, bytes))
        }
        fn sync(&self, name: &str) -> io::Result<()> {
            self.step(true).and_then(|()| self.disk.sync(name))
        }
        fn sync_directory(&self) -> io::Result<()> {
            self.step(true).and_then(|()| self.disk.sync_directory())
        }
        fn rename(&self, from: &str, to: &str) -> io::Result<()> {
            self.step(false).and_then(|()| self.disk.rename(from, to))
        }
        fn remove(&self, name: &str) -> io::Result<()> {
            self.step(false).and_then(|()| self.disk.remove(name))
        }
        fn read(&self, name: &str) -> io::Result<Vec<u8>> {
            self.disk.read(name)
        }
        fn read_at(&self, name: &str, offset: u64, length: usize) -> io::Result<Vec<u8>> {
            self.disk.read_at(name, offset, length)
        }
        fn list(&self) -> io::Result<Vec<String>> {
            self.disk.list()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsynced_directory_changes_can_also_survive_a_crash() {
        let disk = Simulated::default();
        written(&disk);
        disk.sync("a").unwrap();
        let after = disk.crash(Crash::Entries, 1);
        assert_eq!(after.read("a").unwrap(), vec![1u8; 2048]);
        assert_eq!(after.read_at("a", 2040, 100).unwrap(), vec![1u8; 8]);
    }

    fn written(disk: &Simulated) {
        disk.create("a").unwrap();
        disk.write("a", 0, &[1u8; 2048]).unwrap();
    }

    #[test]
    fn a_file_is_gone_after_a_crash_until_its_directory_is_synced() {
        let disk = Simulated::default();
        written(&disk);
        disk.sync("a").unwrap();
        assert!(disk.crash(Crash::Unsynced, 1).list().unwrap().is_empty());
        disk.sync_directory().unwrap();
        let after = disk.crash(Crash::Unsynced, 1);
        assert_eq!(after.read("a").unwrap(), vec![1u8; 2048]);
    }

    #[test]
    fn unsynced_bytes_are_gone_after_a_crash_that_drops_them() {
        let disk = Simulated::default();
        written(&disk);
        disk.sync_directory().unwrap();
        assert_eq!(disk.read("a").unwrap().len(), 2048);
        assert!(disk.crash(Crash::Unsynced, 1).read("a").unwrap().is_empty());
    }

    #[test]
    fn a_torn_write_ends_at_a_sector_boundary() {
        for seed in 1..200 {
            let disk = Simulated::default();
            written(&disk);
            disk.sync_directory().unwrap();
            let length = disk.crash(Crash::Prefix, seed).read("a").unwrap().len();
            assert!(length % 512 == 0 && length <= 2048, "seed {seed}: {length}");
        }
    }

    #[test]
    fn a_later_write_can_survive_without_an_earlier_one() {
        let reordered = (1..200).any(|seed| {
            let disk = Simulated::default();
            disk.create("a").unwrap();
            disk.sync_directory().unwrap();
            disk.write("a", 0, &[1u8; 512]).unwrap();
            disk.write("a", 512, &[2u8; 512]).unwrap();
            let after = disk.crash(Crash::Subset, seed).read("a").unwrap();
            after.len() == 1024 && after[..512] == [0u8; 512] && after[512..] == [2u8; 512]
        });
        assert!(reordered);
    }

    #[test]
    fn a_rename_and_a_removal_last_only_from_the_directory_sync() {
        let disk = Simulated::default();
        written(&disk);
        disk.sync("a").unwrap();
        disk.sync_directory().unwrap();
        disk.rename("a", "b").unwrap();
        assert_eq!(disk.crash(Crash::Unsynced, 1).list().unwrap(), ["a"]);
        disk.sync_directory().unwrap();
        disk.remove("b").unwrap();
        assert_eq!(disk.crash(Crash::Unsynced, 1).list().unwrap(), ["b"]);
    }

    #[test]
    fn neither_disk_replaces_a_file_by_creating_or_renaming() {
        let disk = Simulated::default();
        written(&disk);
        disk.create("b").unwrap();
        assert!(disk.create("a").is_err());
        assert!(disk.rename("b", "a").is_err());
    }

    #[test]
    fn only_a_regular_file_of_the_same_user_with_one_name_is_ours() {
        assert!(ours(libc::S_IFREG | 0o600, 1000, 1, 1000));
        assert!(!ours(libc::S_IFREG | 0o600, 1001, 1, 1000));
        assert!(!ours(libc::S_IFREG | 0o600, 1000, 2, 1000));
        assert!(!ours(libc::S_IFDIR | 0o700, 1000, 1, 1000));
        assert!(!ours(libc::S_IFLNK | 0o777, 1000, 1, 1000));
    }

    struct Place(std::path::PathBuf);

    impl Place {
        fn new(name: &str) -> Place {
            let path =
                std::env::temp_dir().join(format!("job-statelog-{}-{name}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Place(path)
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            if let Ok(entries) = std::fs::read_dir(&self.0) {
                for entry in entries.flatten() {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn the_real_directory_writes_reads_lists_and_renames_without_replacing() {
        let place = Place::new("real");
        let disk = Directory::open(&place.0).unwrap();
        disk.create("a").unwrap();
        disk.write("a", 4, b"body").unwrap();
        disk.sync("a").unwrap();
        disk.sync_directory().unwrap();
        assert_eq!(disk.read("a").unwrap(), b"\0\0\0\0body");
        assert_eq!(disk.read_at("a", 4, 2).unwrap(), b"bo");
        assert_eq!(disk.read_at("a", 6, 100).unwrap(), b"dy");
        assert!(disk.create("a").is_err());
        disk.create("b").unwrap();
        assert!(disk.rename("b", "a").is_err());
        disk.rename("b", "c").unwrap();
        assert_eq!(disk.list().unwrap(), ["a", "c"]);
        disk.remove("c").unwrap();
        assert_eq!(disk.list().unwrap(), ["a"]);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(place.0.join("a"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn the_real_directory_refuses_a_link_in_place_of_a_file() {
        let place = Place::new("links");
        let disk = Directory::open(&place.0).unwrap();
        disk.create("target").unwrap();
        std::os::unix::fs::symlink("target", place.0.join("soft")).unwrap();
        assert!(disk.read("soft").is_err());
        assert!(disk.write("soft", 0, b"x").is_err());
        std::fs::hard_link(place.0.join("target"), place.0.join("hard")).unwrap();
        assert!(disk.read("hard").is_err());
        assert!(disk.read("target").is_err());
    }

    #[test]
    fn the_real_directory_refuses_names_that_leave_it() {
        let place = Place::new("names");
        let disk = Directory::open(&place.0).unwrap();
        for name in ["../x", "a/b", "/etc/hostname", "..", ".", ""] {
            assert!(disk.create(name).is_err(), "{name}");
            assert!(disk.read(name).is_err(), "{name}");
        }
    }
}
