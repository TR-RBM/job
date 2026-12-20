pub fn uid() -> libc::uid_t {
    // SAFETY: getuid takes nothing, touches no memory and cannot fail.
    unsafe { libc::getuid() }
}

pub fn euid() -> libc::uid_t {
    // SAFETY: geteuid takes nothing, touches no memory and cannot fail.
    unsafe { libc::geteuid() }
}

pub fn gid() -> libc::gid_t {
    // SAFETY: getgid takes nothing, touches no memory and cannot fail.
    unsafe { libc::getgid() }
}

pub fn egid() -> libc::gid_t {
    // SAFETY: getegid takes nothing, touches no memory and cannot fail.
    unsafe { libc::getegid() }
}
