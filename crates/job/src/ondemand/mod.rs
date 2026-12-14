pub mod inside;
mod messages;
pub mod restart;
pub mod spawn;
pub mod stop;
pub mod system;
pub use messages::message;

use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::paths;
use crate::service::level::{self, Settings};
use crate::service::{record, startlock};

pub const LOG: &str = "service.log";

pub const LOG_ROTATE_BYTES: u64 = 1 << 20;
const PROBING: Duration = Duration::from_secs(5);
const PROBE_PAUSE: Duration = Duration::from_millis(20);

static QUIET: AtomicBool = AtomicBool::new(false);
static FAILED: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn quiet() {
    QUIET.store(true, Ordering::Relaxed);
}

pub enum Reach {
    OnDemand(Settings),
    Other(String),
}

pub fn reach() -> Reach {
    if paths::mode(&paths::process) == paths::Mode::System {
        return Reach::Other(message(
            "the system service is not running; it is started by the system's service manager (level 3)",
            &[],
        ));
    }
    match crate::config::Config::load() {
        Ok((config, source)) if config.service.starts_on_demand(source.as_deref()) => {
            Reach::OnDemand(config.service)
        }
        Ok((config, source)) if config.service.level.is_none() => Reach::Other(message(
            "the configuration {path} names no level under [service], so a service manager is taken to start the service and this client does not; add level = \"on-demand\" under [service] to let clients start it",
            &[(
                "path",
                source
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
            )],
        )),
        Ok(_) => Reach::Other(message(
            "the configuration names the level of the service under [service], so this client does not start it; start it through its service manager, or run jobd",
            &[],
        )),
        Err(error) => Reach::Other(message(
            "the configuration cannot be read, so no service is started: {error}",
            &[("error", error.to_string())],
        )),
    }
}

fn startable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn state() -> PathBuf {
    crate::store::Store::default_root()
}

fn reachable(own: &Path, state: &Path) -> io::Result<UnixStream> {
    let first = UnixStream::connect(own);
    let Err(error) = first else {
        return first;
    };
    if let Some(recorded) = record::read(state).map(|record| record.socket)
        && recorded != own
        && let Ok(stream) = UnixStream::connect(&recorded)
    {
        return Ok(stream);
    }
    Err(error)
}

pub struct Started {
    ready: OwnedFd,
    log: PathBuf,
    offset: u64,
    state: PathBuf,
    idle: Duration,
}

pub fn connect(own: &Path) -> Result<(UnixStream, Option<Started>), String> {
    let state = state();
    if let Some(failed) = FAILED.get() {
        if let Ok(stream) = reachable(own, &state) {
            return Ok((stream, None));
        }
        return Err(failed.clone());
    }
    let deadline = Instant::now() + PROBING;
    while Instant::now() < deadline {
        let error = match reachable(own, &state) {
            Ok(stream) => return Ok((stream, None)),
            Err(error) => error,
        };
        if !startable(&error) {
            return Err(unanswered(own, &error.to_string()));
        }
        let settings = match reach() {
            Reach::OnDemand(settings) => settings,
            Reach::Other(text) => {
                return Err(format!("{}; {text}", unanswered(own, &error.to_string())));
            }
        };
        if let Some(reason) = inside::job(&state) {
            return waited_inside(own, &state, &reason);
        }
        if inside::pid_namespace_init() {
            return Err(message(
                "this client is PID 1 of its PID namespace, so a service it started would end with it; run the container with an init (for example `docker run --init`) or start `jobd` as the container's main process",
                &[],
            ));
        }
        let Some(mut lock) = locked(&state)? else {
            continue;
        };
        if startlock::store_held(&state).map_err(|error| error.to_string())? {
            drop(lock);
            std::thread::sleep(PROBE_PAUSE);
            continue;
        }
        if let Some(place) = inside::any_job()
            && !QUIET.load(Ordering::Relaxed)
        {
            eprintln!(
                "[job] {}",
                message(
                    "note: this command runs inside {place}, so the service it starts lives in that Job's process tree and cgroup and ends when that Job ends",
                    &[("place", place)],
                )
            );
        }
        startlock::note(
            &mut lock,
            &format!(
                "job client (pid {}) starting the service",
                std::process::id()
            ),
        );
        return launch(&state, lock, &settings).map(|(stream, started)| (stream, Some(started)));
    }
    Err(message(
        "the service holds the state directory but answers at no socket this client can reach; `job doctor` checks the setup",
        &[],
    ))
}

