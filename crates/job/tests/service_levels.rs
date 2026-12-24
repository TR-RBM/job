#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test or a benchmark ends at the first result it does not expect"
)]
use std::fs;
mod records;

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const JOB: &str = env!("CARGO_BIN_EXE_job");

fn program() -> PathBuf {
    std::env::var_os("JOB_LEVELS_PROGRAM")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(JOB))
}

struct Bench {
    base: PathBuf,
    program: PathBuf,
    child: Option<Child>,
}

impl Bench {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("job-levels-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("work")).unwrap();
        fs::write(
            base.join("config.toml"),
            "schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n",
        )
        .unwrap();
        Self {
            base,
            program: program(),
            child: None,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.base.join(name)
    }

    fn state(&self) -> PathBuf {
        self.path("state")
    }

    fn socket(&self) -> PathBuf {
        self.path("run/job.sock")
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("JOB_STATE_LOG_SEGMENT", "262144")
            .env("JOB_STATE_LOG_CHECK", "1")
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path("work"))
            .env("LC_ALL", "C")
            .env("JOB_SESSION", "service-levels")
            .env("JOB_CONFIG", self.path("config.toml"))
            .env("JOB_STATE_DIR", self.state())
            .env("JOB_RUNTIME_DIR", self.path("run"))
            .env("JOB_CGROUP_ROOT", self.path("absent-cgroup"))
            .current_dir(self.path("work"));
        if self.state().join("failpoint-records").exists() {
            command.env("JOB_FAILPOINT", "state-records");
        }
        command
    }

    fn jobd(&self) -> Command {
        let mut command = self.command(&self.program);
        command.arg("daemon").arg("--foreground");
        command
    }

