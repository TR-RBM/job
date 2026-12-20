pub mod access;
pub mod activation;
pub mod discovery;
pub mod idle;
pub mod level;
pub mod log;
mod messages;
pub mod ready;
pub mod record;
pub mod startlock;
pub mod status;
pub mod stop;
pub mod unfinished;
pub use messages::message;

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

use crate::paths;
use crate::store::Store;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Socket {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

impl Socket {
    pub fn unset(&self) -> bool {
        self.group.is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cgroup {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
}

impl Cgroup {
    pub fn unset(&self) -> bool {
        self.root.is_none() && !self.required
    }
}

pub fn restart_needed(old: &crate::config::Config, new: &crate::config::Config) -> Option<String> {
    if old.metrics != new.metrics {
        return Some(crate::metrics::message(
            "changing the metrics listener requires a daemon restart",
        ));
    }
    (old.socket != new.socket || old.cgroup != new.cgroup).then(|| {
        message(
            "changing the socket group or the cgroup root requires a daemon restart",
            &[],
        )
    })
}

pub fn invoked_as_daemon(argv0: Option<&std::ffi::OsStr>) -> bool {
    argv0
        .map(Path::new)
        .and_then(Path::file_name)
        .is_some_and(|name| name == "jobd")
}

const USAGE: &str = "usage: jobd [--system] [--foreground] [--level user|system | --on-demand [--start-lock-fd N]] [--ready-fd N] [--listen-fd N]";

struct Options {
    ready_fd: Option<String>,
    listen_fd: Option<String>,
    start_lock_fd: Option<String>,
    level: Option<String>,
    on_demand: bool,
}

fn usage(text: String) -> io::Error {
    status::tagged(
        status::Status::Usage,
        io::Error::other(format!("{text}\n{}", message(USAGE, &[]))),
    )
}

fn options(arguments: &[String]) -> io::Result<Option<Options>> {
    let mut found = Options {
        ready_fd: None,
        listen_fd: None,
        start_lock_fd: None,
        level: None,
        on_demand: false,
    };
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "--system" => paths::enter_system_mode(),
            "--user" => paths::enter_user_mode(),
            "--foreground" => {}
            "--on-demand" => found.on_demand = true,
            "--level" => {
                let value = rest
                    .next()
                    .cloned()
                    .ok_or_else(|| usage(message("jobd: --level needs user or system", &[])))?;
                if !matches!(value.as_str(), "user" | "system") {
                    return Err(usage(message(
                        "jobd: --level takes user or system, not {value}; a service started on demand is given --on-demand by its starter",
                        &[("value", value)],
                    )));
                }
                found.level = Some(value);
            }
            "--start-lock-fd" => {
                found.start_lock_fd = Some(rest.next().cloned().ok_or_else(|| {
                    usage(message(
                        "jobd: {option} needs a descriptor number",
                        &[("option", argument.clone())],
                    ))
                })?);
            }
            "--ready-fd" | "--listen-fd" => {
                let value = rest.next().cloned().ok_or_else(|| {
                    status::tagged(
                        status::Status::Usage,
                        io::Error::other(format!(
                            "{}\n{}",
                            message(
                                "jobd: {option} needs a descriptor number",
                                &[("option", argument.clone())]
                            ),
                            message(USAGE, &[])
                        )),
                    )
                })?;
                if argument == "--ready-fd" {
                    found.ready_fd = Some(value);
                } else {
                    found.listen_fd = Some(value);
                }
            }
            "--help" | "-h" => {
                println!("{}", message(USAGE, &[]));
                println!(
                    "{}",
                    message(
                        "Runs the job service in the foreground and logs to standard error. See jobd(8).",
                        &[]
                    )
                );
                return Ok(None);
            }
            other => {
                return Err(usage(message(
                    "jobd: unknown option {option}",
                    &[("option", other.to_owned())],
                )));
            }
        }
    }
    if found.on_demand && found.level.is_some() {
        return Err(usage(message(
            "jobd: --on-demand and --level exclude each other",
            &[],
        )));
    }
    if found.start_lock_fd.is_some() && !found.on_demand {
        return Err(usage(message(
            "jobd: --start-lock-fd goes with --on-demand",
            &[],
        )));
    }
    Ok(Some(found))
}

impl Options {
    fn level(&self) -> level::Level {
        match (self.on_demand, self.level.as_deref()) {
            (true, _) => level::Level::OnDemand,
            (false, Some("user")) => level::Level::User,
            (false, Some("system")) => level::Level::System,
            _ => level::Level::Direct,
        }
    }
}

pub struct Start {
    pub level: level::Level,
    pub lock: Option<fs::File>,
}

fn start_lock(text: &str) -> io::Result<fs::File> {
    let fd: i32 = text.parse().ok().filter(|fd| *fd > 2).ok_or_else(|| {
        usage(message(
            "--start-lock-fd needs the number of an open descriptor above 2, not {value}",
            &[("value", text.to_owned())],
        ))
    })?;
    ready::close_on_exec(fd).map_err(|error| {
        usage(message(
            "--start-lock-fd {fd} is not an open descriptor: {error}",
            &[("fd", fd.to_string()), ("error", error.to_string())],
        ))
    })?;
    // SAFETY: the parent handed fd to this process for the start lock alone and it is open, so this process owns it and nothing else here takes it.
    Ok(fs::File::from(unsafe {
        <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd)
    }))
}

