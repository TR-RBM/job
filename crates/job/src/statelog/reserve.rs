//! Space kept on the file system of the state, so that a full disk ends neither the service nor the
//! records of the Jobs it already took.

use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use super::frame::BLOCK;
use crate::host::statvfs_space;
use crate::units::format_bytes;

/// The directory of the pieces.
///
pub const NAME: &str = "reserve";

/// A segment of the log, one of the archive, and as much again for a snapshot and the files beside them.
const SEGMENTS: u64 = 3;

/// The reserve takes at most this part of a small file system.
const SHARE: u64 = 20;

/// The reserve is given piece by piece, so that another program that fills the disk gets only what is
/// left of one piece and not the whole reserve. Each is a file of its own, because btrfs frees space
/// only when nothing uses any part of its extent.
///
pub const PIECES: u64 = 64;

/// How long to wait before the reserve is taken again after that failed, at first and at most.
const AGAIN: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));

/// How often the pieces are compared with what is there, as anybody may have removed some.
const COUNT_AGAIN: Duration = Duration::from_secs(60);

/// The number of the top directory of every btrfs subvolume.
const SUBVOLUME: u64 = 256;

struct Reserve {
    root: PathBuf,
    piece: u64,
    /// One bit for each piece that is there.
    kept: u64,
    possible: bool,
    counted: Option<Instant>,
    failed: Option<(Instant, Duration)>,
}

const WHOLE: u64 = u64::MAX;
const _: () = assert!(PIECES == u64::BITS as u64);

static RESERVE: Mutex<Option<Reserve>> = Mutex::new(None);

const SERVING: u8 = 0;
const STARTING: u8 = 1;
const LEAVING: u8 = 2;
static PHASE: AtomicU8 = AtomicU8::new(SERVING);

fn with<T>(work: impl FnOnce(&mut Reserve) -> T) -> Option<T> {
    RESERVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_mut()
        .map(work)
}

fn place(root: &Path, piece: u64) -> PathBuf {
    root.join(NAME).join(format!("{piece:02}"))
}

/// Not for want of space, but because this file system cannot do it at all.
fn never(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOSYS))
}

impl Reserve {
    fn open(root: &Path, segment: u64) -> Reserve {
        let space = statvfs_space(root);
        let most = space.map_or(0, |space| space.size / SHARE);
        let piece = (SEGMENTS * segment).min(most) / PIECES / BLOCK as u64 * BLOCK as u64;
        let mut reserve = Reserve {
            root: root.to_owned(),
            piece,
            kept: 0,
            possible: piece > 0,
            counted: None,
            failed: None,
        };
        reserve.replaced();
        reserve.count();
        if reserve.free().is_some_and(|free| free < piece) {
            reserve.given(1);
        }
        reserve.tended();
        reserve
    }

    fn size(&self) -> u64 {
        PIECES * self.piece
    }

    /// What a user other than root could still write.
    fn free(&self) -> Option<u64> {
        statvfs_space(&self.root).map(|space| space.free)
    }

    fn usable(&self) -> u64 {
        File::open(&self.root)
            .and_then(|root| job_sys::fs::free(root.as_raw_fd()))
            .unwrap_or(0)
    }

