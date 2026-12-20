use std::ffi::CStr;

use crate::facts::path_of;
use crate::say::say;
use crate::system::{Keep, each_entry, exists, read_small, write_fresh};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    Reboot,
    Poweroff,
    Halt,
}

impl Ending {
    pub fn name(self) -> &'static str {
        match self {
            Ending::Reboot => "reboot",
            Ending::Poweroff => "poweroff",
            Ending::Halt => "halt",
        }
    }

    fn command(self) -> libc::c_int {
        match self {
            Ending::Reboot => libc::RB_AUTOBOOT,
            Ending::Poweroff => libc::RB_POWER_OFF,
            Ending::Halt => libc::RB_HALT_SYSTEM,
        }
    }
}

static mut MOUNTS: [u8; 1 << 20] = [0; 1 << 20];
static mut SWAPS: [u8; 16384] = [0; 16384];

fn unescape_into(field: &[u8], out: &mut [u8; 4096]) -> Option<usize> {
    let mut used = 0usize;
    let mut index = 0usize;
    while let Some(byte) = field.get(index) {
        let (value, step) = if *byte == b'\\' {
            let digits = field.get(index.saturating_add(1)..index.saturating_add(4))?;
            let mut value = 0u8;
            for digit in digits {
                value = value
                    .checked_mul(8)?
                    .checked_add(digit.checked_sub(b'0').filter(|digit| *digit < 8)?)?;
            }
            (value, 4)
        } else {
            (*byte, 1)
        };
        *out.get_mut(used)? = value;
        used = used.checked_add(1)?;
        index = index.saturating_add(step);
    }
    *out.get_mut(used)? = 0;
    Some(used)
}

fn kept(target: &[u8]) -> bool {
    let api = [
        &b"/"[..],
        b"/proc",
        b"/sys",
        b"/dev",
        b"/run",
        b"/dev/pts",
        b"/dev/shm",
        b"/dev/mqueue",
        b"/dev/hugepages",
    ];
    let pseudo = [&b"/proc/"[..], b"/sys/"];
    api.contains(&target) || pseudo.iter().any(|top| target.starts_with(top))
}

fn swap_off_with(table: &[u8], turn_off: &mut dyn FnMut(&CStr) -> Result<(), i32>) {
    let mut path = [0u8; 4096];
    for line in complete_lines(table).split(|b| *b == b'\n').skip(1) {
        let Some(field) = line.split(|b| *b == b' ' || *b == b'\t').next() else {
            continue;
        };
        if field.is_empty() {
            continue;
        }
        let shown = core::str::from_utf8(field).unwrap_or("a path that is not text");
        if unescape_into(field, &mut path).is_none() {
            say!("the swap area {shown} has a path that cannot be decoded; it is left on");
            continue;
        }
        if let Ok(area) = CStr::from_bytes_until_nul(&path)
            && let Err(error) = turn_off(area)
        {
            say!(
                "the swap area {shown} could not be turned off: errno {error}; what holds it stays busy"
            );
        }
    }
}

