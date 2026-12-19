pub mod domain;
pub mod identity;
pub mod listen;
pub mod session;
pub mod state;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::model::{Declared, Env, Job, Spec, State};

pub use identity::Identity;

pub const QUEUE: &str = "services";
pub const DIRECTORY: &str = "/etc/job/services";
pub const DIRECTORY_VARIABLE: &str = "JOB_SERVICES_DIR";

pub fn message(text: &str) -> String {
    text.to_owned()
}
pub const LABEL: &str = "service";
pub const CLEANUP_LABEL: &str = "service-cleanup";

pub(crate) const FIRST_DELAY_MS: u64 = 1000;
pub(crate) const LAST_DELAY_MS: u64 = 60_000;
pub(crate) const STEADY_MS: u64 = 10_000;
pub(crate) const LIMIT_STARTS: usize = 5;
pub(crate) const LIMIT_WINDOW_MS: u64 = 60_000;
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Longrun,
    Oneshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Restart {
    Always,
    OnFailure,
    Never,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub run: Vec<String>,
    #[serde(default)]
    pub kind: Kind,
    #[serde(default)]
    pub cleanup: Vec<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub wait_for: Vec<PathBuf>,
    #[serde(default)]
    pub restart: Option<Restart>,
    #[serde(default)]
    pub memory: Option<String>,
    #[serde(default)]
    pub cores: Option<f64>,
    #[serde(default)]
    pub pids: Option<u64>,
    #[serde(default)]
    pub priority: Option<i32>,
    #[serde(default)]
    pub directory: Option<PathBuf>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub console: Option<PathBuf>,
    #[serde(default)]
    pub login: bool,
    #[serde(default)]
    pub state_directory: Option<String>,
    #[serde(default)]
    pub runtime_directory: Option<String>,
    #[serde(default)]
    pub listen: Vec<listen::Entry>,
    #[serde(default)]
    pub domain: Option<domain::Entry>,
    #[serde(default)]
    pub ready: Option<String>,
    #[serde(default)]
    pub verifies_passwords: bool,
    #[serde(default)]
    pub may_act: Vec<domain::Grant>,
    #[serde(default)]
    pub seccomp_deny: Vec<String>,
    #[serde(default)]
    pub seccomp_allow: Vec<String>,
    #[serde(default)]
    pub rlimit: Vec<String>,
}

fn rlimits(lines: &[String]) -> Result<crate::process_policy::Controls, String> {
    let mut fields = serde_json::Map::new();
    for line in lines {
        let (key, value) = crate::process_policy::parse_option("rlimit", line)
            .unwrap_or_else(|| Err("not a resource limit".to_owned()))
            .map_err(|message| format!("rlimit: {line}: {message}"))?;
        if fields.insert(key, value).is_some() {
            return Err(format!("rlimit: {line}: the resource is named twice"));
        }
    }
    let controls: crate::process_policy::Controls =
        serde_json::from_value(serde_json::Value::Object(fields))
            .map_err(|error| format!("rlimit: {error}"))?;
    controls
        .validate()
        .map_err(|message| format!("rlimit: {message}"))?;
    Ok(controls)
}

pub const SECCOMP_BASELINE: &[&str] = &[
    "ptrace",
    "process_vm_readv",
    "process_vm_writev",
    "kcmp",
    "bpf",
    "userfaultfd",
    "perf_event_open",
    "keyctl",
    "add_key",
    "request_key",
    "mount",
    "umount2",
    "pivot_root",
    "chroot",
    "reboot",
    "kexec_load",
    "io_uring_setup",
    "io_uring_enter",
    "io_uring_register",
];

