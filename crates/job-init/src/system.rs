use std::ffi::CStr;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::say::say;

struct Mount {
    source: &'static CStr,
    target: &'static CStr,
    kind: &'static CStr,
    flags: libc::c_ulong,
    data: &'static CStr,
    fatal: bool,
}

const NOSUID_NODEV_NOEXEC: libc::c_ulong = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;

const MOUNTS: [Mount; 8] = [
    Mount {
        source: c"proc",
        target: c"/proc",
        kind: c"proc",
        flags: NOSUID_NODEV_NOEXEC,
        data: c"",
        fatal: true,
    },
    Mount {
        source: c"sysfs",
        target: c"/sys",
        kind: c"sysfs",
        flags: NOSUID_NODEV_NOEXEC,
        data: c"",
        fatal: true,
    },
    Mount {
        source: c"devtmpfs",
        target: c"/dev",
        kind: c"devtmpfs",
        flags: libc::MS_NOSUID,
        data: c"mode=0755",
        fatal: true,
    },
    Mount {
        source: c"devpts",
        target: c"/dev/pts",
        kind: c"devpts",
        flags: libc::MS_NOSUID | libc::MS_NOEXEC,
        data: c"gid=5,mode=0620,ptmxmode=000",
        fatal: true,
    },
    Mount {
        source: c"shm",
        target: c"/dev/shm",
        kind: c"tmpfs",
        flags: libc::MS_NOSUID | libc::MS_NODEV,
        data: c"mode=1777",
        fatal: true,
    },
    Mount {
        source: c"run",
        target: c"/run",
        kind: c"tmpfs",
        flags: libc::MS_NOSUID | libc::MS_NODEV,
        data: c"mode=0755",
        fatal: true,
    },
    Mount {
        source: c"cgroup2",
        target: c"/sys/fs/cgroup",
        kind: c"cgroup2",
        flags: NOSUID_NODEV_NOEXEC,
        data: c"nsdelegate",
        fatal: false,
    },
    Mount {
        source: c"securityfs",
        target: c"/sys/kernel/security",
        kind: c"securityfs",
        flags: NOSUID_NODEV_NOEXEC,
        data: c"",
        fatal: false,
    },
];

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn plain(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('.')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Labels {
    single: Vec<(String, String)>,
    doubled: Vec<(String, Vec<String>)>,
    refused: Vec<String>,
}

impl Labels {
    pub fn note(&mut self, uevents: &[String]) {
        for uevent in uevents {
            let field = |key: &str| {
                uevent
                    .lines()
                    .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            };
            let (Some(name), Some(device)) = (field("PARTNAME"), field("DEVNAME")) else {
                continue;
            };
            if plain(name) && plain(device) {
                self.claim(name, device);
            }
        }
    }

    fn claim(&mut self, name: &str, device: &str) {
        if let Some((_, devices)) = self.doubled.iter_mut().find(|(known, _)| known == name) {
            if !devices.iter().any(|known| known == device) {
                devices.push(device.to_owned());
            }
            return;
        }
        match self.single.iter().position(|(known, _)| known == name) {
            None => self.single.push((name.to_owned(), device.to_owned())),
            Some(at)
                if self
                    .single
                    .get(at)
                    .is_some_and(|(_, known)| known == device) => {}
            Some(at) => {
                let (label, first) = self.single.remove(at);
                self.doubled.push((label, vec![first, device.to_owned()]));
            }
        }
    }

    fn doubled_among(&self, needed: &[String]) -> Vec<(String, Vec<String>)> {
        self.doubled
            .iter()
            .filter(|(name, _)| needed.contains(name))
            .cloned()
            .collect()
    }
}

const DEV_LINKS: [(&CStr, &CStr); 4] = [
    (c"/proc/self/fd", c"/dev/fd"),
    (c"/proc/self/fd/0", c"/dev/stdin"),
    (c"/proc/self/fd/1", c"/dev/stdout"),
    (c"/proc/self/fd/2", c"/dev/stderr"),
];

pub fn exists(path: &CStr) -> bool {
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    unsafe { libc::access(path.as_ptr(), libc::F_OK) == 0 }
}

pub fn dev_links() {
    for (target, link) in DEV_LINKS {
        // SAFETY: target and link are static NUL-terminated strings.
        unsafe { libc::symlink(target.as_ptr(), link.as_ptr()) };
    }
}

const LABEL_PREFIX: &[u8] = b"/dev/disk/by-partlabel/";
const LABEL_POLL_FIRST_MS: u64 = 5;
const LABEL_POLL_LAST_MS: u64 = 100;

pub fn labels_named<'a>(words: impl Iterator<Item = &'a [u8]>) -> Vec<String> {
    let mut labels: Vec<String> = words
        .filter_map(|word| word.strip_prefix(LABEL_PREFIX))
        .filter_map(|label| std::str::from_utf8(label).ok())
        .map(str::to_owned)
        .collect();
    labels.sort();
    labels.dedup();
    labels
}

fn uevents_under(block: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(block) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("uevent")).ok())
        .collect()
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|found| found.file_type().is_symlink())
}