fn unanswered(own: &Path, error: &str) -> String {
    message(
        "the daemon does not answer at {socket} ({error}); run the command directly, or start the daemon with `jobd`; `job doctor` checks the setup",
        &[
            ("socket", own.display().to_string()),
            ("error", error.to_owned()),
        ],
    )
}

fn locked(state: &Path) -> Result<Option<fs::File>, String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state)
        .map_err(|error| error.to_string())?;
    let file = startlock::open(state).map_err(|error| error.to_string())?;
    if startlock::try_lock(&file).map_err(|error| error.to_string())? {
        return Ok(Some(file));
    }
    let holder = startlock::holder(state).unwrap_or_default();
    if holder.starts_with("job state") && !QUIET.load(Ordering::Relaxed) {
        eprintln!(
            "[job] {}",
            message(
                "waiting for the start lock, which {holder} holds",
                &[("holder", holder.clone())],
            )
        );
    }
    drop(file);
    match startlock::lock_within(state, level::START_LOCK_WAIT).map_err(|e| e.to_string())? {
        Some(file) => Ok(Some(file)),
        None => Err(message(
            "the start lock of {state} stayed held for {seconds} s, by {holder}; try again when it is free",
            &[
                ("state", state.display().to_string()),
                ("seconds", level::START_LOCK_WAIT.as_secs().to_string()),
                (
                    "holder",
                    startlock::holder(state).unwrap_or_else(|| message("an unnamed process", &[])),
                ),
            ],
        )),
    }
}

fn waited_inside(
    own: &Path,
    state: &Path,
    reason: &str,
) -> Result<(UnixStream, Option<Started>), String> {
    static DEADLINE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let deadline = *DEADLINE.get_or_init(|| Instant::now() + level::IN_JOB_WAIT);
    loop {
        if let Ok(stream) = reachable(own, state) {
            return Ok((stream, None));
        }
        if Instant::now() >= deadline {
            return Err(message(
                "the service is gone: this client runs inside a Job ({reason}), where it never starts the service, and none answered within {seconds} s; the Job's supervisor restarts a service that crashed, and a service stopped on purpose stays stopped until a client outside a Job starts it",
                &[
                    ("reason", reason.to_owned()),
                    ("seconds", level::IN_JOB_WAIT.as_secs().to_string()),
                ],
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn remove_socket(path: &Path) {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket()) {
        let _ = fs::remove_file(path);
    }
}

pub fn log_file(state: &Path) -> PathBuf {
    let log = state.join(LOG);
    if fs::metadata(&log).is_ok_and(|meta| meta.len() > LOG_ROTATE_BYTES) {
        let _ = fs::rename(&log, state.join(format!("{LOG}.1")));
    }
    log
}

pub fn bind(socket: &Path) -> io::Result<UnixListener> {
    if let Some(directory) = socket.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
    }
    remove_socket(socket);
    UnixListener::bind(socket)
}

pub fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) })
}

pub fn arguments(listener: i32, ready: i32, lock: i32) -> Vec<String> {
    vec![
        "--on-demand".to_owned(),
        "--listen-fd".to_owned(),
        listener.to_string(),
        "--ready-fd".to_owned(),
        ready.to_string(),
        "--start-lock-fd".to_owned(),
        lock.to_string(),
    ]
}