fn inherited_environment() -> (Option<std::ffi::OsString>, activation::Passed) {
    let take = |name: &str| {
        let value = std::env::var_os(name);
        // SAFETY: service start runs on the only thread of the process, before any thread is spawned, so nothing reads the environment at the same time.
        unsafe { std::env::remove_var(name) };
        value
    };
    let manager = take(ready::CLEARED[0]);
    let passed = activation::Passed {
        fds: take(ready::CLEARED[1]),
        pid: take(ready::CLEARED[2]),
        names: take(ready::CLEARED[3]),
    };
    (manager, passed)
}

fn started(arguments: &[String]) -> io::Result<()> {
    let (manager, passed) = inherited_environment();
    let Some(options) = options(arguments)? else {
        return Ok(());
    };
    let lock = options
        .start_lock_fd
        .as_deref()
        .map(start_lock)
        .transpose()?;
    if let Some(fd) = &options.ready_fd {
        ready::descriptor(fd)?;
    }
    ready::adopt_manager(manager);
    let inherited = activation::take(&passed, options.listen_fd.as_deref(), options.on_demand)?;
    crate::cgroup::Tree::leave_shims();
    let state = Store::default_root();
    if let Some(reason) =
        crate::ondemand::inside::job(&state).or_else(|| crate::ondemand::inside::job_cgroup(&state))
    {
        return Err(status::tagged(
            status::Status::Unusable,
            io::Error::other(message(
                "jobd does not start inside a Job of its own state directory ({reason}): it would live in the Job's process tree, cgroup and confinement and end with it; the Job's supervisor restarts a service that crashed",
                &[("reason", reason)],
            )),
        ));
    }
    // SAFETY: service start runs on the only thread of the process, before any thread is spawned, so nothing reads the environment at the same time.
    unsafe { std::env::remove_var("JOB_ID") };
    // SAFETY: service start runs on the only thread of the process, before any thread is spawned, so nothing reads the environment at the same time.
    unsafe { std::env::remove_var(crate::ondemand::inside::STORE) };
    let signals = stop::signals()?;
    Store::validate_default_selection()
        .map_err(|error| status::tagged(status::Status::Unusable, error))?;
    let store = Store::open(Store::default_root()).map_err(|error| {
        io::Error::new(
            error.kind(),
            message(
                "cannot open the state directory: {error}",
                &[("error", error.to_string())],
            ),
        )
    })?;
    crate::daemon::serve(
        store,
        inherited,
        signals,
        Start {
            level: options.level(),
            lock,
        },
    )
}

