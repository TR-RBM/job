use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::cgroup::Tree;
use crate::model::{Env, Job, ShimResult, State};
use crate::store::{Store, read_json};

const GO: u8 = b'g';
const ATTEMPTS: u32 = 3;
const RECORD_LIMIT: i64 = 16 << 20;
const RECORD_SEALS: libc::c_int = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW;

static FAILURES: Mutex<Option<HashMap<(u64, u64), u32>>> = Mutex::new(None);

#[derive(Serialize, Deserialize)]
struct Started {
    attempt: u64,
    at_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct Handed {
    job: Job,
    env: Option<Env>,
}

fn memory_file() -> io::Result<fs::File> {
    let fd = unsafe {
        libc::memfd_create(
            c"job-record".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

pub fn sealed_record(job: &Job, env: Option<&Env>) -> io::Result<OwnedFd> {
    let bytes = serde_json::to_vec(&Handed {
        job: job.clone(),
        env: env.cloned(),
    })?;
    let mut file = memory_file()?;
    file.write_all(&bytes)?;
    if unsafe {
        libc::fcntl(
            file.as_raw_fd(),
            libc::F_ADD_SEALS,
            RECORD_SEALS | libc::F_SEAL_SEAL,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedFd::from(file))
}

pub fn handed_record(fd: RawFd) -> io::Result<(Job, Option<Env>)> {
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    if seals < 0 {
        return Err(io::Error::last_os_error());
    }
    if seals & RECORD_SEALS != RECORD_SEALS {
        return Err(io::Error::other(
            "the record handed to the supervisor is not sealed",
        ));
    }
    let mut status: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut status) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if status.st_size > RECORD_LIMIT {
        return Err(io::Error::other(
            "the record handed to the supervisor is larger than 16 MiB",
        ));
    }
    let mut bytes = vec![0u8; status.st_size as usize];
    let mut filled = 0;
    while filled < bytes.len() {
        let got = unsafe {
            libc::pread(
                fd,
                bytes[filled..].as_mut_ptr().cast(),
                bytes.len() - filled,
                filled as libc::off_t,
            )
        };
        if got < 0 {
            return Err(io::Error::last_os_error());
        }
        if got == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        filled += got as usize;
    }
    let handed: Handed = serde_json::from_slice(&bytes)?;
    Ok((handed.job, handed.env))
}

pub struct Gate(io::PipeWriter);

pub fn gate_pipe() -> io::Result<(Gate, io::PipeReader)> {
    let (reader, writer) = io::pipe()?;
    Ok((Gate(writer), reader))
}

impl Gate {
    pub fn open(mut self) -> io::Result<()> {
        self.0.write_all(&[GO])
    }
}

pub fn gate(command: &mut Command) -> io::Result<(Gate, io::PipeReader)> {
    let (reader, writer) = io::pipe()?;
    let fd = reader.as_raw_fd();
    command.arg("--gate").arg(fd.to_string());
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((Gate(writer), reader))
}

fn marker(store: &Store, id: u64) -> std::path::PathBuf {
    store.supervised(id).join("started.json")
}

pub fn released(gate: Option<&str>) -> bool {
    let Some(fd) = gate.and_then(|text| text.parse::<i32>().ok()) else {
        return true;
    };
    let mut pipe = unsafe { fs::File::from_raw_fd(fd) };
    let mut byte = [0u8; 1];
    if pipe.read_exact(&mut byte).is_err() || byte[0] != GO {
        return false;
    }
    drop(pipe);
    super::failpoint::pause("launch-confirm-delay");
    true
}

pub fn admitted(store: &Store, job: &Job) -> bool {
    match super::write_in_boot(
        &marker(store, job.id),
        &Started {
            attempt: job.attempt,
            at_ms: crate::shim::now_ms(),
        },
    ) {
        Ok(()) => true,
        Err(error) => {
            crate::service::log::warning(&format!(
                "{}: {error}",
                super::message("cannot record the confirmed launch; the command was not started")
            ));
            false
        }
    }
}

pub fn probe(alive: io::Result<bool>) -> Option<bool> {
    if super::failpoint::fails("liveness-unknown").is_err() {
        return None;
    }
    match alive {
        Ok(alive) => Some(alive),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Some(false),
        Err(_) => None,
    }
}

fn confirmed(store: &Store, job: &Job) -> bool {
    read_json::<Started>(&marker(store, job.id))
        .is_some_and(|started| started.attempt == job.attempt)
}

pub fn confirmed_at(store: &Store, job: &Job) -> Option<u64> {
    read_json::<Started>(&marker(store, job.id))
        .filter(|started| started.attempt == job.attempt)
        .map(|started| started.at_ms)
}

fn populated(job: &Job) -> bool {
    job.workload_cgroup
        .as_ref()
        .is_some_and(|path| Tree::is_populated(path))
}

pub fn never_started(store: &Store, job: &Job) -> bool {
    job.durability.launch_gated
        && job.stop.is_none()
        && !populated(job)
        && match job.state {
            State::Starting => job.shim_pid.is_none(),
            State::Running => {
                job.supervisor_boot_id == crate::process::boot_id().ok() && !confirmed(store, job)
            }
            _ => false,
        }
}

pub fn reset(job: &mut Job) {
    job.state = State::Queued;
    job.started_ms = None;
    job.supervisor_boot_id = None;
    job.shim_pid = None;
    job.shim_start_ticks = None;
    job.workload_cgroup = None;
    job.aggregate_domains.clear();
    job.applied_resources.clear();
    job.effective_spec = None;
    job.admission_snapshot = None;
    job.link = None;
    job.durability.launch_gated = false;
    job.durability.admitted_ms = None;
}

pub fn retry(job: &Job) -> bool {
    let mut failures = FAILURES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let counts = failures.get_or_insert_with(HashMap::new);
    let count = counts.entry((job.id, job.attempt)).or_insert(0);
    *count += 1;
    if *count < ATTEMPTS {
        true
    } else {
        counts.remove(&(job.id, job.attempt));
        false
    }
}

pub fn failed(error: &str, now: u64) -> ShimResult {
    ShimResult {
        start_error: Some(format!(
            "{}: {error}",
            super::message("the launch could not be confirmed; the command never started")
        )),
        finished_ms: now,
        ..ShimResult::default()
    }
}

pub fn unconfirmed() -> String {
    super::message("its supervisor ended before it confirmed the launch")
}

pub fn unconfirmed_saying(store: &Store, id: u64) -> String {
    let said = fs::read(store.job_dir(id).join("shim.err"))
        .ok()
        .and_then(|bytes| last_line(&bytes));
    match said {
        Some(line) => format!("{}; {}: {line}", unconfirmed(), super::message("it said")),
        None => unconfirmed(),
    }
}

fn last_line(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().map(str::trim).rfind(|line| !line.is_empty())?;
    Some(line.chars().take(400).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_line_the_supervisor_wrote_is_named_and_bounded() {
        assert_eq!(last_line(b"first\nsecond\n\n"), Some("second".to_owned()));
        assert_eq!(last_line(b"\n \n"), None);
        assert_eq!(last_line(&[b'x'; 1000]).map(|line| line.len()), Some(400));
    }

    fn job(id: u64) -> Job {
        serde_json::from_value(serde_json::json!({
            "id": id, "attempt": 3, "queue_id": crate::objects::DEFAULT_QUEUE, "policy": "ordinary",
            "state": "Queued", "submitted_ms": id, "released_ms": id,
            "spec": {"argv": ["true"], "cwd": "/", "session": "test", "declared": {"priority": null, "devices": []}},
            "key": "test", "backend": "Watch", "log": "/unused", "usage": crate::model::Usage::default(),
            "reservation": {"vector": {"cores_milli": 0, "memory": 0, "pids": 0}, "disk": 0, "devices": [],
                "cores_source": "Declared", "memory_source": "Unset", "disk_source": "Unset"}
        }))
        .unwrap()
    }

    #[test]
    fn a_sealed_record_reads_back_the_job_and_its_environment() {
        let env = Env {
            vars: vec![("HOME".to_owned(), "/root".to_owned())],
        };
        let record = sealed_record(&job(9), Some(&env)).unwrap();
        let (found, kept) = handed_record(record.as_raw_fd()).unwrap();
        assert_eq!((found.id, found.attempt, kept), (9, 3, Some(env)));
    }

    #[test]
    fn a_record_without_seals_is_refused() {
        let mut file = memory_file().unwrap();
        file.write_all(b"{}").unwrap();
        assert!(handed_record(file.as_raw_fd()).is_err());
    }

    #[test]
    fn a_record_over_the_size_bound_is_refused() {
        let file = memory_file().unwrap();
        file.set_len(RECORD_LIMIT as u64 + 1).unwrap();
        let sealed = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, RECORD_SEALS) };
        assert_eq!(sealed, 0);
        let refused = handed_record(file.as_raw_fd());
        assert!(refused.is_err_and(|error| error.to_string().contains("16 MiB")));
    }
}
