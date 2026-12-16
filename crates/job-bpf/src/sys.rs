use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::code::Insn;

const MAP_CREATE: libc::c_long = 0;
const MAP_LOOKUP_ELEM: libc::c_long = 1;
const MAP_UPDATE_ELEM: libc::c_long = 2;
const PROG_LOAD: libc::c_long = 5;
const OBJ_PIN: libc::c_long = 6;
const OBJ_GET: libc::c_long = 7;
const RAW_TRACEPOINT_OPEN: libc::c_long = 17;
const LINK_CREATE: libc::c_long = 28;

const MAP_TYPE_LRU_HASH: u32 = 9;
const MAP_TYPE_RINGBUF: u32 = 27;
const LOG_SIZE: usize = 65536;
const LOG_KEPT: usize = 1500;

pub const READ_ONLY: u32 = 1 << 3;
pub const PROG_TYPE_CGROUP_SKB: u32 = 8;
pub const PROG_TYPE_TRACING: u32 = 26;
pub const TRACE_RAW_TP: u32 = 23;

fn call(command: libc::c_long, attr: &mut [u64]) -> io::Result<libc::c_long> {
    let size = std::mem::size_of_val(attr);
    let result = unsafe { libc::syscall(libc::SYS_bpf, command, attr.as_mut_ptr(), size) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn descriptor(command: libc::c_long, attr: &mut [u64]) -> io::Result<OwnedFd> {
    let fd = call(command, attr)?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

fn pair(low: u32, high: u32) -> u64 {
    u64::from(low) | (u64::from(high) << 32)
}

fn name(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path holds a zero byte"))
}

pub fn create_map(key_size: u32, value_size: u32, entries: u32) -> io::Result<OwnedFd> {
    let mut attr = [0u64; 10];
    attr[0] = pair(MAP_TYPE_LRU_HASH, key_size);
    attr[1] = pair(value_size, entries);
    descriptor(MAP_CREATE, &mut attr)
}

pub fn create_ring(bytes: u32) -> io::Result<OwnedFd> {
    let mut attr = [0u64; 10];
    attr[0] = pair(MAP_TYPE_RINGBUF, 0);
    attr[1] = pair(0, bytes);
    descriptor(MAP_CREATE, &mut attr)
}

pub struct Kind<'a> {
    pub program_type: u32,
    pub attach_type: u32,
    pub attach_type_id: u32,
    pub license: &'a str,
}

pub fn load(program: &[Insn], kind: &Kind) -> io::Result<OwnedFd> {
    let license = CString::new(kind.license).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "the licence holds a zero byte")
    })?;
    let mut log = vec![0u8; LOG_SIZE];
    let mut attr = [0u64; 18];
    attr[0] = pair(kind.program_type, program.len() as u32);
    attr[1] = program.as_ptr() as u64;
    attr[2] = license.as_ptr() as u64;
    attr[3] = pair(1, LOG_SIZE as u32);
    attr[4] = log.as_mut_ptr() as u64;
    attr[8] = pair(0, kind.attach_type);
    attr[13] = pair(0, kind.attach_type_id);
    descriptor(PROG_LOAD, &mut attr).map_err(|error| {
        let end = log.iter().position(|&byte| byte == 0).unwrap_or(0);
        let said = String::from_utf8_lossy(&log[..end]);
        let said = said.trim();
        let from = said
            .char_indices()
            .rev()
            .nth(LOG_KEPT)
            .map_or(0, |(at, _)| at);
        io::Error::new(
            error.kind(),
            format!("{error}; the verifier said: {}", &said[from..]),
        )
    })
}

pub fn link(program: &OwnedFd, cgroup: &OwnedFd, attach_type: u32) -> io::Result<OwnedFd> {
    descriptor(
        LINK_CREATE,
        &mut [
            pair(program.as_raw_fd() as u32, cgroup.as_raw_fd() as u32),
            pair(attach_type, 0),
            0,
            0,
            0,
            0,
            0,
            0,
        ],
    )
}

pub fn attach_tracepoint(program: &OwnedFd) -> io::Result<OwnedFd> {
    descriptor(
        RAW_TRACEPOINT_OPEN,
        &mut [0, pair(program.as_raw_fd() as u32, 0), 0, 0],
    )
}

pub fn pin(object: &OwnedFd, path: &Path) -> io::Result<()> {
    let name = name(path)?;
    call(
        OBJ_PIN,
        &mut [
            name.as_ptr() as u64,
            pair(object.as_raw_fd() as u32, 0),
            0,
            0,
        ],
    )
    .map(|_| ())
}

pub fn open(path: &Path, flags: u32) -> io::Result<OwnedFd> {
    let name = name(path)?;
    descriptor(OBJ_GET, &mut [name.as_ptr() as u64, pair(0, flags), 0, 0])
}

pub fn lookup(map: &OwnedFd, key: u64) -> io::Result<Option<[u64; 4]>> {
    let mut value = [0u64; 4];
    let found = call(
        MAP_LOOKUP_ELEM,
        &mut [
            pair(map.as_raw_fd() as u32, 0),
            &raw const key as u64,
            value.as_mut_ptr() as u64,
            0,
        ],
    );
    match found {
        Ok(_) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn update(map: &OwnedFd, key: u64, value: [u64; 4]) -> io::Result<()> {
    call(
        MAP_UPDATE_ELEM,
        &mut [
            pair(map.as_raw_fd() as u32, 0),
            &raw const key as u64,
            value.as_ptr() as u64,
            0,
        ],
    )
    .map(|_| ())
}

pub fn file_system(path: &Path) -> io::Result<i64> {
    let name = name(path)?;
    let mut found = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(name.as_ptr(), found.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { found.assume_init() }.f_type)
}

pub fn mount_bpf(path: &Path) -> io::Result<()> {
    let target = name(path)?;
    let kind = c"bpf";
    let done = unsafe {
        libc::mount(
            kind.as_ptr(),
            target.as_ptr(),
            kind.as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    if done != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
