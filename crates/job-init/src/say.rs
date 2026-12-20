use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

const CAPACITY: usize = 512;

static KMSG: AtomicI32 = AtomicI32::new(-1);
static CONSOLE: AtomicI32 = AtomicI32::new(2);
static LOG: AtomicI32 = AtomicI32::new(-1);
static CONSOLE_MUTED: AtomicBool = AtomicBool::new(false);
static MIRROR: AtomicI32 = AtomicI32::new(-1);
static MIRROR_CLOSED: AtomicBool = AtomicBool::new(false);
static SAID: std::sync::Mutex<Said> = std::sync::Mutex::new(Said::new());
static MIRROR_PATHS: std::sync::OnceLock<MirrorPaths> = std::sync::OnceLock::new();
const MIRROR_LIMIT: libc::off_t = 4 << 20;
const OWN: &str = "job-init: ";
const RELAYED_TO_LOG_LIMIT: usize = 8 << 20;
const RELAYED_TO_MIRROR_LIMIT: usize = 1 << 20;
static RELAYED_TO_LOG: AtomicUsize = AtomicUsize::new(0);
static RELAYED_TO_MIRROR: AtomicUsize = AtomicUsize::new(0);
const BLOCK: usize = 8192;

struct MirrorPaths {
    directory: std::ffi::CString,
    log: std::ffi::CString,
    screen: std::ffi::CString,
    source: std::ffi::CString,
}

pub fn set_mirror(directory: &core::ffi::CStr, source: &core::ffi::CStr) {
    let base = directory.to_bytes();
    let joined = |name: &[u8]| {
        let mut bytes = base.to_vec();
        bytes.push(b'/');
        bytes.extend_from_slice(name);
        std::ffi::CString::new(bytes).ok()
    };
    if let (Some(log), Some(screen)) = (joined(b"boot.log"), joined(b"boot.screen")) {
        let _ = MIRROR_PATHS.set(MirrorPaths {
            directory: directory.to_owned(),
            log,
            screen,
            source: source.to_owned(),
        });
    }
}

pub fn mirror_screen() -> Option<&'static core::ffi::CStr> {
    MIRROR_PATHS.get().map(|paths| paths.screen.as_c_str())
}

pub fn mirror_open() -> bool {
    if MIRROR_CLOSED.load(Ordering::Relaxed) {
        return false;
    }
    if MIRROR.load(Ordering::Relaxed) >= 0 {
        return true;
    }
    let Some(paths) = MIRROR_PATHS.get() else {
        return false;
    };
    // SAFETY: the directory is a NUL-terminated string that lives until the call returns.
    unsafe { libc::mkdir(paths.directory.as_ptr(), 0o755) };
    // SAFETY: the log path is a NUL-terminated string that lives until the call returns.
    let fd = unsafe {
        libc::open(
            paths.log.as_ptr(),
            libc::O_WRONLY
                | libc::O_CREAT
                | libc::O_APPEND
                | libc::O_CLOEXEC
                | libc::O_NOCTTY
                | libc::O_DSYNC,
            0o644,
        )
    };
    if fd < 0 {
        return false;
    }
    // SAFETY: stat holds only numbers, for which all zero bytes are a valid value.
    let mut status: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: status is a stat the call fills, and fd was opened above.
    if unsafe { libc::fstat(fd, &mut status) } == 0 && status.st_size > MIRROR_LIMIT {
        // SAFETY: ftruncate takes numbers only.
        unsafe { libc::ftruncate(fd, 0) };
    }
    write_all(fd, b"\n== job-init: a new boot ==\n");
    // SAFETY: the source path is a NUL-terminated string that lives until the call returns.
    let source = unsafe { libc::open(paths.source.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if source >= 0 {
        let mut buffer = [0u8; 4096];
        loop {
            // SAFETY: buffer is a writable buffer of buffer.len() bytes that lives until the call returns.
            let read = unsafe { libc::read(source, buffer.as_mut_ptr().cast(), buffer.len()) };
            let Ok(count) = usize::try_from(read) else {
                break;
            };
            if count == 0 {
                break;
            }
            write_all(fd, buffer.get(..count).unwrap_or(&[]));
        }
        // SAFETY: source was opened above, is owned here, and is not used after this.
        unsafe { libc::close(source) };
    }
    MIRROR.store(fd, Ordering::Relaxed);
    true
}

pub fn open_console() -> bool {
    // SAFETY: the path is a static NUL-terminated string.
    let fd = unsafe {
        libc::open(
            c"/proc/self/fd/2".as_ptr(),
            libc::O_WRONLY | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return false;
    }
    CONSOLE.store(fd, Ordering::Relaxed);
    true
}

fn console() -> i32 {
    CONSOLE.load(Ordering::Relaxed)
}

pub fn mute_console(muted: bool) {
    if let Some(mut said) = said_if_free() {
        said.total = 0;
    }
    CONSOLE_MUTED.store(muted, Ordering::Relaxed);
}

pub struct Line {
    bytes: [u8; CAPACITY],
    used: usize,
}

impl Line {
    pub const fn new() -> Line {
        Line {
            bytes: [0; CAPACITY],
            used: 0,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.used).unwrap_or(&[])
    }

    fn push(&mut self, byte: u8) {
        if let Some(slot) = self.bytes.get_mut(self.used) {
            *slot = byte;
            self.used = self.used.saturating_add(1);
        }
    }
}

impl Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            self.push(byte);
        }
        Ok(())
    }
}

