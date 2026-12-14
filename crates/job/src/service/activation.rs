use std::ffi::OsString;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

use super::message;
use super::status::{Status, tagged};

const FIRST: i32 = 3;
const NAME: &str = "job";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Manager,
    Option,
    Starter,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Manager => "LISTEN_FDS",
            Source::Option => "--listen-fd",
            Source::Starter => "the starter on demand",
        }
    }

    pub fn owned(self) -> bool {
        self == Source::Starter
    }
}

pub struct Inherited {
    pub listener: UnixListener,
    pub path: PathBuf,
    pub source: Source,
}

pub struct Passed {
    pub fds: Option<OsString>,
    pub pid: Option<OsString>,
    pub names: Option<OsString>,
}

fn unusable(text: String) -> io::Error {
    tagged(Status::Unusable, io::Error::other(text))
}

fn number(value: &Option<OsString>) -> Option<u64> {
    value.as_ref()?.to_str()?.parse().ok()
}

fn option(value: &str) -> io::Result<i32> {
    value.parse().ok().filter(|fd| *fd > 2).ok_or_else(|| {
        tagged(
            Status::Usage,
            io::Error::other(message(
                "--listen-fd needs the number of an open descriptor above 2, not {value}",
                &[("value", value.to_owned())],
            )),
        )
    })
}

fn chosen(passed: &Passed) -> io::Result<Option<i32>> {
    if number(&passed.pid) != Some(u64::from(std::process::id())) {
        return Ok(None);
    }
    let Some(count) = number(&passed.fds).filter(|count| *count > 0) else {
        return Ok(None);
    };
    let last = FIRST + i32::try_from(count).unwrap_or(i32::MAX - FIRST);
    for fd in FIRST..last {
        super::ready::close_on_exec(fd).map_err(|error| {
            unusable(message(
                "LISTEN_FDS passes descriptor {fd}, which is not open: {error}",
                &[("fd", fd.to_string()), ("error", error.to_string())],
            ))
        })?;
    }
    if count == 1 {
        return Ok(Some(FIRST));
    }
    let Some(index) = named(passed.names.as_ref(), count) else {
        return Err(unusable(message(
            "LISTEN_FDS passes {count} descriptors and none is named {name} in LISTEN_FDNAMES; pass one socket, or name the job socket with FileDescriptorName={name}",
            &[("count", count.to_string()), ("name", NAME.to_owned())],
        )));
    };
    let fd = FIRST + i32::try_from(index).unwrap_or(0);
    for other in (FIRST..last).filter(|other| *other != fd) {
        unsafe { libc::close(other) };
    }
    Ok(Some(fd))
}

fn named(names: Option<&OsString>, count: u64) -> Option<usize> {
    names?
        .to_string_lossy()
        .split(':')
        .position(|name| name == NAME)
        .filter(|index| (*index as u64) < count)
}

fn socket_option(fd: i32, name: libc::c_int) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            name,
            (&mut value as *mut libc::c_int).cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

fn checked(fd: i32, source: Source) -> io::Result<Inherited> {
    let refused = |what: &str| {
        unusable(message(
            "the descriptor {fd} from {source} is not {what}",
            &[
                ("fd", fd.to_string()),
                ("source", source.name().to_owned()),
                ("what", message(what, &[])),
            ],
        ))
    };
    super::ready::close_on_exec(fd).map_err(|_| refused("an open descriptor"))?;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 || stat.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err(refused("a socket"));
    }
    if socket_option(fd, libc::SO_DOMAIN).ok() != Some(libc::AF_UNIX)
        || socket_option(fd, libc::SO_TYPE).ok() != Some(libc::SOCK_STREAM)
    {
        return Err(refused("a Unix stream socket"));
    }
    if socket_option(fd, libc::SO_ACCEPTCONN).ok() != Some(1) {
        return Err(refused("a listening socket"));
    }
    let listener = UnixListener::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let path = listener
        .local_addr()
        .ok()
        .and_then(|address| address.as_pathname().map(PathBuf::from))
        .filter(|path| path.is_absolute())
        .ok_or_else(|| refused("bound to a path in the file system"))?;
    listener.set_nonblocking(false)?;
    Ok(Inherited {
        listener,
        path,
        source,
    })
}

static STARTER: std::sync::Mutex<Option<(PathBuf, u64)>> = std::sync::Mutex::new(None);

pub fn abandon() {
    use std::os::unix::fs::MetadataExt;
    let Some((path, inode)) = STARTER.lock().unwrap_or_else(|p| p.into_inner()).take() else {
        return;
    };
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.ino() == inode) {
        let _ = std::fs::remove_file(&path);
    }
}

pub fn take(
    passed: &Passed,
    option: Option<&str>,
    on_demand: bool,
) -> io::Result<Option<Inherited>> {
    let from_manager = chosen(passed)?;
    let from_option = option.map(self::option).transpose()?;
    match (from_manager, from_option) {
        (Some(_), Some(_)) => Err(tagged(
            Status::Usage,
            io::Error::other(message(
                "a socket was passed both by LISTEN_FDS and by --listen-fd; pass it one way",
                &[],
            )),
        )),
        (Some(fd), None) => checked(fd, Source::Manager).map(Some),
        (None, Some(fd)) => {
            let inherited = checked(
                fd,
                if on_demand {
                    Source::Starter
                } else {
                    Source::Option
                },
            )?;
            if inherited.source == Source::Starter {
                use std::os::unix::fs::MetadataExt;
                if let Ok(meta) = std::fs::symlink_metadata(&inherited.path) {
                    *STARTER.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some((inherited.path.clone(), meta.ino()));
                }
            }
            Ok(Some(inherited))
        }
        (None, None) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_descriptor_named_job_is_chosen_only_among_those_passed() {
        let names = OsString::from("metrics:job:other");
        assert_eq!(named(Some(&names), 3), Some(1));
        assert_eq!(named(Some(&names), 1), None);
        assert_eq!(named(Some(&OsString::from("metrics:jobs")), 2), None);
        assert_eq!(named(None, 2), None);
    }
}