pub fn run(arguments: &[String]) -> ExitCode {
    access::begin_service();
    log::begin();
    status::end_on_panic();
    match started(arguments) {
        Ok(()) => status::Status::Stopped.exit(),
        Err(error) => {
            let code = status::of(&error);
            let text = error.to_string();
            if code == status::Status::Usage {
                eprintln!("{text}");
            } else {
                log::error(&format!("job daemon: {text}"));
            }
            activation::abandon();
            ready::failed(&text);
            code.exit()
        }
    }
}

pub fn recovery_status(selection: &unfinished::Selection) -> String {
    match selection {
        unfinished::Selection::All(_) => message("reading every Job record", &[]),
        unfinished::Selection::Unfinished(ids) | unfinished::Selection::Logged(ids) => message(
            "reading {count} unfinished Jobs",
            &[("count", ids.len().to_string())],
        ),
    }
}

pub fn recovered(selection: &unfinished::Selection, unfinished: usize) -> String {
    match selection {
        unfinished::Selection::All(reason) => message(
            "read every Job record because {reason}; {count} Jobs are unfinished",
            &[
                ("reason", message(reason.describe(), &[])),
                ("count", unfinished.to_string()),
            ],
        ),
        unfinished::Selection::Unfinished(_) => message(
            "read the {count} unfinished Jobs named in the index that the last clean stop or migration wrote; records of ended Jobs are read in the background now",
            &[("count", unfinished.to_string())],
        ),
        unfinished::Selection::Logged(_) => message(
            "read the {count} unfinished Jobs that the state log names after a stop that was not clean; records of ended Jobs are read in the background now",
            &[("count", unfinished.to_string())],
        ),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub state: PathBuf,
    #[serde(default)]
    pub socket: PathBuf,
    #[serde(default)]
    pub socket_rule: String,
    #[serde(default)]
    pub socket_group: Option<String>,
    #[serde(default)]
    pub cgroup_root: Option<PathBuf>,
    #[serde(default)]
    pub cgroup_rule: Option<String>,
    #[serde(default)]
    pub cgroup_skipped: Vec<String>,
    #[serde(default)]
    pub level: level::Level,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub started_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
}

static PUBLISHED: std::sync::OnceLock<Info> = std::sync::OnceLock::new();

pub fn render(info: &Info) -> Vec<String> {
    let uptime =
        crate::units::format_duration_ms(crate::shim::now_ms().saturating_sub(info.started_ms));
    let ending = match info.idle_ms {
        Some(idle) => message(
            "it ends when it has been idle for {idle}",
            &[("idle", crate::units::format_duration_ms(idle))],
        ),
        None => message("it does not end when idle", &[]),
    };
    let mut lines = vec![message(
        "service: {level}, pid {pid}, running for {uptime}; {ending}",
        &[
            ("level", info.level.describe()),
            ("pid", info.pid.to_string()),
            ("uptime", uptime),
            ("ending", ending),
        ],
    )];
    if !info.refused.is_empty() {
        lines.push(message(
            "  not available at this level: {features}",
            &[("features", info.refused.join(", "))],
        ));
    }
    lines
}

pub fn published() -> Option<Info> {
    PUBLISHED.get().cloned()
}

pub fn announce(
    endpoint: &Endpoint,
    found: &discovery::Found,
    settings: &Socket,
    level: level::Level,
    idle: Option<std::time::Duration>,
) -> String {
    let _ = PUBLISHED.set(Info {
        mode: endpoint.mode.name().to_owned(),
        uid: job_sys::ids::uid(),
        state: endpoint.state.clone(),
        socket: endpoint.runtime.socket.clone(),
        socket_rule: endpoint.rule().to_owned(),
        socket_group: settings.group.clone(),
        cgroup_root: found.tree.as_ref().map(|tree| tree.root.clone()),
        cgroup_rule: found.rule.map(|rule| rule.name().to_owned()),
        cgroup_skipped: found.skipped.clone(),
        level,
        pid: std::process::id(),
        started_ms: crate::operations::health::start(),
        idle_ms: idle.map(|idle| idle.as_millis() as u64),
        refused: level.refused(),
    });
    format!(
        "{}; {}; {}",
        endpoint.describe(settings),
        found.describe(),
        level.describe()
    )
}

pub fn find_cgroup_in(config: &crate::config::Config) -> io::Result<discovery::Found> {
    let found = discovery::discover(config.cgroup.root.as_deref())?;
    if config.cgroup.required && found.tree.is_none() {
        return Err(io::Error::other(crate::operations::mode::missing(&found)));
    }
    Ok(found)
}

pub struct Endpoint {
    pub mode: paths::Mode,
    pub runtime: paths::Runtime,
    state: PathBuf,
    received: Option<activation::Source>,
}

pub struct Unbind<'a> {
    endpoint: &'a Endpoint,
    armed: bool,
}