const KEPT: usize = 16;

struct Said {
    lines: [Line; KEPT],
    total: usize,
}

impl Said {
    const fn new() -> Said {
        Said {
            lines: [const { Line::new() }; KEPT],
            total: 0,
        }
    }

    fn keep_bytes(&mut self, bytes: &[u8]) {
        if let Some(slot) = self
            .lines
            .get_mut(self.total.checked_rem(KEPT).unwrap_or(0))
        {
            slot.used = 0;
            for byte in bytes {
                slot.push(*byte);
            }
        }
        self.total = self.total.saturating_add(1);
    }

    fn dropped(&self) -> usize {
        self.total.saturating_sub(KEPT)
    }

    fn latest(&self, most: usize) -> impl Iterator<Item = &Line> {
        let kept = self.total.min(KEPT).min(most);
        (self.total.saturating_sub(kept)..self.total)
            .filter_map(|index| self.lines.get(index.checked_rem(KEPT).unwrap_or(0)))
    }
}

fn said_if_free() -> Option<std::sync::MutexGuard<'static, Said>> {
    match SAID.try_lock() {
        Ok(said) => Some(said),
        Err(std::sync::TryLockError::Poisoned(held)) => Some(held.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

pub fn said_while_muted(into: &mut [crate::text::Text<200>]) -> usize {
    let Some(said) = said_if_free() else {
        return 0;
    };
    let mut count = 0usize;
    let most = into.len();
    for (slot, line) in into.iter_mut().zip(said.latest(most)) {
        let bytes = line.as_bytes();
        slot.set(bytes.strip_prefix(OWN.as_bytes()).unwrap_or(bytes));
        count = count.saturating_add(1);
    }
    count
}

pub fn say_again() {
    CONSOLE_MUTED.store(false, Ordering::Relaxed);
    let Some(mut said) = said_if_free() else {
        return;
    };
    let mut out = Line::new();
    if said.dropped() > 0 {
        let _ = writeln!(
            out,
            "job-init: {} earlier lines are not shown",
            said.dropped()
        );
        write_all(console(), out.as_bytes());
    }
    for line in said.latest(KEPT) {
        out.used = 0;
        for byte in line.as_bytes() {
            out.push(*byte);
        }
        out.used = out.used.min(CAPACITY.saturating_sub(1));
        out.push(b'\n');
        write_all(console(), out.as_bytes());
    }
    said.total = 0;
}

fn write_all(fd: i32, bytes: &[u8]) {
    let mut rest = bytes;
    while !rest.is_empty() {
        // SAFETY: rest is a readable buffer of rest.len() bytes that lives until the call returns.
        let written = unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len()) };
        if written <= 0 {
            return;
        }
        let Ok(count) = usize::try_from(written) else {
            return;
        };
        rest = rest.get(count..).unwrap_or(&[]);
    }
}

pub fn open_sinks(log: Option<&core::ffi::CStr>) {
    // SAFETY: the path is a static NUL-terminated string.
    let kmsg = unsafe {
        libc::open(
            c"/dev/kmsg".as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOCTTY,
        )
    };
    KMSG.store(kmsg, Ordering::Relaxed);
    if let Some(path) = log {
        open_log(path);
    }
}