    /// The pieces are in a subvolume of their own on btrfs: a snapshot of the state would hold their
    /// space too, and removing them would free nothing.
    fn directory(&self) -> io::Result<()> {
        let path = self.root.join(NAME);
        let root = File::open(&self.root)?;
        let btrfs = job_sys::fs::is_btrfs(root.as_raw_fd())?;
        match std::fs::symlink_metadata(&path) {
            Ok(found) if !found.is_dir() => return Err(io::ErrorKind::NotADirectory.into()),
            Ok(found) if !btrfs || found.ino() == SUBVOLUME => return Ok(()),
            Ok(_) if std::fs::remove_dir(&path).is_err() => return Ok(()),
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        if btrfs && job_sys::fs::make_subvolume(root.as_raw_fd(), NAME).is_ok() {
            return std::fs::set_permissions(&path, Permissions::from_mode(0o700));
        }
        DirBuilder::new().mode(0o700).create(&path)
    }

    /// A state that was copied or restored can bring the pieces in a plain directory. They are given up
    /// here, when there is room to take them again in a subvolume.
    fn replaced(&self) {
        let path = self.root.join(NAME);
        let plain = std::fs::symlink_metadata(&path)
            .is_ok_and(|found| found.is_dir() && found.ino() != SUBVOLUME);
        let btrfs = File::open(&self.root)
            .and_then(|root| job_sys::fs::is_btrfs(root.as_raw_fd()))
            .unwrap_or(false);
        if plain && btrfs && self.free().is_some_and(|free| free >= 2 * self.size()) {
            for piece in 0..PIECES {
                let _ = std::fs::remove_file(place(&self.root, piece));
            }
        }
    }

    /// Looks which pieces are there and removes what is not whole.
    fn count(&mut self) {
        self.kept = 0;
        for piece in 0..PIECES {
            let path = place(&self.root, piece);
            match std::fs::symlink_metadata(&path) {
                Ok(found) if found.is_file() && found.blocks() * 512 >= self.piece => {
                    self.kept |= 1 << piece;
                }
                Ok(_) => {
                    let _ = std::fs::remove_file(&path);
                }
                Err(_) => {}
            }
        }
        self.counted = Some(Instant::now());
    }

    /// Gives as many pieces as these bytes need beside what is free, or none when that is not enough.
    fn given(&mut self, bytes: u64) -> bool {
        let missing = bytes.saturating_sub(self.usable());
        let mut needed = missing.div_ceil(self.piece.max(1)).max(1);
        if u64::from(self.kept.count_ones()) < needed {
            return false;
        }
        if self.kept == WHOLE {
            crate::service::log::warning(&super::messages::message(
                "the disk of the state directory {state} is full; the {size} kept for this case are used now, and no new Job is taken or started until {needed} are free",
                &[
                    ("state", self.root.display().to_string()),
                    ("size", format_bytes(self.size())),
                    ("needed", format_bytes(2 * self.size())),
                ],
            ));
        }
        let mut any = false;
        while needed > 0 && self.kept != 0 {
            let piece = u64::from(self.kept.ilog2());
            self.kept &= !(1 << piece);
            if std::fs::remove_file(place(&self.root, piece)).is_ok() {
                needed -= 1;
                any = true;
            }
        }
        any
    }

    /// What has to be free for new Jobs. Without the whole reserve it is twice as much, so that as much
    /// stays free once the reserve is taken again.
    fn needed(&self) -> u64 {
        if self.kept == WHOLE || !self.possible {
            self.size()
        } else {
            2 * self.size()
        }
    }

    fn tended(&mut self) {
        if !self.possible {
            return;
        }
        if self
            .counted
            .is_none_or(|counted| counted.elapsed() >= COUNT_AGAIN)
        {
            self.count();
        }
        if self.kept == WHOLE
            || self.free().is_none_or(|free| free < self.needed())
            || self.failed.is_some_and(|(at, pause)| at.elapsed() < pause)
        {
            return;
        }
        let Err(error) = self.filled() else {
            self.failed = None;
            return;
        };
        self.possible = !never(&error);
        if self.failed.is_none() {
            crate::service::log::warning(&super::messages::message(
                "no space can be kept for a full disk in {state}: {error}",
                &[
                    ("state", self.root.display().to_string()),
                    ("error", error.to_string()),
                ],
            ));
        }
        let pause = self
            .failed
            .map_or(AGAIN.0, |(_, pause)| AGAIN.1.min(2 * pause));
        self.failed = Some((Instant::now(), pause));
    }

    fn filled(&mut self) -> io::Result<()> {
        self.directory()?;
        for piece in 0..PIECES {
            if self.kept & (1 << piece) != 0 {
                continue;
            }
            if let Err(error) = self.taken(piece) {
                let _ = std::fs::remove_file(place(&self.root, piece));
                return Err(error);
            }
            self.kept |= 1 << piece;
        }
        Ok(())
    }

    fn taken(&self, piece: u64) -> io::Result<()> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(place(&self.root, piece))?;
        job_sys::fs::allocate(file.as_raw_fd(), self.piece)
    }