pub fn swap_off() {
    // SAFETY: process 1 runs one thread and does not enter this function again while the borrow lives, so this is the only reference to SWAPS.
    let buffer = unsafe { &mut *core::ptr::addr_of_mut!(SWAPS) };
    let used = match read_small(c"/proc/swaps", buffer) {
        Ok(used) => used,
        Err(error) => {
            say!("the list of swap areas could not be read: errno {error}; none is turned off");
            return;
        }
    };
    if used >= buffer.len() {
        say!(
            "the list of swap areas is longer than {} bytes; the areas after that stay on",
            buffer.len()
        );
    }
    swap_off_with(buffer.get(..used).unwrap_or(&[]), &mut |area| {
        // SAFETY: area is a NUL-terminated string that lives until the call returns.
        answer(unsafe { libc::swapoff(area.as_ptr()) })
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unmounted {
    Cleanly,
    DetachedReadOnly(i32),
    DetachedWritable(i32, i32),
}

fn unmount_by(
    unmount: &mut dyn FnMut(libc::c_int) -> Result<(), i32>,
    make_read_only: &mut dyn FnMut() -> Result<(), i32>,
) -> Unmounted {
    let Err(refused) = unmount(0) else {
        return Unmounted::Cleanly;
    };
    let left = match make_read_only() {
        Ok(()) => Unmounted::DetachedReadOnly(refused),
        Err(still_writable) => Unmounted::DetachedWritable(refused, still_writable),
    };
    let _ = unmount(libc::MNT_DETACH);
    left
}

fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn answer(done: libc::c_int) -> Result<(), i32> {
    if done == 0 { Ok(()) } else { Err(last_errno()) }
}

fn unmount_one(path: &CStr) {
    let name = path.to_str().unwrap_or("a mount");
    let left = unmount_by(
        &mut |flags| {
            // SAFETY: path is a NUL-terminated string that lives until the call returns.
            answer(unsafe { libc::umount2(path.as_ptr(), flags) })
        },
        &mut || {
            // SAFETY: path is a NUL-terminated string that lives until the call returns, and the other pointers are null.
            answer(unsafe {
                libc::mount(
                    core::ptr::null(),
                    path.as_ptr(),
                    core::ptr::null(),
                    libc::MS_REMOUNT | libc::MS_RDONLY,
                    core::ptr::null(),
                )
            })
        },
    );
    match left {
        Unmounted::Cleanly => {}
        Unmounted::DetachedReadOnly(refused) => say!(
            "{name} could not be unmounted: errno {refused}; it was made read-only and detached, and goes when its last user does"
        ),
        Unmounted::DetachedWritable(refused, still_writable) => say!(
            "{name} could not be unmounted: errno {refused}, nor made read-only: errno {still_writable}; it was detached while still writable"
        ),
    }
}

fn unmount_with(
    table: Result<&[u8], i32>,
    unmount: &mut dyn FnMut(&CStr),
    remount_root: &mut dyn FnMut(),
) {
    match table {
        Ok(text) => {
            let mut path = [0u8; 4096];
            for line in text.split(|b| *b == b'\n').rev() {
                let Some(field) = line.split(|b| *b == b' ').nth(1) else {
                    continue;
                };
                let Some(length) = unescape_into(field, &mut path) else {
                    say!(
                        "the mount at {} has a path that cannot be decoded; it is not unmounted",
                        core::str::from_utf8(field).unwrap_or("a path that is not text")
                    );
                    continue;
                };
                if kept(path.get(..length).unwrap_or(&[])) {
                    continue;
                }
                if let Ok(target) = CStr::from_bytes_until_nul(&path) {
                    unmount(target);
                }
            }
        }
        Err(error) => {
            say!(
                "the mount table could not be read: errno {error}; no mount is unmounted, and the remount of / read-only follows"
            );
        }
    }
    remount_root();
}

pub fn unmount_all() {
    // SAFETY: process 1 runs one thread and does not enter this function again while the borrow lives, so this is the only reference to MOUNTS.
    let buffer = unsafe { &mut *core::ptr::addr_of_mut!(MOUNTS) };
    let table = read_small(c"/proc/self/mounts", buffer);
    if table.is_ok_and(|used| used >= buffer.len()) {
        say!(
            "the mount table is longer than {} bytes; the mounts after that are not unmounted",
            buffer.len()
        );
    }
    let text = table.map(|used| complete_lines(buffer.get(..used).unwrap_or(&[])));
    unmount_with(text, &mut unmount_one, &mut remount_root_read_only);
}

const REMOUNT_TRIES: u32 = 50;
const REMOUNT_PAUSE_NS: libc::c_long = 100_000_000;

fn remount_root_with(
    attempt: &mut dyn FnMut() -> Result<(), i32>,
    others_remain: &mut dyn FnMut() -> bool,
    pause: &mut dyn FnMut(),
) -> i32 {
    let mut errno = 0;
    for tries_left in (0..REMOUNT_TRIES).rev() {
        match attempt() {
            Ok(()) => return 0,
            Err(error) => errno = error,
        }
        if errno != libc::EBUSY || tries_left == 0 || !others_remain() {
            break;
        }
        pause();
    }
    errno
}

fn remount_root_read_only() {
    let errno = remount_root_with(
        &mut || {
            // SAFETY: sync takes nothing and touches no memory.
            unsafe { libc::sync() };
            // SAFETY: the target is a static NUL-terminated string, and the other pointers are null.
            let done = unsafe {
                libc::mount(
                    core::ptr::null(),
                    c"/".as_ptr(),
                    core::ptr::null(),
                    libc::MS_REMOUNT | libc::MS_RDONLY,
                    core::ptr::null(),
                )
            };
            answer(done)
        },
        &mut || remaining_processes(&mut [0u8; 256]).0 > 0,
        &mut || {
            let pause = libc::timespec {
                tv_sec: 0,
                tv_nsec: REMOUNT_PAUSE_NS,
            };
            // SAFETY: pause is a timespec that lives until the call returns, and a null rest asks for nothing back.
            unsafe { libc::nanosleep(&pause, core::ptr::null_mut()) };
        },
    );
    if errno == 0 {
        return;
    }
    let mut names = [0u8; 256];
    let (count, used) = remaining_processes(&mut names);
    if count == 0 && errno == libc::EBUSY {
        say!(
            "remounting / read-only failed: errno 16 although no other process remains; a file deleted while still in use, such as a job-init replaced while it ran, keeps / busy, and its journal is recovered at the next boot"
        );
        return;
    }
    say!(
        "remounting / read-only failed: errno {}; {} processes other than job-init remain: {}",
        errno,
        count,
        core::str::from_utf8(names.get(..used).unwrap_or(&[])).unwrap_or("?")
    );
}

static mut DIRENTS: [u8; 32768] = [0; 32768];

fn remaining_processes(names: &mut [u8; 256]) -> (u32, usize) {
    // SAFETY: process 1 runs one thread and does not enter this function again while the borrow lives, so this is the only reference to DIRENTS.
    let buffer = unsafe { &mut *core::ptr::addr_of_mut!(DIRENTS) };
    let mut count = 0u32;
    let mut used = 0usize;
    each_entry(c"/proc", buffer, &mut |name| {
        if name.iter().all(u8::is_ascii_digit)
            && name != b"1"
            && let Some(comm) = user_process_name(name)
        {
            count = count.saturating_add(1);
            for byte in comm.iter().chain(b" ") {
                if let Some(slot) = names.get_mut(used) {
                    *slot = *byte;
                    used = used.saturating_add(1);
                }
            }
        }
    });
    (count, used)
}

fn user_process_name(pid: &[u8]) -> Option<[u8; 16]> {
    let mut path = [0u8; 40];
    let mut write = |part: &[u8], from: usize| -> Option<usize> {
        let end = from.checked_add(part.len())?;
        path.get_mut(from..end)?.copy_from_slice(part);
        Some(end)
    };
    let mut end = write(b"/proc/", 0)?;
    end = write(pid, end)?;
    let base = end;
    end = write(b"/cmdline\0", base)?;
    let _ = end;
    let mut cmdline = [0u8; 8];
    let path_c = core::ffi::CStr::from_bytes_until_nul(&path).ok()?;
    let length = crate::system::read_small(path_c, &mut cmdline).ok()?;
    if length == 0 {
        return None;
    }
    let comm_end = base.checked_add(6)?;
    path.get_mut(base..comm_end)?.copy_from_slice(b"/comm\0");
    let path_c = core::ffi::CStr::from_bytes_until_nul(&path).ok()?;
    let mut comm = [0u8; 16];
    let length = crate::system::read_small(path_c, &mut comm).ok()?;
    let mut name = [b' '; 16];
    for (slot, byte) in name.iter_mut().zip(comm.iter().take(length)) {
        *slot = if *byte == b'\n' { b' ' } else { *byte };
    }
    Some(name)
}

#[repr(C)]
struct MapperRequest {
    version: [u32; 3],
    data_size: u32,
    data_start: u32,
    target_count: u32,
    open_count: i32,
    flags: u32,
    event_nr: u32,
    padding: u32,
    dev: u64,
    name: [u8; 128],
    uuid: [u8; 129],
    data: [u8; 7],
}

const MAPPER_VERSION: [u32; 3] = [4, 0, 0];
const MAPPER_REMOVE: libc::Ioctl = 0xC138_FD04u32 as libc::Ioctl;
const LOOP_CLEAR: libc::Ioctl = 0x4C01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Device {
    Mapper,
    Loop,
}

fn device_kind(name: &[u8]) -> Option<Device> {
    let numbered = |rest: &[u8]| !rest.is_empty() && rest.iter().all(u8::is_ascii_digit);
    if name.strip_prefix(b"dm-").is_some_and(numbered) {
        Some(Device::Mapper)
    } else if name.strip_prefix(b"loop").is_some_and(numbered) {
        Some(Device::Loop)
    } else {
        None
    }
}

fn device_number(text: &[u8]) -> Option<u64> {
    let text = core::str::from_utf8(text).ok()?.trim_end();
    let (major, minor) = text.split_once(':')?;
    Some(libc::makedev(major.parse().ok()?, minor.parse().ok()?))
}

fn set_up(name: &[u8], kind: Device) -> bool {
    let mut path = [0u8; 128];
    match kind {
        Device::Mapper => true,
        Device::Loop => {
            path_of(&mut path, &[b"/sys/block/", name, b"/loop/backing_file"]).is_some_and(exists)
        }
    }
}

fn take_down(name: &[u8], kind: Device, control: libc::c_int) -> Result<(), i32> {
    let mut path = [0u8; 128];
    let node = path_of(&mut path, &[b"/dev/", name]).ok_or(libc::ENAMETOOLONG)?;
    // SAFETY: node is a NUL-terminated string that lives until the call returns.
    let fd = unsafe {
        libc::open(
            node.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    match kind {
        Device::Loop => {
            if fd < 0 {
                return Err(last_errno());
            }
            // SAFETY: LOOP_CLEAR takes no argument, and fd is the loop device opened above.
            let cleared = answer(unsafe { libc::ioctl(fd, LOOP_CLEAR, 0) });
            // SAFETY: fd was opened above, is owned here, and is not used after this.
            unsafe { libc::close(fd) };
            cleared
        }
        Device::Mapper => {
            if fd >= 0 {
                // SAFETY: fsync takes a number only.
                unsafe { libc::fsync(fd) };
                // SAFETY: fd was opened above, is owned here, and is not used after this.
                unsafe { libc::close(fd) };
            }
            let mut number = [0u8; 32];
            let mut path = [0u8; 128];
            let place =
                path_of(&mut path, &[b"/sys/block/", name, b"/dev"]).ok_or(libc::ENAMETOOLONG)?;
            let used = read_small(place, &mut number)?;
            let dev = device_number(number.get(..used).unwrap_or(&[])).ok_or(libc::EINVAL)?;
            // SAFETY: MapperRequest holds only numbers and byte arrays, for which all zero bytes are a valid value.
            let mut request: MapperRequest = unsafe { core::mem::zeroed() };
            request.version = MAPPER_VERSION;
            request.data_size = u32::try_from(core::mem::size_of::<MapperRequest>()).unwrap_or(0);
            request.dev = dev;
            // SAFETY: request is a MapperRequest of the size it names, which the call reads and writes.
            answer(unsafe { libc::ioctl(control, MAPPER_REMOVE, &mut request) })
        }
    }
}

fn devices_set_up() -> Option<u32> {
    let mut entries = [0u8; 4096];
    let mut count = 0u32;
    each_entry(c"/sys/block", &mut entries, &mut |name| {
        if device_kind(name).is_some_and(|kind| set_up(name, kind)) {
            count = count.saturating_add(1);
        }
    })
    .then_some(count)
}

fn mapper_text<'a>(name: &[u8], attribute: &[u8], into: &'a mut [u8; 160]) -> &'a str {
    let mut path = [0u8; 128];
    let used = path_of(&mut path, &[b"/sys/block/", name, b"/dm/", attribute])
        .and_then(|place| read_small(place, into).ok())
        .unwrap_or(0);
    core::str::from_utf8(into.get(..used).unwrap_or(&[]))
        .unwrap_or("")
        .trim_end()
}

fn holds_a_key(uuid: &str) -> bool {
    uuid.starts_with("CRYPT-") && !uuid.starts_with("CRYPT-VERITY-")
}

fn devices_round(report: bool) {
    // SAFETY: the path is a static NUL-terminated string.
    let control = unsafe {
        libc::open(
            c"/dev/mapper/control".as_ptr(),
            libc::O_RDWR | libc::O_CLOEXEC,
        )
    };
    let no_control = last_errno();
    let mut entries = [0u8; 4096];
    each_entry(c"/sys/block", &mut entries, &mut |name| {
        let Some(kind) = device_kind(name).filter(|kind| set_up(name, *kind)) else {
            return;
        };
        let taken = match kind {
            Device::Mapper if control < 0 => Err(no_control),
            _ => take_down(name, kind, control),
        };
        if !report {
            return;
        }
        let shown = core::str::from_utf8(name).unwrap_or("?");
        match (kind, taken) {
            (Device::Mapper, Err(error)) => {
                let (mut called, mut uuid) = ([0u8; 160], [0u8; 160]);
                let called = mapper_text(name, b"name", &mut called);
                let key = if holds_a_key(mapper_text(name, b"uuid", &mut uuid)) {
                    "; its key stays in the kernel's memory"
                } else {
                    ""
                };
                say!(
                    "the device-mapper device {shown} ({called}) stays set up: errno {error}{key}"
                );
            }
            (Device::Loop, Err(error)) => {
                say!("the loop device {shown} stays attached: errno {error}")
            }
            (Device::Loop, Ok(())) if set_up(name, kind) => {
                say!("the loop device {shown} stays attached until its last user lets go of it")
            }
            _ => {}
        }
    });
    if control >= 0 {
        // SAFETY: control was opened above, is owned here, and is not used after this.
        unsafe { libc::close(control) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Settled {
    found: u32,
    left: u32,
}

fn settle(set_up: &mut dyn FnMut() -> Option<u32>, round: &mut dyn FnMut(bool)) -> Option<Settled> {
    let found = set_up()?;
    let mut left = found;
    let mut rounds = left;
    while left > 0 && rounds > 0 {
        round(false);
        let now = set_up().unwrap_or(left);
        if now >= left {
            break;
        }
        left = now;
        rounds = rounds.saturating_sub(1);
    }
    if left > 0 {
        round(true);
        left = set_up().unwrap_or(left);
    }
    Some(Settled { found, left })
}

pub fn detach_devices() {
    match settle(&mut devices_set_up, &mut devices_round) {
        None => say!(
            "/sys/block could not be read: no mapped or loop device was looked for, none was taken down"
        ),
        Some(Settled { found: 0, .. }) => {
            say!("no mapped or loop device was set up: 0 were taken down")
        }
        Some(Settled { found, left: 0 }) => {
            say!("{found} mapped and loop devices were set up: all {found} were taken down")
        }
        Some(Settled { found, left }) => say!(
            "{found} mapped and loop devices were set up: {} were taken down, {left} stay and are named above",
            found.saturating_sub(left)
        ),
    }
}

const SHUTDOWN: &CStr = c"/run/job/shutdown";

fn announce_at(path: &CStr, ending: Ending) -> Result<(), i32> {
    write_fresh(path, ending.name().as_bytes(), 0o644, Keep::Volatile)
}

pub fn announce(ending: Ending) {
    if let Err(error) = announce_at(SHUTDOWN, ending) {
        say!(
            "jobd cannot be told of the {}: {}: errno {error}",
            ending.name(),
            SHUTDOWN.to_string_lossy()
        );
    }
}

pub fn signal_everyone(signal: libc::c_int) {
    let _ = job_sys::process::kill(-1, signal);
}

fn exit_code_after(done: libc::c_int, errno: i32) -> libc::c_int {
    if done == 0 { 0 } else { errno.clamp(1, 255) }
}

fn reboot_refusal(status: libc::c_int) -> Option<i32> {
    libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status))
}

pub fn finish(ending: Ending, system: bool) -> ! {
    // SAFETY: sync takes nothing and touches no memory.
    unsafe { libc::sync() };
    if !system {
        say!("{} (no system mode: the test ends here)", ending.name());
        job_sys::process::exit_now(0);
    }
    say!("{}", ending.name());
    crate::say::say_again();
    // SAFETY: process 1 runs one thread, so no lock in the child's copy of memory is held by another thread.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        // SAFETY: reboot takes a number only.
        let done = unsafe { libc::reboot(ending.command()) };
        job_sys::process::exit_now(exit_code_after(done, last_errno()))
    }
    if pid > 0 {
        let (waited, status) = job_sys::process::wait(pid, 0).unwrap_or((-1, 0));
        match reboot_refusal(status).filter(|_| waited == pid) {
            Some(0) => say!("reboot() returned in the child without ending the machine"),
            Some(error) => say!("reboot() was refused in the child: errno {error}"),
            None => say!("the child that called reboot() ended without an exit status"),
        }
    } else {
        let fork_error = last_errno();
        // SAFETY: reboot takes a number only.
        let done = unsafe { libc::reboot(ending.command()) };
        match exit_code_after(done, last_errno()) {
            0 => say!(
                "reboot() returned without ending the machine, called directly after fork failed: errno {fork_error}"
            ),
            error => say!(
                "reboot() was refused: errno {error}, called directly after fork failed: errno {fork_error}"
            ),
        }
    }
    crate::crash::act("reboot() did not end the machine")
}

fn complete_lines(text: &[u8]) -> &[u8] {
    if text.last() == Some(&b'\n') {
        return text;
    }
    match text.iter().rposition(|byte| *byte == b'\n') {
        Some(at) => text.get(..at).unwrap_or(&[]),
        None => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_is_made_read_only_when_the_mount_table_cannot_be_read() {
        let mut unmounted = 0u32;
        let mut remounted = 0u32;
        unmount_with(
            Err(libc::EIO),
            &mut |_| unmounted = unmounted.saturating_add(1),
            &mut || remounted = remounted.saturating_add(1),
        );
        assert_eq!((unmounted, remounted), (0, 1));
    }

    #[test]
    fn a_mount_that_could_not_be_unmounted_is_named_with_both_reasons() {
        let mut flags_seen: Vec<libc::c_int> = Vec::new();
        let mut refuse = |flags| {
            flags_seen.push(flags);
            Err(libc::EINVAL)
        };
        assert_eq!(
            unmount_by(&mut refuse, &mut || Ok(())),
            Unmounted::DetachedReadOnly(libc::EINVAL)
        );
        assert_eq!(
            unmount_by(&mut refuse, &mut || Err(libc::EACCES)),
            Unmounted::DetachedWritable(libc::EINVAL, libc::EACCES)
        );
        assert_eq!(flags_seen, [0, libc::MNT_DETACH, 0, libc::MNT_DETACH]);
        assert_eq!(
            unmount_by(&mut |_| Ok(()), &mut || Err(libc::EACCES)),
            Unmounted::Cleanly
        );
    }

    #[test]
    fn the_request_to_remove_a_mapped_device_has_the_kernels_layout() {
        assert_eq!(core::mem::size_of::<MapperRequest>(), 312);
        assert_eq!(core::mem::offset_of!(MapperRequest, data_size), 12);
        assert_eq!(core::mem::offset_of!(MapperRequest, dev), 40);
        assert_eq!(core::mem::offset_of!(MapperRequest, name), 48);
        assert_eq!(core::mem::offset_of!(MapperRequest, data), 305);
        let composed: u32 = (3 << 30) | (312 << 16) | (0xfd << 8) | 4;
        assert_eq!(MAPPER_REMOVE, composed as libc::Ioctl);
        assert_eq!(device_number(b"254:300\n"), Some(0x10_FE2C));
        assert_eq!(device_number(b"254\n"), None);
        assert_eq!(device_number(b"254:x\n"), None);
    }

    #[test]
    fn only_an_encrypted_mapping_is_said_to_hold_a_key() {
        assert!(holds_a_key("CRYPT-LUKS2-0123456789abcdef-var-crypt"));
        assert!(holds_a_key("CRYPT-INTEGRITY-0123-data"));
        assert!(!holds_a_key("CRYPT-VERITY-0123456789abcdef-usr"));
        assert!(!holds_a_key("LVM-0123"));
        assert!(!holds_a_key(""));
    }

    #[test]
    fn devices_are_taken_down_until_a_round_removes_none() {
        let run = |counts: &[Option<u32>]| {
            let mut counts = counts.iter().copied();
            let mut rounds: Vec<bool> = Vec::new();
            let settled = settle(&mut || counts.next().unwrap_or(Some(0)), &mut |report| {
                rounds.push(report)
            });
            (rounds, settled.map(|settled| (settled.found, settled.left)))
        };
        assert_eq!(run(&[Some(0)]), (vec![], Some((0, 0))));
        assert_eq!(
            run(&[Some(3), Some(2), Some(1), Some(0)]),
            (vec![false, false, false], Some((3, 0)))
        );
        assert_eq!(
            run(&[Some(2), Some(1), Some(1), Some(1)]),
            (vec![false, false, true], Some((2, 1)))
        );
        assert_eq!(
            run(&[Some(2), Some(2), Some(1)]),
            (vec![false, true], Some((2, 1)))
        );
        assert_eq!(run(&[None]), (vec![], None));
        assert_eq!(
            run(&[Some(2), None, None]),
            (vec![false, true], Some((2, 2)))
        );
    }

    #[test]
    fn mapped_and_loop_devices_are_told_from_the_other_block_devices() {
        let directory = std::env::temp_dir().join(format!("job-init-{}-block", std::process::id()));
        let _ = std::fs::create_dir_all(&directory);
        for name in ["dm-0", "loop12", "sda", "loop", "dm-x", "nvme0n1"] {
            assert!(std::fs::write(directory.join(name), b"").is_ok());
        }
        let path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(
            directory.as_os_str(),
        ))
        .unwrap_or_default();
        let mut found: Vec<(String, Device)> = Vec::new();
        let mut entries = [0u8; 4096];
        assert!(each_entry(&path, &mut entries, &mut |name| {
            if let Some(kind) = device_kind(name) {
                found.push((String::from_utf8_lossy(name).into_owned(), kind));
            }
        }));
        found.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            found,
            [
                ("dm-0".to_owned(), Device::Mapper),
                ("loop12".to_owned(), Device::Loop)
            ]
        );
        for name in ["dm-0", "loop12", "sda", "loop", "dm-x", "nvme0n1"] {
            let _ = std::fs::remove_file(directory.join(name));
        }
        let _ = std::fs::remove_dir(&directory);
    }

    fn pauses_before_giving_up(processes_left: u32) -> (u32, i32) {
        let mut left = processes_left;
        let mut pauses = 0u32;
        let errno = remount_root_with(
            &mut || Err(libc::EBUSY),
            &mut || {
                let remain = left > 0;
                left = left.saturating_sub(1);
                remain
            },
            &mut || pauses = pauses.saturating_add(1),
        );
        (pauses, errno)
    }

    #[test]
    fn a_busy_root_is_not_waited_for_once_no_other_process_remains() {
        assert_eq!(pauses_before_giving_up(0), (0, libc::EBUSY));
        assert_eq!(pauses_before_giving_up(3), (3, libc::EBUSY));
        assert_eq!(pauses_before_giving_up(1000), (49, libc::EBUSY));
    }

    #[test]
    fn the_ending_is_written_to_a_file_of_its_own_in_place_of_a_link() {
        let directory =
            std::env::temp_dir().join(format!("job-init-{}-announce", std::process::id()));
        let _ = std::fs::create_dir_all(&directory);
        let place = directory.join("shutdown");
        let target = directory.join("target");
        assert!(std::fs::write(&target, b"kept").is_ok());
        assert!(std::os::unix::fs::symlink(&target, &place).is_ok());
        let path =
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(place.as_os_str()))
                .unwrap_or_default();
        assert_eq!(announce_at(&path, Ending::Reboot), Ok(()));
        assert_eq!(std::fs::read(&target).ok(), Some(b"kept".to_vec()));
        assert!(std::fs::symlink_metadata(&place).is_ok_and(|found| found.is_file()));
        assert_eq!(std::fs::read(&place).ok(), Some(b"reboot".to_vec()));
        assert_eq!(announce_at(&path, Ending::Halt), Ok(()));
        assert_eq!(std::fs::read(&place).ok(), Some(b"halt".to_vec()));
        let _ = std::fs::remove_file(&place);
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn an_escape_takes_octal_digits_only() {
        let mut out = [0u8; 4096];
        assert_eq!(unescape_into(b"/a\\040b", &mut out), Some(4));
        assert_eq!(out.get(..4), Some(&b"/a b"[..]));
        assert_eq!(unescape_into(b"/a\\089b", &mut out), None);
        assert_eq!(unescape_into(b"/a\\777b", &mut out), None);
        assert_eq!(unescape_into(b"/a\\04", &mut out), None);
    }

    #[test]
    fn swap_areas_are_turned_off_by_their_decoded_paths_and_a_cut_line_is_left() {
        let table = b"Filename\tType\tSize\tUsed\tPriority\n/dev/zram0 partition 1 0 100\n/var/swap\\040file file 1 0 -2\n/var/sw";
        let mut seen: Vec<String> = Vec::new();
        swap_off_with(table, &mut |area| {
            seen.push(area.to_string_lossy().into_owned());
            Err(libc::ENOMEM)
        });
        assert_eq!(seen, ["/dev/zram0", "/var/swap file"]);
    }

    #[test]
    fn a_refused_reboot_hands_its_errno_from_the_child_to_process_1() {
        assert_eq!(exit_code_after(-1, libc::EPERM), 1);
        assert_eq!(exit_code_after(-1, libc::EINVAL), 22);
        assert_eq!(exit_code_after(-1, 4095), 255);
        assert_eq!(exit_code_after(0, libc::EINVAL), 0);
        assert_eq!(reboot_refusal(22 << 8), Some(libc::EINVAL));
        assert_eq!(reboot_refusal(0), Some(0));
        assert_eq!(reboot_refusal(libc::SIGKILL), None);
    }

    #[test]
    fn mounts_are_unmounted_newest_first_and_the_api_ones_kept() {
        let table = b"proc /proc proc rw 0 0\n/dev/a /var btrfs rw 0 0\n/dev/b /var/a\\040b ext4 rw 0 0\ntmpfs /run tmpfs rw 0 0\nfs /run/x vfat rw 0 0\n";
        let mut seen: Vec<String> = Vec::new();
        let mut remounted = 0u32;
        unmount_with(
            Ok(table),
            &mut |path| seen.push(path.to_string_lossy().into_owned()),
            &mut || remounted = remounted.saturating_add(1),
        );
        assert_eq!(seen, ["/run/x", "/var/a b", "/var"]);
        assert_eq!(remounted, 1);
    }
}