pub fn open_log(path: &core::ffi::CStr) {
    // SAFETY: path is a NUL-terminated string that lives until the call returns.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_WRONLY
                | libc::O_CREAT
                | libc::O_APPEND
                | libc::O_CLOEXEC
                | libc::O_NOCTTY
                | libc::O_NOFOLLOW,
            0o640,
        )
    };
    LOG.store(fd, Ordering::Relaxed);
}

pub fn close_mirror() {
    MIRROR_CLOSED.store(true, Ordering::Relaxed);
    let fd = MIRROR.swap(-1, Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: the swap took fd out of MIRROR, so nothing else uses it after this.
        unsafe { libc::close(fd) };
    }
}

pub fn close_log() {
    let fd = LOG.swap(-1, Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: the swap took fd out of LOG, so nothing else uses it after this.
        unsafe { libc::close(fd) };
    }
}

pub fn emit(line: &Line) {
    let mut framed = Line::new();
    let _ = framed.write_str(OWN);
    for byte in line.as_bytes() {
        if framed.used >= CAPACITY.saturating_sub(1) {
            break;
        }
        framed.push(if *byte == b'\n' { b' ' } else { *byte });
    }
    framed.used = framed.used.min(CAPACITY.saturating_sub(1));
    framed.push(b'\n');
    if CONSOLE_MUTED.load(Ordering::Relaxed) {
        if let Some(mut said) = said_if_free() {
            said.keep_bytes(without_newline(framed.as_bytes()));
        }
    } else {
        write_all(console(), framed.as_bytes());
    }
    let kmsg = KMSG.load(Ordering::Relaxed);
    if kmsg >= 0 {
        let mut leveled = Line::new();
        let _ = leveled.write_str("<5>");
        for byte in framed.as_bytes() {
            leveled.push(*byte);
        }
        write_all(kmsg, leveled.as_bytes());
    }
    let mirrored = mirror_open();
    let log = LOG.load(Ordering::Relaxed);
    if log >= 0 {
        write_all(log, framed.as_bytes());
    }
    if mirrored {
        write_all(MIRROR.load(Ordering::Relaxed), framed.as_bytes());
    }
}

fn without_newline(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}

pub struct Block {
    bytes: [u8; BLOCK],
    used: usize,
}

impl Block {
    pub const fn new() -> Block {
        Block {
            bytes: [0; BLOCK],
            used: 0,
        }
    }

    pub fn line(&mut self, source: &str, text: &[u8], end: crate::relay::End) {
        let mut framed = Line::new();
        let _ = framed.write_str(source);
        crate::relay::shown(text, |byte| framed.push(byte));
        let _ = framed.write_str(match end {
            crate::relay::End::Newline => "",
            crate::relay::End::Cut => " [cut]",
            crate::relay::End::Unended => " [unended]",
        });
        framed.used = framed.used.min(CAPACITY.saturating_sub(1));
        framed.push(b'\n');
        if CONSOLE_MUTED.load(Ordering::Relaxed)
            && let Some(mut said) = said_if_free()
        {
            said.keep_bytes(without_newline(framed.as_bytes()));
        }
        if self.used.saturating_add(framed.used) > BLOCK {
            self.flush();
        }
        if let Some(slot) = self
            .bytes
            .get_mut(self.used..self.used.saturating_add(framed.used))
        {
            slot.copy_from_slice(framed.as_bytes());
            self.used = self.used.saturating_add(framed.used);
        }
    }

    pub fn flush(&mut self) {
        let bytes = self.bytes.get(..self.used).unwrap_or(&[]);
        if bytes.is_empty() {
            return;
        }
        if !CONSOLE_MUTED.load(Ordering::Relaxed) {
            write_all(console(), bytes);
        }
        relay_kept(
            LOG.load(Ordering::Relaxed),
            &RELAYED_TO_LOG,
            RELAYED_TO_LOG_LIMIT,
            bytes,
        );
        if mirror_open() {
            relay_kept(
                MIRROR.load(Ordering::Relaxed),
                &RELAYED_TO_MIRROR,
                RELAYED_TO_MIRROR_LIMIT,
                bytes,
            );
        }
        self.used = 0;
    }
}