fn launch(
    state: &Path,
    lock: fs::File,
    settings: &Settings,
) -> Result<(UnixStream, Started), String> {
    let failed = |error: io::Error| {
        message(
            "cannot start the service on demand: {error}",
            &[("error", error.to_string())],
        )
    };
    let socket = paths::runtime(paths::mode(&paths::process), &paths::process)?;
    let socket = if socket.separate() {
        socket.socket
    } else {
        state.join(paths::STATE_SOCKET)
    };
    let listener = bind(&socket).map_err(failed)?;
    let stream = UnixStream::connect(&socket).map_err(failed)?;
    let (ready, signal) = pipe().map_err(failed)?;
    let log = log_file(state);
    let offset = fs::metadata(&log).map_or(0, |meta| meta.len());
    let prepared = spawn::Prepared::new(
        Path::new("/proc/self/exe"),
        "jobd",
        &arguments(listener.as_raw_fd(), signal.as_raw_fd(), lock.as_raw_fd()),
        &log,
        vec![listener.as_raw_fd(), signal.as_raw_fd(), lock.as_raw_fd()],
        &["JOB_FAILPOINT"],
    )
    .map_err(failed)?;
    prepared.detached().map_err(failed)?;
    drop(prepared);
    drop(signal);
    drop(listener);
    drop(lock);
    Ok((
        stream,
        Started {
            ready,
            log,
            offset,
            state: state.to_path_buf(),
            idle: settings.idle(),
        },
    ))
}

pub fn readiness(ready: &OwnedFd, bound: Duration) -> Option<bool> {
    let mut poll = libc::pollfd {
        fd: ready.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let deadline = Instant::now() + bound;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let result =
            unsafe { libc::poll(&mut poll, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        if result < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if result <= 0 {
            return None;
        }
        let mut bytes = [0u8; 64];
        let read = unsafe { libc::read(ready.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        return Some(read > 0 && bytes[..read as usize].starts_with(b"READY=1"));
    }
}

pub fn reason(log: &Path, offset: u64) -> String {
    let mut text = String::new();
    if let Ok(mut file) = fs::File::open(log) {
        use std::io::Seek;
        let _ = file.seek(io::SeekFrom::Start(offset));
        let _ = file.read_to_string(&mut text);
    }
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let errors: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| line.contains(" error ") || line.starts_with("error "))
        .collect();
    let chosen = if errors.is_empty() { lines } else { errors };
    chosen
        .iter()
        .rev()
        .take(3)
        .rev()
        .map(|line| line.trim())
        .collect::<Vec<_>>()
        .join("; ")
}

impl Started {
    pub fn confirm(self) -> Result<(), String> {
        let confirmed = self.confirmed();
        if let Err(reason) = &confirmed {
            let _ = FAILED.set(reason.clone());
        }
        confirmed
    }

    fn confirmed(self) -> Result<(), String> {
        match readiness(&self.ready, level::READY_WAIT) {
            Some(true) => {
                if !QUIET.load(Ordering::Relaxed)
                    && !crate::commands::output::enveloped()
                    && !std::env::args()
                        .take_while(|argument| argument != "--")
                        .any(|argument| argument == "--json")
                {
                    eprintln!(
                        "[job] {}",
                        message(
                            "started the job service on demand (level 1): state {state}, it ends {idle} after the last Job",
                            &[
                                ("state", shown(&self.state)),
                                (
                                    "idle",
                                    crate::units::format_duration_ms(self.idle.as_millis() as u64)
                                ),
                            ],
                        )
                    );
                }
                Ok(())
            }
            Some(false) => {
                let reason = reason(&self.log, self.offset);
                Err(message(
                    "the service started on demand did not start: {reason} (its log is {log})",
                    &[
                        (
                            "reason",
                            if reason.is_empty() {
                                message("it gave no reason", &[])
                            } else {
                                reason
                            },
                        ),
                        ("log", self.log.display().to_string()),
                    ],
                ))
            }
            None => Err(message(
                "the service started on demand did not report readiness within {seconds} s; its log is {log}",
                &[
                    ("seconds", level::READY_WAIT.as_secs().to_string()),
                    ("log", self.log.display().to_string()),
                ],
            )),
        }
    }
}

fn shown(path: &Path) -> String {
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(home) if path.starts_with(&home) && home != Path::new("/") => {
            format!("~/{}", path.strip_prefix(&home).unwrap_or(path).display())
        }
        _ => path.display().to_string(),
    }
}
