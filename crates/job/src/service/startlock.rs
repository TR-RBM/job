use std::fs;
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const FILE: &str = "start.lock";

pub fn path(state: &Path) -> PathBuf {
    state.join(FILE)
}

pub fn open(state: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path(state))
}

fn flock(file: &fs::File, operation: libc::c_int) -> io::Result<bool> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => return Ok(false),
            _ => return Err(error),
        }
    }
}

pub fn try_lock(file: &fs::File) -> io::Result<bool> {
    flock(file, libc::LOCK_EX | libc::LOCK_NB)
}

pub fn lock(file: &fs::File) -> io::Result<()> {
    flock(file, libc::LOCK_EX).map(|_| ())
}

pub fn unlock(file: &fs::File) {
    let _ = flock(file, libc::LOCK_UN);
}

pub fn lock_within(state: &Path, bound: Duration) -> io::Result<Option<fs::File>> {
    let file = open(state)?;
    if try_lock(&file)? {
        return Ok(Some(file));
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = lock(&file).map(|()| file);
        let _ = sender.send(result);
    });
    match receiver.recv_timeout(bound) {
        Ok(result) => result.map(Some),
        Err(_) => Ok(None),
    }
}

pub fn note(file: &mut fs::File, holder: &str) {
    let _ = file.set_len(0);
    let _ = file.rewind();
    let _ = writeln!(file, "{holder}");
}

pub fn holder(state: &Path) -> Option<String> {
    let mut text = String::new();
    fs::File::open(path(state))
        .ok()?
        .read_to_string(&mut text)
        .ok()?;
    let text = text.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

pub fn store_held(state: &Path) -> io::Result<bool> {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(state.join("daemon.lock"))?;
    Ok(!try_lock(&file)?)
}