fn link_labels(labels: &mut Labels, links: &Path) -> Vec<String> {
    let mut linked = Vec::new();
    let mut clashing = Vec::new();
    for (name, device) in &labels.single {
        let link = links.join(name);
        let wanted = format!("../../{device}");
        let made = match std::fs::read_link(&link) {
            Ok(found) if found == Path::new(&wanted) => Ok(()),
            Ok(found) => {
                let target = found.to_string_lossy();
                let other = target.strip_prefix("../../").unwrap_or(&target).to_owned();
                clashing.push((name.clone(), other));
                continue;
            }
            Err(_) if std::fs::symlink_metadata(&link).is_ok() => {
                Err("something that is not a link is in its place".to_owned())
            }
            Err(_) => std::os::unix::fs::symlink(&wanted, &link).map_err(|error| error.to_string()),
        };
        match made {
            Ok(()) => linked.push(name.clone()),
            Err(reason) if !labels.refused.contains(name) => {
                say!("{} could not be made: {reason}", link.display());
                labels.refused.push(name.clone());
            }
            Err(_) => {}
        }
    }
    for (name, other) in clashing {
        labels.claim(&name, &other);
    }
    for (name, _) in &labels.doubled {
        let link = links.join(name);
        if is_link(&link)
            && let Err(error) = std::fs::remove_file(&link)
        {
            say!("{} could not be removed: {error}", link.display());
        }
    }
    linked
}

fn next_pause(pause_ms: u64) -> u64 {
    pause_ms.saturating_mul(2).min(LABEL_POLL_LAST_MS)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Waited {
    pub missing: Vec<String>,
    pub doubled: Vec<(String, Vec<String>)>,
}

impl Waited {
    pub fn messages(&self, wait_s: u32) -> Vec<String> {
        let mut lines: Vec<String> = self
            .doubled
            .iter()
            .map(|(name, devices)| {
                format!(
                    "the label {name} is on more than one partition ({}); it gets no link and the boot steps that name it will fail",
                    devices.join(", ")
                )
            })
            .collect();
        if !self.missing.is_empty() {
            lines.push(format!(
                "no partition labelled {} appeared within {wait_s} s; the boot steps that name it will fail",
                self.missing.join(", ")
            ));
        }
        lines
    }
}

fn wait_for_labels(block: &Path, links: &Path, needed: &[String], wait_ms: u64) -> Waited {
    let mut labels = Labels::default();
    let started = std::time::Instant::now();
    let mut pause_ms = LABEL_POLL_FIRST_MS;
    loop {
        labels.note(&uevents_under(block));
        let linked = link_labels(&mut labels, links);
        let doubled = labels.doubled_among(needed);
        let missing: Vec<String> = needed
            .iter()
            .filter(|label| !linked.contains(label))
            .filter(|label| !doubled.iter().any(|(name, _)| name == *label))
            .cloned()
            .collect();
        if missing.is_empty() || started.elapsed().as_millis() >= u128::from(wait_ms) {
            return Waited { missing, doubled };
        }
        std::thread::sleep(std::time::Duration::from_millis(pause_ms));
        pause_ms = next_pause(pause_ms);
    }
}

pub fn partition_links(needed: &[String], wait_s: u32) {
    let links = Path::new("/dev/disk/by-partlabel");
    if std::fs::create_dir_all(links).is_err() {
        say!("/dev/disk/by-partlabel could not be made; boot steps find no partition by its label");
        return;
    }
    let waited = wait_for_labels(
        Path::new("/sys/class/block"),
        links,
        needed,
        u64::from(wait_s).saturating_mul(1000),
    );
    for line in waited.messages(wait_s) {
        say!("{line}");
    }
}

pub fn close_root() {
    // SAFETY: the path is a static NUL-terminated string.
    if unsafe { libc::chmod(c"/".as_ptr(), 0o755) } != 0 {
        say!(
            "the root directory could not be set to mode 755: errno {}",
            errno()
        );
    }
}

pub fn mount_api() -> Result<(), &'static CStr> {
    for mount in &MOUNTS {
        // SAFETY: the target is a static NUL-terminated string.
        unsafe { libc::mkdir(mount.target.as_ptr(), 0o755) };
        if is_mount_point(mount.target) {
            continue;
        }
        let data = if mount.data.is_empty() {
            core::ptr::null()
        } else {
            mount.data.as_ptr().cast()
        };
        // SAFETY: source, target and kind are static NUL-terminated strings, and data is null or one too.
        let done = unsafe {
            libc::mount(
                mount.source.as_ptr(),
                mount.target.as_ptr(),
                mount.kind.as_ptr(),
                mount.flags,
                data,
            )
        };
        if done == 0 {
            continue;
        }
        let error = errno();
        if error == libc::EBUSY {
            continue;
        }
        say!(
            "mounting {} failed: errno {error}",
            mount.target.to_string_lossy()
        );
        if mount.fatal {
            return Err(mount.target);
        }
    }
    Ok(())
}

fn mount_root(target: &CStr) -> Option<bool> {
    // SAFETY: statx holds only numbers, for which all zero bytes are a valid value.
    let mut found: libc::statx = unsafe { core::mem::zeroed() };
    // SAFETY: target is a NUL-terminated string that lives until the call returns, and found is a statx the call fills.
    let done = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::AT_NO_AUTOMOUNT,
            libc::STATX_TYPE,
            &mut found,
        )
    };
    let bit = u64::try_from(libc::STATX_ATTR_MOUNT_ROOT).ok()?;
    (done == 0 && found.stx_attributes_mask & bit != 0).then_some(found.stx_attributes & bit != 0)
}

