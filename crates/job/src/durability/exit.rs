use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use crate::model::{Job, ShimResult, StopKind};
use crate::statelog::disk::transient;
use crate::store::Store;

static UNREAD: Mutex<BTreeSet<(u64, u64)>> = Mutex::new(BTreeSet::new());

#[derive(serde::Deserialize)]
struct Started {
    attempt: u64,
}

fn read<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(error) if transient(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

fn started(store: &Store, id: u64) -> io::Result<Option<Started>> {
    read(&store.supervised(id).join("started.json"))
}

fn sync(path: &Path) {
    if let Ok(directory) = fs::File::open(path) {
        let _ = directory.sync_all();
    }
}

fn set_aside(store: &Store, id: u64, attempt: u64, name: &str) {
    let directory = store.supervised(id);
    let archive = store.job_dir(id).join("attempts").join(attempt.to_string());
    let target = if fs::symlink_metadata(&archive).is_ok_and(|meta| meta.is_dir()) {
        archive.join(format!("late-{name}"))
    } else {
        directory.join(format!("stale-{attempt}-{name}"))
    };
    if fs::rename(directory.join(name), &target).is_ok() {
        if let Some(parent) = target.parent() {
            sync(parent);
        }
        sync(&directory);
    }
}

pub fn result(store: &Store, job: &Job) -> Option<ShimResult> {
    finished(store, job).ok().flatten()
}

fn finished(store: &Store, job: &Job) -> io::Result<Option<ShimResult>> {
    let Some(result) = read::<ShimResult>(&store.result_file(job.id))? else {
        return Ok(None);
    };
    match result.attempt {
        Some(attempt) if attempt != job.attempt => {
            set_aside(store, job.id, attempt, "result.json");
            Ok(None)
        }
        _ => Ok(Some(result)),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Exit {
    pub attempt: u64,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub at_ms: u64,
}

pub fn record(
    store: &Store,
    id: u64,
    attempt: u64,
    status: &std::io::Result<std::process::ExitStatus>,
) {
    use std::os::unix::process::ExitStatusExt;
    let Ok(status) = status else {
        return;
    };
    let exit = Exit {
        attempt,
        exit_code: status.code(),
        signal: status.signal(),
        at_ms: crate::shim::now_ms(),
    };
    if let Err(error) = super::write_in_boot(&store.supervised(id).join("exit.json"), &exit) {
        crate::service::log::warning(&format!(
            "{}: {error}",
            super::message("cannot record the exit status")
        ));
    }
}

fn written(store: &Store, id: u64, attempt: u64) -> Option<Exit> {
    crate::store::read_json::<Exit>(&store.supervised(id).join("exit.json"))
        .filter(|exit| exit.attempt == attempt)
}

pub fn ended(store: &Store, job: &Job) -> Option<Exit> {
    written(store, job.id, job.attempt)
}

fn recorded(store: &Store, job: &Job) -> io::Result<Option<ShimResult>> {
    let Some(exit) = read::<Exit>(&store.supervised(job.id).join("exit.json"))? else {
        return Ok(None);
    };
    if exit.attempt != job.attempt {
        set_aside(store, job.id, exit.attempt, "exit.json");
        return Ok(None);
    }
    let held_ms = job
        .durability
        .stop_ordered_ms
        .and_then(|ordered_ms| ordered_ms.checked_sub(exit.at_ms))
        .filter(|held_ms| *held_ms > 0);
    Ok(Some(ShimResult {
        held_ms,
        attempt: Some(exit.attempt),
        exit_code: exit.exit_code,
        signal: exit.signal,
        finished_ms: exit.at_ms,
        command_ended_ms: Some(exit.at_ms),
        notes: vec![super::message(
            "its supervisor ended after the command exited and before cleanup completed; leftover processes, usage and the end of the output were not recorded",
        )],
        ..ShimResult::default()
    }))
}

pub enum Left {
    Result(ShimResult),
    Exit(ShimResult),
    NeverStarted,
    Nothing,
}

pub fn left(store: &Store, job: &Job) -> io::Result<Left> {
    let left = look(store, job);
    let mut unread = UNREAD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match &left {
        Ok(_) => {
            unread.remove(&(job.id, job.attempt));
        }
        Err(error) if unread.insert((job.id, job.attempt)) => {
            crate::service::log::warning(&format!(
                "job {}: {}: {error}",
                job.id,
                super::message("its outcome cannot be read at the moment and is looked for again")
            ))
        }
        Err(_) => {}
    }
    left
}

fn look(store: &Store, job: &Job) -> io::Result<Left> {
    if let Some(result) = finished(store, job)? {
        return Ok(Left::Result(result));
    }
    if let Some(result) = recorded(store, job)? {
        return Ok(Left::Exit(result));
    }
    let confirmed = started(store, job.id)?.is_some_and(|started| started.attempt == job.attempt);
    if let Err(error) = crate::process::boot_id()
        && transient(&error)
    {
        return Err(error);
    }
    if !confirmed && super::launch::never_started(store, job) {
        return Ok(Left::NeverStarted);
    }
    Ok(Left::Nothing)
}

const FIRST_PAUSE: Duration = Duration::from_millis(500);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

fn dropped(store: &Store, id: u64, attempt: Option<u64>) -> bool {
    let directory = store.job_dir(id);
    let gone = fs::symlink_metadata(&directory)
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
    let replaced = attempt.is_some_and(|attempt| {
        let archive = directory.join("attempts").join(attempt.to_string());
        fs::symlink_metadata(archive).is_ok()
            || started(store, id)
                .ok()
                .flatten()
                .is_some_and(|started| started.attempt > attempt)
    });
    if gone || replaced {
        crate::service::log::warning(&super::message(if gone {
            "the directory of the Job is gone; its outcome is dropped"
        } else {
            "a later attempt has taken the place of this one; its outcome is dropped"
        }));
    }
    gone || replaced
}

fn make_up(store: &Store, id: u64, result: &ShimResult) {
    let (Some(attempt), Some(at_ms)) = (result.attempt, result.command_ended_ms) else {
        return;
    };
    if result.exit_code.or(result.signal).is_none() || written(store, id, attempt).is_some() {
        return;
    }
    let exit = Exit {
        attempt,
        exit_code: result.exit_code,
        signal: result.signal,
        at_ms,
    };
    let _ = super::write_in_boot(&store.supervised(id).join("exit.json"), &exit);
}

fn write_result(store: &Store, id: u64, result: &ShimResult) -> io::Result<()> {
    super::failpoint::fails("shim-result-save")?;
    let path = store.result_file(id);
    store.save_result(id, result).inspect_err(|_| {
        let _ = fs::remove_file(super::unfinished(&path));
    })
}

pub fn save_result(store: &Store, id: u64, result: &ShimResult) {
    super::failpoint("shim-before-result");
    let begun = Instant::now();
    let mut held = result.clone();
    let mut pause = Duration::ZERO;
    loop {
        make_up(store, id, &held);
        let Err(error) = write_result(store, id, &held) else {
            return;
        };
        if dropped(store, id, result.attempt) {
            return;
        }
        if crate::statelog::disk::full(&error)
            && crate::statelog::reserve::given_beside(&store.root)
        {
            continue;
        }
        let failed = format!("{}: {error}", super::message("cannot write the result"));
        if store.load_result(id).as_ref() == Some(&held) {
            crate::service::log::warning(&failed);
            return;
        }
        let next = (pause * 2).clamp(FIRST_PAUSE, LONGEST_PAUSE);
        if next != pause {
            crate::service::log::warning(&format!(
                "{failed}; {}",
                super::message("next attempt in {seconds} s")
                    .replace("{seconds}", &next.as_secs_f32().to_string())
            ));
        }
        pause = next;
        std::thread::sleep(pause);
        if dropped(store, id, result.attempt) {
            return;
        }
        held.held_ms = Some(u64::try_from(begun.elapsed().as_millis()).unwrap_or(u64::MAX));
    }
}

pub fn ask(job: &mut Job) -> bool {
    let ordered = job.stop.is_some() || job.preempted_for.is_some() || job.durability.stop_bound;
    let news = job.state.active() && ordered && !job.durability.stop_asked;
    job.durability.stop_asked |= news;
    news
}

pub fn drop_late_stop(job: &mut Job, result: &ShimResult) -> bool {
    let ordered_ms = job.durability.stop_ordered_ms.take();
    let bound = std::mem::take(&mut job.durability.stop_bound);
    if std::mem::take(&mut job.durability.stop_asked) {
        job.preempted_for = None;
        return true;
    }
    let cancelled = !bound
        && job.preempted_for.is_none()
        && job
            .stop
            .as_ref()
            .is_some_and(|stop| stop.kind == StopKind::Cancelled);
    let ended_ms = result.command_ended_ms.unwrap_or(result.finished_ms);
    let late = result.held_ms.is_some() && ordered_ms.is_some_and(|at_ms| ended_ms < at_ms);
    if late && !cancelled {
        job.stop = None;
        job.preempted_for = None;
        job.termination_deadline_ms = None;
    }
    false
}

pub fn save_terminal(store: &Store, job: &Job) {
    crate::store::unsaved(job.id);
    for attempt in 1..=2 {
        match super::failpoint::fails("finalize-save").and_then(|()| store.save_job(job)) {
            Ok(()) => return,
            Err(error) => crate::service::log::warning(&format!(
                "job {}: {} ({attempt}/2): {error}",
                job.id,
                super::message("cannot write the final record")
            )),
        }
    }
}
