use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

use crate::Options;

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Spawn {
        id: u64,
        cgroup: Option<PathBuf>,
        terminal: Option<PathBuf>,
        socket_group: Option<String>,
    },
    Signal {
        pid: i32,
        start_ticks: u64,
        signal: i32,
    },
    Auth {
        mode: String,
        user: String,
        values: Vec<String>,
    },
    RemoveRuntime {
        uid: u32,
    },
    OpenAs {
        uid: u32,
        flags: i32,
        path: PathBuf,
    },
    CgroupJoin {
        pid: i32,
        start_ticks: u64,
        cgroup: PathBuf,
    },
    Portal {
        pid: i32,
        start_ticks: u64,
    },
}

pub const PATH_HEX: usize = 2 * libc::PATH_MAX as usize;

pub const REQUEST_BYTES: usize = PATH_HEX + 64;

pub const OPEN_AS_FLAGS: i32 =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_PATH | libc::O_NONBLOCK | libc::O_NOFOLLOW;

pub const OPEN_AS_UNBLOCKED: i32 = libc::O_PATH | libc::O_NONBLOCK | libc::O_DIRECTORY;

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || !text.len().is_multiple_of(2) || text.len() > PATH_HEX {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

fn optional(word: &str) -> Option<PathBuf> {
    (word != "-").then(|| PathBuf::from(word))
}

fn start_time(word: &str) -> Result<u64, String> {
    word.parse()
        .ok()
        .filter(|ticks| *ticks != 0)
        .ok_or_else(|| format!("{word} is not a start time"))
}

pub fn parse(text: &str) -> Result<Request, String> {
    let words: Vec<&str> = text.split(' ').collect();
    match words.as_slice() {
        ["spawn", id, cgroup, terminal, group @ ..] if group.len() <= 1 => Ok(Request::Spawn {
            id: id
                .parse()
                .map_err(|_| format!("{id} is not a Job number"))?,
            cgroup: optional(cgroup),
            terminal: optional(terminal),
            socket_group: group
                .first()
                .filter(|group| **group != "-")
                .map(|group| (*group).to_owned()),
        }),
        ["signal", pid, ticks, signal] => Ok(Request::Signal {
            pid: pid.parse().map_err(|_| format!("{pid} is not a pid"))?,
            start_ticks: start_time(ticks)?,
            signal: signal
                .parse()
                .map_err(|_| format!("{signal} is not a signal"))?,
        }),
        ["cgroup-join", pid, ticks, cgroup] => Ok(Request::CgroupJoin {
            pid: pid.parse().map_err(|_| format!("{pid} is not a pid"))?,
            start_ticks: start_time(ticks)?,
            cgroup: PathBuf::from(cgroup),
        }),
        ["portal", pid, ticks] => Ok(Request::Portal {
            pid: pid.parse().map_err(|_| format!("{pid} is not a pid"))?,
            start_ticks: start_time(ticks)?,
        }),
        ["open-as", uid, flags, path] => Ok(Request::OpenAs {
            uid: uid
                .parse()
                .map_err(|_| format!("{uid} is not a user number"))?,
            flags: i32::from_str_radix(flags, 16)
                .map_err(|_| format!("{flags} is not a set of open flags"))?,
            path: PathBuf::from(
                <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(
                    from_hex(path).ok_or_else(|| "the path is not hexadecimal".to_owned())?,
                ),
            ),
        }),
        ["runtime-remove", uid] => Ok(Request::RemoveRuntime {
            uid: uid
                .parse()
                .map_err(|_| format!("{uid} is not a user number"))?,
        }),
        ["auth", user] => Ok(Request::Auth {
            mode: "user".to_owned(),
            user: (*user).to_owned(),
            values: Vec::new(),
        }),
        ["auth", mode, user, values @ ..] => Ok(Request::Auth {
            mode: (*mode).to_owned(),
            user: (*user).to_owned(),
            values: values.iter().map(|value| (*value).to_owned()).collect(),
        }),
        _ => Err(format!("unknown request {text}")),
    }
}

fn plain(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

fn under(path: &Path, root: &Path) -> bool {
    plain(path) && path.starts_with(root) && path != root
}

pub fn user_name(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && text.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn hex_value(text: &str) -> bool {
    !text.is_empty() && text.len() <= 1024 && text.chars().all(|c| c.is_ascii_hexdigit())
}

fn socket_group(text: &str) -> bool {
    let Some((number, name)) = text.split_once(':') else {
        return false;
    };
    number.chars().all(|c| c.is_ascii_digit())
        && number.parse::<u32>().is_ok()
        && !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

impl Request {
    pub fn check(&self, options: &Options) -> Result<String, String> {
        match self {
            Request::Spawn {
                id,
                cgroup,
                terminal,
                socket_group: group,
            } => {
                let directory = options.state.join("jobs").join(id.to_string());
                if !directory.is_dir() {
                    return Err(format!(
                        "there is no Job {id} in {}",
                        options.state.display()
                    ));
                }
                if let Some(path) = cgroup
                    && !under(path, &options.cgroup.join("jobs"))
                {
                    return Err(format!(
                        "{} is not a cgroup below {}",
                        path.display(),
                        options.cgroup.join("jobs").display()
                    ));
                }
                if let Some(path) = terminal
                    && !under(path, &options.state)
                    && !under(path, &options.runtime)
                {
                    return Err(format!(
                        "{} is neither in {} nor in {}",
                        path.display(),
                        options.state.display(),
                        options.runtime.display()
                    ));
                }
                if let Some(text) = group
                    && !socket_group(text)
                {
                    return Err(format!("{text} is not a socket group such as 961:job"));
                }
                Ok(format!("spawn Job {id}"))
            }
            Request::Signal { pid, signal, .. } => {
                if *pid <= 1 || !(1..=64).contains(signal) {
                    return Err(format!("signal {signal} to pid {pid} is not allowed"));
                }
                Ok(format!("signal {signal} to pid {pid}"))
            }
            Request::CgroupJoin { pid, cgroup, .. } => {
                if *pid <= 1 {
                    return Err(format!("pid {pid} does not join a Job"));
                }
                if !under(cgroup, &options.cgroup.join("jobs")) {
                    return Err(format!(
                        "{} is not a cgroup below {}",
                        cgroup.display(),
                        options.cgroup.join("jobs").display()
                    ));
                }
                Ok(format!("move pid {pid} into {}", cgroup.display()))
            }
            Request::Portal { pid, .. } => {
                if *pid <= 1 {
                    return Err(format!("pid {pid} is not read"));
                }
                Ok(format!("read the portal facts of pid {pid}"))
            }
            Request::OpenAs { uid, flags, path } => {
                if flags & !OPEN_AS_FLAGS != 0 {
                    return Err(format!("open flags {flags:#x} ask for more than reading"));
                }
                if flags & OPEN_AS_UNBLOCKED == 0 {
                    return Err(format!(
                        "open flags {flags:#x} could wait for ever; give O_PATH, O_NONBLOCK or O_DIRECTORY"
                    ));
                }
                if path.as_os_str().as_encoded_bytes().contains(&0) {
                    return Err("a NUL byte in the path".to_owned());
                }
                Ok(format!("open {} as uid {uid}", path.display()))
            }
            Request::RemoveRuntime { uid } => {
                use std::os::unix::fs::MetadataExt;
                let place = runtime_directory(*uid);
                let found = std::fs::symlink_metadata(&place)
                    .map_err(|error| format!("{}: {error}", place.display()))?;
                if !found.is_dir() || found.uid() != *uid {
                    return Err(format!(
                        "{} is not a directory of uid {uid}",
                        place.display()
                    ));
                }
                Ok(format!("remove {}", place.display()))
            }
            Request::Auth { mode, user, values } => {
                if options.auth.is_none() {
                    return Err("no verifier was named with --auth".to_owned());
                }
                if !user_name(user) {
                    return Err(format!("{user} is not a user name"));
                }
                let expected = match mode.as_str() {
                    "user" | "enroll" | "passwd" => 0,
                    "sign" => 3,
                    "counter" => 1,
                    _ => return Err(format!("{mode} is not a verification")),
                };
                if values.len() != expected || !values.iter().all(|value| hex_value(value)) {
                    return Err(format!("{mode} takes {expected} hexadecimal values"));
                }
                Ok(format!("{mode} for {user}"))
            }
        }
    }
}

pub fn runtime_directory(uid: u32) -> PathBuf {
    Path::new("/run/user").join(uid.to_string())
}

pub fn cgroup_of(pid: i32) -> Option<PathBuf> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let line = text.lines().find(|line| line.starts_with("0::"))?;
    let relative = line.trim_start_matches("0::").trim_start_matches('/');
    Some(Path::new("/sys/fs/cgroup").join(relative))
}

pub fn drop_bounding_set() -> bool {
    (0..64).all(|capability| {
        // SAFETY: PR_CAPBSET_DROP takes numbers only.
        let result = unsafe { libc::prctl(libc::PR_CAPBSET_DROP, capability, 0, 0, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL)
    })
}

pub fn start_ticks(pid: i32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = text.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse().ok()
}

pub struct Pidfd {
    fd: OwnedFd,
    pid: i32,
}

impl Pidfd {
    pub fn open(pid: i32) -> Result<Pidfd, String> {
        // SAFETY: pidfd_open takes numbers only.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        let fd = libc::c_int::try_from(raw)
            .ok()
            .filter(|fd| *fd >= 0)
            .ok_or_else(|| format!("pid {pid}: {}", std::io::Error::last_os_error()))?;
        Ok(Pidfd {
            // SAFETY: pidfd_open returned fd as a new descriptor of this process that nothing else owns.
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            pid,
        })
    }

    pub fn raw(&self) -> libc::c_int {
        self.fd.as_raw_fd()
    }

    pub fn send(&self, signal: i32) -> Result<(), String> {
        // SAFETY: a null siginfo asks the kernel to fill one in, and the rest are numbers and an open descriptor.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if sent == 0 {
            Ok(())
        } else {
            Err(format!(
                "signal {signal} to pid {}: {}",
                self.pid,
                std::io::Error::last_os_error()
            ))
        }
    }
}

fn same_process(pidfd: &Pidfd, expected_ticks: u64) -> Result<(), String> {
    if expected_ticks == 0 || start_ticks(pidfd.pid) != Some(expected_ticks) {
        return Err(format!(
            "pid {} is not the process that was meant",
            pidfd.pid
        ));
    }
    Ok(())
}

fn no_new_privileges(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("NoNewPrivs:"))
            .is_some_and(|value| value.trim() == "1")
    })
}

