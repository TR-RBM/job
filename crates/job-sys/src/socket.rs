use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

const DESCRIPTOR: usize = size_of::<RawFd>();
const WORD: usize = size_of::<u64>();

fn too_many() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "too many descriptors for one message",
    )
}

fn payload(count: usize) -> io::Result<u32> {
    count
        .checked_mul(DESCRIPTOR)
        .and_then(|bytes| u32::try_from(bytes).ok())
        .ok_or_else(too_many)
}

fn space(payload: u32) -> io::Result<usize> {
    // SAFETY: CMSG_SPACE only computes a size from its argument and touches no memory.
    let space = unsafe { libc::CMSG_SPACE(payload) };
    usize::try_from(space).map_err(|_| too_many())
}

fn control(space: usize) -> Vec<u64> {
    vec![0u64; space.div_ceil(WORD)]
}

#[allow(
    clippy::useless_conversion,
    reason = "msg_controllen is a usize with glibc and a u32 with musl"
)]
fn attach(message: &mut libc::msghdr, control: &mut [u64], space: usize) -> io::Result<()> {
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = space.try_into().map_err(|_| too_many())?;
    Ok(())
}

pub fn send(
    socket: BorrowedFd<'_>,
    bytes: &[u8],
    descriptors: &[BorrowedFd<'_>],
) -> io::Result<usize> {
    let payload = payload(descriptors.len())?;
    let space = if descriptors.is_empty() {
        0
    } else {
        space(payload)?
    };
    let mut control = control(space);
    let mut part = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: msghdr is a C struct of integers and pointers, for which all zero bytes are a valid value.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    if !descriptors.is_empty() {
        attach(&mut message, &mut control, space)?;
        // SAFETY: message points at a control buffer of space bytes that lives in this function.
        let header = unsafe { libc::CMSG_FIRSTHDR(&message) };
        if header.is_null() {
            return Err(too_many());
        }
        // SAFETY: cmsghdr is a C struct of integers, for which all zero bytes are a valid value.
        let mut filled: libc::cmsghdr = unsafe { std::mem::zeroed() };
        filled.cmsg_level = libc::SOL_SOCKET;
        filled.cmsg_type = libc::SCM_RIGHTS;
        // SAFETY: CMSG_LEN only computes a size from its argument and touches no memory.
        filled.cmsg_len = unsafe { libc::CMSG_LEN(payload) } as _;
        // SAFETY: header is the first header of a buffer of u64 words, so it is aligned for cmsghdr, and CMSG_SPACE made room for it.
        unsafe { header.write(filled) };
        let raws: Vec<RawFd> = descriptors.iter().map(AsRawFd::as_raw_fd).collect();
        // SAFETY: header is a valid header of the control buffer built above.
        let data = unsafe { libc::CMSG_DATA(header) };
        // SAFETY: CMSG_SPACE made room for payload bytes after the header, raws holds exactly that many bytes, and the two do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(raws.as_ptr().cast::<u8>(), data, raws.len() * DESCRIPTOR)
        };
    }
    // SAFETY: message and everything it points to live until sendmsg returns, and sendmsg only reads them.
    let written = unsafe { libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL) };
    usize::try_from(written).map_err(|_| io::Error::last_os_error())
}