fn is_mount_point(target: &CStr) -> bool {
    mount_root(target).unwrap_or_else(|| differs_from_parent(target))
}

fn differs_from_parent(target: &CStr) -> bool {
    let mut parent_path = [0u8; 256];
    let bytes = target.to_bytes();
    let parent = match bytes.iter().rposition(|byte| *byte == b'/') {
        Some(0) => &b"/"[..],
        Some(at) => bytes.get(..at).unwrap_or(b"/"),
        None => return false,
    };
    if parent.len() >= parent_path.len() {
        return false;
    }
    for (slot, byte) in parent_path.iter_mut().zip(parent) {
        *slot = *byte;
    }
    // SAFETY: stat holds only numbers, for which all zero bytes are a valid value.
    let mut own: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: stat holds only numbers, for which all zero bytes are a valid value.
    let mut above: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: target is a NUL-terminated string that lives until the call returns, and own is a stat the call fills.
    let own_read = unsafe { libc::stat(target.as_ptr(), &mut own) } == 0;
    // SAFETY: parent_path holds the parent and is zero after it, so it is NUL-terminated; above is a stat the call fills.
    let ok = own_read && unsafe { libc::stat(parent_path.as_ptr().cast(), &mut above) } == 0;
    ok && (own.st_dev != above.st_dev || own.st_ino == above.st_ino)
}

fn read_all(fd: libc::c_int, buffer: &mut [u8]) -> Result<usize, i32> {
    let mut used = 0usize;
    loop {
        let rest = buffer.get_mut(used..).unwrap_or(&mut []);
        if rest.is_empty() {
            return Ok(used);
        }
        // SAFETY: rest is a writable buffer of rest.len() bytes that lives until the call returns.
        let count = unsafe { libc::read(fd, rest.as_mut_ptr().cast(), rest.len()) };
        match usize::try_from(count) {
            Ok(0) => return Ok(used),
            Ok(read) => used = used.saturating_add(read),
            Err(_) => return Err(errno()),
        }
    }
}

pub fn read_small(path: &CStr, buffer: &mut [u8]) -> Result<usize, i32> {
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(errno());
    }
    let outcome = read_all(fd, buffer);
    // SAFETY: fd was opened above, is owned here, and is not used after this.
    unsafe { libc::close(fd) };
    outcome
}

fn plain_file(fd: libc::c_int) -> Result<(), i32> {
    // SAFETY: stat holds only numbers, for which all zero bytes are a valid value.
    let mut found: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: found is a stat the call fills; a bad fd only makes the call fail.
    if unsafe { libc::fstat(fd, &mut found) } != 0 {
        Err(errno())
    } else if found.st_mode & libc::S_IFMT != libc::S_IFREG {
        Err(libc::EINVAL)
    } else if found.st_nlink != 1 {
        Err(libc::EMLINK)
    } else {
        Ok(())
    }
}

const FOREIGN: libc::c_int = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

pub fn read_foreign(path: &CStr, buffer: &mut [u8]) -> Result<usize, i32> {
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | FOREIGN) };
    if fd < 0 {
        return Err(errno());
    }
    let outcome = plain_file(fd).and_then(|()| read_all(fd, buffer));
    // SAFETY: fd was opened above, is owned here, and is not used after this.
    unsafe { libc::close(fd) };
    outcome
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    Durable,
    Volatile,
}

fn write_all(fd: libc::c_int, bytes: &[u8]) -> Result<(), i32> {
    let mut rest = bytes;
    while !rest.is_empty() {
        // SAFETY: rest is a readable buffer of rest.len() bytes that lives until the call returns.
        let count = unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len()) };
        match usize::try_from(count) {
            Ok(0) => return Err(libc::EIO),
            Ok(written) => rest = rest.get(written..).unwrap_or(&[]),
            Err(_) => return Err(errno()),
        }
    }
    Ok(())
}

pub fn write_small(path: &CStr, bytes: &[u8], mode: libc::mode_t, keep: Keep) -> Result<(), i32> {
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode,
        )
    };
    if fd < 0 {
        return Err(errno());
    }
    finish(fd, bytes, keep)
}

pub fn write_fresh(path: &CStr, bytes: &[u8], mode: libc::mode_t, keep: Keep) -> Result<(), i32> {
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    if unsafe { libc::unlink(path.as_ptr()) } != 0 {
        let error = errno();
        if error != libc::ENOENT {
            return Err(error);
        }
    }
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | FOREIGN,
            mode,
        )
    };
    if fd < 0 {
        return Err(errno());
    }
    if let Err(error) = plain_file(fd) {
        // SAFETY: fd was opened above, is owned here, and is not used after this.
        unsafe { libc::close(fd) };
        return Err(error);
    }
    finish(fd, bytes, keep)
}