    fn spawn(&mut self, mut command: Command) -> &mut Child {
        let errors = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path("daemon.err"))
            .unwrap();
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(errors))
            .spawn()
            .unwrap();
        self.child = Some(child);
        self.child.as_mut().unwrap()
    }

    fn errors(&self) -> String {
        fs::read_to_string(self.path("daemon.err")).unwrap_or_default()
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

    fn start(&mut self) -> Duration {
        let started = Instant::now();
        let command = self.jobd();
        self.spawn(command);
        self.answered(started)
    }

    fn answered(&mut self, started: Instant) -> Duration {
        let deadline = started + Duration::from_secs(600);
        loop {
            if self.pong() {
                return started.elapsed();
            }
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                panic!("jobd ended with {status}: {}", self.errors());
            }
            assert!(Instant::now() < deadline, "no answer: {}", self.errors());
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn terminate(&mut self) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("a running service");
        let _ = job_sys::process::kill(child.id() as i32, libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "jobd did not stop");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn job(&self, args: &[&str]) -> Output {
        self.command(&self.program).args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.job(args);
        assert!(output.status.success(), "{args:?}: {}", both(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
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

fn grown(bench: &mut Bench, ended: u64) {
    if ended == 0 {
        return;
    }
    bench.start();
    let template = submitted(&bench.ok(&["submit", "--", "true"]));
    bench.ok(&["wait", &template.to_string()]);
    bench.kill();
    let state = bench.state();
    let source = state.join(format!("jobs/{template}"));
    let mut job: Value = records::record(&state, template);
    let finished = job["finished_ms"].as_u64().unwrap();
    let history = fs::read_to_string(state.join("history.jsonl")).unwrap_or_default();
    let line: Option<Value> = history
        .lines()
        .last()
        .map(|l| serde_json::from_str(l).unwrap());
    let mut appended = String::new();
    for number in 1..ended {
        let id = template + number;
        job["id"] = json!(id);
        job["finished_ms"] = json!(finished + number);
        job["result"]["finished_ms"] = json!(finished + number);
        job["log"] = json!(state.join(format!("jobs/{id}/output.log")));
        let directory = state.join(format!("jobs/{id}"));
        fs::create_dir(&directory).unwrap();
        for from in [source.clone(), source.join("run")] {
            let Ok(entries) = fs::read_dir(&from) else {
                continue;
            };
            for entry in entries {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_file() {
                    fs::copy(entry.path(), directory.join(entry.file_name())).unwrap();
                }
            }
        }
        if directory.join("streams.json").exists() {
            let mut streams: Value =
                serde_json::from_slice(&fs::read(directory.join("streams.json")).unwrap()).unwrap();
            streams["job_id"] = json!(id);
            fs::write(directory.join("streams.json"), streams.to_string()).unwrap();
        }
        fs::create_dir_all(state.join("failpoint-records")).unwrap();
        fs::write(
            state.join(format!("failpoint-records/{id}.json")),
            job.to_string(),
        )
        .unwrap();
        if let Some(line) = &line {
            let mut line = line.clone();
            line["job_id"] = json!(id);
            line["finished_ms"] = json!(finished + number);
            appended.push_str(&line.to_string());
            appended.push('\n');
        }
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(state.join("history.jsonl"))
        .unwrap();
    file.write_all(appended.as_bytes()).unwrap();
    fs::write(
        state.join("failpoint-records/next-id"),
        (template + ended).to_string(),
    )
    .unwrap();
}

fn milliseconds(times: &[Duration]) -> String {
    times
        .iter()
        .map(|time| format!("{:.1}", time.as_secs_f64() * 1000.0))
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
#[ignore = "prints start-up times for the evidence and asserts no speed"]
fn measure_first_answer_after_start_with_many_ended_jobs() {
    let sizes: Vec<u64> = std::env::var("JOB_LEVELS_SIZES")
        .ok()
        .map(|text| text.split(',').map(|n| n.parse().unwrap()).collect())
        .unwrap_or_else(|| vec![0, 1, 33, 2038, 5046, 10_000]);
    println!("program {}", program().display());
    for size in sizes {
        let mut bench = Bench::new(&format!("measure-{size}"));
        grown(&mut bench, size);
        let mut killed = Vec::new();
        for _ in 0..5 {
            killed.push(bench.start());
            bench.kill();
        }
        let mut stopped = Vec::new();
        bench.start();
        for _ in 0..5 {
            bench.terminate();
            stopped.push(bench.start());
        }
        bench.kill();
        println!(
            "records {size}: after kill {} ms; after SIGTERM {} ms",
            milliseconds(&killed),
            milliseconds(&stopped)
        );
    }
}

impl Bench {
    fn signal(&self, signal: i32) {
        let child = self.child.as_ref().expect("a running service");
        assert!(job_sys::process::kill(child.id() as i32, signal).is_ok());
    }

    fn ended(&mut self, limit: Duration) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("a running service");
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("jobd did not end within {limit:?}: {}", self.errors());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn ready_on(&mut self, command: Command) {
        let started = Instant::now();
        self.spawn(command);
        self.answered(started);
    }

    fn record(&self, id: u64) -> Value {
        records::record(&self.state(), id)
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

    fn until(&self, id: u64, wanted: &[&str]) -> String {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let state = self.state_of(id);
            if wanted.contains(&state.as_str()) {
                return state;
            }
            assert!(Instant::now() < deadline, "Job {id} stays {state}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn said(&self, text: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !self.errors().contains(text) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    fn interface(&self, requests: &[Value]) -> Vec<Value> {
        use std::io::BufRead;
        let stream = UnixStream::connect(self.socket()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = std::io::BufReader::new(stream);
        writeln!(
            writer,
            "{{\"hello\":{{\"versions\":{{\"min\":1,\"max\":1}},\"client\":\"service-levels 1\"}}}}"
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
}

const IN_FLIGHT: &str = "JOB_FAILPOINT";

fn pipe() -> (fs::File, fs::File) {
    let (read, write) = job_sys::fs::pipe(0).unwrap();
    (fs::File::from(read), fs::File::from(write))
}

fn handed(command: &mut Command, pairs: &[(i32, i32)]) {
    use std::os::unix::process::CommandExt;
    let pairs = pairs.to_vec();
    let moved = move || {
        let mut parked = Vec::new();
        for (index, (from, _)) in pairs.iter().enumerate() {
            parked.push(job_sys::fs::duplicate_above(*from, 200 + index as i32)?);
        }
        // SAFETY: close_range takes numbers only and touches no memory.
        unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3 as libc::c_uint,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        for (high, (_, to)) in parked.iter().zip(&pairs) {
            job_sys::fs::duplicate_onto(std::os::fd::AsRawFd::as_raw_fd(high), *to)?;
        }
        Ok(())
    };
    // SAFETY: glibc keeps its allocator usable in a forked child, and the closure otherwise makes only system calls.
    unsafe { command.pre_exec(moved) };
}

fn logged(line: &str) -> bool {
    let bytes = line.as_bytes();
    let shape = "dddd-dd-ddTdd:dd:dd.dddZ ";
    bytes.len() > shape.len()
        && shape.bytes().zip(bytes).all(|(want, got)| match want {
            b'd' => got.is_ascii_digit(),
            other => other == *got,
        })
        && ["info ", "warning ", "error "]
            .iter()
            .any(|level| line[shape.len()..].starts_with(level))
}

#[test]
fn a_clean_stop_answers_what_it_read_removes_its_socket_and_leaves_jobs_running() {
    let mut bench = Bench::new("clean-stop");
    bench.start();
    let release = bench.base.join("release");
    let held = format!(
        "i=0; while [ ! -e {} ] && [ $i -lt 6000 ]; do sleep 0.1; i=$((i + 1)); done",
        release.display()
    );
    let long = submitted(&bench.ok(&["submit", "--", "sh", "-c", &held]));
    bench.until(long, &["running"]);
    bench.kill();
    let mut command = bench.jobd();
    command.env(IN_FLIGHT, "request-pause@2");
    bench.ready_on(command);
    let socket = bench.socket();
    let paused = std::thread::spawn(move || {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        writeln!(stream, "\"Ping\"").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    });
    std::thread::sleep(Duration::from_millis(200));
    let waiting = bench
        .command(&bench.program)
        .args(["wait", &long.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    holds_a_socket(waiting.id());
    let asked = Instant::now();
    bench.signal(libc::SIGTERM);
    let status = bench.ended(Duration::from_secs(120));
    let took = asked.elapsed();
    assert_eq!(status.code(), Some(0), "{}", bench.errors());
    assert!(took < Duration::from_secs(7), "{took:?}");
    assert!(paused.join().unwrap().contains("Pong"));
    assert!(!bench.socket().exists());
    assert!(bench.errors().contains(
        "SIGTERM: the service stops accepting, answers what it has read and leaves every Job running"
    ));
    assert!(
        bench
            .errors()
            .contains("stopped; 1 unfinished Jobs are recorded")
    );
    assert_eq!(index(&bench.state())["jobs"], json!([long]));
    let supervisor = bench.record(long)["shim_pid"].as_u64().unwrap();
    assert!(Path::new(&format!("/proc/{supervisor}")).exists());
    assert_eq!(bench.record(long)["state"], "Running");
    bench.start();
    fs::write(&release, "").unwrap();
    let output = waiting.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", both(&output));
    assert_eq!(bench.state_of(long), "succeeded");
    let audit = bench.ok(&["audit", "--json"]);
    assert!(!audit.contains("outcome unknown"), "{audit}");
    for line in bench.errors().lines() {
        assert!(logged(line), "{line}");
    }
}

#[test]
fn a_start_after_a_clean_stop_reads_only_unfinished_jobs_and_answers_as_before() {
    let mut bench = Bench::new("same-answers");
    bench.start();
    bench.ok(&["queue", "create", "parked"]);
    bench.ok(&["queue", "pause", "parked"]);
    bench.ok(&["run", "--label", "kind=plain", "--", "true"]);
    bench.ok(&["run", "--", "sh", "-c", "echo out; echo err >&2"]);
    let failed = submitted(&bench.ok(&["submit", "--", "sh", "-c", "exit 3"]));
    bench.until(failed, &["failed"]);
    let cancelled = submitted(&bench.ok(&["submit", "--", "sleep", "600"]));
    bench.until(cancelled, &["running"]);
    bench.ok(&["cancel", &cancelled.to_string()]);
    bench.until(cancelled, &["cancelled"]);
    let removed = submitted(&bench.ok(&["submit", "--", "true"]));
    bench.until(removed, &["succeeded"]);
    bench.ok(&["remove", &removed.to_string()]);
    let retried = submitted(&bench.ok(&["submit", "--", "sh", "-c", "exit 4"]));
    bench.until(retried, &["failed"]);
    bench.ok(&["retry", &retried.to_string()]);
    bench.until(retried, &["failed"]);
    let held = submitted(&bench.ok(&["create", "--", "true"]));
    let queued = submitted(&bench.ok(&["submit", "-q", "parked", "--", "true"]));
    let running = submitted(&bench.ok(&["submit", "--", "sleep", "3600"]));
    bench.until(running, &["running"]);
    for _ in 0..12 {
        bench.ok(&["run", "--", "true"]);
    }
    let ids: Vec<u64> = (1..=running + 12).filter(|id| *id != removed).collect();

    bench.terminate();
    let history = fs::read_to_string(bench.state().join("history.jsonl")).unwrap();
    let mut keys = std::collections::HashMap::<String, usize>::new();
    for line in history.lines() {
        let entry: Value = serde_json::from_str(line).unwrap();
        *keys
            .entry(entry["key"].as_str().unwrap().to_owned())
            .or_default() += 1;
    }
    assert!(keys.values().all(|count| *count <= 10), "{keys:?}");
    bench.start();
    assert!(
        bench.said("read the 3 unfinished Jobs named in the index"),
        "{}",
        bench.errors()
    );
    let retry_answer = bench.ok(&["retry", &failed.to_string(), "--hold"]);
    assert!(!retry_answer.is_empty());
    let events = bench.ok(&["events", "--json", "--job", &failed.to_string()]);
    let last: Value = serde_json::from_str(events.lines().last().unwrap()).unwrap();
    assert_eq!(last["from"], "failed", "{events}");
    assert_eq!(last["reason"], "retry held", "{events}");
    bench.terminate();
    bench.start();
    let trusted = answers(&bench, &ids);

    bench.kill();
    bench.start();
    assert!(
        bench.said("unfinished Jobs that the state log names after a stop that was not clean"),
        "{}",
        bench.errors()
    );
    let whole = answers(&bench, &ids);
    let mut differences = Vec::new();
    differ("", &trusted, &whole, &mut differences);
    assert!(differences.is_empty(), "{differences:#?}");
    assert_eq!(bench.state_of(held), "held");
    assert_eq!(bench.state_of(queued), "queued");
    bench.ok(&["cancel", &running.to_string()]);
}

fn holds_a_socket(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let sockets = fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .any(|target| target.to_string_lossy().starts_with("socket:"));
        if sockets {
            return;
        }
        assert!(Instant::now() < deadline, "process {pid} opened no socket");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn differ(at: &str, left: &Value, right: &Value, found: &mut Vec<String>) {
    match (left, right) {
        (Value::Object(one), Value::Object(two)) => {
            let keys: std::collections::BTreeSet<&String> = one.keys().chain(two.keys()).collect();
            for key in keys {
                let (a, b) = (&one.get(key), &two.get(key));
                match (a, b) {
                    (Some(a), Some(b)) => differ(&format!("{at}/{key}"), a, b, found),
                    _ if a != b => found.push(format!("{at}/{key}: {a:?} against {b:?}")),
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
            ] {
                map.remove(key);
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
    found.insert(
        "list".into(),
        parsed(&bench.ok(&["list", "--all", "--json"])),
    );
    for id in ids {
        let id = id.to_string();
        let shown = bench.job(&["show", &id, "--json"]);
        found.insert(
            format!("show {id}"),
            json!([
                shown.status.code(),
                parsed(&String::from_utf8_lossy(&shown.stdout))
            ]),
        );
        let logs = bench.job(&["logs", &id]);
        found.insert(
            format!("logs {id}"),
            json!([logs.status.code(), String::from_utf8_lossy(&logs.stdout)]),
        );
        let explained = bench.job(&["explain", &id]);
        found.insert(
            format!("explain {id}"),
            json!([
                explained.status.code(),
                String::from_utf8_lossy(&explained.stdout)
            ]),
        );
    }
    for kind in ["job", "anyjob", "ended"] {
        found.insert(
            format!("complete {kind}"),
            json!(bench.ok(&["__complete", kind, ""])),
        );
    }
    let metrics: Vec<String> = bench
        .ok(&["metrics"])
        .lines()
        .filter(|line| line.starts_with("job_jobs") || line.starts_with("job_queue_wait"))
        .map(str::to_owned)
        .collect();
    found.insert("metrics".into(), json!(metrics));
    let host: Value = serde_json::from_str(&bench.ok(&["host", "--json"])).unwrap();
    found.insert("host jobs".into(), host["health"]["jobs"].clone());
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
    let mut paged = Vec::new();
    for order in ["id", "ended", "activity"] {
        let mut cursor: Option<Value> = None;
        loop {
            let mut args = json!({"order": order, "limit": 3});
            if let Some(cursor) = &cursor {
                args["cursor"] = cursor.clone();
            }
            let answer = bench
                .interface(&[json!({"op": "jobs", "args": args})])
                .remove(0);
            paged.push(answer["ok"]["rows"].clone());
            match answer["ok"].get("after") {
                Some(after) if !after.is_null() => cursor = Some(after.clone()),
                _ => break,
            }
            assert!(paged.len() < 100, "the pages do not end");
        }
    }
    let mut paged = json!(paged);
    steady(&mut paged);
    found.insert("pages".into(), paged);
    Value::Object(found)
}

fn read_all(mut file: fs::File) -> String {
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    text
}

#[test]
fn readiness_is_written_on_a_descriptor_once_the_socket_answers() {
    use std::os::fd::AsRawFd;
    let mut bench = Bench::new("ready-fd");
    let (reader, writer) = pipe();
    let mut command = bench.jobd();
    command.args(["--ready-fd", "7"]);
    handed(&mut command, &[(writer.as_raw_fd(), 7)]);
    bench.spawn(command);
    drop(writer);
    let said = read_all(reader);
    assert_eq!(said, "READY=1\n", "{}", bench.errors());
    assert!(bench.pong(), "the socket did not answer at readiness");
    bench.kill();

    fs::write(
        bench.path("config.toml"),
        "schema_version = 1\nprofile = 'ordinary'\n[socket]\ngroup = 'no-such-group-for-job'\n",
    )
    .unwrap();
    let (reader, writer) = pipe();
    let mut command = bench.jobd();
    command.args(["--ready-fd", "7"]);
    handed(&mut command, &[(writer.as_raw_fd(), 7)]);
    bench.spawn(command);
    drop(writer);
    assert_eq!(read_all(reader), "");
    assert_eq!(bench.ended(Duration::from_secs(120)).code(), Some(78));
    assert!(bench.errors().contains("no-such-group-for-job"));

    let output = bench.jobd().args(["--ready-fd", "9"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", both(&output));
    assert!(both(&output).contains("--ready-fd 9 is not an open descriptor"));
}

fn notifications(socket: &std::os::unix::net::UnixDatagram, until: &str) -> Vec<String> {
    socket
        .set_read_timeout(Some(Duration::from_secs(120)))
        .unwrap();
    let mut seen = Vec::new();
    while !seen.iter().any(|text: &String| text.contains(until)) {
        let mut buffer = [0u8; 4096];
        let length = socket.recv(&mut buffer).unwrap();
        seen.push(String::from_utf8_lossy(&buffer[..length]).into_owned());
    }
    seen
}

#[test]
fn readiness_and_stopping_are_told_to_notify_socket_on_a_path_and_an_abstract_name() {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let mut bench = Bench::new("notify");
    let path = bench.path("notify.sock");
    let listener = UnixDatagram::bind(&path).unwrap();
    let mut command = bench.jobd();
    command.env("NOTIFY_SOCKET", &path);
    bench.spawn(command);
    let seen = notifications(&listener, "READY=1");
    assert!(
        seen[0].starts_with("STATUS=reading 0 unfinished Jobs"),
        "{seen:?}"
    );
    let ready = seen.last().unwrap();
    assert!(bench.pong(), "{seen:?}");
    let pid = bench.child.as_ref().unwrap().id();
    assert!(ready.contains(&format!("MAINPID={pid}")), "{ready}");
    assert!(ready.contains("STATUS=monitoring mode"), "{ready}");
    bench.signal(libc::SIGTERM);
    let stopping = notifications(&listener, "STOPPING=1");
    assert_eq!(stopping.last().unwrap(), "STOPPING=1");
    assert_eq!(bench.ended(Duration::from_secs(120)).code(), Some(0));

    let name = format!("job-levels-notify-{}", std::process::id());
    let address = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let listener = UnixDatagram::bind_addr(&address).unwrap();
    let mut command = bench.jobd();
    command.env("NOTIFY_SOCKET", format!("@{name}"));
    bench.spawn(command);
    let seen = notifications(&listener, "READY=1");
    assert!(
        seen[0].starts_with("STATUS=reading 0 unfinished Jobs"),
        "{seen:?}"
    );
    assert!(bench.pong());
}

fn with_listen_pid(command: &Command, rest: &[&str]) -> Command {
    let mut wrapped = Command::new("sh");
    wrapped.arg("-c").arg("LISTEN_PID=$$ exec \"$0\" \"$@\"");
    wrapped.arg(command.get_program());
    wrapped.args(command.get_args());
    wrapped.args(rest);
    wrapped.env_clear();
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            wrapped.env(key, value);
        }
    }
    if let Some(directory) = command.get_current_dir() {
        wrapped.current_dir(directory);
    }
    wrapped
}

#[test]
fn a_listening_socket_from_listen_fds_is_used_and_kept_with_its_backlog() {
    use std::os::fd::AsRawFd;
    let mut bench = Bench::new("activation");
    fs::create_dir_all(bench.path("run")).unwrap();
    let socket = std::os::unix::net::UnixListener::bind(bench.socket()).unwrap();
    let early = {
        let path = bench.socket();
        std::thread::spawn(move || {
            let mut stream = UnixStream::connect(path).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(120)))
                .unwrap();
            writeln!(stream, "\"Ping\"").unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            answer
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    let mut command = with_listen_pid(&bench.jobd(), &[]);
    command.env("LISTEN_FDS", "1").env("LISTEN_FDNAMES", "job");
    handed(&mut command, &[(socket.as_raw_fd(), 3)]);
    bench.spawn(command);
    assert!(early.join().unwrap().contains("Pong"));
    assert!(bench.said("chosen by LISTEN_FDS"), "{}", bench.errors());
    let host: Value = serde_json::from_str(&bench.ok(&["host", "--json"])).unwrap();
    assert_eq!(host["service"]["socket_rule"], "LISTEN_FDS");
    bench.signal(libc::SIGTERM);
    assert_eq!(bench.ended(Duration::from_secs(120)).code(), Some(0));
    assert!(bench.socket().exists(), "the manager's socket was removed");
    let waiting = {
        let path = bench.socket();
        std::thread::spawn(move || {
            let mut stream = UnixStream::connect(path).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(120)))
                .unwrap();
            writeln!(stream, "\"Ping\"").unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            answer
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    let mut command = bench.jobd();
    command.args(["--listen-fd", "5"]);
    handed(&mut command, &[(socket.as_raw_fd(), 5)]);
    bench.spawn(command);
    assert!(waiting.join().unwrap().contains("Pong"));
    assert!(bench.said("chosen by --listen-fd"), "{}", bench.errors());
    bench.kill();

    let (reader, writer) = pipe();
    let mut command = with_listen_pid(&bench.jobd(), &[]);
    command
        .env("LISTEN_FDS", "2")
        .env("LISTEN_FDNAMES", "metrics:job");
    handed(
        &mut command,
        &[(writer.as_raw_fd(), 3), (socket.as_raw_fd(), 4)],
    );
    bench.spawn(command);
    bench.answered(Instant::now());
    bench.kill();
    drop(reader);

    let mut command = with_listen_pid(&bench.jobd(), &[]);
    command.env("LISTEN_FDS", "2");
    handed(
        &mut command,
        &[(writer.as_raw_fd(), 3), (socket.as_raw_fd(), 4)],
    );
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(78), "{}", both(&output));
    assert!(both(&output).contains("none is named job in LISTEN_FDNAMES"));

    let mut command = with_listen_pid(&bench.jobd(), &[]);
    command.env("LISTEN_FDS", "1");
    handed(&mut command, &[(writer.as_raw_fd(), 3)]);
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(78), "{}", both(&output));
    assert!(both(&output).contains("the descriptor 3 from LISTEN_FDS is not a socket"));

    drop(socket);
    fs::remove_file(bench.socket()).unwrap();
    let mut command = bench.jobd();
    command.env("LISTEN_FDS", "1").env("LISTEN_PID", "1");
    bench.ready_on(command);
    assert!(
        bench.said("chosen by JOB_RUNTIME_DIR"),
        "{}",
        bench.errors()
    );
}

#[test]
fn jobs_inherit_neither_the_managers_variables_nor_its_descriptors() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let mut bench = Bench::new("inherited");
    fs::create_dir_all(bench.path("run")).unwrap();
    let socket = std::os::unix::net::UnixListener::bind(bench.socket()).unwrap();
    let notify = std::os::unix::net::UnixDatagram::bind(bench.path("notify.sock")).unwrap();
    let (reader, writer) = pipe();
    let mut command = with_listen_pid(&bench.jobd(), &["--ready-fd", "6"]);
    command
        .env("LISTEN_FDS", "1")
        .env("LISTEN_FDNAMES", "job")
        .env("NOTIFY_SOCKET", bench.path("notify.sock"));
    handed(
        &mut command,
        &[(socket.as_raw_fd(), 3), (writer.as_raw_fd(), 6)],
    );
    bench.spawn(command);
    drop(writer);
    assert_eq!(read_all(reader), "READY=1\n");
    notifications(&notify, "READY=1");
    let inode = fs::metadata(format!("/proc/self/fd/{}", socket.as_raw_fd()))
        .map(|meta| meta.ino())
        .unwrap_or_default();
    let shown = bench.ok(&[
        "run",
        "--",
        "sh",
        "-c",
        "env | grep -E '^(NOTIFY_SOCKET|LISTEN_)' ; for fd in /proc/$$/fd/*; do readlink $fd; done; echo end",
    ]);
    assert!(!shown.contains("NOTIFY_SOCKET"), "{shown}");
    assert!(!shown.contains("LISTEN_"), "{shown}");
    let socket_link = format!("socket:[{inode}]");
    assert!(!shown.contains(&socket_link), "{shown}");
    let pid = bench.child.as_ref().unwrap().id();
    for entry in fs::read_dir(format!("/proc/{pid}/fdinfo")).unwrap() {
        let entry = entry.unwrap();
        let Ok(info) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .map(|text| u32::from_str_radix(text.trim(), 8).unwrap())
            .unwrap_or(0);
        let fd: i32 = entry.file_name().to_string_lossy().parse().unwrap();
        if fd > 2 {
            let target = fs::read_link(format!("/proc/{pid}/fd/{fd}")).unwrap_or_default();
            assert_ne!(
                flags & libc::O_CLOEXEC as u32,
                0,
                "descriptor {fd} of jobd, {}",
                target.display()
            );
        }
    }
}

#[test]
fn exit_statuses_tell_a_manager_whether_to_start_again() {
    let mut bench = Bench::new("statuses");
    let output = bench.jobd().arg("--bogus").output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", both(&output));
    bench.start();
    let second = bench.jobd().output().unwrap();
    assert_eq!(second.status.code(), Some(125), "{}", both(&second));
    assert!(both(&second).contains("another daemon holds"));
    bench.kill();
    fs::write(
        bench.path("config.toml"),
        "schema_version = 1\nprofile = 'nonsense'\n",
    )
    .unwrap();
    let output = bench.jobd().output().unwrap();
    assert_eq!(output.status.code(), Some(78), "{}", both(&output));

    fs::write(
        bench.path("config.toml"),
        "schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n",
    )
    .unwrap();
    let mut command = bench.jobd();
    command.env(IN_FLIGHT, "ticker-panic@3");
    bench.spawn(command);
    let status = bench.ended(Duration::from_secs(120));
    assert_eq!(status.code(), Some(70), "{}", bench.errors());
    assert!(
        bench
            .errors()
            .lines()
            .any(|line| logged(line) && line.contains("its thread ticker panicked")),
        "{}",
        bench.errors()
    );

    let mut command = bench.jobd();
    command.env(IN_FLIGHT, "request-panic@2");
    bench.ready_on(command);
    let output = bench.job(&["list"]);
    assert!(!output.status.success());
    assert_eq!(bench.ended(Duration::from_secs(120)).code(), Some(70));
}

#[test]
fn sighup_reloads_the_configuration_with_the_refusals_of_config_reload() {
    let mut bench = Bench::new("sighup");
    bench.start();
    fs::write(
        bench.path("config.toml"),
        "schema_version = 1\nprofile = 'ordinary'\n[audit]\nkeep_files = 4\n",
    )
    .unwrap();
    bench.signal(libc::SIGHUP);
    assert!(
        bench.said("SIGHUP: the configuration was reloaded"),
        "{}",
        bench.errors()
    );
    let shown = bench.ok(&["config", "show", "--json"]);
    assert!(shown.contains("\"keep_files\": 4"), "{shown}");
    let audit = bench.ok(&["audit", "--action", "config-reload", "--json"]);
    assert_eq!(audit.lines().count(), 1, "{audit}");
    let held = submitted(&bench.ok(&["create", "--", "true"]));
    fs::write(
        bench.path("config.toml"),
        "schema_version = 1\nprofile = 'ordinary'\n[audit]\nkeep_files = 5\n",
    )
    .unwrap();
    bench.signal(libc::SIGHUP);
    assert!(
        bench.said(
            "SIGHUP: the configuration was not reloaded: configuration reload requires draining"
        ),
        "{}",
        bench.errors()
    );
    assert!(bench.pong());
    assert_eq!(bench.state_of(held), "held");
}

fn first_answers(bench: &mut Bench, times: usize) -> Vec<Duration> {
    bench.start();
    let mut found = Vec::new();
    for _ in 0..times {
        bench.terminate();
        found.push(bench.start());
    }
    bench.kill();
    found
}

#[test]
fn the_first_answer_after_a_clean_stop_does_not_grow_with_ended_jobs() {
    let mut empty = Bench::new("first-empty");
    let none = first_answers(&mut empty, 3);
    let mut full = Bench::new("first-full");
    grown(&mut full, 10_000);
    let many = first_answers(&mut full, 3);
    let none_best = none.iter().min().unwrap();
    let many_best = many.iter().min().unwrap();
    println!(
        "first answer: none {} ms, 10000 ended {} ms",
        milliseconds(&none),
        milliseconds(&many)
    );
    assert!(
        *many_best <= *none_best * 2,
        "{many_best:?} with 10000 ended Jobs against {none_best:?} with none"
    );
    let history = fs::read_to_string(full.state().join("history.jsonl")).unwrap();
    assert!(history.lines().count() <= 10, "{}", history.lines().count());
    full.start();
    let host = read_through(&full);
    assert_eq!(host["health"]["jobs"]["succeeded"], 10_000);
}

fn read_through(bench: &Bench) -> Value {
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        let host: Value = serde_json::from_str(&bench.ok(&["host", "--json"])).unwrap();
        if host["health"]["ended_pending"] == false {
            return host;
        }
        assert!(Instant::now() < deadline, "{}", host["health"]);
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ended_only(bench: &mut Bench, ended: u64) {
    ended_before(bench, ended, 0);
}

fn ended_before(bench: &mut Bench, ended: u64, ago_ms: u64) -> u64 {
    bench.start();
    let template = submitted(&bench.ok(&["submit", "--", "true"]));
    bench.ok(&["wait", &template.to_string()]);
    bench.kill();
    let state = bench.state();
    let mut job: Value = records::record(&state, template);
    let finished = job["finished_ms"].as_u64().unwrap() - ago_ms;
    fs::create_dir_all(state.join("failpoint-records")).unwrap();
    for number in 1..ended {
        let id = template + number;
        job["id"] = json!(id);
        job["finished_ms"] = json!(finished + number);
        job["result"]["finished_ms"] = json!(finished + number);
        job["log"] = json!(state.join(format!("jobs/{id}/output.log")));
        fs::write(
            state.join(format!("failpoint-records/{id}.json")),
            job.to_string(),
        )
        .unwrap();
    }
    fs::write(
        state.join("failpoint-records/next-id"),
        (template + ended).to_string(),
    )
    .unwrap();
    bench.start();
    bench.terminate();
    template
}

#[test]
fn a_start_counts_old_ended_jobs_from_the_index_and_reads_only_the_newest_records() {
    const ENDED: u64 = 60;
    const HOURS_2: u64 = 7_200_000;
    let mut bench = Bench::new("old-ended");
    let template = ended_before(&mut bench, ENDED, HOURS_2);
    let (oldest, newest) = (template + 1, template + ENDED - 1);
    let records = bench.state().join("failpoint-records");
    fs::create_dir_all(&records).unwrap();
    for id in [oldest, newest] {
        fs::write(records.join(format!("{id}.json")), "spoiled").unwrap();
    }
    bench.start();
    bench.terminate();
    let before = bench.errors().len();
    let mut command = bench.jobd();
    command.env("JOB_CLIENT_INDEX_ENDED", "10");
    bench.ready_on(command);
    let deadline = Instant::now() + Duration::from_secs(60);
    let health = loop {
        let host: Value = serde_json::from_str(&bench.ok(&["host", "--json"])).unwrap();
        if host["health"]["ended_pending"] == false {
            break host["health"].clone();
        }
        assert!(Instant::now() < deadline, "{host}");
    };
    assert_eq!(health["jobs"]["succeeded"], ENDED - 1, "{health}");
    let said = bench.errors().split_off(before);
    let unreadable = |id: u64| said.contains(&format!("the record of Job {id} in the archive"));
    assert!(unreadable(newest), "{said}");
    assert!(!unreadable(oldest), "{said}");
    let metrics = bench.ok(&["metrics"]);
    let counted = |line: &str| metrics.lines().any(|found| found == line);
    assert!(counted("job_ended_records_pending 0"), "{metrics}");
    let succeeded = format!("job_jobs{{state=\"succeeded\"}} {}", ENDED - 1);
    assert!(counted(&succeeded), "{metrics}");
    let known = bench.job(&["status", &(oldest + 1).to_string(), "--json"]);
    assert!(known.status.success(), "{}", both(&known));
}

#[test]
#[ignore = "prints how long a start reads ended Jobs for the evidence and asserts no speed"]
fn measure_the_reading_of_ended_jobs_after_a_start() {
    const HOURS_2: u64 = 7_200_000;
    let sizes = std::env::var("JOB_LEVELS_SIZES").unwrap_or_else(|_| "50000".to_owned());
    println!("program {}", program().display());
    for size in sizes.split(',').map(|size| size.parse().unwrap()) {
        let mut bench = Bench::new(&format!("reading-{size}"));
        ended_before(&mut bench, size, HOURS_2);
        bench.start();
        let started = Instant::now();
        let mut first = None;
        loop {
            let output = bench.job(&["host", "--json"]);
            if let Ok(host) = serde_json::from_slice::<Value>(&output.stdout) {
                let answered = started.elapsed().as_millis();
                first.get_or_insert(answered);
                if host["health"]["ended_pending"] != true {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        println!(
            "ended Jobs {size}: first answer of job host {} ms, all known {} ms",
            first.unwrap_or_default(),
            started.elapsed().as_millis()
        );
    }
}

const READING: u64 = 50_000;

#[test]
fn job_host_answers_within_a_second_while_ended_jobs_are_still_read() {
    let mut bench = Bench::new("host-while-reading");
    ended_only(&mut bench, READING);
    bench.start();
    let asked = Instant::now();
    let host: Value = serde_json::from_str(&bench.ok(&["host", "--json"])).unwrap();
    let waited = asked.elapsed();
    println!(
        "job host answered {} ms after the first answer with {READING} ended Jobs",
        waited.as_millis()
    );
    assert!(
        waited < Duration::from_secs(1),
        "job host waited {waited:?} with {READING} ended Jobs"
    );
    assert_eq!(host["health"]["ended_pending"], true, "{}", host["health"]);
}

#[test]
fn job_run_ends_while_ended_jobs_are_still_read() {
    let mut bench = Bench::new("run-while-reading");
    ended_only(&mut bench, READING);
    bench.start();
    let asked = Instant::now();
    let output = bench.job(&["run", "--", "true"]);
    println!(
        "job run -- true ended {} ms after the first answer with {READING} ended Jobs",
        asked.elapsed().as_millis()
    );
    assert!(output.status.success(), "{}", both(&output));
    let host: Value = serde_json::from_str(&bench.ok(&["host", "--json"])).unwrap();
    assert_eq!(host["health"]["ended_pending"], true, "{}", host["health"]);
}

#[test]
fn a_subscription_made_while_ended_jobs_are_read_gets_resync_caught_up() {
    let mut bench = Bench::new("subscribe-while-reading");
    ended_only(&mut bench, READING);
    bench.start();
    let stream = UnixStream::connect(bench.socket()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let mut next = || -> Value {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}"))
    };
    writeln!(
        writer,
        "{}",
        json!({"hello": {"versions": {"min": 1, "max": 1}, "client": "service-levels-test 1"}})
    )
    .unwrap();
    let greeting = next();
    assert!(greeting.get("hello").is_some(), "{greeting}");
    writeln!(
        writer,
        "{}",
        json!({"id": 1, "op": "subscribe", "args": {}})
    )
    .unwrap();
    let answer = next();
    assert_eq!(
        answer["ok"]["snapshot"]["health"]["ended_pending"], true,
        "{answer}"
    );
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        let pushed = next();
        if pushed["push"] == "resync" {
            assert_eq!(pushed["reason"], "caught_up", "{pushed}");
            return;
        }
        assert!(Instant::now() < deadline, "no resync: {pushed}");
    }
}

fn snapshot(state: &Path) -> Option<PathBuf> {
    let mut names: Vec<PathBuf> = fs::read_dir(state.join("log"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("snap-"))
        })
        .collect();
    names.sort();
    names.pop()
}

fn index(state: &Path) -> Value {
    let bytes = fs::read(snapshot(state).unwrap()).unwrap();
    let kept: Value = serde_json::from_slice(&bytes[32..]).unwrap();
    kept["stop"].clone()
}

#[test]
fn a_store_changed_after_the_clean_stop_is_read_whole_and_nothing_is_missed() {
    let mut bench = Bench::new("changed");
    bench.start();
    bench.ok(&["run", "--", "true"]);
    bench.terminate();
    bench.start();
    let running = submitted(&bench.ok(&["submit", "--", "sleep", "600"]));
    bench.until(running, &["running"]);
    bench.terminate();
    fs::write(bench.state().join("next-id"), "999").unwrap();
    bench.start();
    assert!(
        bench.said("read every Job record because the state changed after the last clean stop"),
        "{}",
        bench.errors()
    );
    assert_eq!(bench.state_of(running), "running");
    bench.ok(&["cancel", &running.to_string()]);
    bench.until(running, &["cancelled"]);

    let ended = submitted(&bench.ok(&["submit", "--", "true"]));
    bench.until(ended, &["succeeded"]);
    bench.terminate();
    let mut record: Value = records::record(&bench.state(), ended);
    record["state"] = json!("Held");
    record["result"] = Value::Null;
    record["finished_ms"] = Value::Null;
    fs::create_dir_all(bench.state().join("failpoint-records")).unwrap();
    fs::write(
        bench
            .state()
            .join(format!("failpoint-records/{ended}.json")),
        record.to_string(),
    )
    .unwrap();
    bench.start();
    assert!(bench.said("named in the index"), "{}", bench.errors());
    bench.ok(&["host"]);
    assert!(
        bench.said(&format!(
            "Job {ended} is not ended but was missing from the index of unfinished Jobs; it is adopted now"
        )),
        "{}",
        bench.errors()
    );
    assert_eq!(bench.state_of(ended), "held");
}

#[test]
fn a_migrated_store_starts_from_the_index_the_migration_wrote() {
    let mut bench = Bench::new("migrated");
    bench.start();
    bench.ok(&["run", "--", "true"]);
    assert!(!bench.job(&["run", "--", "false"]).status.success());
    bench.kill();
    let source = bench.state();
    let converted = bench.path("converted");
    let backup = bench.path("backup");
    let output = bench.job(&[
        "state",
        "migrate",
        "--source",
        source.to_str().unwrap(),
        "--destination",
        converted.to_str().unwrap(),
        "--backup",
        backup.to_str().unwrap(),
        "--profile",
        "ordinary",
    ]);
    assert!(output.status.success(), "{}", both(&output));
    assert_eq!(index(&converted)["jobs"], json!([]));
    let mut command = bench.jobd();
    command.env("JOB_STATE_DIR", &converted);
    bench.ready_on(command);
    assert!(
        bench.said("read the 0 unfinished Jobs named in the index"),
        "{}",
        bench.errors()
    );
}

#[test]
fn review_a_job_whose_final_record_was_not_saved_is_named_in_the_index() {
    let mut bench = Bench::new("unsaved");
    let mut command = bench.jobd();
    command.env(IN_FLIGHT, "finalize-save");
    bench.ready_on(command);
    let id = submitted(&bench.ok(&["submit", "--", "true"]));
    assert!(
        bench.said("cannot write the final record (2/2)"),
        "{}",
        bench.errors()
    );
    assert_eq!(bench.record(id)["state"], "Running");
    bench.terminate();
    assert_eq!(index(&bench.state())["jobs"], json!([id]));
    bench.start();
    let waited = bench.job(&["wait", &id.to_string(), "--timeout", "120s"]);
    assert_eq!(waited.status.code(), Some(0), "{}", both(&waited));
    assert_eq!(bench.state_of(id), "succeeded");
}

#[test]
fn review_a_queued_record_left_out_of_the_index_is_adopted_and_started_without_a_request() {
    let mut bench = Bench::new("adopted");
    bench.start();
    let id = submitted(&bench.ok(&["create", "--", "true"]));
    bench.ok(&["cancel", &id.to_string()]);
    bench.until(id, &["cancelled"]);
    bench.terminate();
    let mut record: Value = records::record(&bench.state(), id);
    record["state"] = json!("Queued");
    record["result"] = Value::Null;
    record["finished_ms"] = Value::Null;
    record["stop"] = Value::Null;
    fs::create_dir_all(bench.state().join("failpoint-records")).unwrap();
    fs::write(
        bench.state().join(format!("failpoint-records/{id}.json")),
        record.to_string(),
    )
    .unwrap();
    bench.start();
    assert!(bench.said("it is adopted now"), "{}", bench.errors());
    bench.until(id, &["succeeded"]);
}

#[test]
fn review_a_damaged_ended_record_is_named_after_a_clean_stop_and_at_a_full_read() {
    let mut bench = Bench::new("damaged");
    bench.start();
    bench.ok(&["run", "--", "true"]);
    bench.terminate();
    fs::create_dir_all(bench.state().join("failpoint-records")).unwrap();
    fs::write(bench.state().join("failpoint-records/1.json"), "garbage").unwrap();
    bench.start();
    assert!(
        bench.said("the record of Job 1 in the archive cannot be read; the service leaves it out"),
        "{}",
        bench.errors()
    );
    bench.kill();
    bench.start();
    assert!(bench.pong());
    bench.terminate();
    let state = bench.state();
    let validated = bench.job(&["state", "validate", "--source", state.to_str().unwrap()]);
    assert!(!validated.status.success(), "{}", both(&validated));
    assert!(
        both(&validated)
            .contains("the archive of the state log holds records that cannot be read: Jobs 1"),
        "{}",
        both(&validated)
    );
}

#[test]
fn review_a_panic_inside_a_command_of_the_client_interface_leaves_the_service_running() {
    let mut bench = Bench::new("command-panic");
    let mut command = bench.jobd();
    command.env(IN_FLIGHT, "command-panic");
    bench.ready_on(command);
    let work = bench.path("work");
    let answers = bench.interface(&[json!({
        "op": "command",
        "args": {"words": ["group", "create", "builds"], "cwd": work}
    })]);
    assert_ne!(answers[0]["ok"]["exit_status"], 0, "{}", answers[0]);
    assert!(
        bench.said("injected failure at failpoint: command-panic"),
        "{}",
        bench.errors()
    );
    assert!(bench.pong());
    assert!(bench.child.as_mut().unwrap().try_wait().unwrap().is_none());
}

#[test]
fn review_a_request_read_after_the_drain_is_closed_unanswered_and_a_second_signal_ends_at_once() {
    let mut bench = Bench::new("late");
    let mut command = bench.jobd();
    command.env(IN_FLIGHT, "stop-after-drain");
    bench.ready_on(command);
    let mut late = UnixStream::connect(bench.socket()).unwrap();
    late.set_read_timeout(Some(Duration::from_secs(120)))
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    bench.signal(libc::SIGTERM);
    assert!(
        bench.said("SIGTERM: the service stops accepting"),
        "{}",
        bench.errors()
    );
    writeln!(late, "\"Ping\"").unwrap();
    let mut answer = String::new();
    let _ = late.read_to_string(&mut answer);
    assert_eq!(answer, "");
    assert_eq!(bench.ended(Duration::from_secs(120)).code(), Some(0));
    assert!(!index(&bench.state()).is_null());

    let mut command = bench.jobd();
    command.env(IN_FLIGHT, "stop-after-drain");
    bench.ready_on(command);
    let stops = bench.errors().matches("leaves every Job running").count();
    bench.signal(libc::SIGTERM);
    let deadline = Instant::now() + Duration::from_secs(120);
    while bench.errors().matches("leaves every Job running").count() == stops {
        assert!(Instant::now() < deadline, "{}", bench.errors());
        std::thread::sleep(Duration::from_millis(10));
    }
    let asked = Instant::now();
    bench.signal(libc::SIGTERM);
    assert_eq!(
        bench.ended(Duration::from_secs(120)).code(),
        Some(128 + libc::SIGTERM)
    );
    assert!(
        asked.elapsed() < Duration::from_millis(1000),
        "{:?}",
        asked.elapsed()
    );
    let last = bench.errors().lines().last().unwrap_or_default().to_owned();
    assert!(
        last.starts_with("error job daemon: a second signal ended the service at once"),
        "{last}"
    );
    let whole = "unfinished Jobs that the state log names after a stop that was not clean";
    let before = bench.errors().matches(whole).count();
    bench.start();
    let deadline = Instant::now() + Duration::from_secs(120);
    while bench.errors().matches(whole).count() == before {
        assert!(Instant::now() < deadline, "{}", bench.errors());
        std::thread::sleep(Duration::from_millis(10));
    }
}