pub fn receive(
    socket: BorrowedFd<'_>,
    buffer: &mut [u8],
    most: usize,
) -> io::Result<(usize, Vec<OwnedFd>)> {
    let space = space(payload(most.max(1))?)?;
    let mut control = control(space);
    let mut part = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // SAFETY: msghdr is a C struct of integers and pointers, for which all zero bytes are a valid value.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    attach(&mut message, &mut control, space)?;
    // SAFETY: message points at buffer and at the control buffer, both writable and alive until recvmsg returns.
    let read = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) };
    let read = usize::try_from(read).map_err(|_| io::Error::last_os_error())?;
    let mut received = Vec::new();
    // SAFETY: recvmsg left message pointing at the control buffer, with msg_controllen set to the bytes it filled.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(&message) };
    while !header.is_null() {
        // SAFETY: header lies inside the control buffer, the kernel aligned it, and it is read as a copy.
        let found = unsafe { header.read_unaligned() };
        if found.cmsg_level == libc::SOL_SOCKET && found.cmsg_type == libc::SCM_RIGHTS {
            // SAFETY: CMSG_LEN only computes a size from its argument and touches no memory.
            let start = unsafe { libc::CMSG_LEN(0) } as usize;
            let count = (found.cmsg_len as usize).saturating_sub(start) / DESCRIPTOR;
            // SAFETY: header is a valid header of the control buffer filled by recvmsg.
            let data = unsafe { libc::CMSG_DATA(header) }.cast::<RawFd>();
            for index in 0..count {
                // SAFETY: the kernel wrote count descriptors after this header, so index stays inside the control buffer.
                let at = unsafe { data.add(index) };
                // SAFETY: at points at a descriptor number the kernel wrote, read as a copy without alignment.
                let raw = unsafe { at.read_unaligned() };
                // SAFETY: SCM_RIGHTS installed raw as a new descriptor of this process that nothing else owns.
                received.push(unsafe { OwnedFd::from_raw_fd(raw) });
            }
        }
        // SAFETY: message and header still describe the control buffer filled by recvmsg.
        header = unsafe { libc::CMSG_NXTHDR(&message, header) };
    }
    if message.msg_flags & libc::MSG_TRUNC != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the message was longer than the buffer",
        ));
    }
    if message.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "more descriptors came than were expected; all were closed",
        ));
    }
    Ok((read, received))
}

fn option<T>(socket: BorrowedFd<'_>, name: libc::c_int, value: &mut T) -> io::Result<usize> {
    let mut length = libc::socklen_t::try_from(size_of::<T>()).map_err(io::Error::other)?;
    // SAFETY: value is a valid, writable T of length bytes, and getsockopt writes at most length bytes into it.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            name,
            std::ptr::from_mut(value).cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    usize::try_from(length).map_err(io::Error::other)
}

pub fn option_int(socket: BorrowedFd<'_>, name: libc::c_int) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    option(socket, name, &mut value)?;
    Ok(value)
}

pub fn peer(socket: BorrowedFd<'_>) -> io::Result<libc::ucred> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    option(socket, libc::SO_PEERCRED, &mut credentials)?;
    Ok(credentials)
}

pub fn peer_pidfd(socket: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    let mut raw: libc::c_int = -1;
    option(socket, libc::SO_PEERPIDFD, &mut raw)?;
    if raw < 0 {
        return Err(io::Error::other("the kernel gave no pidfd for the peer"));
    }
    // SAFETY: SO_PEERPIDFD installed raw as a new descriptor of this process that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

pub fn peer_groups(socket: BorrowedFd<'_>) -> io::Result<Vec<u32>> {
    let mut groups: Vec<libc::gid_t> = vec![0; 64];
    loop {
        let bytes = groups.len().saturating_mul(size_of::<libc::gid_t>());
        let mut length = libc::socklen_t::try_from(bytes).map_err(io::Error::other)?;
        // SAFETY: groups is a writable buffer of length bytes, and getsockopt writes at most length bytes into it.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERGROUPS,
                groups.as_mut_ptr().cast(),
                &mut length,
            )
        };
        let count = usize::try_from(length).map_err(io::Error::other)? / size_of::<libc::gid_t>();
        if result == 0 {
            groups.truncate(count);
            return Ok(groups);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ERANGE) || count <= groups.len() {
            return Err(error);
        }
        groups.resize(count, 0);
    }
}

fn address(path: &std::path::Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: sockaddr_un is a C struct of integers and a byte array, for which all zero bytes are a valid value.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the socket path is too long or holds a NUL byte",
        ));
    }
    for (place, byte) in address.sun_path.iter_mut().zip(bytes) {
        *place = *byte as libc::c_char;
    }
    let length = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    let length = libc::socklen_t::try_from(length).map_err(io::Error::other)?;
    Ok((address, length))
}

