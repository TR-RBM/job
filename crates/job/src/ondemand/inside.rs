use std::path::{Path, PathBuf};

use super::message;

fn arguments(pid: i32) -> Vec<String> {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| {
            bytes
                .split(|byte| *byte == 0)
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn supervised_state(arguments: &[String]) -> Option<PathBuf> {
    if arguments.get(1).map(String::as_str) != Some("shim") {
        return None;
    }
    let at = arguments.iter().position(|word| word == "--state")?;
    arguments.get(at + 1).map(PathBuf::from)
}

fn same(left: &Path, right: &Path) -> bool {
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    canonical(left) == canonical(right)
}

fn supervisor_ancestor(state: &Path) -> Option<i32> {
    let mut pid = parent();
    let mut steps = 0;
    while pid > 1 && steps < 256 {
        if supervised_state(&arguments(pid)).is_some_and(|supervised| same(&supervised, state)) {
            return Some(pid);
        }
        pid = crate::procs::stat_of(pid)?.parent;
        steps += 1;
    }
    None
}

pub const STORE: &str = "JOB_STORE";

fn recorded(state: &Path, id: u64) -> Option<serde_json::Value> {
    let store = crate::store::Store {
        root: state.to_path_buf(),
    };
    serde_json::to_value(store.read_job(id)?).ok()
}

fn job_named(state: &Path) -> Option<u64> {
    let id: u64 = std::env::var("JOB_ID").ok()?.parse().ok()?;
    let store = std::env::var_os(STORE).filter(|store| !store.is_empty())?;
    if !same(Path::new(&store), state) {
        return None;
    }
    let job = recorded(state, id)?;
    let running = matches!(
        job.get("state").and_then(serde_json::Value::as_str),
        Some("Starting" | "Running" | "Suspended" | "Stopping")
    );
    running.then_some(id)
}

fn init_of_job(state: &Path) -> bool {
    let name = std::fs::read_to_string("/proc/1/comm").unwrap_or_default();
    name.trim() == "job-init"
        && supervised_state(&arguments(1)).is_some_and(|supervised| same(&supervised, state))
}

pub fn job(state: &Path) -> Option<String> {
    if let Some(id) = job_named(state) {
        return Some(message(
            "JOB_ID names the running Job {id} of this state directory",
            &[("id", id.to_string())],
        ));
    }
    if let Some(pid) = supervisor_ancestor(state) {
        return Some(message(
            "the process {pid} above it is a supervisor of this state directory",
            &[("pid", pid.to_string())],
        ));
    }
    if init_of_job(state) {
        return Some(message("PID 1 here is the init of a Job", &[]));
    }
    None
}

fn any_supervisor() -> Option<(i32, PathBuf)> {
    let mut pid = parent();
    let mut steps = 0;
    while pid > 1 && steps < 256 {
        if let Some(state) = supervised_state(&arguments(pid)) {
            return Some((pid, state));
        }
        pid = crate::procs::stat_of(pid)?.parent;
        steps += 1;
    }
    None
}

pub fn any_job() -> Option<String> {
    if let (Some(id), Some(store)) = (std::env::var_os("JOB_ID"), std::env::var_os(STORE)) {
        return Some(message(
            "Job {id} of {store}",
            &[
                ("id", id.to_string_lossy().into_owned()),
                ("store", PathBuf::from(store).display().to_string()),
            ],
        ));
    }
    any_supervisor().map(|(pid, state)| {
        message(
            "a Job of {store}, whose supervisor is the process {pid}",
            &[
                ("store", state.display().to_string()),
                ("pid", pid.to_string()),
            ],
        )
    })
}

pub fn job_cgroup(state: &Path) -> Option<String> {
    let own = crate::cgroup::Tree::own()?;
    let id = own.ancestors().find_map(|ancestor| {
        let id: u64 = ancestor.file_name()?.to_str()?.parse().ok()?;
        let job = recorded(state, id)?;
        let leaf = PathBuf::from(job.get("workload_cgroup")?.as_str()?);
        let active = matches!(
            job.get("state").and_then(serde_json::Value::as_str),
            Some("Starting" | "Running" | "Suspended" | "Stopping")
        );
        (active && (own.starts_with(&leaf) || leaf.starts_with(ancestor))).then_some(id)
    })?;
    Some(message(
        "its cgroup {own} belongs to the running Job {id} of this state directory",
        &[("own", own.display().to_string()), ("id", id.to_string())],
    ))
}

pub fn pid_namespace_init() -> bool {
    std::process::id() == 1
}

fn parent() -> i32 {
    i32::try_from(std::os::unix::process::parent_id()).unwrap_or(0)
}