fn relay_kept(fd: i32, kept: &AtomicUsize, limit: usize, bytes: &[u8]) {
    if fd < 0 {
        return;
    }
    let before = kept.load(Ordering::Relaxed);
    match crate::relay::within(before, bytes.len(), limit) {
        crate::relay::Keep::All => {
            write_all(fd, bytes);
            kept.store(before.saturating_add(bytes.len()), Ordering::Relaxed);
        }
        crate::relay::Keep::Notice => {
            kept.store(limit, Ordering::Relaxed);
            let mut notice = Line::new();
            let _ = writeln!(
                notice,
                "{OWN}jobd's output passed {limit} bytes in this file this boot; the rest is not kept here"
            );
            write_all(fd, notice.as_bytes());
        }
        crate::relay::Keep::Nothing => {}
    }
}

macro_rules! say {
    ($($arg:tt)*) => {{
        let mut line = $crate::say::Line::new();
        let _ = core::fmt::Write::write_fmt(&mut line, format_args!($($arg)*));
        $crate::say::emit(&line);
    }};
}

pub(crate) use say;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_mirror_stays_closed() {
        let directory =
            std::env::temp_dir().join(format!("job-init-{}-mirror", std::process::id()));
        let _ = std::fs::create_dir_all(&directory);
        let place = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(
            directory.as_os_str(),
        ))
        .unwrap_or_default();
        set_mirror(&place, c"/dev/null");
        assert!(mirror_open());
        assert!(directory.join("boot.log").exists());
        close_mirror();
        assert!(std::fs::remove_file(directory.join("boot.log")).is_ok());
        assert!(!mirror_open());
        assert!(!directory.join("boot.log").exists());
        let _ = std::fs::remove_dir(&directory);
    }
    #[test]
    fn the_console_of_process_1_is_its_own_and_fd_2_keeps_its_flags() {
        // SAFETY: F_GETFL takes numbers only.
        let before = unsafe { libc::fcntl(2, libc::F_GETFL) };
        assert!(open_console());
        // SAFETY: F_GETFL takes numbers only.
        let own = unsafe { libc::fcntl(console(), libc::F_GETFL) };
        assert_ne!(console(), 2);
        assert_ne!(own & libc::O_NONBLOCK, 0);
        // SAFETY: F_GETFL takes numbers only.
        let after = unsafe { libc::fcntl(2, libc::F_GETFL) };
        assert_eq!(after, before);
    }

    #[test]
    fn past_the_limit_one_notice_is_written_and_then_nothing() {
        use std::os::fd::AsRawFd;
        let path = std::env::temp_dir().join(format!("job-init-{}-relayed", std::process::id()));
        let file = std::fs::File::create(&path);
        assert!(file.is_ok(), "no file at {}", path.display());
        let Ok(file) = file else {
            return;
        };
        let kept = AtomicUsize::new(0);
        relay_kept(file.as_raw_fd(), &kept, 10, b"jobd: ab\n");
        relay_kept(file.as_raw_fd(), &kept, 10, b"jobd: cd\n");
        relay_kept(file.as_raw_fd(), &kept, 10, b"jobd: ef\n");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            [
                "jobd: ab",
                "job-init: jobd's output passed 10 bytes in this file this boot; the rest is not kept here"
            ]
        );
    }

    #[test]
    fn the_last_lines_said_are_kept_in_their_order() {
        let mut said = Said::new();
        let text = |said: &Said, most| {
            said.latest(most)
                .map(|line| String::from_utf8_lossy(line.as_bytes()).into_owned())
                .collect::<Vec<_>>()
        };
        for number in 0..3 {
            let mut line = Line::new();
            let _ = write!(line, "line {number}");
            said.keep_bytes(line.as_bytes());
        }
        assert_eq!(text(&said, KEPT), ["line 0", "line 1", "line 2"]);
        assert_eq!(text(&said, 2), ["line 1", "line 2"]);
        assert_eq!(said.dropped(), 0);
        for number in 3..20 {
            let mut line = Line::new();
            let _ = write!(line, "line {number}");
            said.keep_bytes(line.as_bytes());
        }
        assert_eq!(said.dropped(), 4);
        assert_eq!(
            text(&said, KEPT).first().map(String::as_str),
            Some("line 4")
        );
        assert_eq!(
            text(&said, KEPT).last().map(String::as_str),
            Some("line 19")
        );
        assert_eq!(text(&said, KEPT).len(), KEPT);
    }
}
