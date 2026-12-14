use std::io::{self, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::Mutex;

use super::message;

static DESCRIPTOR: Mutex<Option<OwnedFd>> = Mutex::new(None);
static WATCHDOG: Mutex<Option<u64>> = Mutex::new(None);

pub const WATCHDOG_VARIABLE: &str = "JOB_INIT_WATCHDOG";
const WATCHDOG_EVERY_MS: u64 = 5000;
static MANAGER: Mutex<Option<SocketAddr>> = Mutex::new(None);

pub const CLEARED: [&str; 4] = [
    "NOTIFY_SOCKET",
    "LISTEN_FDS",
    "LISTEN_PID",
    "LISTEN_FDNAMES",
];

pub fn close_on_exec(fd: i32) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn descriptor(text: &str) -> io::Result<()> {
    let fd: i32 = text.parse().ok().filter(|fd| *fd > 2).ok_or_else(|| {
        super::status::tagged(
            super::status::Status::Usage,
            io::Error::other(message(
                "--ready-fd needs the number of an open descriptor above 2, not {value}",
                &[("value", text.to_owned())],
            )),
        )
    })?;
    close_on_exec(fd).map_err(|error| {
        super::status::tagged(
            super::status::Status::Usage,
            io::Error::other(message(
                "--ready-fd {fd} is not an open descriptor: {error}",
                &[("fd", fd.to_string()), ("error", error.to_string())],
            )),
        )
    })?;
    *DESCRIPTOR.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(unsafe { OwnedFd::from_raw_fd(fd) });
    if std::env::var_os(WATCHDOG_VARIABLE).is_some() {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags >= 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }
        *WATCHDOG.lock().unwrap_or_else(|p| p.into_inner()) = Some(0);
    }
    Ok(())
}

pub fn watchdog(now_ms: u64) {
    let mut last = WATCHDOG.lock().unwrap_or_else(|p| p.into_inner());
    let Some(at) = *last else {
        return;
    };
    if now_ms.saturating_sub(at) < WATCHDOG_EVERY_MS {
        return;
    }
    *last = Some(now_ms);
    if let Some(fd) = DESCRIPTOR
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        let line = b"WATCHDOG=1\n";
        unsafe {
            libc::write(
                std::os::fd::AsRawFd::as_raw_fd(fd),
                line.as_ptr().cast(),
                line.len(),
            )
        };
    }
}

fn address(text: &str) -> Option<SocketAddr> {
    if let Some(name) = text.strip_prefix('@') {
        return SocketAddr::from_abstract_name(name.as_bytes()).ok();
    }
    text.starts_with('/')
        .then(|| SocketAddr::from_pathname(text).ok())
        .flatten()
}

pub fn adopt_manager(value: Option<std::ffi::OsString>) {
    let Some(value) = value else {
        return;
    };
    let text = value.to_string_lossy().into_owned();
    match address(&text) {
        Some(address) => *MANAGER.lock().unwrap_or_else(|p| p.into_inner()) = Some(address),
        None => super::log::warning(&message(
            "NOTIFY_SOCKET names {value}, which is neither a path nor an abstract socket; the service manager is not told when the service is ready",
            &[("value", text)],
        )),
    }
}

pub fn tell(lines: &[String]) {
    let Some(address) = MANAGER.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
        return;
    };
    let text = lines.join("\n");
    let sent =
        UnixDatagram::unbound().and_then(|socket| socket.send_to_addr(text.as_bytes(), &address));
    if let Err(error) = sent {
        super::log::warning(&message(
            "cannot tell the service manager {text}: {error}",
            &[
                ("text", text.replace('\n', " ")),
                ("error", error.to_string()),
            ],
        ));
    }
}

pub fn status(text: &str) {
    tell(&[format!("STATUS={}", text.replace('\n', " "))]);
}

fn finish(bytes: &[u8]) {
    if WATCHDOG.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
        if let Some(fd) = DESCRIPTOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            unsafe {
                libc::write(
                    std::os::fd::AsRawFd::as_raw_fd(fd),
                    bytes.as_ptr().cast(),
                    bytes.len(),
                )
            };
        }
        return;
    }
    if let Some(fd) = DESCRIPTOR.lock().unwrap_or_else(|p| p.into_inner()).take() {
        let mut file = std::fs::File::from(fd);
        if let Err(error) = file.write_all(bytes) {
            super::log::warning(&message(
                "cannot write to the readiness descriptor: {error}",
                &[("error", error.to_string())],
            ));
        }
    }
}

pub fn ready(summary: &str) {
    finish(b"READY=1\n");
    tell(&[
        "READY=1".to_owned(),
        format!("STATUS={}", summary.replace('\n', " ")),
        format!("MAINPID={}", std::process::id()),
    ]);
}

pub fn failed(reason: &str) {
    drop(DESCRIPTOR.lock().unwrap_or_else(|p| p.into_inner()).take());
    status(&reason.replace('\n', "; "));
}

pub fn stopping() {
    tell(&["STOPPING=1".to_owned()]);
}
