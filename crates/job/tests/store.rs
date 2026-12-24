#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test or a benchmark ends at the first result it does not expect"
)]
use std::collections::BTreeMap;
mod records;

use std::fs;
use std::io::{BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const JOB: &str = env!("CARGO_BIN_EXE_job");

struct Bench {
    base: PathBuf,
    program: PathBuf,
    child: Option<Child>,
}

impl Bench {
    fn new(name: &str, extra: &str) -> Self {
        Self::with_program(name, extra, PathBuf::from(JOB))
    }

    fn with_program(name: &str, extra: &str, program: PathBuf) -> Self {
        let base = std::env::temp_dir().join(format!("job-store-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("work")).unwrap();
        fs::write(
            base.join("config.toml"),
            format!("schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n{extra}"),
        )
        .unwrap();
        Self {
            base,
            program,
            child: None,
        }
    }

    fn state(&self) -> PathBuf {
        self.base.join("state")
    }

    fn socket(&self) -> PathBuf {
        self.base.join("run/job.sock")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .env_clear()
            .env("JOB_STATE_LOG_SEGMENT", "262144")
            .env("JOB_STATE_LOG_CHECK", "1")
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.base.join("work"))
            .env("LC_ALL", "C")
            .env("JOB_SESSION", "store")
            .env("JOB_CONFIG", self.base.join("config.toml"))
            .env("JOB_STATE_DIR", self.state())
            .env("JOB_RUNTIME_DIR", self.base.join("run"))
            .env("JOB_CGROUP_ROOT", self.base.join("absent-cgroup"))
            .current_dir(self.base.join("work"));
        command
    }

    fn errors(&self) -> String {
        fs::read_to_string(self.base.join("daemon.err")).unwrap_or_default()
    }

    fn pong(&self) -> bool {
        let Ok(mut stream) = UnixStream::connect(self.socket()) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
        let mut answer = String::new();
        writeln!(stream, "\"Ping\"").is_ok()
            && stream.read_to_string(&mut answer).is_ok()
            && answer.contains("Pong")
    }

    fn spawn(&mut self, failpoint: &str) {
        let errors = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.base.join("daemon.err"))
            .unwrap();
        let mut command = self.command();
        command.arg("daemon").arg("--foreground");
        if !failpoint.is_empty() {
            command.env("JOB_FAILPOINT", failpoint);
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(errors))
            .spawn()
            .unwrap();
        self.child = Some(child);
    }

    fn start_with(&mut self, failpoint: &str) {
        self.spawn(failpoint);
        let deadline = Instant::now() + Duration::from_secs(600);
        loop {
            if self.pong() {
                return;
            }
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                panic!("jobd ended with {status}: {}", self.errors());
            }
            assert!(Instant::now() < deadline, "no answer: {}", self.errors());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn start(&mut self) {
        self.start_with("");
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn died(&mut self) {
        let mut child = self.child.take().expect("a running service");
        let deadline = Instant::now() + Duration::from_secs(120);
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the service did not end");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn terminate(&mut self) {
        let mut child = self.child.take().expect("a running service");
        let _ = job_sys::process::kill(child.id() as i32, libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "{status}: {}", self.errors());
                return;
            }
            assert!(Instant::now() < deadline, "jobd did not stop");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn job(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.job(args);
        assert!(output.status.success(), "{args:?}: {}", both(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn submit(&self, args: &[&str]) -> u64 {
        submitted(&self.ok(&[&["submit", "--"], args].concat()))
    }

    fn state_of(&self, id: u64) -> String {
        let output = self.job(&["status", &id.to_string(), "--json"]);
        let status: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("status {id}: {}", both(&output)));
        status["state"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
    }

    fn until(&self, id: u64, wanted: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let state = self.state_of(id);
            if wanted.contains(&state.as_str()) {
                return;
            }
            assert!(Instant::now() < deadline, "Job {id} stays {state}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn ran(&self, args: &[&str]) -> u64 {
        let id = self.submit(args);
        self.until(id, &["succeeded", "failed"]);
        id
    }

    fn host(&self) -> Value {
        serde_json::from_str(&self.ok(&["host", "--json"])).unwrap()
    }

    fn interface(&self, requests: &[Value]) -> Vec<Value> {
        let stream = UnixStream::connect(self.socket()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = std::io::BufReader::new(stream);
        writeln!(
            writer,
            "{{\"hello\":{{\"versions\":{{\"min\":1,\"max\":1}},\"client\":\"store 1\"}}}}"
        )
        .unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut answers = Vec::new();
        for (number, request) in requests.iter().enumerate() {
            let mut request = request.clone();
            request["id"] = json!(number + 1);
            writeln!(writer, "{request}").unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            answers.push(serde_json::from_str(&line).unwrap());
        }
        answers
    }

    fn recorded(&self, id: u64) -> u64 {
        recorded_in(&self.state().join(format!("jobs/{id}")))
    }

    fn counted_on_disk(&self) -> BTreeMap<String, u64> {
        let mut counts = BTreeMap::new();
        let dumped = records::dumped(&self.state());
        for entry in fs::read_dir(dumped.join("jobs")).into_iter().flatten() {
            let path = entry.unwrap().path().join("job.json");
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(record) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let state = record["state"].as_str().unwrap().to_ascii_lowercase();
            *counts.entry(state).or_default() += 1;
        }
        let _ = fs::remove_dir_all(&dumped);
        counts
    }

    fn counted_by_service(&self) -> BTreeMap<String, u64> {
        let host = self.host();
        host["health"]["jobs"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, count)| count.as_u64() != Some(0))
            .map(|(state, count)| (state.clone(), count.as_u64().unwrap()))
            .collect()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.kill();
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn both(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn submitted(text: &str) -> u64 {
    text.split(|c: char| !c.is_ascii_digit())
        .find(|word| !word.is_empty())
        .and_then(|word| word.parse().ok())
        .unwrap_or_else(|| panic!("no Job ID in {text:?}"))
}

fn counted(name: &str) -> bool {
    matches!(name, "output.log" | "output.tail0" | "output.tail1")
        || (name.starts_with("streams-") && name.ends_with(".bin"))
}

fn own(directory: &Path) -> u64 {
    [directory.to_path_buf(), directory.join("run")]
        .iter()
        .flat_map(fs::read_dir)
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(counted))
        .filter_map(|entry| entry.metadata().ok())
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
        .sum()
}

fn recorded_in(directory: &Path) -> u64 {
    own(directory)
        + fs::read_dir(directory.join("attempts"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| own(&entry.path()))
            .sum::<u64>()
}

fn differ(at: &str, left: &Value, right: &Value, found: &mut Vec<String>) {
    match (left, right) {
        (Value::Object(one), Value::Object(two)) => {
            let keys: std::collections::BTreeSet<&String> = one.keys().chain(two.keys()).collect();
            for key in keys {
                match (one.get(key), two.get(key)) {
                    (Some(a), Some(b)) => differ(&format!("{at}/{key}"), a, b, found),
                    (a, b) if a != b => found.push(format!("{at}/{key}: {a:?} against {b:?}")),
                    _ => {}
                }
            }
        }
        (Value::Array(one), Value::Array(two)) if one.len() == two.len() => {
            for (index, (a, b)) in one.iter().zip(two).enumerate() {
                differ(&format!("{at}/{index}"), a, b, found);
            }
        }
        _ if left != right => found.push(format!("{at}: {left} against {right}")),
        _ => {}
    }
}

fn steady(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in [
                "timing",
                "elapsed_ms",
                "active_ms",
                "uptime_ms",
                "before",
                "after",
                "seq",
                "now_ms",
                "memory_available",
                "state_free_bytes",
                "live",
                "started_ms",
            ] {
                if key != "started_ms" || map.contains_key("uptime_ms") {
                    map.remove(key);
                }
            }
            map.values_mut().for_each(steady);
        }
        Value::Array(items) => items.iter_mut().for_each(steady),
        _ => {}
    }
}

fn parsed(text: &str) -> Value {
    let mut value: Value = serde_json::from_str(text).unwrap_or_else(|_| json!(text));
    steady(&mut value);
    value
}

fn answers(bench: &Bench, ids: &[u64]) -> Value {
    let mut found = serde_json::Map::new();
    for listing in [
        vec!["list", "--all", "--json"],
        vec!["list", "--json"],
        vec!["list", "--state", "failed", "--json"],
        vec!["list", "--all", "--limit", "5"],
    ] {
        let output = bench.job(&listing);
        found.insert(
            listing.join(" "),
            json!([
                output.status.code(),
                parsed(&String::from_utf8_lossy(&output.stdout))
            ]),
        );
    }
    for id in ids {
        let id = id.to_string();
        for asked in [
            vec!["show", &id, "--json"],
            vec!["explain", &id],
            vec!["logs", &id],
            vec!["attempts", &id, "--json"],
        ] {
            let output = bench.job(&asked);
            found.insert(
                asked.join(" "),
                json!([
                    output.status.code(),
                    parsed(&String::from_utf8_lossy(&output.stdout))
                ]),
            );
        }
    }
    for kind in ["job", "anyjob", "ended", "held", "waiting"] {
        found.insert(
            format!("complete {kind}"),
            json!(bench.ok(&["__complete", kind, ""])),
        );
    }
    let metrics: Vec<String> = bench
        .ok(&["metrics"])
        .lines()
        .filter(|line| {
            line.starts_with("job_jobs")
                || line.starts_with("job_queue_wait")
                || line.starts_with("job_output")
                || line.starts_with("job_unreadable_records")
        })
        .map(str::to_owned)
        .collect();
    found.insert("metrics".into(), json!(metrics));
    let host = bench.host();
    found.insert("host jobs".into(), host["health"]["jobs"].clone());
    found.insert("host unreadable".into(), host["unreadable_records"].clone());
    let mut queue = parsed(&bench.ok(&["queue", "show", "default", "--json"]));
    if let Some(depth) = queue.pointer_mut("/depth") {
        steady(depth);
    }
    found.insert("queue".into(), queue);
    let mut requests = vec![json!({"op": "totals", "args": {}})];
    for order in ["activity", "id", "started", "ended"] {
        requests.push(json!({"op": "jobs", "args": {"order": order, "limit": 4}}));
        requests.push(json!({"op": "jobs", "args": {"order": order, "ids_only": true}}));
    }
    for id in ids {
        requests.push(json!({"op": "job", "args": {"id": id}}));
    }
    let mut interface = bench.interface(&requests);
    for answer in &mut interface {
        steady(answer);
    }
    found.insert("interface".into(), json!(interface));
    let text = Value::Object(found)
        .to_string()
        .replace(&bench.base.display().to_string(), "BASE");
    serde_json::from_str(&text).unwrap()
}

fn compared(left: &Value, right: &Value) -> Vec<String> {
    let mut differences = Vec::new();
    differ("", left, right, &mut differences);
    differences
}

fn copied(from: &Bench, name: &str, program: PathBuf) -> Bench {
    let bench = Bench::with_program(name, "", program);
    fs::copy(
        from.base.join("config.toml"),
        bench.base.join("config.toml"),
    )
    .unwrap();
    let status = Command::new("cp")
        .arg("-a")
        .arg(from.state())
        .arg(bench.state())
        .status()
        .unwrap();
    assert!(status.success());
    bench
}

const MIXED_BUDGET: &str = "[output]\nbudget_bytes = '300K'\n";

fn mixed(bench: &mut Bench) -> Vec<u64> {
    bench.start();
    bench.ok(&["queue", "create", "parked"]);
    bench.ok(&["queue", "pause", "parked"]);
    bench.ok(&["run", "--label", "kind=plain", "--", "true"]);
    let printed = "head -c 120000 /dev/zero | tr '\\0' a";
    for _ in 0..3 {
        bench.ran(&["sh", "-c", printed]);
    }
    bench.ok(&["run", "--", "sh", "-c", "echo out; echo err >&2"]);
    bench.ran(&["sh", "-c", "exit 3"]);
    let cancelled = bench.submit(&["sleep", "600"]);
    bench.until(cancelled, &["running"]);
    bench.ok(&["cancel", &cancelled.to_string()]);
    bench.until(cancelled, &["cancelled"]);
    let removed = bench.ran(&["true"]);
    bench.ok(&["remove", &removed.to_string()]);
    let retried = bench.ran(&["sh", "-c", "echo again; exit 4"]);
    bench.ok(&["retry", &retried.to_string()]);
    bench.until(retried, &["failed"]);
    bench.ok(&["create", "--", "true"]);
    bench.ok(&["submit", "-q", "parked", "--", "true"]);
    for _ in 0..6 {
        bench.ok(&["run", "--", "true"]);
    }
    let last = bench.ran(&["true"]);
    (1..=last).filter(|id| *id != removed).collect()
}

#[test]
fn store_answers_after_a_clean_start_and_after_a_crash_are_the_same_and_count_what_is_on_disk() {
    let mut bench = Bench::new("same-answers", MIXED_BUDGET);
    let ids = mixed(&mut bench);
    assert_eq!(bench.counted_by_service(), bench.counted_on_disk());
    bench.terminate();
    bench.start();
    let clean = answers(&bench, &ids);
    assert_eq!(bench.counted_by_service(), bench.counted_on_disk());
    bench.kill();
    bench.start();
    let crashed = answers(&bench, &ids);
    assert_eq!(bench.counted_by_service(), bench.counted_on_disk());
    let differences = compared(&clean, &crashed);
    assert!(differences.is_empty(), "{differences:#?}");
    let next = bench.submit(&["true"]);
    assert_eq!(next, ids.iter().max().unwrap() + 1);
    bench.until(next, &["succeeded"]);
    bench.terminate();
    if let Some(baseline) = std::env::var_os("JOB_STORE_BASELINE") {
        let mut earlier = copied(&bench, "same-answers-baseline", PathBuf::from(baseline));
        let mut later = copied(&bench, "same-answers-later", PathBuf::from(JOB));
        earlier.start();
        later.start();
        let before = answers(&earlier, &ids);
        let after = answers(&later, &ids);
        let differences = compared(&before, &after);
        assert!(differences.is_empty(), "{differences:#?}");
        println!(
            "compared {} answers of {} and {}",
            after.as_object().unwrap().len(),
            earlier.program.display(),
            later.program.display()
        );
    }
}

#[test]
fn store_ids_are_never_given_twice_across_removal_restarts_and_a_kill() {
    let mut bench = Bench::new("ids", "");
    bench.start();
    for _ in 0..3 {
        bench.ran(&["true"]);
    }
    bench.ok(&["remove", "3"]);
    bench.terminate();
    bench.start();
    assert_eq!(bench.submit(&["true"]), 4);
    bench.until(4, &["succeeded"]);
    bench.ok(&["remove", "4"]);
    bench.kill();
    bench.start();
    assert_eq!(bench.submit(&["true"]), 5);

    let acknowledged = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let clients: Vec<_> = (0..8)
        .map(|_| {
            let acknowledged = Arc::clone(&acknowledged);
            let stop = Arc::clone(&stop);
            let mut command = bench.command();
            command.args(["submit", "--", "true"]);
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let output = command.output().unwrap();
                    if !output.status.success() {
                        return;
                    }
                    acknowledged
                        .lock()
                        .unwrap()
                        .push(submitted(&String::from_utf8_lossy(&output.stdout)));
                }
            })
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(120);
    while acknowledged.lock().unwrap().len() < 24 {
        assert!(Instant::now() < deadline, "too few submissions answered");
        std::thread::sleep(Duration::from_millis(5));
    }
    bench.kill();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    for client in clients {
        client.join().unwrap();
    }
    bench.start();
    let mut answered = acknowledged.lock().unwrap().clone();
    answered.sort_unstable();
    let before = answered.len();
    answered.dedup();
    assert_eq!(
        answered.len(),
        before,
        "an ID was given twice: {answered:?}"
    );
    let replies = bench.interface(
        &answered
            .iter()
            .map(|id| json!({"op": "job", "args": {"id": id}}))
            .collect::<Vec<_>>(),
    );
    for (id, reply) in answered.iter().zip(&replies) {
        assert!(reply.get("ok").is_some(), "Job {id}: {reply}");
    }
    let highest = fs::read_dir(bench.state().join("jobs"))
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().to_str()?.parse::<u64>().ok())
        .max()
        .unwrap();
    let next = bench.submit(&["true"]);
    assert!(next > highest && next > *answered.last().unwrap());
    bench.until(next, &["succeeded"]);
    let deadline = Instant::now() + Duration::from_secs(60);
    while bench.counted_by_service().contains_key("running") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(bench.counted_by_service(), bench.counted_on_disk());
}

fn trimmed(bench: &Bench, directory: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(120);
    while own(directory) != 0 {
        if Instant::now() >= deadline || bench.child.is_none() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

fn log_files(bench: &Bench, prefix: &str) -> usize {
    fs::read_dir(bench.state().join("log"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .is_ok_and(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
        })
        .count()
}

#[test]
fn store_a_running_service_trims_its_log_and_a_kill_afterwards_loses_nothing() {
    let mut bench = Bench::new("trimmed-log", "");
    bench.start();
    let long = format!(": {}", "a".repeat(8192));
    let ids: Vec<u64> = (0..40).map(|_| bench.ran(&["sh", "-c", &long])).collect();
    let segments = log_files(&bench, "seg-");
    assert!(
        segments <= 4,
        "{segments} segments of 256 KiB stay after 40 Jobs of 8 KiB records"
    );
    assert_eq!(log_files(&bench, "snap-"), 1);
    bench.kill();
    bench.start();
    for id in &ids {
        assert_eq!(bench.state_of(*id), "succeeded", "Job {id}");
    }
    let next = bench.submit(&["true"]);
    assert_eq!(next, ids.iter().max().unwrap() + 1);
    bench.until(next, &["succeeded"]);
    bench.terminate();
}

#[test]
fn store_budget_is_a_running_sum_through_ends_removal_retry_and_restarts() {
    let mut bench = Bench::new("budget", "[output]\nbudget_bytes = '450K'\n");
    bench.start();
    let write = |bytes: u64| format!("head -c {bytes} /dev/zero | tr '\\0' a");
    let first = bench.ran(&["sh", "-c", &write(100_000)]);
    let second = bench.ran(&["sh", "-c", &write(100_000)]);
    let third = bench.ran(&["sh", "-c", &write(100_000)]);
    let state = bench.state();
    let job = |id: u64| state.join(format!("jobs/{id}"));
    assert!(trimmed(&bench, &job(first)), "{}", bench.errors());
    assert!(bench.recorded(second) > 0 && bench.recorded(third) > 0);
    bench.ok(&["remove", &second.to_string()]);
    let fourth = bench.ran(&["sh", "-c", &write(100_000)]);
    assert!(
        bench.recorded(third) > 0,
        "the removal of Job {second} was not taken off the sum"
    );
    bench.ok(&["retry", &third.to_string()]);
    bench.until(third, &["succeeded"]);
    assert!(
        trimmed(&bench, &job(third).join("attempts/1")),
        "{}",
        bench.errors()
    );
    assert!(own(&job(third)) > 0 && bench.recorded(fourth) > 0);

    bench.terminate();
    bench.start();
    let fifth = bench.ran(&["sh", "-c", &write(50_000)]);
    assert!(trimmed(&bench, &job(third)), "{}", bench.errors());
    assert!(bench.recorded(fourth) > 0 && bench.recorded(fifth) > 0);

    bench.kill();
    bench.start();
    let sixth = bench.ran(&["sh", "-c", &write(100_000)]);
    assert!(trimmed(&bench, &job(fourth)), "{}", bench.errors());
    assert!(bench.recorded(fifth) > 0 && bench.recorded(sixth) > 0);
    let total: u64 = [fifth, sixth].iter().map(|id| bench.recorded(*id)).sum();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let reported = bench.host();
        let interface = bench.interface(&[json!({"op": "totals", "args": {}})]);
        let figure = &interface[0]["ok"]["capacity"]["output"]["recorded_bytes"];
        if figure == &json!(total) {
            assert!(
                reported["unreadable_records"]
                    .as_array()
                    .is_none_or(|ids| ids.is_empty())
            );
            break;
        }
        assert!(Instant::now() < deadline, "{figure} against {total}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn template_files(bench: &Bench) -> Vec<String> {
    let mut names = Vec::new();
    for directory in fs::read_dir(bench.state().join("templates"))
        .into_iter()
        .flatten()
        .flatten()
    {
        for file in fs::read_dir(directory.path()).unwrap().flatten() {
            names.push(file.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    names
}

/// The service writes these files after the end of a Job, not at it.
fn until_kept(bench: &Bench, wanted: &[&str]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while template_files(bench) != wanted {
        assert!(Instant::now() < deadline, "{:?}", template_files(bench));
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn last_change(bench: &Bench) -> (String, u64) {
    let spent = bench.host()["activity"]["last_change"].clone();
    (
        spent["action"].as_str().unwrap_or_default().to_owned(),
        spent["sync_calls"].as_u64().unwrap(),
    )
}

#[test]
fn store_removal_syncs_each_changed_directory_once_and_not_once_per_job() {
    const JOBS: u64 = 40;
    let mut bench = Bench::new("removal-syncs", "");
    bench.start();
    for _ in 0..JOBS {
        bench.ok(&["run", "--", "true"]);
    }
    until_kept(&bench, &["38.txt", "39.txt", "40.txt"]);
    bench.ok(&["remove", &format!("1-{JOBS}")]);
    let (action, syncs) = last_change(&bench);
    assert_eq!(action, "remove");
    assert!(
        syncs <= 20,
        "removing {JOBS} Jobs of one command cost {syncs} sync calls"
    );
    assert!(template_files(&bench).is_empty());
    assert!(
        fs::read_dir(bench.state().join("jobs"))
            .unwrap()
            .next()
            .is_none()
    );
    assert_eq!(bench.submit(&["true"]), JOBS + 1);
}

fn removal_interrupted(failpoint: &str) {
    let mut bench = Bench::new(failpoint, "");
    bench.start_with(failpoint);
    for _ in 0..6 {
        bench.ok(&["run", "--", "true"]);
    }
    bench.ok(&["create", "--", "true"]);
    until_kept(&bench, &["4.txt", "5.txt", "6.txt"]);
    let output = bench.job(&["remove", "1-6"]);
    assert!(!output.status.success(), "{}", both(&output));
    bench.died();
    bench.start();
    for id in 1..=6 {
        assert!(!bench.state().join(format!("jobs/{id}")).exists());
    }
    assert!(
        template_files(&bench).is_empty(),
        "{:?}",
        template_files(&bench)
    );
    assert!(!bench.state().join("removals/pending.json").exists());
    assert!(bench.state().join("removals/job-1.json").exists());
    assert_eq!(
        bench.counted_by_service(),
        BTreeMap::from([("held".to_owned(), 1)])
    );
    assert_eq!(bench.counted_by_service(), bench.counted_on_disk());
    assert_eq!(bench.submit(&["true"]), 8);
}

#[test]
fn store_a_crash_after_the_jobs_were_moved_away_finishes_the_removal_at_the_next_start() {
    removal_interrupted("removal-after-move");
}

#[test]
fn store_a_directory_that_comes_back_after_its_removal_was_logged_does_not_stop_a_start() {
    let mut bench = Bench::new("removal-comes-back", "");
    bench.start_with("removal-after-release");
    for _ in 0..2 {
        bench.ok(&["run", "--", "true"]);
    }
    assert!(!bench.job(&["remove", "1-2"]).status.success());
    bench.died();
    let retired = bench.state().join(".removed/job-1");
    for id in ["1", "2"] {
        fs::rename(retired.join(id), bench.state().join("jobs").join(id)).unwrap();
    }
    bench.start();
    assert_eq!(job_directories(&bench), Vec::<u64>::new());
    assert!(!bench.state().join("removals/pending.json").exists());
    assert_eq!(bench.submit(&["true"]), 3);
}

#[test]
fn store_a_crash_before_the_template_directories_were_synced_finishes_the_removal() {
    removal_interrupted("removal-after-templates");
}

fn stored_environments(bench: &Bench) -> usize {
    fs::read_dir(bench.state().join("blobs"))
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("blob-"))
        .count()
}

#[test]
fn store_an_environment_whose_submission_never_reached_the_log_is_deleted_at_the_next_start() {
    let mut bench = Bench::new("environment-orphan", "");
    bench.start();
    bench.terminate();
    bench.start_with("submit-after-environment");
    let output = bench.job(&["submit", "--", "true"]);
    assert!(!output.status.success(), "{}", both(&output));
    bench.died();
    assert_eq!(stored_environments(&bench), 1);
    fs::remove_dir_all(bench.state().join("jobs/1")).unwrap();
    bench.start();
    assert_eq!(stored_environments(&bench), 0);
    assert_eq!(bench.submit(&["true"]), 2);
}

fn job_directories(bench: &Bench) -> Vec<u64> {
    let mut ids: Vec<u64> = fs::read_dir(bench.state().join("jobs"))
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().to_str()?.parse().ok())
        .collect();
    ids.sort_unstable();
    ids
}

fn until_left(bench: &Bench, wanted: &[u64]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while job_directories(bench) != wanted {
        assert!(
            Instant::now() < deadline,
            "{:?}: {}",
            job_directories(bench),
            bench.errors()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn keeping(bench: &Bench, retention: &str) {
    fs::write(
        bench.base.join("config.toml"),
        format!(
            "schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n[retention]\n{retention}"
        ),
    )
    .unwrap();
}

#[test]
fn store_retention_removes_what_is_over_and_keeps_what_is_needed() {
    let mut bench = Bench::new("retention", "");
    bench.start();
    let gone: Vec<u64> = (0..40).map(|_| bench.ran(&["true"])).collect();
    let failed = bench.ran(&["false"]);
    let named = bench.ran(&["true"]);
    let waiting = submitted(&bench.ok(&["create", "--after", &named.to_string(), "--", "true"]));
    assert_eq!(job_directories(&bench).len(), 43);
    bench.terminate();
    let samples = fs::read(bench.state().join("history.jsonl")).unwrap_or_default();

    keeping(&bench, "succeeded = '0s'\n");
    bench.start();
    until_left(&bench, &[failed, named, waiting]);
    assert!(
        !bench
            .job(&["status", &gone[0].to_string()])
            .status
            .success()
    );
    assert_eq!(bench.state_of(failed), "failed");
    assert_eq!(
        fs::read(bench.state().join("history.jsonl")).unwrap_or_default(),
        samples
    );
    let last = bench.ran(&["true"]);
    assert_eq!(last, waiting + 1);
    bench.ok(&["release", &waiting.to_string()]);
    bench.until(waiting, &["succeeded"]);

    bench.terminate();
    bench.start();
    until_left(&bench, &[failed]);
    let deadline = Instant::now() + Duration::from_secs(30);
    while bench.counted_by_service() != BTreeMap::from([("failed".to_owned(), 1)]) {
        assert!(
            Instant::now() < deadline,
            "{:?}",
            bench.counted_by_service()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    bench.terminate();
    let receipts: Vec<_> = fs::read_dir(bench.state().join("removals"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(receipts, [format!("job-{last}.json")]);
    assert_eq!(
        bench.counted_on_disk(),
        BTreeMap::from([("failed".to_owned(), 1)])
    );
}

#[test]
fn store_retention_goes_on_after_a_crash_in_the_middle() {
    for failpoint in [
        "removal-after-release",
        "removal-after-move",
        "removal-after-templates",
    ] {
        let mut bench = Bench::new(&format!("retention-{failpoint}"), "");
        bench.start();
        for _ in 0..3 {
            bench.ran(&["true"]);
        }
        let failed = bench.ran(&["false"]);
        bench.terminate();
        keeping(&bench, "succeeded = '0s'\n");
        bench.spawn(failpoint);
        bench.died();
        bench.start();
        until_left(&bench, &[failed]);
        assert_eq!(bench.ran(&["true"]), failed + 1);
        bench.terminate();
    }
}

#[test]
fn store_retention_lets_a_job_run_again_whose_dependency_is_gone() {
    let mut bench = Bench::new("retention-dependency", "");
    bench.start();
    let first = bench.ran(&["true"]);
    let after = submitted(&bench.ok(&["submit", "--after", &first.to_string(), "--", "false"]));
    bench.until(after, &["failed"]);
    bench.terminate();
    keeping(&bench, "succeeded = '0s'\n");
    bench.start();
    until_left(&bench, &[after]);
    bench.ok(&["retry", &after.to_string()]);
    bench.until(after, &["failed"]);
    let status: Value =
        serde_json::from_slice(&bench.job(&["status", &after.to_string(), "--json"]).stdout)
            .unwrap();
    assert_eq!(status["attempt"], 2, "{status}");
    bench.terminate();
}

fn holds_in(directory: &Path, text: &str) -> bool {
    fs::read_dir(directory).unwrap().flatten().any(|entry| {
        fs::read(entry.path()).is_ok_and(|bytes| {
            bytes
                .windows(text.len())
                .any(|part| part == text.as_bytes())
        })
    })
}

#[test]
fn store_retention_leaves_no_record_and_no_number_that_is_given_again() {
    let mut bench = Bench::new("retention-traces", "");
    bench.start();
    let secret = "argument-nobody-should-find";
    let failed = bench.ran(&["sh", "-c", "exit 1", secret]);
    for _ in 0..3 {
        bench.ran(&["true"]);
    }
    let highest = bench.ran(&["true"]);
    bench.terminate();
    assert!(holds_in(&bench.state().join("archive"), secret));
    keeping(&bench, "succeeded = '0s'\n");
    bench.start();
    until_left(&bench, &[failed]);
    bench.terminate();
    keeping(&bench, "succeeded = '0s'\nothers = '0s'\n");
    bench.start();
    until_left(&bench, &[]);
    let deadline = Instant::now() + Duration::from_secs(30);
    while holds_in(&bench.state().join("archive"), secret) {
        assert!(Instant::now() < deadline, "{}", bench.errors());
        std::thread::sleep(Duration::from_millis(20));
    }
    bench.terminate();
    let receipts: Vec<_> = fs::read_dir(bench.state().join("removals"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(receipts, [format!("job-{highest}.json")]);
    assert_eq!(
        fs::read_dir(bench.state().join(".removed"))
            .unwrap()
            .count(),
        0
    );
}