impl Unbind<'_> {
    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for Unbind<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.endpoint.release();
        }
    }
}

const RUNTIME_LOCK: &str = "job.lock";

fn claim(directory: &Path, state: &Path) -> io::Result<fs::File> {
    use std::io::{Read, Seek, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let path = directory.join(RUNTIME_LOCK);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    if job_sys::fs::lock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB).is_err() {
        let mut other = String::new();
        let _ = file.read_to_string(&mut other);
        return Err(io::Error::other(message(
            "another job service already serves the runtime directory {path}; its state directory is {state}; stop it first, or give this one its own JOB_RUNTIME_DIR",
            &[
                ("path", directory.display().to_string()),
                ("state", other.trim().to_owned()),
            ],
        )));
    }
    file.set_len(0)?;
    file.rewind()?;
    writeln!(file, "{}", state.display())?;
    Ok(file)
}

fn remove_socket(path: &Path) {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket()) {
        let _ = fs::remove_file(path);
    }
}

impl Endpoint {
    pub fn plan(store: &Store, inherited: Option<&activation::Inherited>) -> io::Result<Self> {
        let mode = paths::mode(&paths::process);
        let runtime = paths::runtime(mode, &paths::process).map_err(io::Error::other)?;
        let runtime = if runtime.separate() {
            runtime
        } else {
            paths::Runtime {
                directory: store.root.clone(),
                socket: store.root.join(paths::STATE_SOCKET),
                rule: runtime.rule,
            }
        };
        if runtime.separate() {
            idle::hold_store(
                claim(&runtime.directory, &store.root)
                    .map_err(|error| status::tagged(status::Status::Held, error))?,
            );
        }
        let kept = inherited.map(|inherited| inherited.path.as_path());
        for path in [store.root.join(paths::STATE_SOCKET), runtime.socket.clone()] {
            if kept != Some(path.as_path()) {
                remove_socket(&path);
            }
        }
        let runtime = match inherited {
            Some(inherited) => paths::Runtime {
                directory: inherited
                    .path
                    .parent()
                    .map_or_else(|| runtime.directory.clone(), Path::to_path_buf),
                socket: inherited.path.clone(),
                rule: runtime.rule,
            },
            None => runtime,
        };
        Ok(Self {
            mode,
            runtime,
            state: store.root.clone(),
            received: inherited.map(|inherited| inherited.source),
        })
    }