pub fn guard(
    unprivileged: bool,
    deny: &[String],
    allow: &[String],
) -> Result<crate::security::Controls, String> {
    for name in allow {
        if !SECCOMP_BASELINE.contains(&name.as_str()) {
            return Err(format!(
                "seccomp_allow: {name} is not in the baseline a service's filter denies, so there is nothing to allow"
            ));
        }
    }
    if !unprivileged && !allow.is_empty() {
        return Err(
            "seccomp_allow: a service that runs as root has no baseline to allow from".to_owned(),
        );
    }
    let mut names: Vec<String> = if unprivileged {
        SECCOMP_BASELINE
            .iter()
            .filter(|name| !allow.iter().any(|allowed| allowed == *name))
            .map(|name| (*name).to_owned())
            .collect()
    } else {
        Vec::new()
    };
    for name in deny {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    let seccomp_deny = if names.is_empty() {
        None
    } else {
        Some(
            crate::security::Deny::try_from(names.join(","))
                .map_err(|message| format!("seccomp_deny: {message}"))?,
        )
    };
    Ok(crate::security::Controls {
        no_new_privs: unprivileged.then_some(true),
        cap_drop: None,
        seccomp_deny,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Declaration {
    pub file: File,
    pub restart: Restart,
    pub identity: Option<Identity>,
    pub memory: Option<u64>,
    pub dynamic: bool,
    pub listen: Vec<listen::Socket>,
    pub domain: Option<domain::Domain>,
    pub ready: Option<PathBuf>,
    pub may_act: Vec<domain::Grant>,
    pub security: crate::security::Controls,
    pub process: crate::process_policy::Controls,
}

pub fn guard_of(status: &str, account: impl Fn(u32) -> String) -> Vec<String> {
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .map(str::trim)
    };
    let mut lines = Vec::new();
    if let Some(uid) = field("Uid:")
        .and_then(|value| value.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u32>().ok())
    {
        lines.push(format!("  account {} (uid {uid})", account(uid)));
    }
    let mask = |name: &str| field(name).and_then(|value| u64::from_str_radix(value, 16).ok());
    let names = |mask: u64| {
        let names: Vec<String> = (0..64)
            .filter(|bit| mask & (1u64 << bit) != 0)
            .map(identity::capability_name)
            .collect();
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        }
    };
    let effective = mask("CapEff:");
    if let Some(permitted) = mask("CapPrm:").or(effective) {
        lines.push(format!("  capabilities {}", names(permitted)));
        if let Some(effective) = effective.filter(|effective| *effective != permitted) {
            lines.push(format!("  effective {}", names(effective)));
        }
    }
    if let Some(ambient) = mask("CapAmb:").filter(|ambient| *ambient != 0) {
        lines.push(format!("  ambient {}", names(ambient)));
    }
    if let Some(value) = field("NoNewPrivs:") {
        lines.push(format!(
            "  no_new_privs {}",
            if value == "1" { "on" } else { "off" }
        ));
    }
    if let Some(value) = field("Seccomp:") {
        lines.push(format!(
            "  seccomp {}",
            match value {
                "0" => "off",
                "1" => "strict",
                "2" => "filter",
                other => other,
            }
        ));
    }
    lines
}

pub fn check_name(name: &str) -> Result<(), String> {
    let fits = !name.is_empty()
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && name.chars().next().is_some_and(|c| c.is_ascii_lowercase());
    if fits {
        Ok(())
    } else {
        Err(format!(
            "{name} is not a service name: lowercase letters, digits, - and _, starting with a letter"
        ))
    }
}

pub const DYNAMIC: &str = "dynamic";

pub const STATE_ROOT: &str = "/var/lib";

pub const RUNTIME_ROOT: &str = "/run";

pub fn declare(text: &str, root: &Path) -> Result<Declaration, String> {
    let file: File = toml::from_str(text).map_err(|error| error.message().to_owned())?;
    let program = file
        .run
        .first()
        .ok_or_else(|| "run names no program".to_owned())?;
    if !program.starts_with('/') {
        return Err(format!("run: {program} is not an absolute path"));
    }
    if let Some(program) = file.cleanup.first()
        && !program.starts_with('/')
    {
        return Err(format!("cleanup: {program} is not an absolute path"));
    }
    for path in &file.wait_for {
        if !path.is_absolute() {
            return Err(format!(
                "wait_for: {} is not an absolute path",
                path.display()
            ));
        }
    }
    if let Some(console) = &file.console
        && !(console.starts_with("/dev/") && plain(console))
    {
        return Err(format!(
            "console: {} is not a terminal device below /dev",
            console.display()
        ));
    }
    if file.login && file.console.is_none() {
        return Err("login: a login service needs its console".to_owned());
    }
    let restart = file.restart.unwrap_or(match file.kind {
        Kind::Longrun => Restart::Always,
        Kind::Oneshot => Restart::Never,
    });
    if let Some(name) = &file.state_directory {
        check_name(name).map_err(|message| format!("state_directory: {message}"))?;
        if name == state::PRIVATE {
            return Err(format!(
                "state_directory: {name} is where the state directories of dynamic services are kept; choose another name"
            ));
        }
    }
    if let Some(name) = &file.runtime_directory {
        check_name(name).map_err(|message| format!("runtime_directory: {message}"))?;
    }
    let dynamic = file.user.as_deref() == Some(DYNAMIC);
    if dynamic && file.runtime_directory.is_some() {
        return Err(format!(
            "user = \"{DYNAMIC}\" is not offered yet together with a runtime_directory"
        ));
    }
    if dynamic && (file.capabilities.is_some() || file.console.is_some()) {
        return Err(format!(
            "user = \"{DYNAMIC}\" is not offered yet together with capabilities or a console"
        ));
    }
    let identity = match (&file.user, &file.capabilities) {
        (None, None) => None,
        _ if dynamic => None,
        (Some(user), None) if user == "root" => None,
        (user, capabilities) => Some(identity::resolve(
            root,
            user.as_deref().unwrap_or("root"),
            capabilities.as_deref().unwrap_or(&[]),
        )?),
    };
    let memory = match &file.memory {
        Some(text) => Some(crate::units::parse_bytes(text).map_err(|e| format!("memory: {e}"))?),
        None => None,
    };
    if file
        .cores
        .is_some_and(|cores| !(cores > 0.0 && cores <= 4096.0))
    {
        return Err("cores is a number of cores above 0, such as 0.5 or 2".to_owned());
    }
    let listen = listen::declare(&file.listen)?;
    let domain = domain::declare(
        file.domain.as_ref(),
        file.runtime_directory.as_deref(),
        &crate::grammar::area_names(),
    )?;
    let ready = domain::ready_file(file.ready.as_deref(), file.runtime_directory.as_deref())?;
    let may_act = domain::granted(&file.may_act)?;
    let unprivileged = dynamic || identity.as_ref().is_some_and(|identity| identity.uid != 0);
    let security = guard(unprivileged, &file.seccomp_deny, &file.seccomp_allow)?;
    let process = rlimits(&file.rlimit)?;
    Ok(Declaration {
        process,
        file,
        restart,
        identity,
        memory,
        dynamic,
        listen,
        domain,
        ready,
        may_act,
        security,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Waiting(String),
    Starting,
    Running,
    Done,
    Stopping,
    Stopped,
    Failed(String),
    Limited,
    Disabled,
    Invalid(String),
}

impl Phase {
    pub fn word(&self) -> &'static str {
        match self {
            Phase::Waiting(_) => "waiting",
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Done => "done",
            Phase::Stopping => "stopping",
            Phase::Stopped => "stopped",
            Phase::Failed(_) => "failed",
            Phase::Limited => "start-limit",
            Phase::Disabled => "disabled",
            Phase::Invalid(_) => "invalid",
        }
    }

    fn settled(&self) -> bool {
        !matches!(self, Phase::Waiting(_) | Phase::Starting)
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub declaration: Result<Declaration, String>,
    pub enabled: bool,
    pub wanted: bool,
    pub phase: Phase,
    pub job: Option<u64>,
    pub since_ms: u64,
    pub starts: Vec<u64>,
    pub delay_ms: u64,
    pub next_ms: u64,
    pub last_end: Option<String>,
    pub runs: u64,
    pub again: bool,
    pub upstream: Option<String>,
    pub exempt: bool,
    pub started: bool,
    pub cleanup_due: bool,
    pub cleanup_job: Option<u64>,
}

impl Entry {
    fn new(declaration: Result<Declaration, String>, enabled: bool, now: u64) -> Entry {
        let phase = match (&declaration, enabled) {
            (Err(error), _) => Phase::Invalid(error.clone()),
            (Ok(_), false) => Phase::Disabled,
            (Ok(_), true) => Phase::Waiting("waiting for jobd".to_owned()),
        };
        Entry {
            wanted: enabled && declaration.is_ok(),
            declaration,
            enabled,
            phase,
            job: None,
            since_ms: now,
            starts: Vec::new(),
            delay_ms: FIRST_DELAY_MS,
            next_ms: 0,
            last_end: None,
            runs: 0,
            again: false,
            upstream: None,
            exempt: false,
            started: false,
            cleanup_due: false,
            cleanup_job: None,
        }
    }

    fn cleans_up(&self) -> bool {
        self.declaration
            .as_ref()
            .is_ok_and(|declaration| !declaration.file.cleanup.is_empty())
    }

    fn ready(&self) -> bool {
        match &self.declaration {
            Ok(declaration) => match declaration.file.kind {
                Kind::Longrun => self.phase == Phase::Running,
                Kind::Oneshot => self.phase == Phase::Done,
            },
            Err(_) => false,
        }
    }
}

pub struct Start {
    pub name: String,
    pub spec: Spec,
    pub env: Env,
}

#[derive(Default)]
pub struct Manager {
    pub entries: BTreeMap<String, Entry>,
    directory: PathBuf,
    root: PathBuf,
    state: PathBuf,
    status: Option<PathBuf>,
    disabled_file: Option<PathBuf>,
    active: bool,
}

fn declaration_of(
    path: &Path,
    name: &str,
    root: &Path,
    integrity: &crate::manifest::Integrity,
) -> Result<Declaration, String> {
    let inside = inside(path, root);
    check_name(name)
        .and_then(|()| crate::manifest::check(integrity, root, &inside))
        .and_then(|()| {
            std::fs::read_to_string(path)
                .map_err(|error| format!("{}: {error}", path.display()))
                .and_then(|text| declare(&text, root))
        })
}

fn inside(path: &Path, root: &Path) -> String {
    path.strip_prefix(root).map_or_else(
        |_| path.display().to_string(),
        |relative| format!("/{}", relative.display()),
    )
}

fn missing_signed(missing: &str) -> String {
    format!("{missing} is in the signed configuration manifest but missing")
}

fn read_disabled(path: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

impl Manager {
    pub fn load(directory: &Path, root: &Path, runtime: &Path, state: &Path, now: u64) -> Manager {
        let disabled_file = state.join("services-disabled.json");
        let disabled = read_disabled(&disabled_file);
        let mut entries = BTreeMap::new();
        let mut names: Vec<PathBuf> = std::fs::read_dir(directory)
            .map(|read| {
                read.filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        let integrity = crate::manifest::integrity(root, Some(state));
        if let crate::manifest::Integrity::Broken(reason) = &integrity {
            crate::service::log::warning(&format!(
                "no service starts: the signed configuration manifest is refused: {reason}"
            ));
        }
        for missing in crate::manifest::missing(&integrity, root) {
            let path = root.join(missing.trim_start_matches('/'));
            if path.parent() == Some(directory)
                && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
            {
                entries.insert(
                    name.to_owned(),
                    Entry::new(Err(missing_signed(&missing)), !disabled.contains(name), now),
                );
            }
        }
        for path in names {
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let declaration = declaration_of(&path, name, root, &integrity);
            let enabled = !disabled.contains(name);
            entries.insert(name.to_owned(), Entry::new(declaration, enabled, now));
        }
        let status = runtime.join("services");
        carry_over(
            &mut entries,
            &std::fs::read_to_string(&status).unwrap_or_default(),
        );
        let mut manager = Manager {
            entries,
            directory: directory.to_path_buf(),
            root: root.to_path_buf(),
            state: state.to_path_buf(),
            status: Some(status),
            disabled_file: Some(disabled_file),
            active: true,
        };
        manager.check_requirements();
        manager.check_listen_clashes();
        manager
    }

    pub fn active(&self) -> bool {
        self.active
    }

    fn reread(&mut self, name: &str, now: u64) -> Result<(), String> {
        if check_name(name).is_err() {
            return Ok(());
        }
        let running = self.job_of(name).is_some();
        let path = self.directory.join(format!("{name}.toml"));
        if running && !path.is_file() {
            return Err(format!(
                "{} is gone; the running {name} goes on until job system stop {name}",
                path.display()
            ));
        }
        let integrity = crate::manifest::integrity(&self.root, Some(&self.state));
        let declaration = if path.is_file() {
            declaration_of(&path, name, &self.root, &integrity)
        } else {
            let inside = inside(&path, &self.root);
            if !crate::manifest::missing(&integrity, &self.root).contains(&inside) {
                self.entries.remove(name);
                self.check_requirements();
                return Ok(());
            }
            Err(missing_signed(&inside))
        };
        if running {
            let declaration = declaration
                .and_then(|declaration| match self.conflict(name, &declaration) {
                    Some(reason) => Err(reason),
                    None => Ok(declaration),
                })
                .map_err(|error| {
                    format!("the running {name} goes on with its earlier declaration: {error}")
                })?;
            if let Some(entry) = self.entries.get_mut(name) {
                entry.declaration = Ok(declaration);
            }
            return Ok(());
        }
        match self.entries.get_mut(name) {
            Some(entry) => {
                match &declaration {
                    Err(error) => {
                        entry.phase = Phase::Invalid(error.clone());
                        entry.wanted = false;
                    }
                    Ok(_) if matches!(entry.phase, Phase::Invalid(_)) => {
                        entry.phase = if entry.enabled {
                            Phase::Stopped
                        } else {
                            Phase::Disabled
                        };
                    }
                    Ok(_) => {}
                }
                entry.declaration = declaration;
            }
            None => {
                let enabled = self
                    .disabled_file
                    .as_deref()
                    .is_none_or(|file| !read_disabled(file).contains(name));
                let mut entry = Entry::new(declaration, enabled, now);
                entry.wanted = false;
                if matches!(entry.phase, Phase::Waiting(_)) {
                    entry.phase = Phase::Stopped;
                }
                self.entries.insert(name.to_owned(), entry);
            }
        }
        self.check_requirements();
        self.check_listen_clashes();
        Ok(())
    }

    fn conflict(&self, name: &str, declaration: &Declaration) -> Option<String> {
        if let Some(missing) = declaration
            .file
            .requires
            .iter()
            .chain(&declaration.file.after)
            .find(|other| !self.entries.contains_key(*other))
        {
            return Some(format!(
                "it names the service {missing}, which is not declared"
            ));
        }
        let declared: Vec<(String, Vec<listen::Socket>)> = self
            .entries
            .iter()
            .filter(|(other, _)| other.as_str() != name)
            .filter_map(|(other, entry)| {
                let declaration = entry.declaration.as_ref().ok()?;
                Some((other.clone(), declaration.listen.clone()))
            })
            .chain([(name.to_owned(), declaration.listen.clone())])
            .collect();
        listen::clashes(&declared)
            .into_iter()
            .find(|(service, _)| service == name)
            .map(|(_, reason)| reason)
    }

    fn check_listen_clashes(&mut self) {
        let declared: Vec<(String, Vec<listen::Socket>)> = self
            .entries
            .iter()
            .filter_map(|(name, entry)| {
                let declaration = entry.declaration.as_ref().ok()?;
                Some((name.clone(), declaration.listen.clone()))
            })
            .collect();
        for (service, reason) in listen::clashes(&declared) {
            if let Some(entry) = self.entries.get_mut(&service)
                && entry.job.is_none()
            {
                entry.phase = Phase::Invalid(reason.clone());
                entry.declaration = Err(reason);
                entry.wanted = false;
            }
        }
    }

    fn check_requirements(&mut self) {
        let names: BTreeSet<String> = self.entries.keys().cloned().collect();
        for entry in self.entries.values_mut() {
            let Ok(declaration) = &entry.declaration else {
                continue;
            };
            if entry.job.is_some() {
                continue;
            }
            if let Some(missing) = declaration
                .file
                .requires
                .iter()
                .chain(&declaration.file.after)
                .find(|name| !names.contains(*name))
            {
                let reason = format!("it names the service {missing}, which is not declared");
                entry.phase = Phase::Invalid(reason.clone());
                entry.declaration = Err(reason);
                entry.wanted = false;
            }
        }
    }

    pub fn adopt<'a>(&mut self, jobs: impl Iterator<Item = &'a Job>, now: u64) {
        for job in jobs {
            let Some(name) = job.spec.declared.labels.get(LABEL) else {
                continue;
            };
            if !job.state.active() && job.state != State::Queued {
                continue;
            }
            if let Some(entry) = self.entries.get_mut(name) {
                entry.job = Some(job.id);
                entry.wanted = true;
                entry.phase = if job.state == State::Queued {
                    Phase::Starting
                } else {
                    entry.started = true;
                    Phase::Running
                };
                entry.since_ms = job.started_ms.unwrap_or(now);
            }
        }
    }

    pub fn due(&mut self, now: u64) -> Vec<Start> {
        if !self.active {
            return Vec::new();
        }
        let ready: BTreeSet<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.ready())
            .map(|(name, _)| name.clone())
            .collect();
        let pending: BTreeSet<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.wanted && !entry.phase.settled())
            .map(|(name, _)| name.clone())
            .collect();
        let failed: BTreeMap<String, String> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                matches!(
                    entry.phase,
                    Phase::Failed(_) | Phase::Limited | Phase::Invalid(_) | Phase::Disabled
                ) || (!entry.wanted && entry.job.is_none())
            })
            .map(|(name, entry)| (name.clone(), entry.phase.word().to_owned()))
            .collect();
        let mut starts = Vec::new();
        for (name, entry) in &mut self.entries {
            if !entry.wanted || entry.job.is_some() || entry.next_ms > now {
                continue;
            }
            if entry.cleanup_due || entry.cleanup_job.is_some() {
                continue;
            }
            if !matches!(entry.phase, Phase::Waiting(_)) {
                continue;
            }
            let Ok(declaration) = &entry.declaration else {
                continue;
            };
            let file = &declaration.file;
            if let Some((missing, word)) = file
                .requires
                .iter()
                .find_map(|other| failed.get(other).map(|word| (other, word)))
            {
                entry.phase = Phase::Waiting(format!("requires {missing}, which is {word}"));
                continue;
            }
            if let Some(other) = file.requires.iter().find(|other| !ready.contains(*other)) {
                entry.phase = Phase::Waiting(format!("requires {other}, not ready yet"));
                continue;
            }
            if let Some(other) = file.after.iter().find(|other| pending.contains(*other)) {
                entry.phase = Phase::Waiting(format!("after {other}, still starting"));
                continue;
            }
            if let Some((path, unseen)) =
                file.wait_for
                    .iter()
                    .find_map(|path| match path.try_exists() {
                        Ok(true) => None,
                        Ok(false) => Some((path, None)),
                        Err(error) => Some((path, Some(error))),
                    })
            {
                entry.phase = Phase::Waiting(match unseen {
                    None => format!("waits for {}", path.display()),
                    Some(error) => format!(
                        "waits for {}, which the service cannot see ({error}); a path to wait for must be visible to the user jobd runs as",
                        path.display()
                    ),
                });
                continue;
            }
            entry
                .starts
                .retain(|at| now.saturating_sub(*at) < LIMIT_WINDOW_MS);
            if std::mem::take(&mut entry.exempt) {
            } else if entry.starts.len() >= LIMIT_STARTS {
                entry.phase = Phase::Limited;
                entry.wanted = false;
                continue;
            } else {
                entry.starts.push(now);
            }
            entry.phase = Phase::Starting;
            entry.since_ms = now;
            starts.push(Start {
                name: name.clone(),
                spec: spec_of(name, declaration),
                env: env_of(declaration),
            });
        }
        starts
    }

    pub fn submitted(&mut self, name: &str, result: Result<u64, String>, now: u64) {
        let Some(entry) = self.entries.get_mut(name) else {
            return;
        };
        match result {
            Ok(id) => entry.job = Some(id),
            Err(error) => {
                entry.phase = Phase::Failed(format!("not submitted: {error}"));
                entry.since_ms = now;
                entry.next_ms = now.saturating_add(entry.delay_ms);
                entry.delay_ms = entry.delay_ms.saturating_mul(2).min(LAST_DELAY_MS);
            }
        }
    }

    pub fn observe(&mut self, jobs: &BTreeMap<u64, Job>) {
        for entry in self.entries.values_mut() {
            let Some(job) = entry.job.and_then(|id| jobs.get(&id)) else {
                continue;
            };
            let said_ready = entry
                .declaration
                .as_ref()
                .ok()
                .and_then(|declaration| declaration.ready.as_ref())
                .is_none_or(|path| path.exists());
            if entry.phase == Phase::Starting && job.state.active() && said_ready {
                entry.started = true;
                entry.phase = Phase::Running;
                entry.since_ms = job.started_ms.unwrap_or(entry.since_ms);
            }
        }
    }

    pub fn ended(&mut self, job: &Job, now: u64) -> Option<String> {
        if self.cleanup_ended(job.id, job.succeeded(), &ending_of(job), now) {
            return None;
        }
        let name = self
            .entries
            .iter()
            .find(|(_, entry)| entry.job == Some(job.id))
            .map(|(name, _)| name.clone())?;
        let longrun = self
            .entries
            .get(&name)
            .and_then(|entry| entry.declaration.as_ref().ok())
            .is_some_and(|declaration| declaration.file.kind == Kind::Longrun);
        self.ended_entry(&name, job, now);
        longrun.then_some(name)
    }

    pub fn cleanups(&mut self) -> Vec<Start> {
        let mut found = Vec::new();
        for (name, entry) in &mut self.entries {
            if !entry.cleanup_due || entry.job.is_some() || entry.cleanup_job.is_some() {
                continue;
            }
            entry.cleanup_due = false;
            if let Ok(declaration) = &entry.declaration {
                found.push(Start {
                    name: name.clone(),
                    spec: cleanup_spec_of(name, declaration),
                    env: env_of(declaration),
                });
            }
        }
        found
    }

    pub fn cleanup_submitted(&mut self, name: &str, result: Result<u64, String>, now: u64) {
        let Some(entry) = self.entries.get_mut(name) else {
            return;
        };
        match result {
            Ok(id) => entry.cleanup_job = Some(id),
            Err(error) => {
                entry.last_end = Some(format!("cleanup not submitted: {error}"));
                entry.since_ms = now;
                if entry.phase == Phase::Stopping {
                    entry.phase = Phase::Stopped;
                }
            }
        }
    }

    pub fn cleanup_ended(&mut self, id: u64, succeeded: bool, words: &str, now: u64) -> bool {
        let Some(entry) = self
            .entries
            .values_mut()
            .find(|entry| entry.cleanup_job == Some(id))
        else {
            return false;
        };
        entry.cleanup_job = None;
        if !succeeded {
            entry.last_end = Some(format!("cleanup Job {id}: {words}"));
        }
        if entry.phase == Phase::Stopping {
            entry.phase = Phase::Stopped;
            entry.since_ms = now;
        }
        true
    }

    pub fn end_all(&mut self) {
        for entry in self.entries.values_mut() {
            entry.wanted = false;
            if entry.phase == Phase::Done && entry.cleans_up() {
                entry.cleanup_due = true;
            }
        }
    }

    pub fn dependents_to_restart(&mut self, name: &str) -> Vec<u64> {
        let mut jobs = Vec::new();
        for entry in self.entries.values_mut() {
            let requires = entry.declaration.as_ref().is_ok_and(|declaration| {
                declaration.file.requires.iter().any(|other| other == name)
            });
            if let (true, Some(id)) = (requires, entry.job) {
                entry.again = true;
                entry.upstream = Some(name.to_owned());
                jobs.push(id);
            }
        }
        jobs
    }

    fn ended_entry(&mut self, name: &str, job: &Job, now: u64) {
        let Some(entry) = self.entries.get_mut(name) else {
            return;
        };
        entry.job = None;
        entry.runs = entry.runs.saturating_add(1);
        let succeeded = job.succeeded();
        let words = ending_of(job);
        entry.last_end = Some(format!("Job {}: {words}", job.id));
        let ran_ms = now.saturating_sub(job.started_ms.unwrap_or(now));
        if ran_ms >= STEADY_MS {
            entry.delay_ms = FIRST_DELAY_MS;
        }
        entry.since_ms = now;
        let Ok(declaration) = &entry.declaration else {
            return;
        };
        let started = std::mem::take(&mut entry.started);
        let undone = declaration.file.kind == Kind::Oneshot && succeeded;
        if started && !undone && !declaration.file.cleanup.is_empty() {
            entry.cleanup_due = true;
        }
        if entry.again {
            entry.again = false;
            entry.wanted = true;
            entry.next_ms = now;
            entry.delay_ms = FIRST_DELAY_MS;
            entry.phase = Phase::Waiting(match entry.upstream.take() {
                Some(upstream) => {
                    entry.exempt = true;
                    format!("restarting because {upstream}, which it requires, ended")
                }
                None => "restarting on request".to_owned(),
            });
            return;
        }
        if !entry.wanted {
            entry.phase = if entry.cleanup_due {
                Phase::Stopping
            } else {
                Phase::Stopped
            };
            return;
        }
        let again = match declaration.restart {
            Restart::Always => true,
            Restart::OnFailure => !succeeded,
            Restart::Never => false,
        };
        if again {
            entry.phase = Phase::Waiting(format!(
                "restarts in {} after {words}",
                crate::units::format_duration_ms(entry.delay_ms)
            ));
            entry.next_ms = now.saturating_add(entry.delay_ms);
            entry.delay_ms = entry.delay_ms.saturating_mul(2).min(LAST_DELAY_MS);
        } else if succeeded && declaration.file.kind == Kind::Oneshot {
            entry.phase = Phase::Done;
        } else if succeeded {
            entry.phase = Phase::Stopped;
            entry.wanted = false;
        } else {
            entry.phase = Phase::Failed(words);
            entry.wanted = false;
        }
    }

    fn entry(&mut self, name: &str) -> Result<&mut Entry, String> {
        self.entries.get_mut(name).ok_or_else(|| {
            format!(
                "no service {name} is declared in {}",
                self.directory.display()
            )
        })
    }

    pub fn start(&mut self, name: &str, now: u64) -> Result<String, String> {
        if self.job_of(name).is_none() {
            self.reread(name, now)?;
        }
        let entry = self.entry(name)?;
        if let Err(error) = &entry.declaration {
            return Err(format!("{name} cannot start: {error}"));
        }
        if let Some(id) = entry.job {
            if !entry.wanted && !entry.again {
                entry.again = true;
                return Ok(format!(
                    "{name} is stopping (Job {id}); it starts again once that Job ended"
                ));
            }
            return Ok(format!("{name} is {} already", entry.phase.word()));
        }
        entry.wanted = true;
        entry.next_ms = now;
        entry.delay_ms = FIRST_DELAY_MS;
        entry.phase = Phase::Waiting("asked to start".to_owned());
        Ok(format!("{name} is started"))
    }

    pub fn stop(&mut self, name: &str, now: u64) -> Result<(String, Option<u64>), String> {
        let entry = self.entry(name)?;
        entry.wanted = false;
        entry.since_ms = now;
        match entry.job {
            Some(id) => Ok((format!("{name} is stopped (Job {id})"), Some(id))),
            None if entry.phase == Phase::Done && entry.cleans_up() => {
                entry.cleanup_due = true;
                entry.phase = Phase::Stopping;
                Ok((format!("{name} is stopping: its cleanup runs"), None))
            }
            None => {
                if !matches!(entry.phase, Phase::Invalid(_) | Phase::Disabled) {
                    entry.phase = Phase::Stopped;
                }
                Ok((format!("{name} was not running"), None))
            }
        }
    }

    pub fn restart(&mut self, name: &str, now: u64) -> Result<(String, Option<u64>), String> {
        self.reread(name, now)?;
        let entry = self.entry(name)?;
        if let Err(error) = &entry.declaration {
            return Err(format!("{name} cannot start: {error}"));
        }
        match entry.job {
            Some(id) => {
                entry.again = true;
                Ok((
                    format!("{name} is restarted: Job {id} stops, then a new Job starts"),
                    Some(id),
                ))
            }
            None => self.start(name, now).map(|line| (line, None)),
        }
    }

    pub fn reset(&mut self, name: &str, now: u64) -> Result<String, String> {
        let entry = self.entry(name)?;
        entry.starts.clear();
        entry.delay_ms = FIRST_DELAY_MS;
        if matches!(entry.phase, Phase::Limited | Phase::Failed(_)) {
            entry.phase = Phase::Stopped;
            entry.since_ms = now;
        }
        Ok(format!(
            "{name}: its start count and delay are reset; start it with job system start {name}"
        ))
    }

    pub fn enable(&mut self, name: &str, enabled: bool, now: u64) -> Result<String, String> {
        let entry = self.entry(name)?;
        entry.enabled = enabled;
        if !enabled && entry.job.is_none() && !matches!(entry.phase, Phase::Invalid(_)) {
            entry.phase = Phase::Disabled;
            entry.since_ms = now;
        } else if enabled && entry.phase == Phase::Disabled {
            entry.phase = Phase::Stopped;
        }
        let disabled: BTreeSet<&String> = self
            .entries
            .iter()
            .filter(|(_, entry)| !entry.enabled)
            .map(|(name, _)| name)
            .collect();
        if let Some(path) = &self.disabled_file {
            let text = serde_json::to_string(&disabled).unwrap_or_default();
            let temporary = path.with_extension("json.new");
            std::fs::write(&temporary, text)
                .and_then(|()| std::fs::rename(&temporary, path))
                .map_err(|error| format!("{}: {error}", path.display()))?;
        }
        Ok(if enabled {
            format!(
                "{name} is enabled: it starts at the next boot; job system start {name} starts it now"
            )
        } else {
            format!(
                "{name} is disabled: it does not start at the next boot; a running {name} goes on until job system stop {name}"
            )
        })
    }

    pub fn job_of(&self, name: &str) -> Option<u64> {
        self.entries.get(name).and_then(|entry| entry.job)
    }

    pub fn table(&self, now: u64, main_pid: impl Fn(u64) -> Option<i32>) -> String {
        let mut lines = vec![format!(
            "{:<16} {:<12} {:>6} {:>7} {:>9}  {}",
            "SERVICE", "STATE", "JOB", "PID", "SINCE", "DETAIL"
        )];
        for (name, entry) in &self.entries {
            let job = entry
                .job
                .map_or_else(|| "-".to_owned(), |id| id.to_string());
            let pid = entry
                .job
                .and_then(&main_pid)
                .map_or_else(|| "-".to_owned(), |pid| pid.to_string());
            let since = crate::units::format_duration_ms(now.saturating_sub(entry.since_ms));
            lines.push(format!(
                "{name:<16} {:<12} {job:>6} {pid:>7} {since:>9}  {}",
                entry.phase.word(),
                detail(entry)
            ));
        }
        lines.join("\n")
    }

    pub fn describe(&self, name: &str, now: u64, main_pid: Option<i32>) -> Result<String, String> {
        let entry = self.entries.get(name).ok_or_else(|| {
            format!(
                "no service {name} is declared in {}",
                self.directory.display()
            )
        })?;
        let mut lines = vec![format!(
            "{name}: {} for {}{}",
            entry.phase.word(),
            crate::units::format_duration_ms(now.saturating_sub(entry.since_ms)),
            match detail(entry) {
                text if text.is_empty() => String::new(),
                text => format!(" ({text})"),
            }
        )];
        lines.push(format!(
            "  declared in {}",
            self.directory.join(format!("{name}.toml")).display()
        ));
        lines.push(format!(
            "  enabled at boot: {}",
            if entry.enabled { "yes" } else { "no" }
        ));
        if let Ok(declaration) = &entry.declaration {
            let file = &declaration.file;
            lines.push(format!("  runs: {}", file.run.join(" ")));
            lines.push(format!(
                "  kind {}, restart {}",
                match file.kind {
                    Kind::Longrun => "longrun",
                    Kind::Oneshot => "oneshot",
                },
                match declaration.restart {
                    Restart::Always => "always",
                    Restart::OnFailure => "on-failure",
                    Restart::Never => "never",
                }
            ));
            lines.push(match &declaration.identity {
                Some(identity) => format!(
                    "  as {} (uid {}, gid {}), capabilities {}",
                    identity.name,
                    identity.uid,
                    identity.gid,
                    if identity.capabilities.is_empty() {
                        "none".to_owned()
                    } else {
                        identity
                            .capabilities
                            .iter()
                            .map(|number| identity::capability_name(*number))
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                ),
                None if declaration.dynamic => format!(
                    "  as a dynamic uid from {} to {}, chosen at each start, no capabilities",
                    crate::isolation::subordinate::SYSTEM_POOL.0,
                    crate::isolation::subordinate::SYSTEM_POOL.1
                ),
                None => "  as root with every capability".to_owned(),
            });
            if !file.requires.is_empty() {
                lines.push(format!("  requires {}", file.requires.join(", ")));
            }
            if !file.after.is_empty() {
                lines.push(format!("  after {}", file.after.join(", ")));
            }
        }
        if let Some(id) = entry.job {
            lines.push(format!(
                "  Job {id}{}; its output: job output {id}",
                main_pid.map_or_else(String::new, |pid| format!(", main process {pid}"))
            ));
            if let Some(status) =
                main_pid.and_then(|pid| std::fs::read_to_string(format!("/proc/{pid}/status")).ok())
            {
                lines.extend(guard_of(&status, crate::users::describe));
            }
        }
        lines.push(format!(
            "  started {} times, {} in the last minute",
            entry.runs.saturating_add(u64::from(entry.job.is_some())),
            entry
                .starts
                .iter()
                .filter(|at| now.saturating_sub(**at) < LIMIT_WINDOW_MS)
                .count()
        ));
        if let Some(last) = &entry.last_end {
            lines.push(format!("  last end: {last}"));
        }
        Ok(lines.join("\n"))
    }

    pub fn write_status(&self, now: u64, main_pid: impl Fn(u64) -> Option<i32>) {
        let Some(path) = &self.status else {
            return;
        };
        let mut text = String::new();
        for (name, entry) in &self.entries {
            let pid = entry.job.and_then(&main_pid).unwrap_or(0);
            let since = entry.since_ms.min(now);
            let restart = match &entry.declaration {
                Ok(declaration) => match declaration.restart {
                    Restart::Always => "restart",
                    Restart::OnFailure => "on-failure",
                    Restart::Never => "none",
                },
                Err(_) => "",
            };
            text.push_str(&format!(
                "{name}\t{}\t{pid}\t{since}\t{}\t{}\t{restart}\n",
                entry.phase.word(),
                entry.job.unwrap_or(0),
                detail(entry).replace(['\t', '\n'], " ")
            ));
        }
        let temporary = path.with_extension("new");
        if std::fs::write(&temporary, text).is_ok() {
            let _ = std::fs::rename(&temporary, path);
        }
    }
}

fn carry_over(entries: &mut BTreeMap<String, Entry>, earlier: &str) {
    for line in earlier.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let (Some(name), Some(phase)) = (fields.first(), fields.get(1)) else {
            continue;
        };
        let Some(entry) = entries.get_mut(*name) else {
            continue;
        };
        if entry.declaration.is_err() {
            continue;
        }
        let since = fields
            .get(3)
            .and_then(|text| text.parse().ok())
            .unwrap_or(entry.since_ms);
        let detail = fields.get(5).copied().unwrap_or_default().to_owned();
        let kept = match *phase {
            "done" => Some((Phase::Done, true)),
            "stopped" | "stopping" => Some((Phase::Stopped, false)),
            "failed" => Some((Phase::Failed(detail.clone()), false)),
            "start-limit" => Some((Phase::Limited, false)),
            _ => None,
        };
        if let Some((phase, wanted)) = kept {
            entry.phase = phase;
            entry.wanted = wanted;
            entry.since_ms = since;
            if !detail.is_empty() {
                entry.last_end = Some(detail);
            }
        }
    }
}

fn detail(entry: &Entry) -> String {
    match &entry.phase {
        Phase::Waiting(reason) | Phase::Failed(reason) | Phase::Invalid(reason) => reason.clone(),
        Phase::Limited => format!(
            "start limit: {LIMIT_STARTS} starts in {}; job system reset NAME",
            crate::units::format_duration_ms(LIMIT_WINDOW_MS)
        ),
        _ => entry.last_end.clone().unwrap_or_default(),
    }
}

fn ending_of(job: &Job) -> String {
    if let Some(stop) = &job.stop {
        return stop.line.clone();
    }
    match &job.result {
        Some(result) => {
            if let Some(error) = &result.start_error {
                format!("did not start: {error}")
            } else if let Some(code) = result.exit_code {
                format!("exit {code}")
            } else if let Some(signal) = result.signal {
                format!("signal {signal}")
            } else {
                format!("{:?}", job.state).to_lowercase()
            }
        }
        None => format!("{:?}", job.state).to_lowercase(),
    }
}

fn spec_of(name: &str, declaration: &Declaration) -> Spec {
    let file = &declaration.file;
    let mut labels = BTreeMap::new();
    labels.insert(LABEL.to_owned(), name.to_owned());
    Spec {
        argv: file.run.clone(),
        cwd: file
            .directory
            .clone()
            .or_else(|| {
                declaration
                    .identity
                    .as_ref()
                    .map(|identity| identity.home.clone())
            })
            .filter(|path| path.is_dir())
            .unwrap_or_else(|| PathBuf::from("/")),
        session: format!("service:{name}"),
        declared: Declared {
            memory: declaration.memory,
            cores_milli: file.cores.map(|cores| (cores * 1000.0).round() as u64),
            pids: file.pids,
            priority: file.priority,
            labels,
            identity: declaration.identity.clone().map(Box::new),
            console: file.console.clone(),
            run_as: declaration
                .dynamic
                .then_some(crate::isolation::subordinate::RunAs::Dynamic),
            state_directory: file
                .state_directory
                .as_ref()
                .map(|name| PathBuf::from(STATE_ROOT).join(name)),
            runtime_directory: file
                .runtime_directory
                .as_ref()
                .map(|name| PathBuf::from(RUNTIME_ROOT).join(name)),
            listen: declaration.listen.clone(),
            domain: declaration.domain.clone(),
            ready: declaration.ready.clone(),
            verifies_passwords: file.verifies_passwords,
            may_act: declaration.may_act.clone(),
            security: declaration.security.clone(),
            process: declaration.process.clone(),
            ..Declared::default()
        },
        queue: Some(QUEUE.to_owned()),
    }
}

fn cleanup_spec_of(name: &str, declaration: &Declaration) -> Spec {
    let mut spec = spec_of(name, declaration);
    spec.argv = declaration.file.cleanup.clone();
    spec.session = format!("service:{name}:cleanup");
    spec.declared.labels.remove(LABEL);
    spec.declared
        .labels
        .insert(CLEANUP_LABEL.to_owned(), name.to_owned());
    spec.declared.console = None;
    spec.declared.state_directory = None;
    spec.declared.runtime_directory = None;
    spec.declared.listen = Vec::new();
    spec.declared.domain = None;
    spec.declared.ready = None;
    spec.declared.verifies_passwords = false;
    spec.declared.may_act = Vec::new();
    spec
}

fn env_of(declaration: &Declaration) -> Env {
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    vars.insert("PATH".to_owned(), PATH.to_owned());
    vars.insert("TERM".to_owned(), "linux".to_owned());
    match &declaration.identity {
        None if declaration.dynamic => {
            vars.insert("HOME".to_owned(), "/".to_owned());
            vars.insert("USER".to_owned(), DYNAMIC.to_owned());
            vars.insert("LOGNAME".to_owned(), DYNAMIC.to_owned());
        }
        Some(identity) => {
            vars.insert("HOME".to_owned(), identity.home.display().to_string());
            vars.insert("USER".to_owned(), identity.name.clone());
            vars.insert("LOGNAME".to_owned(), identity.name.clone());
        }
        None => {
            vars.insert("HOME".to_owned(), "/root".to_owned());
            vars.insert("USER".to_owned(), "root".to_owned());
            vars.insert("LOGNAME".to_owned(), "root".to_owned());
        }
    }
    for (key, value) in &declaration.file.environment {
        vars.insert(key.clone(), value.clone());
    }
    Env {
        vars: vars.into_iter().collect(),
    }
}

fn plain(path: &Path) -> bool {
    path.components().all(|component| {
        matches!(
            component,
            std::path::Component::RootDir | std::path::Component::Normal(_)
        )
    })
}

pub fn root_under_job_init() -> bool {
    std::fs::read_to_string("/proc/1/comm").is_ok_and(|name| name.starts_with("job-init"))
}

pub fn main_pid(shim: Option<i32>) -> Option<i32> {
    let shim = shim?;
    let text = std::fs::read_to_string(format!("/proc/{shim}/task/{shim}/children")).ok()?;
    text.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dynamic_user_makes_a_job_under_a_dynamic_uid_without_capabilities() {
        let declaration = declare(
            "run = [\"/usr/bin/true\"]\nuser = \"dynamic\"\n",
            Path::new("/"),
        )
        .unwrap();
        assert!(declaration.dynamic && declaration.identity.is_none());
        let spec = spec_of("worker", &declaration);
        assert_eq!(
            spec.declared.run_as,
            Some(crate::isolation::subordinate::RunAs::Dynamic)
        );
        assert!(
            declare(
                "run = [\"/usr/bin/true\"]\nuser = \"dynamic\"\ncapabilities = [\"CAP_NET_ADMIN\"]\n",
                Path::new("/")
            )
            .is_err()
        );
    }

    #[test]
    fn a_runtime_directory_lies_under_run_and_is_not_offered_to_dynamic_services() {
        let declaration = declare(
            "run = [\"/usr/bin/true\"]\nruntime_directory = \"network\"\n",
            Path::new("/"),
        )
        .unwrap();
        assert_eq!(
            spec_of("network", &declaration).declared.runtime_directory,
            Some(PathBuf::from("/run/network"))
        );
        for refused in [
            "run = [\"/usr/bin/true\"]\nruntime_directory = \"../etc\"\n",
            "run = [\"/usr/bin/true\"]\nuser = \"dynamic\"\nruntime_directory = \"network\"\n",
        ] {
            assert!(declare(refused, Path::new("/")).is_err(), "{refused}");
        }
    }

    #[test]
    fn the_private_parent_is_not_a_state_directory() {
        let refused = declare(
            "run = [\"/usr/bin/true\"]\nuser = \"dynamic\"\nstate_directory = \"private\"\n",
            Path::new("/"),
        )
        .err()
        .unwrap_or_default();
        assert!(refused.contains("private"), "{refused}");
        assert!(
            declare(
                "run = [\"/usr/bin/true\"]\nuser = \"dynamic\"\nstate_directory = \"cache\"\n",
                Path::new("/")
            )
            .is_ok()
        );
    }

    #[test]
    fn with_a_manifest_key_an_unsigned_declaration_is_not_used() {
        let root = std::env::temp_dir().join(format!("job-services-signed-{}", std::process::id()));
        let services = root.join("etc/job/services");
        std::fs::create_dir_all(&services).unwrap();
        std::fs::create_dir_all(root.join("usr/share/job")).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::write(services.join("added.toml"), "run = [\"/usr/bin/true\"]\n").unwrap();
        std::fs::write(root.join(crate::manifest::PUBLIC_KEY), "not a key").unwrap();
        let loaded = Manager::load(&services, &root, &root.join("run"), &root.join("state"), 0);
        let declaration = &loaded.entries["added"].declaration;
        assert!(
            declaration
                .as_ref()
                .is_err_and(|message| message.contains("cannot be trusted")),
            "{declaration:?}"
        );
    }

    #[test]
    fn a_service_file_written_after_the_load_starts_on_job_system_start() {
        let root = std::env::temp_dir().join(format!("job-services-added-{}", std::process::id()));
        let services = root.join("etc/job/services");
        std::fs::create_dir_all(&services).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::write(services.join("network.toml"), "run = [\"/bin/net\"]\n").unwrap();
        let mut loaded = Manager::load(&services, &root, &root.join("run"), &root.join("state"), 0);
        assert_eq!(names(&loaded.due(0)), vec!["network"]);
        std::fs::write(services.join("seatd.toml"), "run = [\"/usr/bin/seatd\"]\n").unwrap();
        assert_eq!(loaded.start("seatd", 1), Ok("seatd is started".to_owned()));
        assert_eq!(names(&loaded.due(1)), vec!["seatd"]);
    }

    #[test]
    fn a_signed_service_file_deleted_after_the_load_is_named_on_job_system_start() {
        use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
        let root =
            std::env::temp_dir().join(format!("job-services-deleted-{}", std::process::id()));
        let services = root.join("etc/job/services");
        std::fs::create_dir_all(&services).unwrap();
        std::fs::create_dir_all(root.join("usr/share/job")).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::write(services.join("sshd.toml"), "run = [\"/usr/bin/sshd\"]\n").unwrap();
        let key = p256::ecdsa::SigningKey::from_slice(&[9u8; 32]).unwrap();
        std::fs::write(
            root.join(crate::manifest::PUBLIC_KEY),
            key.verifying_key()
                .to_public_key_pem(LineEnding::LF)
                .unwrap(),
        )
        .unwrap();
        let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        let (text, signature) = crate::manifest::sign(&root, &pem, 1).unwrap();
        std::fs::write(root.join(crate::manifest::MANIFEST), text).unwrap();
        std::fs::write(root.join(crate::manifest::SIGNATURE), signature).unwrap();
        let mut loaded = Manager::load(&services, &root, &root.join("run"), &root.join("state"), 0);
        assert!(loaded.entries["sshd"].declaration.is_ok());
        std::fs::remove_file(services.join("sshd.toml")).unwrap();
        assert_eq!(
            loaded.start("sshd", 1),
            Err("sshd cannot start: /etc/job/services/sshd.toml is in the signed configuration manifest but missing".to_owned())
        );
    }

    #[test]
    fn a_start_while_the_stop_is_settling_starts_the_service_again() {
        let mut services = manager(&[("seatd", "run = [\"/usr/bin/seatd\"]\n")]);
        assert_eq!(names(&services.due(0)), vec!["seatd"]);
        services.submitted("seatd", Ok(5), 0);
        assert_eq!(
            services.stop("seatd", 1),
            Ok(("seatd is stopped (Job 5)".to_owned(), Some(5)))
        );
        assert_eq!(
            services.start("seatd", 2),
            Ok("seatd is stopping (Job 5); it starts again once that Job ended".to_owned())
        );
        assert!(
            services
                .entries
                .get("seatd")
                .is_some_and(|entry| entry.again)
        );
    }

    fn manager(files: &[(&str, &str)]) -> Manager {
        let mut entries = BTreeMap::new();
        for (name, text) in files {
            entries.insert(
                (*name).to_owned(),
                Entry::new(declare(text, Path::new("/")), true, 0),
            );
        }
        let mut manager = Manager {
            entries,
            directory: PathBuf::from("/etc/job/services"),
            root: PathBuf::from("/"),
            state: PathBuf::new(),
            status: None,
            disabled_file: None,
            active: true,
        };
        manager.check_requirements();
        manager.check_listen_clashes();
        manager
    }

    fn names(starts: &[Start]) -> Vec<&str> {
        starts.iter().map(|start| start.name.as_str()).collect()
    }

    #[test]
    fn a_service_waits_for_what_it_requires_to_be_ready() {
        let mut services = manager(&[
            ("network", "run = [\"/bin/net\"]\nkind = \"oneshot\"\n"),
            (
                "ssh",
                "run = [\"/usr/bin/sshd\", \"-D\"]\nrequires = [\"network\"]\n",
            ),
        ]);
        assert_eq!(names(&services.due(0)), vec!["network"]);
        assert!(matches!(
            services.entries.get("ssh").map(|e| &e.phase),
            Some(Phase::Waiting(reason)) if reason.contains("requires network")
        ));
        if let Some(entry) = services.entries.get_mut("network") {
            entry.phase = Phase::Done;
            entry.job = None;
        }
        assert_eq!(names(&services.due(1)), vec!["ssh"]);
    }

    #[test]
    fn a_dependent_restarts_with_what_it_requires_outside_its_start_limit() {
        let mut services = manager(&[
            ("network", "run = [\"/usr/bin/network\"]\n"),
            (
                "network-dhcp",
                "run = [\"/usr/bin/network-dhcp\"]\nrequires = [\"network\"]\n",
            ),
            ("other", "run = [\"/usr/bin/other\"]\n"),
        ]);
        if let Some(entry) = services.entries.get_mut("network-dhcp") {
            entry.job = Some(41);
            entry.phase = Phase::Running;
        }
        if let Some(entry) = services.entries.get_mut("other") {
            entry.job = Some(42);
            entry.phase = Phase::Running;
        }
        assert_eq!(services.dependents_to_restart("network"), vec![41]);
        let Some(entry) = services.entries.get_mut("network-dhcp") else {
            unreachable!("network-dhcp is declared");
        };
        assert!(entry.again);
        assert_eq!(entry.upstream.as_deref(), Some("network"));
        entry.job = None;
        entry.again = false;
        entry.upstream = None;
        entry.exempt = true;
        entry.wanted = true;
        entry.next_ms = 0;
        entry.phase = Phase::Waiting("restarting".to_owned());
        entry.starts = vec![0; LIMIT_STARTS];
        if let Some(network) = services.entries.get_mut("network") {
            network.phase = Phase::Running;
            network.job = Some(40);
        }
        assert_eq!(names(&services.due(1)), vec!["network-dhcp"]);
    }

    #[test]
    fn a_service_with_a_ready_file_is_running_only_once_the_file_exists() {
        let declared = declare(
            "run = [\"/usr/bin/network\"]\nruntime_directory = \"network\"\nready = \"ready\"\n",
            Path::new("/"),
        );
        assert_eq!(
            declared.map(|declaration| declaration.ready),
            Ok(Some(PathBuf::from("/run/network/ready")))
        );
        assert!(
            declare(
                "run = [\"/usr/bin/network\"]\nready = \"ready\"\n",
                Path::new("/")
            )
            .is_err()
        );
    }

    #[test]
    fn a_running_service_shows_its_account_capabilities_and_guard() {
        let status = "Name:\tsleep\nUid:\t2001\t2001\t2001\t2001\nNoNewPrivs:\t1\nSeccomp:\t2\nCapEff:\t0000000000001000\n";
        let lines = guard_of(status, |uid| format!("user{uid}"));
        assert_eq!(
            lines,
            vec![
                "  account user2001 (uid 2001)",
                "  capabilities CAP_NET_ADMIN",
                "  no_new_privs on",
                "  seccomp filter",
            ]
        );
        assert_eq!(
            guard_of("CapEff:\t0000000000000000\nSeccomp:\t0\n", |_| String::new(
            )),
            vec!["  capabilities none", "  seccomp off"]
        );
    }

    #[test]
    fn capabilities_a_service_may_raise_again_are_shown() {
        let status =
            "CapPrm:\t0000000000001000\nCapEff:\t0000000000000000\nCapAmb:\t0000000000001000\n";
        assert_eq!(
            guard_of(status, |_| String::new()),
            vec![
                "  capabilities CAP_NET_ADMIN",
                "  effective none",
                "  ambient CAP_NET_ADMIN",
            ]
        );
    }

    #[test]
    fn a_service_that_is_not_root_runs_under_no_new_privs_and_the_baseline_filter() {
        let guarded = guard(true, &["socket".to_owned()], &["bpf".to_owned()]).unwrap();
        assert_eq!(guarded.no_new_privs, Some(true));
        let names: Vec<String> = guarded
            .seccomp_deny
            .as_ref()
            .unwrap()
            .names()
            .map(str::to_owned)
            .collect();
        assert!(names.contains(&"ptrace".to_owned()));
        assert!(names.contains(&"socket".to_owned()));
        assert!(!names.contains(&"bpf".to_owned()));
        let root = guard(false, &[], &[]).unwrap();
        assert_eq!(root.no_new_privs, None);
        assert!(root.seccomp_deny.is_none());
        assert!(guard(true, &[], &["socket".to_owned()]).is_err());
        assert!(guard(false, &[], &["ptrace".to_owned()]).is_err());
        assert!(guard(true, &["no_such_call".to_owned()], &[]).is_err());
    }

    #[test]
    fn an_undeclared_requirement_makes_the_service_invalid() {
        let services = manager(&[("ssh", "run = [\"/usr/bin/sshd\"]\nrequires = [\"net\"]\n")]);
        assert!(matches!(
            services.entries.get("ssh").map(|e| &e.phase),
            Some(Phase::Invalid(reason)) if reason.contains("net")
        ));
    }

    #[test]
    fn unknown_keys_and_relative_programs_are_refused() {
        assert!(declare("run = [\"/bin/a\"]\nrestrat = \"always\"\n", Path::new("/")).is_err());
        assert!(declare("run = [\"sshd\"]\n", Path::new("/")).is_err());
        assert!(declare("run = []\n", Path::new("/")).is_err());
        assert!(check_name("Sshd").is_err());
        assert!(check_name("getty-tty1").is_ok());
    }

    #[test]
    fn a_login_service_names_a_terminal_below_dev() {
        let root = Path::new("/");
        let declared = declare(
            "run = [\"/usr/bin/job\", \"login\"]\nconsole = \"/dev/tty1\"\nlogin = true\n",
            root,
        );
        assert!(declared.is_ok_and(
            |d| spec_of("login-tty1", &d).declared.console == Some(PathBuf::from("/dev/tty1"))
        ));
        assert!(
            declare(
                "run = [\"/bin/a\"]\nconsole = \"/dev/../etc/shadow\"\n",
                root
            )
            .is_err()
        );
        assert!(declare("run = [\"/bin/a\"]\nconsole = \"/tmp/tty\"\n", root).is_err());
        assert!(declare("run = [\"/bin/a\"]\nlogin = true\n", root).is_err());
    }

    #[test]
    fn the_spec_carries_the_label_the_queue_and_the_limits() {
        let declaration = declare(
            "run = [\"/usr/bin/sshd\", \"-D\"]\nmemory = \"64M\"\ncores = 0.5\npids = 64\n",
            Path::new("/"),
        );
        let spec = declaration.map(|d| spec_of("ssh", &d));
        let spec = spec.ok();
        assert_eq!(
            spec.as_ref().and_then(|s| s.queue.clone()),
            Some(QUEUE.to_owned())
        );
        assert_eq!(
            spec.as_ref()
                .and_then(|s| s.declared.labels.get(LABEL).cloned()),
            Some("ssh".to_owned())
        );
        assert_eq!(
            spec.as_ref().and_then(|s| s.declared.memory),
            Some(64 << 20)
        );
        assert_eq!(
            spec.as_ref().and_then(|s| s.declared.cores_milli),
            Some(500)
        );
    }

    #[test]
    fn the_spec_carries_the_resource_limits_of_the_processes() {
        let declaration = declare(
            "run = [\"/usr/bin/dockerd\"]\nrlimit = [\"nofile=1048576\", \"nproc=4096:unlimited\"]\n",
            Path::new("/"),
        );
        let process = declaration
            .map(|d| spec_of("docker", &d).declared.process)
            .map(|process| serde_json::to_value(process).unwrap_or_default());
        assert_eq!(
            process.as_ref().map(|p| p["rlimit_nofile"].clone()),
            Ok(serde_json::json!({"soft": 1_048_576, "hard": 1_048_576}))
        );
        assert_eq!(
            process.as_ref().map(|p| p["rlimit_nproc"].clone()),
            Ok(serde_json::json!({"soft": 4096, "hard": "unlimited"}))
        );
        assert_eq!(
            process.as_ref().map(|p| p["rlimit_core"].clone()),
            Ok(serde_json::Value::Null)
        );
    }

    #[test]
    fn a_resource_limit_that_cannot_be_read_makes_the_declaration_invalid() {
        for (lines, word) in [
            ("[\"files=10\"]", "files=10"),
            ("[\"nofile\"]", "nofile"),
            ("[\"nofile=many\"]", "nofile=many"),
            ("[\"nofile=20:10\"]", "rlimit"),
            ("[\"nofile=10\", \"nofile=20\"]", "twice"),
        ] {
            let declared = declare(
                &format!("run = [\"/bin/a\"]\nrlimit = {lines}\n"),
                Path::new("/"),
            );
            assert!(
                declared.is_err_and(|error| error.starts_with("rlimit: ") && error.contains(word)),
                "{lines}"
            );
        }
    }

    #[test]
    fn a_new_jobd_keeps_what_the_last_one_finished_or_stopped() {
        let mut entries = BTreeMap::new();
        for name in ["network", "sshd", "scan"] {
            entries.insert(
                name.to_owned(),
                Entry::new(declare("run = [\"/bin/a\"]\n", Path::new("/")), true, 0),
            );
        }
        carry_over(
            &mut entries,
            "network\tdone\t0\t5\t0\tJob 11: exit 0\tnone\nsshd\trunning\t202\t5\t12\t\trestart\nscan\tstopped\t0\t5\t0\t\trestart\n",
        );
        assert_eq!(
            entries.get("network").map(|e| e.phase.clone()),
            Some(Phase::Done)
        );
        assert!(
            entries
                .get("sshd")
                .is_some_and(|e| e.wanted && matches!(e.phase, Phase::Waiting(_)))
        );
        assert!(
            entries
                .get("scan")
                .is_some_and(|e| !e.wanted && e.phase == Phase::Stopped)
        );
    }

    #[test]
    fn a_stopped_oneshot_runs_its_cleanup_and_is_stopped_when_that_ended() {
        let mut services = manager(&[(
            "tunnel",
            "run = [\"/usr/bin/wg-quick\", \"up\", \"wg0\"]\nkind = \"oneshot\"\ncleanup = [\"/usr/bin/wg-quick\", \"down\", \"wg0\"]\n",
        )]);
        assert_eq!(names(&services.due(0)), vec!["tunnel"]);
        if let Some(entry) = services.entries.get_mut("tunnel") {
            entry.phase = Phase::Done;
            entry.job = None;
        }
        assert!(services.cleanups().is_empty());
        let stopped = services.stop("tunnel", 1);
        assert!(matches!(&stopped, Ok((line, None)) if line.contains("cleanup")));
        assert_eq!(
            services.entries.get("tunnel").map(|e| e.phase.clone()),
            Some(Phase::Stopping)
        );
        let cleanups = services.cleanups();
        assert_eq!(names(&cleanups), vec!["tunnel"]);
        assert_eq!(
            cleanups.first().map(|start| start.spec.argv.clone()),
            Some(vec![
                "/usr/bin/wg-quick".to_owned(),
                "down".to_owned(),
                "wg0".to_owned()
            ])
        );
        assert!(
            cleanups
                .first()
                .is_some_and(|start| !start.spec.declared.labels.contains_key(LABEL))
        );
        assert!(services.cleanups().is_empty());
        services.cleanup_submitted("tunnel", Ok(7), 2);
        assert!(!services.cleanup_ended(8, true, "exit 0", 3));
        assert!(services.cleanup_ended(7, true, "exit 0", 3));
        assert_eq!(
            services.entries.get("tunnel").map(|e| e.phase.clone()),
            Some(Phase::Stopped)
        );
    }

    #[test]
    fn a_service_is_not_started_again_before_its_cleanup_ended() {
        let mut services = manager(&[(
            "daemon",
            "run = [\"/usr/bin/daemon\"]\nrestart = \"always\"\ncleanup = [\"/usr/bin/rm\", \"-f\", \"/run/daemon.sock\"]\n",
        )]);
        assert_eq!(names(&services.due(0)), vec!["daemon"]);
        if let Some(entry) = services.entries.get_mut("daemon") {
            entry.job = None;
            entry.cleanup_due = true;
            entry.next_ms = 0;
            entry.phase = Phase::Waiting("restarts".to_owned());
        }
        assert!(services.due(1).is_empty());
        assert_eq!(names(&services.cleanups()), vec!["daemon"]);
        services.cleanup_submitted("daemon", Ok(9), 1);
        assert!(services.due(2).is_empty());
        assert!(services.cleanup_ended(9, false, "exit 1", 3));
        assert_eq!(names(&services.due(4)), vec!["daemon"]);
        assert_eq!(
            services
                .entries
                .get("daemon")
                .and_then(|e| e.last_end.clone()),
            Some("cleanup Job 9: exit 1".to_owned())
        );
    }

    #[test]
    fn a_shutdown_asks_for_the_cleanup_of_every_oneshot_that_is_done() {
        let mut services = manager(&[
            (
                "array",
                "run = [\"/usr/bin/open\"]\nkind = \"oneshot\"\ncleanup = [\"/usr/bin/close\"]\n",
            ),
            ("plain", "run = [\"/usr/bin/once\"]\nkind = \"oneshot\"\n"),
        ]);
        for entry in services.entries.values_mut() {
            entry.phase = Phase::Done;
        }
        services.end_all();
        assert_eq!(names(&services.cleanups()), vec!["array"]);
    }

    #[test]
    fn a_cleanup_names_an_absolute_program() {
        assert!(
            declare("run = [\"/bin/a\"]\ncleanup = [\"b\"]\n", Path::new("/"))
                .is_err_and(|error| error.contains("cleanup"))
        );
    }

    #[test]
    fn a_crash_loop_ends_in_the_start_limit() {
        let mut services = manager(&[("bad", "run = [\"/bin/false\"]\n")]);
        let mut now = 0;
        for round in 0..LIMIT_STARTS {
            let starts = services.due(now);
            assert_eq!(starts.len(), 1, "round {round}");
            if let Some(entry) = services.entries.get_mut("bad") {
                entry.job = None;
                entry.phase = Phase::Waiting("restarts".to_owned());
                entry.next_ms = 0;
            }
            now += 1000;
        }
        assert!(services.due(now).is_empty());
        assert_eq!(
            services.entries.get("bad").map(|e| e.phase.clone()),
            Some(Phase::Limited)
        );
    }
}