pub fn join_allowed(pidfd: &Pidfd, expected_ticks: u64) -> Result<(), String> {
    let pid = pidfd.pid;
    same_process(pidfd, expected_ticks)?;
    if !no_new_privileges(pid) {
        return Err(format!("pid {pid} has not set no_new_privs"));
    }
    cgroup_of(pid).ok_or_else(|| format!("pid {pid} does not exist"))?;
    Ok(())
}

pub fn join_confirmed(pidfd: &Pidfd, cgroup: &Path) -> Result<(), String> {
    let pid = pidfd.pid;
    pidfd.send(0).map_err(|_| {
        format!(
            "pid {pid} ended while it was moved into {}",
            cgroup.display()
        )
    })?;
    match cgroup_of(pid) {
        Some(found) if found == cgroup => Ok(()),
        found => Err(format!(
            "pid {pid} is in {} after the move, not in {}",
            found.map_or_else(|| "no cgroup".to_owned(), |path| path.display().to_string()),
            cgroup.display()
        )),
    }
}

const FACT_BYTES: usize = 512;

fn hex_of(bytes: Option<Vec<u8>>) -> String {
    match bytes {
        Some(bytes) if !bytes.is_empty() => bytes
            .iter()
            .take(FACT_BYTES)
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        _ => "-".to_owned(),
    }
}