    pub fn rule(&self) -> &'static str {
        self.received
            .filter(|source| !source.owned())
            .map_or_else(|| self.runtime.rule.name(), activation::Source::name)
    }

    pub fn source(&self) -> &'static str {
        self.received.map_or("bound", activation::Source::name)
    }

    pub fn owns_socket(&self) -> bool {
        self.received.is_none_or(activation::Source::owned)
    }

    pub fn release(&self) {
        if self.owns_socket() {
            remove_socket(&self.runtime.socket);
        }
    }

    pub fn unbound_on_failure(&self) -> Unbind<'_> {
        Unbind {
            endpoint: self,
            armed: true,
        }
    }

    pub fn rebind(&self, settings: &Socket) -> io::Result<UnixListener> {
        let policy = access::Policy::resolve(settings)?;
        remove_socket(&self.runtime.socket);
        let listener = UnixListener::bind(&self.runtime.socket)?;
        policy.share_socket(&self.runtime.socket)?;
        Ok(listener)
    }

    pub fn listen(
        &self,
        settings: &Socket,
        inherited: Option<activation::Inherited>,
    ) -> io::Result<UnixListener> {
        let policy = access::Policy::resolve(settings)?;
        let shared = policy.group.is_some();
        if let Some(inherited) = inherited {
            let directory = self.runtime.directory.clone();
            let owner = fs::metadata(&directory)?.uid();
            if owner != policy.uid {
                return Err(status::tagged(
                    status::Status::Unusable,
                    io::Error::other(message(
                        "the runtime directory {path} belongs to user {owner}, not to this service",
                        &[
                            ("path", directory.display().to_string()),
                            ("owner", owner.to_string()),
                        ],
                    )),
                ));
            }
            if shared && directory == self.state {
                return Err(io::Error::other(message(
                    "a group-shared socket needs a runtime directory apart from the private state directory; set JOB_RUNTIME_DIR or XDG_RUNTIME_DIR, or run with --system",
                    &[],
                )));
            }
            if directory != self.state {
                policy.share(
                    &directory,
                    if crate::broker::active() {
                        0o711
                    } else if shared {
                        0o750
                    } else {
                        0o700
                    },
                )?;
            }
            policy.share_socket(&inherited.path)?;
            access::install(policy);
            return Ok(inherited.listener);
        }
        if self.runtime.separate() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.runtime.directory)?;
            let owner = fs::metadata(&self.runtime.directory)?.uid();
            if owner != policy.uid {
                return Err(io::Error::other(message(
                    "the runtime directory {path} belongs to user {owner}, not to this service",
                    &[
                        ("path", self.runtime.directory.display().to_string()),
                        ("owner", owner.to_string()),
                    ],
                )));
            }
            policy.share(
                &self.runtime.directory,
                if crate::broker::active() {
                    0o711
                } else if shared {
                    0o750
                } else {
                    0o700
                },
            )?;
        } else if shared {
            return Err(io::Error::other(message(
                "a group-shared socket needs a runtime directory apart from the private state directory; set JOB_RUNTIME_DIR or XDG_RUNTIME_DIR, or run with --system",
                &[],
            )));
        }
        let listener = UnixListener::bind(&self.runtime.socket)?;
        policy.share_socket(&self.runtime.socket)?;
        access::install(policy);
        Ok(listener)
    }

    pub fn describe(&self, settings: &Socket) -> String {
        let mut text = message(
            "{mode} service, state {state}, socket {socket}, chosen by {rule}",
            &[
                ("mode", message(self.mode.name(), &[])),
                ("state", self.state.display().to_string()),
                ("socket", self.runtime.socket.display().to_string()),
                ("rule", message(self.rule(), &[])),
            ],
        );
        if let Some(group) = &settings.group {
            text.push_str(", ");
            text.push_str(&message(
                "shared with group {group}",
                &[("group", group.clone())],
            ));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_runs_when_called_jobd() {
        for name in ["jobd", "/usr/bin/jobd"] {
            assert!(
                invoked_as_daemon(Some(std::ffi::OsStr::new(name))),
                "{name}"
            );
        }
        for name in ["job", "x", "jobdd", "/usr/bin/job"] {
            assert!(
                !invoked_as_daemon(Some(std::ffi::OsStr::new(name))),
                "{name}"
            );
        }
        assert!(!invoked_as_daemon(None));
    }
}