fn finish(fd: libc::c_int, bytes: &[u8], keep: Keep) -> Result<(), i32> {
    let mut outcome = write_all(fd, bytes);
    // SAFETY: fsync takes a number only.
    if outcome.is_ok() && keep == Keep::Durable && unsafe { libc::fsync(fd) } != 0 {
        outcome = Err(errno());
    }
    // SAFETY: the caller hands over fd, which is not used after this.
    if unsafe { libc::close(fd) } != 0 && outcome.is_ok() {
        outcome = Err(errno());
    }
    outcome
}

pub fn set_hostname() {
    let mut buffer = [0u8; 65];
    let Ok(used) = read_small(c"/etc/hostname", &mut buffer) else {
        return;
    };
    let text = buffer.get(..used).unwrap_or(&[]);
    let name = text
        .split(|b| *b == b'\n' || *b == b' ')
        .next()
        .unwrap_or(&[]);
    if name.is_empty() || name.len() > 64 {
        return;
    }
    // SAFETY: name is a readable buffer of name.len() bytes that lives until the call returns.
    if unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) } != 0 {
        say!("setting the host name failed: errno {}", errno());
    }
}

pub fn loopback_up() {
    // SAFETY: socket takes numbers only.
    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if socket < 0 {
        say!("no socket for the loopback interface: errno {}", errno());
        return;
    }
    // SAFETY: ifreq holds a name and a union of numbers, for which all zero bytes are a valid value.
    let mut request: libc::ifreq = unsafe { core::mem::zeroed() };
    for (slot, byte) in request.ifr_name.iter_mut().zip(b"lo") {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: request is an ifreq with a NUL-terminated name, which SIOCGIFFLAGS fills.
    let read = unsafe { libc::ioctl(socket, libc::SIOCGIFFLAGS, &mut request) } == 0;
    let ok = read && {
        // SAFETY: SIOCGIFFLAGS filled the flags member of the union.
        let flags = unsafe { request.ifr_ifru.ifru_flags };
        request.ifr_ifru.ifru_flags = flags | libc::IFF_UP as libc::c_short;
        // SAFETY: request is the ifreq read above with the flags set, and the call only reads it.
        unsafe { libc::ioctl(socket, libc::SIOCSIFFLAGS, &request) == 0 }
    };
    if !ok {
        say!(
            "bringing up the loopback interface failed: errno {}",
            errno()
        );
    }
    // SAFETY: socket was opened above, is owned here, and is not used after this.
    unsafe { libc::close(socket) };
}

const SEED_DIRECTORY: &CStr = c"/var/lib/job-init";
const SEED_FILE: &CStr = c"random-seed";
const SEED_POOL: &CStr = c"/dev/urandom";
const SEED_PREFIX: &[u8] = b"job-init random seed 1";
const SEED_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seed {
    Renewed,
    First,
    Unread(i32),
    Unmixed(i32),
}

pub fn next_seed(old: &[u8], fresh: &[u8; SEED_BYTES]) -> [u8; SEED_BYTES] {
    let length = |bytes: &[u8]| u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes();
    let mut hash = Sha256::new();
    hash.update(SEED_PREFIX);
    hash.update(length(old));
    hash.update(old);
    hash.update(length(fresh));
    hash.update(fresh);
    let digest = hash.finalize();
    let mut next = *fresh;
    for (slot, byte) in next.iter_mut().rev().zip(digest.iter().rev()) {
        *slot = *byte;
    }
    next
}

fn fill_random(buffer: &mut [u8]) -> Result<(), i32> {
    let mut used = 0usize;
    let mut flags = libc::GRND_NONBLOCK;
    loop {
        let rest = buffer.get_mut(used..).unwrap_or(&mut []);
        if rest.is_empty() {
            return Ok(());
        }
        // SAFETY: rest is a writable buffer of rest.len() bytes that lives until the call returns.
        let got = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), flags) };
        match usize::try_from(got) {
            Ok(0) => return Err(libc::EIO),
            Ok(count) => used = used.saturating_add(count),
            Err(_) => match errno() {
                libc::EINTR => {}
                libc::EAGAIN if flags == libc::GRND_NONBLOCK => flags = libc::GRND_INSECURE,
                error => return Err(error),
            },
        }
    }
}

