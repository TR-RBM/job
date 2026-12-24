use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::model::{Env, HistoryEntry, Job, Queue, ShimResult};

pub const RUN: &str = "run";

#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn default_root() -> PathBuf {
        use crate::paths;
        paths::state(paths::mode(&paths::process), &paths::process)
            .unwrap_or_else(|_| PathBuf::from("/dev/null/job"))
    }

    pub fn validate_default_selection() -> io::Result<()> {
        use crate::paths;
        let mode = paths::mode(&paths::process);
        let root = paths::state(mode, &paths::process).map_err(io::Error::other)?;
        if paths::state_explicit(&paths::process) || mode == paths::Mode::System {
            return Ok(());
        }
        if Self::legacy_store(&root).is_some() {
            return Err(io::Error::other(crate::migration::message(
                "legacy exec state exists; migrate explicitly or select JOB_STATE_DIR",
            )));
        }
        Ok(())
    }

    pub fn legacy_store(root: &Path) -> Option<PathBuf> {
        let legacy = root.with_file_name("exec");
        ["jobs", "objects.json", "next-id", "daemon.sock"]
            .iter()
            .any(|name| legacy.join(name).exists())
            .then_some(legacy)
    }

    pub fn open(root: PathBuf) -> io::Result<Store> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        fs::create_dir_all(root.join("jobs"))?;
        Ok(Store { root })
    }

    pub fn make_private(&self) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        match fs::DirBuilder::new().mode(0o700).create(&self.root) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let root = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.root)?;
        let found = root.metadata()?;
        let me = job_sys::ids::euid();
        if found.uid() != me {
            return Err(io::Error::other(format!(
                "{} belongs to uid {}, not to uid {me} that runs the service; the state of a service is its own",
                self.root.display(),
                found.uid()
            )));
        }
        if found.mode() & 0o066 != 0 {
            // SAFETY: fchmod takes numbers only and touches no memory.
            if unsafe { libc::fchmod(root.as_raw_fd(), 0o700 | (found.mode() & 0o011)) } != 0 {
                return Err(io::Error::last_os_error());
            }
            crate::service::log::info(&format!(
                "{} was open to other users (mode {:o}); they may now only pass through it",
                self.root.display(),
                found.mode() & 0o777
            ));
        }
        Ok(())
    }

    pub fn socket(&self) -> PathBuf {
        crate::paths::socket_beside(&self.root)
    }

    pub fn lock(&self) -> PathBuf {
        self.root.join("daemon.lock")
    }

    pub fn job_dir(&self, id: u64) -> PathBuf {
        self.root.join("jobs").join(id.to_string())
    }

    pub fn run_dir(&self, id: u64) -> PathBuf {
        self.job_dir(id).join(RUN)
    }

    pub fn supervised(&self, id: u64) -> PathBuf {
        let run = self.run_dir(id);
        if run.is_dir() { run } else { self.job_dir(id) }
    }

    pub fn make_run_dir(&self, id: u64) -> io::Result<()> {
        match fs::DirBuilder::new().mode(0o770).create(self.run_dir(id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn job_file(&self, id: u64) -> PathBuf {
        self.job_dir(id).join("job.json")
    }

    pub fn env_file(&self, id: u64) -> PathBuf {
        self.job_dir(id).join("env.json")
    }

    pub fn result_file(&self, id: u64) -> PathBuf {
        self.supervised(id).join("result.json")
    }

    pub fn log_file(&self, id: u64) -> PathBuf {
        self.supervised(id).join("output.log")
    }

    pub fn load_queues(&self) -> io::Result<Vec<Queue>> {
        let entries = match fs::read_dir(self.root.join("queues")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut queues = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.path().extension().is_some_and(|x| x == "json") {
                queues.push(
                    serde_json::from_slice::<Queue>(&fs::read(entry.path())?)
                        .map_err(io::Error::other)?,
                );
            }
        }
        queues.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(queues)
    }

    pub fn link_file(&self, name: &str) -> PathBuf {
        self.root.join("links").join(format!("{name}.json"))
    }

    pub fn link_log(&self, name: &str) -> PathBuf {
        self.root.join("links").join(format!("{name}.log"))
    }

    pub fn save_link(&self, link: &crate::link::Link) -> io::Result<()> {
        fs::create_dir_all(self.root.join("links"))?;
        write_json(&self.link_file(&link.name), link)
    }

    pub fn remove_link(&self, name: &str) {
        let _ = fs::remove_file(self.link_file(name));
        let _ = fs::remove_file(self.link_log(name));
    }

    pub fn load_links(&self) -> Vec<crate::link::Link> {
        let Ok(entries) = fs::read_dir(self.root.join("links")) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| read_json(&e.path()))
            .collect()
    }

    pub fn history_file(&self) -> PathBuf {
        self.root.join("history.jsonl")
    }

    pub fn job_ids(&self) -> Vec<u64> {
        if let Some(ids) = crate::statelog::service::ids() {
            return ids;
        }
        if let Some(ids) = self.outside(|reading| reading.ids()) {
            return ids;
        }
        let Ok(entries) = fs::read_dir(self.root.join("jobs")) else {
            return Vec::new();
        };
        let mut ids: Vec<u64> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Whether the state holds a record of the Job; the record itself may be unreadable.
    ///
    pub fn holds(&self, id: u64) -> bool {
        crate::statelog::service::holds(id).unwrap_or_else(|| self.recorded(id) != Recorded::Absent)
    }

    pub fn job_directories(&self) -> Vec<u64> {
        let Ok(entries) = fs::read_dir(self.root.join("jobs")) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    pub fn save_job(&self, job: &Job) -> io::Result<()> {
        let job = &revised(job);
        crate::durability::failpoint::refuses_record(&self.root, job.id)
            .and_then(|()| crate::statelog::service::record(job, true))
            .inspect_err(|_| unsaved(job.id))?;
        saved(job.id);
        crate::pacing::job_record_written();
        observed(self, job);
        Ok(())
    }

    pub fn save_job_unsynced(&self, job: &Job) -> io::Result<()> {
        let job = &revised(job);
        crate::durability::failpoint::refuses_record(&self.root, job.id)
            .and_then(|()| crate::statelog::service::record(job, false))
            .inspect_err(|_| unsaved(job.id))?;
        saved(job.id);
        crate::pacing::job_record_written();
        observed(self, job);
        Ok(())
    }

    pub fn sync_job_records(&self, _ids: &[u64], _directories: bool) -> io::Result<()> {
        crate::statelog::service::settle()
    }

    pub fn load_job(&self, id: u64) -> Option<Job> {
        let job = self.read_job(id)?;
        crate::operations::journal::prime(&job);
        Some(job)
    }

    pub fn read_job(&self, id: u64) -> Option<Job> {
        let mut job: Job = match crate::statelog::service::job(id) {
            Some(found) => found?,
            None => match self.outside(|reading| reading.job(id)) {
                Some(found) => found?,
                None => read_json(&self.job_file(id))?,
            },
        };
        job = job.recorded();
        job.log = self.log_file(id);
        if job.state == crate::model::State::Finished {
            job.state = job.outcome();
        }
        job.update_timing(crate::shim::now_ms());
        Some(job)
    }

    pub fn read_attempt(&self, id: u64, attempt: u64) -> Option<Job> {
        match crate::statelog::service::attempt(id, attempt) {
            Some(found) => found,
            None => match self.outside(|reading| reading.attempt(id, attempt)) {
                Some(found) => found,
                None => read_json(
                    &self
                        .job_dir(id)
                        .join("attempts")
                        .join(attempt.to_string())
                        .join("job.json"),
                ),
            },
        }
    }

    pub fn publish_submission(
        &self,
        job: &Job,
        env: &Env,
        replace: bool,
        retry: bool,
        net_secret: Option<&str>,
    ) -> io::Result<()> {
        let job = &revised(job);
        let transactions = self.root.join(".transactions");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&transactions)?;
        let path = transactions.join(format!(
            "{}-{}-{}",
            job.id,
            std::process::id(),
            crate::shim::now_ms()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let stage = SubmissionStage(path);
        if replace {
            crate::attempts::stage(self, job, &stage.0, retry)?;
        }
        crate::netsecret::stage(&stage.0, net_secret)?;
        crate::pacing::together(&[], &[&stage.0])?;
        crate::pacing::job_record_written();
        let source = std::ffi::CString::new(stage.0.as_os_str().as_encoded_bytes())?;
        let destination =
            std::ffi::CString::new(self.job_dir(job.id).as_os_str().as_encoded_bytes())?;
        let flag = if replace {
            libc::RENAME_EXCHANGE
        } else {
            libc::RENAME_NOREPLACE
        };
        crate::rename::renameat2(&source, &destination, flag)?;
        crate::pacing::directory(&self.root.join("jobs"))?;
        crate::statelog::service::submitted(job, env)?;
        observed(self, job);
        Ok(())
    }

    pub fn load_env(&self, id: u64) -> Option<Env> {
        match crate::statelog::service::env(id) {
            Some(found) => found,
            None => match self.outside(|reading| reading.env(id)) {
                Some(found) => found,
                None => read_json(&self.env_file(id)),
            },
        }
    }

    pub fn next_id(&self) -> Option<u64> {
        crate::statelog::service::next().or_else(|| self.outside(|reading| reading.next_id()))
    }

    fn outside<T>(&self, work: impl FnOnce(&crate::statelog::reading::Reading) -> T) -> Option<T> {
        if crate::statelog::service::claimed() {
            return None;
        }
        crate::statelog::reading::with(&self.root, work)
    }

    pub fn recorded(&self, id: u64) -> Recorded {
        if let Some(found) = crate::statelog::service::recorded(id) {
            return found;
        }
        if let Some(found) = self.outside(|reading| reading.recorded(id)) {
            return found;
        }
        if !self.job_file(id).exists() {
            Recorded::Absent
        } else if read_json::<Job>(&self.job_file(id)).is_some() {
            Recorded::Readable
        } else {
            Recorded::Unreadable
        }
    }

    pub fn save_result(&self, id: u64, result: &ShimResult) -> io::Result<()> {
        write_json(&self.result_file(id), result)
    }

    pub fn load_result(&self, id: u64) -> Option<ShimResult> {
        read_json(&self.result_file(id))
    }

    pub fn append_history(&self, entry: &HistoryEntry) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.history_file())?;
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        file.write_all(&line)
    }

    pub fn load_history(&self) -> Vec<HistoryEntry> {
        let Ok(file) = fs::File::open(self.history_file()) else {
            return Vec::new();
        };
        io::BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str(&line).ok())
            .collect()
    }

    pub fn compact_history(&self, window: usize) -> io::Result<()> {
        let text = match fs::read_to_string(self.history_file()) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let lines: Vec<(&str, Option<String>)> = text
            .lines()
            .map(|line| {
                let key = serde_json::from_str::<HistoryEntry>(line)
                    .ok()
                    .map(|entry| entry.key);
                (line, key)
            })
            .collect();
        let mut seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        let mut kept = vec![true; lines.len()];
        for (index, (_, key)) in lines.iter().enumerate().rev() {
            let Some(key) = key else {
                continue;
            };
            let count = seen.entry(key.as_str()).or_default();
            *count += 1;
            kept[index] = *count <= window;
        }
        if kept.iter().all(|kept| *kept) {
            return Ok(());
        }
        let mut retained = String::new();
        for ((line, _), kept) in lines.iter().zip(kept) {
            if kept {
                retained.push_str(line);
                retained.push('\n');
            }
        }
        write_atomic(&self.history_file(), retained.as_bytes())
    }

    #[cfg(test)]
    pub fn trim_logs(&self, budget: u64) -> Vec<u64> {
        crate::streams::budget::Ledger::measured(self, &self.job_ids()).decide(
            self,
            budget,
            &[],
            &|_| false,
            0,
        )
    }
}

#[derive(Debug)]
pub struct Ids {
    next: u64,
}

impl Ids {
    pub fn following(next: u64, highest_job: Option<u64>, highest_removed: u64) -> Ids {
        let after = |id: u64| id.saturating_add(1);
        Ids {
            next: next
                .max(highest_job.map_or(1, after))
                .max(after(highest_removed)),
        }
    }

    pub fn peek(&self) -> u64 {
        self.next
    }

    pub fn take(&mut self, store: &Store) -> io::Result<u64> {
        let id = self.next;
        let following = id
            .checked_add(1)
            .filter(|following| *following != u64::MAX)
            .ok_or_else(|| {
                io::Error::other(crate::migration::message(
                    "next Job identity does not exceed all persisted identities",
                ))
            })?;
        let _ = store;
        crate::statelog::service::next_id(following)?;
        self.next = following;
        Ok(id)
    }
}

static UNSAVED: std::sync::Mutex<std::collections::BTreeSet<u64>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

pub fn unsaved(id: u64) {
    UNSAVED.lock().unwrap_or_else(|p| p.into_inner()).insert(id);
}

fn saved(id: u64) {
    UNSAVED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&id);
}

