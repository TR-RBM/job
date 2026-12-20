use std::ffi::CString;
use std::io;

pub struct NoNetwork {
    user_namespace: bool,
    uid_map: Vec<u8>,
    gid_map: Vec<u8>,
    setgroups: CString,
    uid_path: CString,
    gid_path: CString,
}

impl NoNetwork {
    pub fn prepare() -> NoNetwork {
        let uid = job_sys::ids::uid();
        let gid = job_sys::ids::gid();
        let path = |name: &str| CString::new(format!("/proc/self/{name}")).unwrap_or_default();
        NoNetwork {
            user_namespace: job_sys::ids::euid() != 0,
            uid_map: format!("{uid} {uid} 1").into_bytes(),
            gid_map: format!("{gid} {gid} 1").into_bytes(),
            setgroups: path("setgroups"),
            uid_path: path("uid_map"),
            gid_path: path("gid_map"),
        }
    }

    pub fn enters_user_namespace(&self) -> bool {
        self.user_namespace
    }

    pub fn enter(&self) -> io::Result<()> {
        if !self.user_namespace {
            // SAFETY: unshare takes flags only and touches no memory.
            if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
                return Err(io::Error::last_os_error());
            }
            return loopback_up();
        }
        // SAFETY: unshare takes flags only and touches no memory.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) } != 0 {
            return Err(io::Error::last_os_error());
        }
        job_sys::fs::write(&self.setgroups, b"deny")?;
        job_sys::fs::write(&self.uid_path, &self.uid_map)?;
        job_sys::fs::write(&self.gid_path, &self.gid_map)?;
        loopback_up()
    }
}

fn loopback_up() -> io::Result<()> {
    // SAFETY: socket takes numbers only.
    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if socket < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ifreq holds a name and a union of numbers, for which all zero bytes are a valid value.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (slot, byte) in request.ifr_name.iter_mut().zip(b"lo\0") {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: request is an ifreq with a NUL-terminated name, which SIOCGIFFLAGS fills.
    let result = if unsafe { libc::ioctl(socket, libc::SIOCGIFFLAGS as _, &mut request) } != 0 {
        -1
    } else {
        // SAFETY: SIOCGIFFLAGS filled the flags member of the union.
        let flags = unsafe { request.ifr_ifru.ifru_flags };
        request.ifr_ifru.ifru_flags = flags | libc::IFF_UP as libc::c_short;
        // SAFETY: request is the ifreq read above with the flags set, and the call only reads it.
        unsafe { libc::ioctl(socket, libc::SIOCSIFFLAGS as _, &request) }
    };
    let error = io::Error::last_os_error();
    // SAFETY: socket was opened above, is owned here, and is not used after this.
    unsafe { libc::close(socket) };
    if result == 0 { Ok(()) } else { Err(error) }
}

pub struct LinkedNetwork {
    user: std::fs::File,
    net: std::fs::File,
    resolver: CString,
    target: CString,
    root: CString,
    uid_map: Vec<u8>,
    gid_map: Vec<u8>,
    setgroups: CString,
    uid_path: CString,
    gid_path: CString,
}

impl LinkedNetwork {
    pub fn prepare(holder: i32, resolver: &std::path::Path) -> io::Result<LinkedNetwork> {
        let uid = job_sys::ids::uid();
        let gid = job_sys::ids::gid();
        let text = |t: &str| CString::new(t).map_err(io::Error::other);
        Ok(LinkedNetwork {
            user: std::fs::File::open(format!("/proc/{holder}/ns/user"))?,
            net: std::fs::File::open(format!("/proc/{holder}/ns/net"))?,
            resolver: CString::new(resolver.as_os_str().as_encoded_bytes())
                .map_err(io::Error::other)?,
            target: text("/etc/resolv.conf")?,
            root: text("/")?,
            uid_map: format!("{uid} 0 1").into_bytes(),
            gid_map: format!("{gid} 0 1").into_bytes(),
            setgroups: text("/proc/self/setgroups")?,
            uid_path: text("/proc/self/uid_map")?,
            gid_path: text("/proc/self/gid_map")?,
        })
    }

    pub fn enter(&self) -> io::Result<()> {
        use std::os::unix::io::AsRawFd;
        let check = |result: libc::c_int| {
            if result == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };
        // SAFETY: setns takes numbers only, and the namespace file is open.
        check(unsafe { libc::setns(self.user.as_raw_fd(), libc::CLONE_NEWUSER) })?;
        // SAFETY: setns takes numbers only, and the namespace file is open.
        check(unsafe { libc::setns(self.net.as_raw_fd(), libc::CLONE_NEWNET) })?;
        // SAFETY: unshare takes flags only and touches no memory.
        check(unsafe { libc::unshare(libc::CLONE_NEWNS) })?;
        // SAFETY: root is a NUL-terminated CString that lives until the call returns, and the other pointers are null.
        check(unsafe {
            libc::mount(
                std::ptr::null(),
                self.root.as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            )
        })?;
        // SAFETY: resolver and target are NUL-terminated CStrings that live until the call returns, and the other pointers are null.
        check(unsafe {
            libc::mount(
                self.resolver.as_ptr(),
                self.target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        })?;
        // SAFETY: unshare takes flags only and touches no memory.
        check(unsafe { libc::unshare(libc::CLONE_NEWUSER) })?;
        job_sys::fs::write(&self.setgroups, b"deny")?;
        job_sys::fs::write(&self.uid_path, &self.uid_map)?;
        job_sys::fs::write(&self.gid_path, &self.gid_map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unprivileged_supervisor_maps_itself_into_a_user_namespace() {
        let isolation = NoNetwork::prepare();
        assert_eq!(isolation.enters_user_namespace(), job_sys::ids::euid() != 0);
    }
}