pub fn connect_by(
    path: &std::path::Path,
    deadline: Option<std::time::Instant>,
) -> io::Result<std::os::unix::net::UnixStream> {
    let Some(deadline) = deadline else {
        return std::os::unix::net::UnixStream::connect(path);
    };
    let (address, length) = address(path)?;
    // SAFETY: socket takes plain integer arguments and returns a new descriptor or -1.
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket returned raw as a new descriptor of this process that nothing else owns.
    let owned = unsafe { OwnedFd::from_raw_fd(raw) };
    loop {
        // SAFETY: address is a valid sockaddr_un of length bytes that lives across the call.
        let result = unsafe {
            libc::connect(
                owned.as_raw_fd(),
                std::ptr::from_ref(&address).cast(),
                length,
            )
        };
        if result == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(io::Error::from(io::ErrorKind::TimedOut));
                }
                std::thread::sleep(left.min(std::time::Duration::from_millis(10)));
            }
            _ => return Err(error),
        }
    }
    let stream = std::os::unix::net::UnixStream::from(owned);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn a_listening_unix_stream_socket_tells_its_domain_type_and_state() {
        let directory = std::env::temp_dir().join(format!("job-sys-option-{}", std::process::id()));
        let _ = std::fs::remove_file(&directory);
        let listener = std::os::unix::net::UnixListener::bind(&directory).unwrap();
        let fd = std::os::fd::AsFd::as_fd(&listener);
        assert_eq!(option_int(fd, libc::SO_DOMAIN).unwrap(), libc::AF_UNIX);
        assert_eq!(option_int(fd, libc::SO_TYPE).unwrap(), libc::SOCK_STREAM);
        assert_eq!(option_int(fd, libc::SO_ACCEPTCONN).unwrap(), 1);
        let file = std::fs::File::open("/proc/self/exe").unwrap();
        assert!(option_int(std::os::fd::AsFd::as_fd(&file), libc::SO_TYPE).is_err());
        let _ = std::fs::remove_file(&directory);
    }

    #[test]
    fn descriptors_sent_with_bytes_arrive_with_them() {
        let (left, right) = UnixStream::pair().unwrap();
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        assert_eq!(
            send(left.as_fd(), b"one", &[theirs.as_fd(), theirs.as_fd()]).unwrap(),
            3
        );
        let mut buffer = [0u8; 16];
        let (read, received) = receive(right.as_fd(), &mut buffer, 4).unwrap();
        assert_eq!(&buffer[..read], b"one");
        assert_eq!(received.len(), 2);
        let mut passed = UnixStream::from(received.into_iter().next().unwrap());
        ours.write_all(b"x").unwrap();
        let mut byte = [0u8; 1];
        std::io::Read::read_exact(&mut passed, &mut byte).unwrap();
        assert_eq!(&byte, b"x");
    }

    #[test]
    fn more_descriptors_than_expected_are_refused() {
        let (left, right) = UnixStream::pair().unwrap();
        let (_ours, theirs) = UnixStream::pair().unwrap();
        send(left.as_fd(), b"many", &[theirs.as_fd(); 8]).unwrap();
        let mut buffer = [0u8; 16];
        let refused = receive(right.as_fd(), &mut buffer, 1).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn bytes_without_descriptors_arrive_alone() {
        let (left, right) = UnixStream::pair().unwrap();
        send(left.as_fd(), b"plain", &[]).unwrap();
        let mut buffer = [0u8; 16];
        let (read, received) = receive(right.as_fd(), &mut buffer, 1).unwrap();
        assert_eq!((&buffer[..read], received.len()), (&b"plain"[..], 0));
    }

    #[test]
    fn the_peer_of_a_socket_pair_is_this_process() {
        let (left, _right) = UnixStream::pair().unwrap();
        let found = peer(left.as_fd()).unwrap();
        assert_eq!(found.pid, i32::try_from(std::process::id()).unwrap());
        assert!(peer_groups(left.as_fd()).is_ok());
    }
}