pub fn unsaved_ids() -> Vec<u64> {
    UNSAVED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .copied()
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recorded {
    Readable,
    Unreadable,
    Absent,
}

pub fn shadowed(written: io::Result<()>) {
    if let Err(error) = written {
        crate::service::log::warning(&format!(
            "job daemon: the state log did not take a change: {error}"
        ));
    }
}

pub fn revised(job: &Job) -> Job {
    let mut saved = job.recorded();
    saved.durability.revision = Some(crate::clientif::index::revised(job));
    saved
}

pub fn observed(store: &Store, job: &Job) {
    crate::operations::journal::observe_job(job);
    crate::clientif::index::observe(store, job);
    crate::streams::budget::touch(job);
}

struct SubmissionStage(PathBuf);

impl Drop for SubmissionStage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temporary(path: &Path, bytes: &[u8]) -> io::Result<(PathBuf, fs::File)> {
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o660)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    file.write_all(bytes)?;
    Ok((temporary, file))
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    crate::statelog::reserve::used_for(|| replaced(path, bytes))
}

fn replaced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (temporary, file) = temporary(path, bytes)?;
    crate::pacing::file(&file)?;
    drop(file);
    fs::rename(&temporary, path)?;
    if let Some(parent) = path.parent() {
        crate::pacing::directory(parent)?;
    }
    Ok(())
}