type SeedFailure = (&'static str, i32);

fn private_directory(directory: &CStr) -> Result<libc::c_int, SeedFailure> {
    // SAFETY: directory is a NUL-terminated string that lives until the call returns.
    unsafe { libc::mkdir(directory.as_ptr(), 0o700) };
    // SAFETY: directory is a NUL-terminated string that lives until the call returns.
    let fd = unsafe {
        libc::open(
            directory.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(("opening the seed directory", errno()));
    }
    // SAFETY: stat holds only numbers, for which all zero bytes are a valid value.
    let mut found: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: found is a stat the call fills, and fd was opened above.
    let failure = if unsafe { libc::fstat(fd, &mut found) } != 0 {
        Some(("reading the owner of the seed directory", errno()))
    } else if found.st_uid != job_sys::ids::euid() {
        Some(("the seed directory belongs to another user", libc::EPERM))
    // SAFETY: fchmod takes numbers only, and fd was opened above.
    } else if unsafe { libc::fchmod(fd, 0o700) } != 0 {
        Some(("making the seed directory private", errno()))
    } else {
        None
    };
    match failure {
        None => Ok(fd),
        Some(failure) => {
            // SAFETY: fd was opened above, is owned here, and is not used after this.
            unsafe { libc::close(fd) };
            Err(failure)
        }
    }
}

fn take_old_seed(directory: libc::c_int, old: &mut [u8]) -> Result<usize, i32> {
    // SAFETY: the name is a static NUL-terminated string.
    let fd = unsafe { libc::openat(directory, SEED_FILE.as_ptr(), libc::O_RDONLY | FOREIGN) };
    let taken = if fd < 0 {
        match errno() {
            libc::ENOENT => Ok(0),
            error => Err(error),
        }
    } else {
        let read = plain_file(fd).and_then(|()| read_all(fd, old));
        // SAFETY: fd was opened above, is owned here, and is not used after this.
        unsafe { libc::close(fd) };
        read
    };
    // SAFETY: the name is a static NUL-terminated string.
    unsafe { libc::unlinkat(directory, SEED_FILE.as_ptr(), 0) };
    // SAFETY: fsync takes a number only.
    unsafe { libc::fsync(directory) };
    taken
}

fn mix_in(pool: &CStr, bytes: &[u8]) -> Result<(), i32> {
    // SAFETY: pool is a NUL-terminated string that lives until the call returns.
    let fd = unsafe { libc::open(pool.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(errno());
    }
    finish(fd, bytes, Keep::Volatile)
}

fn store_seed(directory: libc::c_int, bytes: &[u8]) -> Result<(), i32> {
    // SAFETY: the name is a static NUL-terminated string.
    let fd = unsafe {
        libc::openat(
            directory,
            SEED_FILE.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(errno());
    }
    finish(fd, bytes, Keep::Durable)?;
    // SAFETY: fsync takes a number only.
    if unsafe { libc::fsync(directory) } != 0 {
        return Err(errno());
    }
    Ok(())
}

fn renew_seed_within(directory: libc::c_int, pool: &CStr) -> Result<Seed, SeedFailure> {
    let mut old = [0u8; SEED_BYTES];
    let taken = take_old_seed(directory, &mut old);
    let old = old.get(..taken.unwrap_or(0)).unwrap_or(&[]);
    let mixed = if old.is_empty() {
        Ok(())
    } else {
        mix_in(pool, old)
    };
    let mut fresh = [0u8; SEED_BYTES];
    fill_random(&mut fresh).map_err(|error| ("reading new random bytes", error))?;
    store_seed(directory, &next_seed(old, &fresh))
        .map_err(|error| ("writing the new seed", error))?;
    Ok(match (taken, mixed) {
        (Err(error), _) => Seed::Unread(error),
        (Ok(_), Err(error)) => Seed::Unmixed(error),
        (Ok(0), Ok(())) => Seed::First,
        (Ok(_), Ok(())) => Seed::Renewed,
    })
}

fn renew_seed_in(directory: &CStr, pool: &CStr) -> Result<Seed, SeedFailure> {
    let fd = private_directory(directory)?;
    let outcome = renew_seed_within(fd, pool);
    // SAFETY: private_directory handed over fd, which is not used after this.
    unsafe { libc::close(fd) };
    outcome
}

pub fn renew_seed() {
    let place = SEED_DIRECTORY.to_string_lossy();
    match renew_seed_in(SEED_DIRECTORY, SEED_POOL) {
        Ok(Seed::Renewed) => say!(
            "the random seed in {place} was mixed into the kernel's pool without credit and replaced"
        ),
        Ok(Seed::First) => say!(
            "no random seed was found in {place}; none was mixed in and a first one was written"
        ),
        Ok(Seed::Unread(error)) => say!(
            "the random seed in {place} could not be read: errno {error}; nothing was mixed in, it was removed and a new one was written"
        ),
        Ok(Seed::Unmixed(error)) => say!(
            "the random seed in {place} was replaced, but mixing the old one into the kernel's pool failed: errno {error}"
        ),
        Err((what, error)) => {
            say!("the random seed in {place} was not renewed: {what}: errno {error}")
        }
    }
}

pub fn prepare_cgroups() {
    for controller in [&b"+cpu"[..], b"+memory", b"+pids", b"+io"] {
        if let Err(error) = write_small(
            c"/sys/fs/cgroup/cgroup.subtree_control",
            controller,
            0o644,
            Keep::Volatile,
        ) {
            say!(
                "enabling the controller {} failed: errno {error}",
                core::str::from_utf8(controller).unwrap_or("?")
            );
        }
    }
    // SAFETY: the path is a static NUL-terminated string.
    unsafe { libc::mkdir(c"/sys/fs/cgroup/job".as_ptr(), 0o755) };
    // SAFETY: the path is a static NUL-terminated string.
    unsafe { libc::mkdir(c"/sys/fs/cgroup/job/daemon".as_ptr(), 0o755) };
}

pub fn prepare_run() {
    // SAFETY: the path is a static NUL-terminated string.
    unsafe { libc::mkdir(c"/run/job".as_ptr(), 0o755) };
}

pub fn each_entry(directory: &CStr, buffer: &mut [u8], visit: &mut dyn FnMut(&[u8])) -> bool {
    // SAFETY: directory is a NUL-terminated string that lives until the call returns.
    let fd = unsafe {
        libc::open(
            directory.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    loop {
        // SAFETY: buffer is a writable buffer of buffer.len() bytes that lives until the call returns.
        let read =
            unsafe { libc::syscall(libc::SYS_getdents64, fd, buffer.as_mut_ptr(), buffer.len()) };
        let Ok(read) = usize::try_from(read) else {
            break;
        };
        if read == 0 {
            break;
        }
        let mut at = 0usize;
        while at < read {
            let Some(length) = buffer
                .get(at.saturating_add(16)..at.saturating_add(18))
                .and_then(|bytes| bytes.try_into().ok())
                .map(u16::from_ne_bytes)
            else {
                break;
            };
            let name_start = at.saturating_add(19);
            let record_end = at.saturating_add(usize::from(length));
            let name = buffer.get(name_start..record_end).unwrap_or(&[]);
            let name = name.split(|byte| *byte == 0).next().unwrap_or(&[]);
            if !name.is_empty() {
                visit(name);
            }
            if length == 0 {
                break;
            }
            at = record_end;
        }
    }
    // SAFETY: fd was opened above, is owned here, and is not used after this.
    unsafe { libc::close(fd) };
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn singles(uevents: &[String]) -> Vec<(String, String)> {
        let mut labels = Labels::default();
        labels.note(uevents);
        labels.single
    }

    #[test]
    fn the_labels_a_step_names_are_collected_once() {
        let words: [&[u8]; 4] = [
            b"open",
            b"/dev/disk/by-partlabel/sys-var",
            b"/dev/disk/by-partlabel/sys-usr-a",
            b"/dev/disk/by-partlabel/sys-var",
        ];
        assert_eq!(
            labels_named(words.into_iter()),
            vec!["sys-usr-a".to_owned(), "sys-var".to_owned()]
        );
    }

    #[test]
    fn a_label_found_on_two_disks_gets_no_link() {
        let uevents = [
            "MAJOR=8\nDEVNAME=sda2\nDEVTYPE=partition\nPARTNAME=sys-usr-a\n".to_owned(),
            "MAJOR=8\nDEVNAME=sdb1\nDEVTYPE=partition\nPARTNAME=esp\n".to_owned(),
            "MAJOR=8\nDEVNAME=sdc1\nDEVTYPE=partition\nPARTNAME=esp\n".to_owned(),
            "MAJOR=8\nDEVNAME=sda\nDEVTYPE=disk\n".to_owned(),
            "MAJOR=8\nDEVNAME=sdd1\nPARTNAME=../evil\n".to_owned(),
        ];
        assert_eq!(
            singles(&uevents),
            vec![("sys-usr-a".to_owned(), "sda2".to_owned())]
        );
    }

    #[test]
    fn a_name_that_starts_with_a_dot_is_no_label() {
        let uevents = [
            "DEVNAME=sdd1\nPARTNAME=..\n".to_owned(),
            "DEVNAME=sde1\nPARTNAME=.\n".to_owned(),
            "DEVNAME=sdf1\nPARTNAME=.hidden\n".to_owned(),
            "DEVNAME=..\nPARTNAME=sys-var\n".to_owned(),
            "DEVNAME=sdg1\nPARTNAME=sys.var\n".to_owned(),
        ];
        assert_eq!(
            singles(&uevents),
            vec![("sys.var".to_owned(), "sdg1".to_owned())]
        );
    }

    fn block_with(directory: &Path, partitions: &[(&str, &str)]) {
        for (device, label) in partitions {
            let entry = directory.join(device);
            let _ = std::fs::create_dir_all(&entry);
            let uevent = format!("DEVNAME={device}\nPARTNAME={label}\n");
            assert!(std::fs::write(entry.join("uevent"), uevent).is_ok());
        }
    }

    fn cleared(directory: &Path) {
        for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            let path = entry.path();
            let _ = std::fs::remove_file(path.join("uevent"));
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_dir(&path);
        }
        let _ = std::fs::remove_dir(directory);
    }

    #[test]
    fn a_label_seen_on_a_second_disk_later_loses_its_link() {
        let links = scratch("later-links");
        let mut labels = Labels::default();
        labels.note(&["DEVNAME=sdb1\nPARTNAME=sys-esp\n".to_owned()]);
        assert_eq!(link_labels(&mut labels, &links), vec!["sys-esp".to_owned()]);
        labels.note(&["DEVNAME=sdc1\nPARTNAME=sys-esp\n".to_owned()]);
        assert_eq!(link_labels(&mut labels, &links), Vec::<String>::new());
        assert!(std::fs::symlink_metadata(links.join("sys-esp")).is_err());
        assert_eq!(
            labels.doubled,
            vec![(
                "sys-esp".to_owned(),
                vec!["sdb1".to_owned(), "sdc1".to_owned()]
            )]
        );
        cleared(&links);
    }

    #[test]
    fn a_link_to_another_device_is_not_taken_as_made() {
        let links = scratch("other-links");
        assert!(std::os::unix::fs::symlink("../../sdz9", links.join("sys-var")).is_ok());
        let mut labels = Labels::default();
        labels.note(&["DEVNAME=sdb1\nPARTNAME=sys-var\n".to_owned()]);
        assert_eq!(link_labels(&mut labels, &links), Vec::<String>::new());
        assert!(std::fs::symlink_metadata(links.join("sys-var")).is_err());
        assert_eq!(
            labels.doubled,
            vec![(
                "sys-var".to_owned(),
                vec!["sdb1".to_owned(), "sdz9".to_owned()]
            )]
        );
        cleared(&links);
    }

    #[test]
    fn a_needed_label_on_two_disks_ends_the_wait_with_its_own_message() {
        let block = scratch("double-block");
        let links = scratch("double-links");
        block_with(&block, &[("sdb1", "sys-var"), ("sdc1", "sys-var")]);
        let started = std::time::Instant::now();
        let waited = wait_for_labels(&block, &links, &["sys-var".to_owned()], 30_000);
        assert!(started.elapsed().as_millis() < 10_000);
        assert!(waited.missing.is_empty());
        let lines = waited.messages(30);
        assert_eq!(lines.len(), 1);
        let line = lines.first().cloned().unwrap_or_default();
        assert!(line.contains("sys-var is on more than one partition"));
        assert!(line.contains("sdb1") && line.contains("sdc1"));
        cleared(&block);
        cleared(&links);
    }

    #[test]
    fn a_label_that_never_appears_is_named_after_the_wait() {
        let block = scratch("missing-block");
        let links = scratch("missing-links");
        block_with(&block, &[("sdb1", "sys-usr-a")]);
        let needed = ["sys-usr-a".to_owned(), "sys-var".to_owned()];
        let waited = wait_for_labels(&block, &links, &needed, 20);
        assert_eq!(waited.missing, vec!["sys-var".to_owned()]);
        assert_eq!(
            std::fs::read_link(links.join("sys-usr-a")).ok(),
            Some(std::path::PathBuf::from("../../sdb1"))
        );
        assert_eq!(
            waited.messages(30),
            vec![
                "no partition labelled sys-var appeared within 30 s; the boot steps that name it will fail"
                    .to_owned()
            ]
        );
        cleared(&block);
        cleared(&links);
    }

    #[test]
    fn the_pause_between_scans_grows_from_5_ms_to_100_ms() {
        let mut pauses = vec![LABEL_POLL_FIRST_MS];
        for _ in 0..6 {
            pauses.push(next_pause(pauses.last().copied().unwrap_or(0)));
        }
        assert_eq!(pauses, vec![5, 10, 20, 40, 80, 100, 100]);
    }

    #[test]
    fn the_kernel_says_whether_a_directory_is_a_mount_point() {
        let plain = scratch("no-mount");
        assert_eq!(mount_root(c"/proc"), Some(true));
        assert_eq!(mount_root(&c_path(&plain)), Some(false));
        assert_eq!(mount_root(c"/nowhere/at/all"), None);
        assert!(is_mount_point(c"/proc"));
        assert!(!is_mount_point(&c_path(&plain)));
        assert!(differs_from_parent(c"/proc"));
        assert!(!differs_from_parent(&c_path(&plain)));
        let _ = std::fs::remove_dir(&plain);
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("job-init-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&directory);
        directory
    }

    fn c_path(path: &std::path::Path) -> std::ffi::CString {
        std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
            .unwrap_or_default()
    }

    #[test]
    fn a_write_does_not_follow_a_link() {
        let directory = scratch("link");
        let target = directory.join("target");
        let link = directory.join("link");
        assert!(std::fs::write(&target, b"kept").is_ok());
        assert!(std::os::unix::fs::symlink(&target, &link).is_ok());
        assert_eq!(
            write_small(&c_path(&link), b"x", 0o600, Keep::Volatile),
            Err(libc::ELOOP)
        );
        assert_eq!(std::fs::read(&target).ok(), Some(b"kept".to_vec()));
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn a_failed_read_is_not_an_empty_file() {
        let directory = scratch("directory");
        let mut buffer = [0u8; 8];
        assert_eq!(
            read_small(&c_path(&directory), &mut buffer),
            Err(libc::EISDIR)
        );
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn a_failed_write_names_the_call_that_failed() {
        assert_eq!(
            write_small(c"/dev/full", b"x", 0o644, Keep::Volatile),
            Err(libc::ENOSPC)
        );
    }

    #[test]
    fn a_failed_sync_fails_only_a_durable_write() {
        assert_eq!(
            write_small(c"/dev/null", b"x", 0o644, Keep::Durable),
            Err(libc::EINVAL)
        );
        assert_eq!(
            write_small(c"/dev/null", b"x", 0o644, Keep::Volatile),
            Ok(())
        );
    }

    fn private(name: &str) -> std::path::PathBuf {
        let directory = scratch(name);
        let rights = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        assert!(std::fs::set_permissions(&directory, rights).is_ok());
        directory
    }

    #[test]
    fn the_new_seed_ends_in_the_hash_of_the_old_and_the_new() {
        let mut fresh = [0u8; SEED_BYTES];
        for (slot, index) in fresh.iter_mut().zip(0u32..) {
            *slot = u8::try_from(index.wrapping_mul(7).wrapping_add(3) % 256).unwrap_or(0);
        }
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let after_old = next_seed(&[0, 1, 2, 3, 4, 5, 6], &fresh);
        let after_none = next_seed(&[], &fresh);
        assert_eq!(after_old.get(..224), fresh.get(..224));
        assert_eq!(
            after_old.get(224..).map(hex).as_deref(),
            Some("1ab33b2985fa391354ef6ace82a60c3fae1abc91c81c20d6e3dabde83843a10c")
        );
        assert_eq!(
            after_none.get(224..).map(hex).as_deref(),
            Some("641ef79ee543dcd89d368ecd0a78ce360b3ba60d1484253aa0fe958acf62496d")
        );
    }

    #[test]
    fn a_seed_is_mixed_in_and_replaced() {
        let directory = private("seed-renewed");
        let seed = directory.join("random-seed");
        let pool = directory.join("pool");
        assert!(std::fs::write(&seed, b"the seed of the last run").is_ok());
        assert!(std::fs::write(&pool, b"").is_ok());
        assert_eq!(
            renew_seed_in(&c_path(&directory), &c_path(&pool)),
            Ok(Seed::Renewed)
        );
        assert_eq!(
            std::fs::read(&pool).ok(),
            Some(b"the seed of the last run".to_vec())
        );
        let written = std::fs::read(&seed).unwrap_or_default();
        assert_eq!(written.len(), SEED_BYTES);
        assert_eq!(
            std::fs::metadata(&seed)
                .ok()
                .map(|found| std::os::unix::fs::PermissionsExt::mode(&found.permissions()) & 0o777),
            Some(0o600)
        );
        let _ = std::fs::remove_file(&seed);
        let _ = std::fs::remove_file(&pool);
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn a_missing_seed_is_told_apart_and_a_first_one_written() {
        let directory = private("seed-first");
        let seed = directory.join("random-seed");
        let pool = directory.join("pool");
        assert!(std::fs::write(&pool, b"").is_ok());
        assert_eq!(
            renew_seed_in(&c_path(&directory), &c_path(&pool)),
            Ok(Seed::First)
        );
        assert_eq!(std::fs::read(&pool).ok(), Some(Vec::new()));
        assert_eq!(
            std::fs::read(&seed).map(|bytes| bytes.len()).ok(),
            Some(SEED_BYTES)
        );
        let _ = std::fs::remove_file(&seed);
        let _ = std::fs::remove_file(&pool);
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn a_link_in_place_of_the_seed_is_neither_read_nor_written_through() {
        let directory = private("seed-link");
        let seed = directory.join("random-seed");
        let pool = directory.join("pool");
        let target = directory.join("target");
        assert!(std::fs::write(&target, b"kept").is_ok());
        assert!(std::fs::write(&pool, b"").is_ok());
        assert!(std::os::unix::fs::symlink(&target, &seed).is_ok());
        assert_eq!(
            renew_seed_in(&c_path(&directory), &c_path(&pool)),
            Ok(Seed::Unread(libc::ELOOP))
        );
        assert_eq!(std::fs::read(&target).ok(), Some(b"kept".to_vec()));
        assert_eq!(std::fs::read(&pool).ok(), Some(Vec::new()));
        assert!(std::fs::symlink_metadata(&seed).is_ok_and(|found| found.is_file()));
        for path in [&seed, &pool, &target] {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn a_seed_that_cannot_be_mixed_in_is_replaced_and_said_so() {
        let directory = private("seed-unmixed");
        let seed = directory.join("random-seed");
        assert!(std::fs::write(&seed, b"the seed of the last run").is_ok());
        assert_eq!(
            renew_seed_in(&c_path(&directory), c"/dev/full"),
            Ok(Seed::Unmixed(libc::ENOSPC))
        );
        assert_eq!(
            std::fs::read(&seed).map(|bytes| bytes.len()).ok(),
            Some(SEED_BYTES)
        );
        let _ = std::fs::remove_file(&seed);
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn a_file_in_anothers_directory_is_read_only_as_a_plain_file() {
        let directory = scratch("foreign");
        let plain = directory.join("plain");
        let link = directory.join("link");
        assert!(std::fs::write(&plain, b"kept").is_ok());
        assert!(std::os::unix::fs::symlink(&plain, &link).is_ok());
        let mut buffer = [0u8; 16];
        assert_eq!(read_foreign(&c_path(&plain), &mut buffer), Ok(4));
        assert_eq!(read_foreign(&c_path(&link), &mut buffer), Err(libc::ELOOP));
        let pipe = directory.join("pipe");
        // SAFETY: c_path gives a NUL-terminated CString that lives until the call returns.
        assert_eq!(unsafe { libc::mkfifo(c_path(&pipe).as_ptr(), 0o600) }, 0);
        assert_eq!(read_foreign(&c_path(&pipe), &mut buffer), Err(libc::EINVAL));
        let second = directory.join("second");
        assert!(std::fs::hard_link(&plain, &second).is_ok());
        assert_eq!(
            read_foreign(&c_path(&plain), &mut buffer),
            Err(libc::EMLINK)
        );
        let _ = std::fs::remove_file(&second);
        let _ = std::fs::remove_file(&pipe);
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&plain);
        let _ = std::fs::remove_dir(&directory);
    }
}