    fn refusal(&mut self) -> Option<String> {
        self.tended();
        let free = self.free()?;
        let needed = self.needed();
        let state = ("state", self.root.display().to_string());
        if free < needed {
            self.counted = None;
            return Some(super::messages::message(
                "the disk of the state directory {state} is full: {free} are free, and no new Job is taken or started until {needed} are",
                &[
                    state,
                    ("free", format_bytes(free)),
                    ("needed", format_bytes(needed)),
                ],
            ));
        }
        (self.possible && self.kept != WHOLE).then(|| {
            super::messages::message(
                "the state directory {state} takes no more data, perhaps because of a quota; no new Job is taken or started until it does",
                &[state],
            )
        })
    }
}

/// Called before the service writes anything.
///
pub fn open(root: &Path, segment: u64) {
    let _ = PHASE.compare_exchange(SERVING, STARTING, Ordering::AcqRel, Ordering::Acquire);
    let reserve = Reserve::open(root, segment);
    *RESERVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reserve);
}

/// Gives so much of the reserve back to the file system that a write of these bytes fits. False when
/// there is not enough left.
///
pub fn given(bytes: u64) -> bool {
    with(|reserve| reserve.given(bytes)).unwrap_or(false)
}

/// Gives one piece from another process, a supervisor whose result does not fit the disk.
///
pub fn given_beside(root: &Path) -> bool {
    (0..PIECES)
        .rev()
        .any(|piece| std::fs::remove_file(place(root, piece)).is_ok())
}

/// Does a write again as a whole, as long as the disk is full and the reserve has a piece for it.
///
pub fn used_for<T>(mut write: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match write() {
            Err(error) if super::disk::full(&error) && given(1) => {}
            done => return done,
        }
    }
}

/// Why no new Job is taken or started. Takes the reserve again once there is room for it.
///
pub fn refusal() -> Option<String> {
    with(Reserve::refusal).flatten()
}

/// The service answers from here on, so a write may wait for space. Before, a start fails instead.
///
pub fn serve() {
    let _ = PHASE.compare_exchange(STARTING, SERVING, Ordering::AcqRel, Ordering::Acquire);
}

/// The service stops: nothing waits for space from here on. Safe in a signal handler.
///
pub fn leave() {
    PHASE.store(LEAVING, Ordering::Release);
}

pub fn waits() -> bool {
    PHASE.load(Ordering::Acquire) == SERVING
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEGMENT: u64 = 256 * 1024;

    fn on_disk(name: &str) -> (PathBuf, Reserve) {
        let root = std::env::temp_dir().join(format!("job-reserve-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let reserve = Reserve::open(&root, SEGMENT);
        assert_eq!(reserve.kept, WHOLE);
        (root, reserve)
    }

    fn there(root: &Path) -> u64 {
        (0..PIECES)
            .filter(|piece| place(root, *piece).exists())
            .count() as u64
    }

    #[test]
    fn what_somebody_removed_is_made_again() {
        let (root, mut reserve) = on_disk("removed");
        std::fs::remove_file(place(&root, 7)).unwrap();
        std::fs::write(place(&root, 9), "").unwrap();
        reserve.counted = None;
        reserve.tended();
        assert_eq!((reserve.kept, there(&root)), (WHOLE, PIECES));
        std::fs::remove_dir_all(root.join(NAME)).unwrap();
        reserve.counted = None;
        reserve.tended();
        assert_eq!((reserve.kept, there(&root)), (WHOLE, PIECES));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_write_takes_only_what_is_missing_and_nothing_when_that_is_too_much() {
        let (root, mut reserve) = on_disk("missing");
        assert!(reserve.given(1));
        assert_eq!(there(&root), PIECES - 1);
        assert!(reserve.given(SEGMENT));
        assert_eq!(there(&root), PIECES - 2);
        let free = reserve.usable();
        assert!(!reserve.given(free + 2 * reserve.size()));
        assert_eq!(there(&root), PIECES - 2);
        std::fs::remove_dir_all(root).unwrap();
    }
}