pub fn portal_facts(
    options: &Options,
    pidfd: &Pidfd,
    expected_ticks: u64,
) -> Result<String, String> {
    use std::os::unix::ffi::OsStrExt;
    let pid = pidfd.pid;
    let cgroup = cgroup_of(pid).ok_or_else(|| format!("pid {pid} does not exist"))?;
    if !under(&cgroup, &options.cgroup.join("jobs")) {
        return Err(format!(
            "pid {pid} is in {}, which is not a Job's cgroup",
            cgroup.display()
        ));
    }
    same_process(pidfd, expected_ticks)?;
    let base = PathBuf::from(format!("/proc/{pid}"));
    let link = |name: &str| {
        std::fs::read_link(base.join(name))
            .ok()
            .map(|path| path.as_os_str().as_bytes().to_vec())
    };
    let status = std::fs::read_to_string(base.join("status"))
        .ok()
        .map(|text| {
            text.lines()
                .filter(|line| line.starts_with("Seccomp:") || line.starts_with("NoNewPrivs:"))
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes()
        });
    let facts = [
        hex_of(link("exe")),
        hex_of(status),
        hex_of(std::fs::read(base.join("stat")).ok()),
        hex_of(link("fd/0")),
        hex_of(link("fd/1")),
        hex_of(link("fd/2")),
    ];
    same_process(pidfd, expected_ticks)?;
    Ok(format!("ok {}", facts.join(" ")))
}

