pub fn terminal_pair() -> (std::fs::File, std::fs::File) {
    use std::os::fd::FromRawFd;
    let (mut master_fd, mut slave_fd) = (-1, -1);
    // SAFETY: the call fills both ints, and the null name, settings and size ask for nothing.
    let opened = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(opened, 0);
    for fd in [master_fd, slave_fd] {
        // SAFETY: F_SETFD takes numbers only.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: openpty returned master_fd as a new descriptor that nothing else owns.
    let master = unsafe { std::fs::File::from_raw_fd(master_fd) };
    // SAFETY: openpty returned slave_fd as a new descriptor that nothing else owns.
    let slave = unsafe { std::fs::File::from_raw_fd(slave_fd) };
    (master, slave)
}

pub fn controlling_terminal() -> std::io::Result<()> {
    job_sys::process::new_session()?;
    // SAFETY: TIOCSCTTY takes a number, and descriptor 0 is the terminal the child was given.
    if unsafe { libc::ioctl(0, libc::TIOCSCTTY, 0) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub fn readable(fd: std::os::fd::RawFd, limit_ms: i32) -> bool {
    let mut watched = [libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }];
    job_sys::process::poll(&mut watched, limit_ms).is_ok_and(|ready| ready > 0)
}