pub fn write_unsynced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    crate::statelog::reserve::used_for(|| {
        let (temporary, file) = temporary(path, bytes)?;
        drop(file);
        fs::rename(&temporary, path)
    })
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_files_are_in_the_run_directory_once_it_exists() {
        let store = store("run");
        fs::create_dir_all(store.job_dir(3)).unwrap();
        assert_eq!(store.supervised(3), store.job_dir(3));
        store.make_run_dir(3).unwrap();
        assert_eq!(store.supervised(3), store.job_dir(3).join(RUN));
        assert_eq!(
            store.log_file(3),
            store.job_dir(3).join(RUN).join("output.log")
        );
    }

    #[test]
    fn a_state_root_open_to_others_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let store = store("private");
        fs::set_permissions(&store.root, fs::Permissions::from_mode(0o755)).unwrap();
        store.make_private().unwrap();
        assert_eq!(fs::metadata(&store.root).unwrap().mode() & 0o777, 0o711);
    }

    #[test]
    fn a_state_root_that_is_a_link_is_refused() {
        let store = store("linked");
        let link = store.root.with_extension("link");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&store.root, &link).unwrap();
        assert!(Store { root: link.clone() }.make_private().is_err());
        fs::remove_file(&link).unwrap();
    }

    #[test]
    fn compaction_keeps_the_newest_runs_of_each_command_and_unreadable_lines() {
        let store = store("compact");
        let line = |key: &str, id: u64| {
            format!(
                "{{\"job_id\":{id},\"key\":\"{key}\",\"finished_ms\":{id},\"wall_ms\":1,\"usage\":{{\"peak_memory\":0,\"peak_pids\":0,\"cpu_ms\":0,\"throttled_ms\":0,\"written\":0}},\"stop\":null,\"memory_limit\":0,\"succeeded\":true}}"
            )
        };
        let mut text = String::new();
        for id in 1..=5 {
            text.push_str(&line("a", id));
            text.push('\n');
        }
        text.push_str("{\"from\":\"a newer version\"}\n");
        text.push_str(&line("b", 6));
        text.push('\n');
        fs::write(store.history_file(), &text).unwrap();
        store.compact_history(2).unwrap();
        let kept = fs::read_to_string(store.history_file()).unwrap();
        let expected: Vec<String> = vec![
            line("a", 4),
            line("a", 5),
            "{\"from\":\"a newer version\"}".to_owned(),
            line("b", 6),
        ];
        assert_eq!(kept.lines().collect::<Vec<_>>(), expected);
    }

    fn store(name: &str) -> Store {
        let root =
            std::env::temp_dir().join(format!("job-store-test-{}-{name}", std::process::id()));
        Store::open(root).unwrap()
    }

    #[test]
    fn ids_are_never_reused() {
        let store = store("ids");
        let mut ids = Ids::following(1, None, 0);
        let first = ids.take(&store).unwrap();
        let second = ids.take(&store).unwrap();
        assert_eq!(second, first + 1);
        let mut ids = Ids::following(second + 1, Some(second + 10), second + 4);
        assert_eq!(ids.take(&store).unwrap(), second + 11);
    }

    #[test]
    fn the_oldest_logs_are_removed_first_until_the_budget_holds() {
        let store = store("trim");
        for id in 1..=3u64 {
            fs::create_dir_all(store.job_dir(id)).unwrap();
            fs::write(store.log_file(id), vec![b'x'; 100]).unwrap();
        }
        assert_eq!(store.trim_logs(150), vec![1, 2]);
        assert!(store.log_file(3).exists());
    }

    fn earlier_record(fields: serde_json::Value) -> Job {
        let mut record = serde_json::json!({
            "id": 7, "attempt": 2, "queue_id": crate::objects::DEFAULT_QUEUE, "policy": "ordinary",
            "state": "Queued", "submitted_ms": 100, "released_ms": 100,
            "started_ms": null, "finished_ms": null, "shim_pid": null, "shim_start_ticks": null,
            "stop": null, "result": null,
            "spec": {"argv": ["true"], "cwd": "/", "session": "test", "declared": {"priority": null, "devices": []}},
            "key": "test", "backend": "Watch", "log": "/unused", "usage": crate::model::Usage::default(),
            "reservation": {"vector": {"cores_milli": 0, "memory": 0, "pids": 0}, "disk": 0, "devices": [],
                "cores_source": "Declared", "memory_source": "Unset", "disk_source": "Unset"}
        });
        record
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::from_value(record).unwrap()
    }

    #[test]
    fn a_restart_time_in_an_earlier_record_is_neither_kept_nor_written() {
        let job = earlier_record(serde_json::json!({"restart_at_ms": 500}));
        assert_eq!(job.recorded().restart_at_ms, None);
        let written = crate::json::value(&revised(&job));
        assert!(written.get("restart_at_ms").is_none());
    }

    #[test]
    fn a_queued_record_with_an_end_time_contradicts_itself() {
        let job = earlier_record(serde_json::json!({"finished_ms": 200}));
        assert!(
            job.contradiction()
                .is_some_and(|text| text.contains("Queued"))
        );
    }

    #[test]
    fn a_record_that_ends_before_it_starts_contradicts_itself() {
        let job = earlier_record(serde_json::json!({
            "state": "Failed", "started_ms": 300, "finished_ms": 200
        }));
        assert!(job.contradiction().is_some());
    }

    #[test]
    fn an_ended_record_in_order_does_not_contradict_itself() {
        let job = earlier_record(serde_json::json!({
            "state": "Succeeded", "started_ms": 150, "finished_ms": 200
        }));
        assert_eq!(job.contradiction(), None);
    }
}