pub fn signal_allowed(options: &Options, pidfd: &Pidfd, expected_ticks: u64) -> Result<(), String> {
    let pid = pidfd.pid;
    let cgroup = cgroup_of(pid).ok_or_else(|| format!("pid {pid} does not exist"))?;
    let jobs = options.cgroup.join("jobs");
    let shims = options.cgroup.join("shims");
    if !under(&cgroup, &jobs) && cgroup != shims {
        return Err(format!(
            "pid {pid} is in {}, which is neither a Job's cgroup nor the supervisors'",
            cgroup.display()
        ));
    }
    same_process(pidfd, expected_ticks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        Options {
            user: "jobd".to_owned(),
            state: std::env::temp_dir(),
            runtime: PathBuf::from("/run/job"),
            cgroup: PathBuf::from("/sys/fs/cgroup/job"),
            image: PathBuf::from("/usr/bin/job"),
            auth: None,
            program: Vec::new(),
        }
    }

    #[test]
    fn requests_are_read_from_one_line() {
        assert_eq!(
            parse("signal 42 1234 15"),
            Ok(Request::Signal {
                pid: 42,
                start_ticks: 1234,
                signal: 15
            })
        );
        assert!(matches!(
            parse("spawn 7 /sys/fs/cgroup/job/jobs/7 - 961:job"),
            Ok(Request::Spawn {
                id: 7,
                terminal: None,
                ..
            })
        ));
        assert!(parse("exec /bin/sh").is_err());
    }

    #[test]
    fn an_open_as_the_owner_carries_its_path_in_hexadecimal() {
        assert_eq!(
            parse("open-as 1000 10000 2f726f6f742f612062"),
            Ok(Request::OpenAs {
                uid: 1000,
                flags: libc::O_DIRECTORY,
                path: PathBuf::from("/root/a b"),
            })
        );
        assert!(parse("open-as 1000 0 2f7").is_err());
        assert!(parse("open-as 1000 0 zz").is_err());
        assert!(parse("open-as root 0 2f").is_err());
    }

    #[test]
    fn the_portal_facts_are_asked_for_one_process_by_its_start_time() {
        assert_eq!(
            parse("portal 350 4711"),
            Ok(Request::Portal {
                pid: 350,
                start_ticks: 4711
            })
        );
        assert!(parse("portal 350 0").is_err());
        assert!(parse("portal 1 4711").is_ok_and(|request| request.check(&options()).is_err()));
        assert!(parse("portal shell 4711").is_err());
    }

    #[test]
    fn a_process_joins_only_a_job_cgroup_of_the_service() {
        let join = |pid, cgroup: &str| Request::CgroupJoin {
            pid,
            start_ticks: 1234,
            cgroup: PathBuf::from(cgroup),
        };
        assert!(
            join(4242, "/sys/fs/cgroup/job/jobs/7")
                .check(&options())
                .is_ok()
        );
        assert!(
            join(4242, "/sys/fs/cgroup/job/jobs")
                .check(&options())
                .is_err()
        );
        assert!(
            join(4242, "/sys/fs/cgroup/job/jobs/../../other")
                .check(&options())
                .is_err()
        );
        assert!(
            join(4242, "/sys/fs/cgroup/system")
                .check(&options())
                .is_err()
        );
        assert!(
            join(1, "/sys/fs/cgroup/job/jobs/7")
                .check(&options())
                .is_err()
        );
        assert_eq!(
            parse("cgroup-join 4242 1234 /sys/fs/cgroup/job/jobs/7"),
            Ok(join(4242, "/sys/fs/cgroup/job/jobs/7"))
        );
        assert!(parse("cgroup-join 4242 /sys/fs/cgroup/job/jobs/7").is_err());
        assert!(parse("cgroup-join 4242 0 /sys/fs/cgroup/job/jobs/7").is_err());
    }

    #[test]
    fn an_open_as_the_owner_only_reads() {
        let reading = |flags| Request::OpenAs {
            uid: 1000,
            flags,
            path: PathBuf::from("/root"),
        };
        assert!(
            reading(libc::O_RDONLY | libc::O_NONBLOCK)
                .check(&options())
                .is_ok()
        );
        assert!(
            reading(libc::O_PATH | libc::O_DIRECTORY)
                .check(&options())
                .is_ok()
        );
        assert!(
            reading(libc::O_RDONLY | libc::O_DIRECTORY)
                .check(&options())
                .is_ok()
        );
        assert!(reading(libc::O_RDONLY).check(&options()).is_err());
        assert!(reading(libc::O_NOFOLLOW).check(&options()).is_err());
        for flags in [
            libc::O_WRONLY,
            libc::O_RDWR,
            libc::O_CREAT,
            libc::O_TRUNC,
            libc::O_APPEND,
        ] {
            assert!(reading(flags).check(&options()).is_err(), "{flags:#x}");
        }
    }

    #[test]
    fn paths_must_stay_below_their_roots() {
        let options = options();
        let escape = Request::Spawn {
            id: 1,
            cgroup: Some(PathBuf::from("/sys/fs/cgroup/job/jobs/../../system")),
            terminal: None,
            socket_group: None,
        };
        assert!(escape.check(&options).is_err());
        assert!(!under(
            Path::new("/sys/fs/cgroup/job/jobs"),
            Path::new("/sys/fs/cgroup/job/jobs")
        ));
        assert!(under(
            Path::new("/sys/fs/cgroup/job/jobs/3"),
            Path::new("/sys/fs/cgroup/job/jobs")
        ));
    }

    #[test]
    fn a_signal_without_a_start_time_is_refused() {
        assert!(parse("signal 4242 0 15").is_err());
        assert!(parse("signal 4242 x 15").is_err());
        assert!(parse("signal 4242 1234 15").is_ok());
        let own = Pidfd::open(std::process::id() as i32);
        assert!(own.is_ok_and(|pidfd| signal_allowed(&options(), &pidfd, 0).is_err()));
    }

    #[test]
    fn signals_to_process_one_or_out_of_range_are_refused() {
        let options = options();
        assert!(
            Request::Signal {
                pid: 1,
                start_ticks: 0,
                signal: 15
            }
            .check(&options)
            .is_err()
        );
        assert!(
            Request::Signal {
                pid: 9,
                start_ticks: 0,
                signal: 99
            }
            .check(&options)
            .is_err()
        );
        assert!(!socket_group("961:Job"));
        assert!(socket_group("961:job"));
        assert!(!socket_group("4294967296:job"));
        assert!(!socket_group("+961:job"));
        assert!(!socket_group(":job"));
    }

    #[test]
    fn a_verification_needs_a_verifier_and_a_plain_user_name() {
        let mut options = options();
        let alice = Request::Auth {
            mode: "user".to_owned(),
            user: "alice".to_owned(),
            values: Vec::new(),
        };
        assert!(alice.check(&options).is_err());
        options.auth = Some(PathBuf::from("/usr/bin/job-auth"));
        assert!(alice.check(&options).is_ok());
        assert_eq!(parse("auth alice"), Ok(alice));
        assert!(parse("auth sign alice ab cd 0f").is_ok_and(|r| r.check(&options).is_ok()));
        assert!(parse("auth sign alice ab cd").is_ok_and(|r| r.check(&options).is_err()));
        assert!(parse("auth exec alice").is_ok_and(|r| r.check(&options).is_err()));
        assert!(parse("auth sign alice ab cd x/").is_ok_and(|r| r.check(&options).is_err()));
        for name in ["", "Alice", "a:b", "../x", "-x", "a b"] {
            assert!(
                Request::Auth {
                    mode: "user".to_owned(),
                    user: name.to_owned(),
                    values: Vec::new(),
                }
                .check(&options)
                .is_err(),
                "{name:?}"
            );
        }
    }

    #[test]
    fn a_spawn_takes_at_most_one_socket_group() {
        let spawn = |text| {
            parse(text).map(|request| match request {
                Request::Spawn { socket_group, .. } => socket_group,
                _ => Some("not a spawn".to_owned()),
            })
        };
        assert_eq!(spawn("spawn 7 - -"), Ok(None));
        assert_eq!(spawn("spawn 7 - - -"), Ok(None));
        assert_eq!(spawn("spawn 7 - - 961:job"), Ok(Some("961:job".to_owned())));
        assert!(spawn("spawn 7 - - 961:job x").is_err());
    }

    fn child(no_new_privs: bool) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new("sleep");
        command.arg("30");
        if no_new_privs {
            // SAFETY: no_new_privileges makes one prctl call, which allocates nothing and takes no lock.
            unsafe { command.pre_exec(job_sys::process::no_new_privileges) };
        }
        match command.spawn() {
            Ok(child) => child,
            Err(error) => unreachable!("sleep: {error}"),
        }
    }

    fn joining(child: &std::process::Child, ticks: Option<u64>) -> Result<(), String> {
        let pid = child.id() as i32;
        let pidfd = Pidfd::open(pid)?;
        let ticks = ticks.or_else(|| start_ticks(pid)).unwrap_or(0);
        join_allowed(&pidfd, ticks)
    }

    fn ended(mut child: std::process::Child) {
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn a_process_joins_only_with_no_new_privs_set() {
        let without = child(false);
        let refused = joining(&without, None);
        ended(without);
        assert!(refused.is_err_and(|message| message.contains("no_new_privs")));
        let with = child(true);
        let allowed = joining(&with, None);
        ended(with);
        assert_eq!(allowed, Ok(()));
    }

    #[test]
    fn a_process_joins_only_when_it_is_the_one_that_was_meant() {
        let with = child(true);
        let refused = joining(&with, Some(1));
        ended(with);
        assert!(refused.is_err_and(|message| message.contains("not the process that was meant")));
    }

    #[test]
    fn a_process_below_the_service_may_join_as_an_ssh_session_of_a_service_sshd_does() {
        let with = child(true);
        let allowed = joining(&with, None);
        ended(with);
        assert!(allowed.is_ok(), "{allowed:?}");
    }

    #[test]
    fn a_move_is_confirmed_only_into_the_cgroup_named() {
        let with = child(true);
        let pid = with.id() as i32;
        let pidfd = Pidfd::open(pid);
        let found = cgroup_of(pid);
        let elsewhere = pidfd
            .as_ref()
            .map_err(Clone::clone)
            .map(|pidfd| join_confirmed(pidfd, Path::new("/sys/fs/cgroup/job/jobs/7")));
        let here = match (&pidfd, &found) {
            (Ok(pidfd), Some(found)) => join_confirmed(pidfd, found),
            _ => Err("no pidfd or cgroup".to_owned()),
        };
        ended(with);
        let gone = pidfd.map(|pidfd| join_confirmed(&pidfd, &found.unwrap_or_default()));
        assert!(elsewhere.is_ok_and(|confirmed| confirmed.is_err()));
        assert_eq!(here, Ok(()));
        assert!(
            gone.is_ok_and(|confirmed| confirmed.is_err_and(|message| message.contains("ended")))
        );
    }

    struct Xorshift(u64);

    impl Xorshift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound.max(1) as u64) as usize
        }
    }

    fn generated(valid: &[Vec<u8>], random: &mut Xorshift, round: usize) -> Vec<u8> {
        let mut line = valid[round % valid.len()].clone();
        match round % 4 {
            0 => {
                let length = random.below(513);
                line = (0..length).map(|_| random.next() as u8).collect();
            }
            1 => {
                let at = random.below(line.len());
                line[at] ^= 1 << random.below(8);
            }
            2 => line.truncate(random.below(line.len() + 1)),
            _ => {
                let start = random.below(line.len());
                let end = start + random.below(line.len() - start + 1);
                let span = line[start..end].to_vec();
                let at = random.below(line.len() + 1);
                line.splice(at..at, span);
            }
        }
        line
    }

    #[test]
    fn a_runtime_directory_is_named_by_number_and_must_belong_to_it() {
        assert!(parse("runtime-remove ../0").is_err());
        assert!(parse("runtime-remove 1001 x").is_err());
        assert_eq!(
            parse("runtime-remove 1001"),
            Ok(Request::RemoveRuntime { uid: 1001 })
        );
        assert_eq!(runtime_directory(1001), Path::new("/run/user/1001"));
        let absent = Request::RemoveRuntime { uid: u32::MAX - 7 };
        assert!(absent.check(&options()).is_err());
    }

    #[test]
    fn parse_never_panics_on_generated_lines() {
        let valid = [
            b"spawn 7 /sys/fs/cgroup/job/jobs/7 - 961:job".to_vec(),
            b"signal 42 1234 15".to_vec(),
            b"auth sign alice 0a 0b 0c".to_vec(),
            b"cgroup-join 4242 1234 /sys/fs/cgroup/job/jobs/7".to_vec(),
        ];
        let mut random = Xorshift(0x9E37_79B9_7F4A_7C15);
        let mut answered = 0;
        for round in 0..20000 {
            let line = generated(&valid, &mut random, round);
            let text = String::from_utf8_lossy(&line);
            let _ = parse(&text).map(|request| request.check(&options()));
            answered += 1;
        }
        assert_eq!(answered, 20000);
    }
}
