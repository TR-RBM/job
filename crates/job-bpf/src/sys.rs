use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::code::Insn;

const MAP_CREATE: libc::c_long = 0;
const MAP_LOOKUP_ELEM: libc::c_long = 1;
const MAP_UPDATE_ELEM: libc::c_long = 2;
const PROG_LOAD: libc::c_long = 5;
const OBJ_PIN: libc::c_long = 6;
const OBJ_GET: libc::c_long = 7;
const OBJ_GET_INFO_BY_FD: libc::c_long = 15;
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

const VALUE_BYTES: u32 = 32;

pub struct Map(OwnedFd);

impl AsFd for Map {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl AsRawFd for Map {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

unsafe fn call(command: libc::c_long, attr: &mut [u64]) -> io::Result<libc::c_long> {
    let size = std::mem::size_of_val(attr);
    // SAFETY: attr is a writable buffer of size bytes, and the caller vouches for every address it holds.
    let result = unsafe { libc::syscall(libc::SYS_bpf, command, attr.as_mut_ptr(), size) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

unsafe fn descriptor(command: libc::c_long, attr: &mut [u64]) -> io::Result<OwnedFd> {
    // SAFETY: the caller vouches for every address in attr.
    let fd = unsafe { call(command, attr) }?;
    let fd = RawFd::try_from(fd).map_err(io::Error::other)?;
    // SAFETY: the bpf call returned fd as a new descriptor of this process that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn pair(low: u32, high: u32) -> u64 {
    u64::from(low) | (u64::from(high) << 32)
}

fn name(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path holds a zero byte"))
}

pub fn create_map(key_size: u32, value_size: u32, entries: u32) -> io::Result<Map> {
    if value_size != VALUE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a map's values are four 64-bit numbers",
        ));
    }
    let mut attr = [0u64; 10];
    attr[0] = pair(MAP_TYPE_LRU_HASH, key_size);
    attr[1] = pair(value_size, entries);
    // SAFETY: attr holds only numbers for MAP_CREATE, no addresses.
    unsafe { descriptor(MAP_CREATE, &mut attr) }.map(Map)
}

pub fn create_ring(bytes: u32) -> io::Result<OwnedFd> {
    let mut attr = [0u64; 10];
    attr[0] = pair(MAP_TYPE_RINGBUF, 0);
    attr[1] = pair(0, bytes);
    // SAFETY: attr holds only numbers for MAP_CREATE, no addresses.
    unsafe { descriptor(MAP_CREATE, &mut attr) }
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
    // SAFETY: attr holds the addresses of program, license and log, which live until the call returns, with their lengths beside them.
    unsafe { descriptor(PROG_LOAD, &mut attr) }.map_err(|error| {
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
    // SAFETY: the attributes of LINK_CREATE given here are numbers and descriptors, no addresses.
    unsafe {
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
}

pub fn attach_tracepoint(program: &OwnedFd) -> io::Result<OwnedFd> {
    // SAFETY: a zero name address asks for the program's own tracepoint, and the rest is a descriptor.
    unsafe {
        descriptor(
            RAW_TRACEPOINT_OPEN,
            &mut [0, pair(program.as_raw_fd() as u32, 0), 0, 0],
        )
    }
}

pub fn pin(object: &impl AsRawFd, path: &Path) -> io::Result<()> {
    let name = name(path)?;
    // SAFETY: attr holds the address of name, a NUL-terminated string that lives until the call returns.
    unsafe {
        call(
            OBJ_PIN,
            &mut [
                name.as_ptr() as u64,
                pair(object.as_raw_fd() as u32, 0),
                0,
                0,
            ],
        )
    }
    .map(|_| ())
}

pub fn open(path: &Path, flags: u32) -> io::Result<OwnedFd> {
    let name = name(path)?;
    // SAFETY: attr holds the address of name, a NUL-terminated string that lives until the call returns.
    unsafe { descriptor(OBJ_GET, &mut [name.as_ptr() as u64, pair(0, flags), 0, 0]) }
}

pub fn open_map(path: &Path, flags: u32) -> io::Result<Map> {
    let map = open(path, flags)?;
    let mut info = [0u32; 20];
    let length = u32::try_from(std::mem::size_of_val(&info)).map_err(io::Error::other)?;
    // SAFETY: attr holds the address of info and its length, and info lives until the call returns.
    unsafe {
        call(
            OBJ_GET_INFO_BY_FD,
            &mut [
                pair(map.as_raw_fd() as u32, length),
                info.as_mut_ptr() as u64,
                0,
            ],
        )
    }?;
    if info[3] != VALUE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} holds values of {} bytes, not {VALUE_BYTES}",
                path.display(),
                info[3]
            ),
        ));
    }
    Ok(Map(map))
}

pub fn lookup(map: &Map, key: u64) -> io::Result<Option<[u64; 4]>> {
    let mut value = [0u64; 4];
    // SAFETY: Map holds only maps whose values are 32 bytes, the size of value, and key and value live until the call returns.
    let found = unsafe {
        call(
            MAP_LOOKUP_ELEM,
            &mut [
                pair(map.as_raw_fd() as u32, 0),
                &raw const key as u64,
                value.as_mut_ptr() as u64,
                0,
            ],
        )
    };
    match found {
        Ok(_) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn update(map: &Map, key: u64, value: [u64; 4]) -> io::Result<()> {
    // SAFETY: Map holds only maps whose values are 32 bytes, the size of value, and key and value live until the call returns.
    unsafe {
        call(
            MAP_UPDATE_ELEM,
            &mut [
                pair(map.as_raw_fd() as u32, 0),
                &raw const key as u64,
                value.as_ptr() as u64,
                0,
            ],
        )
    }
    .map(|_| ())
}

pub fn file_system(path: &Path) -> io::Result<i64> {
    let name = name(path)?;
    let mut found = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: name is a NUL-terminated CString, and found is room for one statfs that the call fills.
    if unsafe { libc::statfs(name.as_ptr(), found.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statfs returned 0, so it filled found.
    Ok(unsafe { found.assume_init() }.f_type)
}

pub fn mount_bpf(path: &Path) -> io::Result<()> {
    let target = name(path)?;
    let kind = c"bpf";
    // SAFETY: kind and target are NUL-terminated strings that live until the call returns, and the data pointer is null.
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
