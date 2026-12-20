#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test or a benchmark ends at the first result it does not expect"
)]
use std::fs;
mod records;

use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use serde_json::Value;

const JOB: &str = env!("CARGO_BIN_EXE_job");
const PATIENCE: Duration = Duration::from_secs(120);
const HELD: &str =
    "i=0; while [ ! -e release ] && [ $i -lt 12000 ]; do sleep 0.05; i=$((i+1)); done; exit 3";

fn held(file: &str) -> String {
    HELD.replace("release", file)
}

struct Bench {
    base: PathBuf,
    program: PathBuf,
}

impl Bench {
    fn new(name: &str, service: &str) -> Self {
        Self::with(name, service, "")
    }

    fn lasting(name: &str) -> Self {
        Self::new(name, "idle = '600s'\n")
    }

    fn with(name: &str, service: &str, rest: &str) -> Self {
        let base = std::env::temp_dir().join(format!("job-od-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("work")).unwrap();
        fs::write(
            base.join("config.toml"),
            format!(
                "schema_version = 1\nprofile = 'ordinary'\n{rest}[service]\n{}{service}",
                if service.contains("level") {
                    ""
                } else {
                    "level = 'on-demand'\n"
                }
            ),
        )
        .unwrap();
        Self {
            base,
            program: PathBuf::from(JOB),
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

    fn command_of(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("JOB_STATE_LOG_SEGMENT", "262144")
            .env("JOB_STATE_LOG_CHECK", "1")
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path("work"))
            .env("LC_ALL", "C")
            .env("JOB_SESSION", "on-demand")
            .env("JOB_CONFIG", self.path("config.toml"))
            .env("JOB_STATE_DIR", self.state())
            .env("JOB_RUNTIME_DIR", self.path("run"))
            .env("JOB_CGROUP_ROOT", self.path("absent-cgroup"))
            .current_dir(self.path("work"))
            .stdin(Stdio::null());
        command
    }

    fn command(&self) -> Command {
        self.command_of(&self.program)
    }

    fn job(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.job(args);
        assert!(output.status.success(), "{args:?}: {}", both(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn record(&self) -> Option<Value> {
        serde_json::from_slice(&fs::read(self.state().join("service.json")).ok()?).ok()
    }

    fn service(&self) -> Option<i32> {
        self.record()
            .and_then(|record| record["pid"].as_i64())
            .map(|pid| pid as i32)
    }

    fn log(&self) -> String {
        fs::read_to_string(self.state().join("service.log")).unwrap_or_default()
    }

    fn starts(&self) -> usize {
        self.log()
            .lines()
            .filter(|line| line.contains("level 1 (on demand)"))
            .count()
    }

    fn note(&self) -> String {
        fs::read_to_string(self.state().join("start.lock")).unwrap_or_default()
    }

    fn release(&self, failpoint: &str) {
        fs::write(self.state().join(format!("failpoint-{failpoint}")), "").unwrap();
    }

    fn submit(&self, script: &str) -> u64 {
        submitted(&self.ok(&["submit", "--", "sh", "-c", script]))
    }

    fn let_go(&self) {
        fs::write(self.path("work/release"), "").unwrap();
    }

    fn stop(&self) {
        if let Some(pid) = self.service().filter(|pid| alive(*pid)) {
            let _ = job_sys::process::kill(pid, libc::SIGTERM);
            until("the service ends after SIGTERM", || !alive(pid));
        }
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = fs::write(self.path("work/release"), "");
        self.stop();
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

fn errors(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn submitted(text: &str) -> u64 {
    text.split(|c: char| !c.is_ascii_digit())
        .find(|word| !word.is_empty())
        .and_then(|word| word.parse().ok())
        .unwrap_or_else(|| panic!("no Job ID in {text:?}"))
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "waited in vain: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn alive(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .map(|(_, rest)| !rest.trim_start().starts_with('Z'))
        })
        .unwrap_or(false)
}

fn stat_field(pid: i32, index: usize) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(index)?.parse().ok()
}

fn parent(pid: i32) -> Option<i32> {
    stat_field(pid, 1)
}

fn session(pid: i32) -> Option<i32> {
    stat_field(pid, 3)
}

fn waiters_on(path: &Path) -> usize {
    let inode = fs::metadata(path).map(|meta| meta.ino()).unwrap_or(0);
    fs::read_to_string("/proc/locks")
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains("->") && line.contains(&format!(":{inode} ")))
        .count()
}

fn shown(bench: &Bench, id: u64) -> Value {
    let output = bench.job(&["show", &id.to_string(), "--json"]);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", both(&output)))
}

fn supervisor(bench: &Bench, id: u64) -> i32 {
    let mut found = 0;
    until("the Job records its supervisor", || {
        found = shown(bench, id)["shim_pid"].as_i64().unwrap_or(0) as i32;
        found > 0
    });
    found
}

fn ping(socket: &Path) -> String {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    writeln!(stream, "\"Ping\"").unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer
}

#[test]
fn races_of_2_to_64_clients_start_exactly_one_service_and_each_is_answered() {
    for clients in [2usize, 8, 64] {
        let bench = Bench::lasting(&format!("race-{clients}"));
        let barrier = Arc::new(Barrier::new(clients));
        let racers: Vec<_> = (0..clients)
            .map(|_| {
                let mut command = bench.command();
                command.args(["list"]);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    command.output().unwrap()
                })
            })
            .collect();
        let outputs: Vec<Output> = racers.into_iter().map(|r| r.join().unwrap()).collect();
        for output in &outputs {
            assert!(output.status.success(), "{clients}: {}", both(output));
        }
        let announced = outputs
            .iter()
            .filter(|output| errors(output).contains("started the job service on demand"))
            .count();
        assert_eq!(announced, 1, "{clients} clients");
        assert_eq!(
            bench.starts(),
            1,
            "{clients} clients: {} {:?}",
            bench.log(),
            fs::read_dir(bench.state()).map(|entries| entries
                .flatten()
                .map(|entry| entry.file_name())
                .collect::<Vec<_>>())
        );
        assert!(alive(bench.service().unwrap()));
    }
}

#[test]
fn the_first_start_says_so_once_and_never_under_json() {
    let bench = Bench::lasting("announce");
    let first = bench.job(&["list", "--json"]);
    assert!(first.status.success(), "{}", both(&first));
    assert!(!errors(&first).contains("started the job service"));
    bench.stop();
    let second = bench.job(&["list"]);
    assert!(
        errors(&second).contains(&format!(
            "[job] started the job service on demand (level 1): state {}, it ends 10m00s after the last Job",
            bench.state().display()
        )),
        "{}",
        both(&second)
    );
    let third = bench.job(&["list"]);
    assert!(!errors(&third).contains("started"), "{}", both(&third));
}

#[test]
fn the_service_runs_in_a_session_of_its_own_and_records_where_it_listens() {
    let bench = Bench::lasting("session");
    bench.ok(&["list"]);
    let record = bench.record().unwrap();
    let pid = record["pid"].as_i64().unwrap() as i32;
    assert_eq!(session(pid), Some(pid));
    assert_ne!(parent(pid), Some(std::process::id() as i32));
    assert_eq!(record["level"], "on-demand");
    assert_eq!(record["socket"], bench.socket().display().to_string());
    assert_eq!(record["binary"], JOB);
    assert_eq!(record["idle_ms"], 600_000);
    assert!(bench.log().contains("info job daemon:"), "{}", bench.log());
    let host = bench.ok(&["host"]);
    assert!(
        host.contains("service: level 1 (on demand), pid ")
            && host.contains("it ends when it has been idle for 10m00s")
            && host.contains(
                "not available at this level: time schedules, integrations, the metrics listener, a shared socket"
            ),
        "{host}"
    );
    let metrics = bench.ok(&["metrics"]);
    assert!(
        metrics.contains("job_service_level_info{level=\"on-demand\"} 1"),
        "{metrics}"
    );
    let doctor = bench.ok(&["doctor"]);
    assert!(
        doctor.contains(
            "level: this client is at level 1 (on demand); the service runs at level 1 (on demand)"
        ),
        "{doctor}"
    );
    let environment = fs::read(format!("/proc/{pid}/environ")).unwrap();
    let variables: Vec<String> = environment
        .split(|byte| *byte == 0)
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect();
    assert!(
        variables
            .iter()
            .any(|entry| entry.starts_with("JOB_STATE_DIR=")),
        "{variables:?}"
    );
    assert!(
        !variables
            .iter()
            .any(|entry| entry.starts_with("JOB_SESSION=")),
        "{variables:?}"
    );
    assert_eq!(
        fs::read_link(format!("/proc/{pid}/cwd")).unwrap(),
        Path::new("/")
    );
    assert!(
        bench.log().contains("started on demand in the cgroup"),
        "{}",
        bench.log()
    );
}

#[test]
fn an_idle_service_ends_and_a_held_job_does_not_keep_it() {
    let bench = Bench::new("idle", "idle = '1s'\n");
    let held = submitted(&bench.ok(&["create", "--", "sh", "-c", "exit 4"]));
    let pid = bench.service().unwrap();
    until("the idle service ends", || !alive(pid));
    assert!(bench.record().is_none());
    assert!(!bench.socket().exists());
    assert!(
        bench
            .log()
            .contains("idle for 1s: nothing waits, runs or is connected"),
        "{}",
        bench.log()
    );
    bench.ok(&["release", &held.to_string()]);
    let waited = bench.job(&["wait", &held.to_string()]);
    assert_eq!(waited.status.code(), Some(4), "{}", both(&waited));
    assert_eq!(bench.starts(), 2);
}

#[test]
fn a_running_job_a_subscription_and_a_waiting_job_keep_the_service_and_a_paused_queue_does_not() {
    let bench = Bench::new("keep", "idle = '1s'\n");
    let running = bench.submit(HELD);
    let pid = bench.service().unwrap();
    std::thread::sleep(Duration::from_millis(2500));
    assert!(alive(pid), "a running Job keeps the service");
    bench.let_go();
    bench.job(&["wait", &running.to_string()]);
    let mut subscriber = UnixStream::connect(bench.socket()).unwrap();
    subscriber.set_read_timeout(Some(PATIENCE)).unwrap();
    writeln!(
        subscriber,
        "{{\"hello\":{{\"versions\":{{\"min\":1,\"max\":1}},\"client\":\"on-demand-test 1\"}}}}"
    )
    .unwrap();
    let mut greeting = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(&subscriber), &mut greeting).unwrap();
    assert!(greeting.contains("\"level\":\"on-demand\""), "{greeting}");
    assert!(
        greeting.contains("level 1, ends when idle and unsubscribed"),
        "{greeting}"
    );
    writeln!(
        subscriber,
        "{{\"id\":1,\"op\":\"subscribe\",\"args\":{{}}}}"
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(2500));
    assert!(alive(pid), "an open client connection keeps the service");
    drop(subscriber);
    until("the service ends once the connection is closed", || {
        !alive(pid)
    });
    bench.ok(&["queue", "add", "parked"]);
    bench.ok(&["queue", "pause", "parked"]);
    let parked = submitted(&bench.ok(&["submit", "-q", "parked", "--", "true"]));
    let second = bench.service().unwrap();
    until("a Job in a paused queue does not keep the service", || {
        !alive(second)
    });
    assert_eq!(shown(&bench, parked)["state"], "Queued");
}

#[test]
fn a_client_arriving_while_the_exit_has_not_removed_the_socket_is_served_and_the_service_stays() {
    let bench = Bench::new("exit-before", "idle = '1s'\n");
    let started = bench
        .command()
        .env("JOB_FAILPOINT", "idle-before-unlink")
        .args(["list"])
        .output()
        .unwrap();
    assert!(started.status.success(), "{}", both(&started));
    let pid = bench.service().unwrap();
    until("the exit has taken the start lock", || {
        bench.note().contains("ending when idle")
    });
    let mut late = UnixStream::connect(bench.socket()).unwrap();
    late.set_read_timeout(Some(PATIENCE)).unwrap();
    writeln!(late, "\"Ping\"").unwrap();
    bench.release("idle-before-unlink");
    let mut answer = String::new();
    late.read_to_string(&mut answer).unwrap();
    assert!(answer.contains("Pong"), "{answer}");
    assert!(alive(pid));
    until("the service listens again", || bench.socket().exists());
    assert!(ping(&bench.socket()).contains("Pong"));
    assert_eq!(bench.service(), Some(pid));
}

#[test]
fn a_connection_that_writes_nothing_within_the_drain_bound_is_closed_unanswered() {
    let bench = Bench::new("exit-silent", "idle = '1s'\n");
    let started = bench
        .command()
        .env("JOB_FAILPOINT", "idle-before-unlink")
        .args(["list"])
        .output()
        .unwrap();
    assert!(started.status.success(), "{}", both(&started));
    until("the exit has taken the start lock", || {
        bench.note().contains("ending when idle")
    });
    let mut silent = UnixStream::connect(bench.socket()).unwrap();
    silent.set_read_timeout(Some(PATIENCE)).unwrap();
    let began = Instant::now();
    bench.release("idle-before-unlink");
    let mut answer = String::new();
    let read = silent.read_to_string(&mut answer);
    assert!(read.is_err() || answer.is_empty(), "{answer}");
    assert!(began.elapsed() >= Duration::from_secs(2));
    let listed = bench.ok(&["list", "--all", "--format", "tsv"]);
    assert_eq!(listed.lines().count(), 1, "{listed}");
}

#[test]
fn a_client_arriving_after_the_socket_was_removed_waits_and_starts_the_next_service() {
    for (point, note) in [
        ("idle-after-unlink", "socket removed"),
        ("idle-after-drain", "backlog drained"),
    ] {
        let bench = Bench::new(point, "idle = '1s'\n");
        let started = bench
            .command()
            .env("JOB_FAILPOINT", point)
            .args(["list"])
            .output()
            .unwrap();
        assert!(started.status.success(), "{}", both(&started));
        let pid = bench.service().unwrap();
        until("the exit has removed the socket", || {
            bench.note().contains(note)
        });
        assert!(!bench.socket().exists());
        let late = bench.command().args(["list"]).spawn().unwrap();
        let lock = bench.state().join("start.lock");
        until("the late client waits for the start lock", || {
            waiters_on(&lock) > 0
        });
        bench.release(point);
        let output = late.wait_with_output().unwrap();
        assert!(output.status.success(), "{point}: {}", both(&output));
        assert!(!alive(pid));
        assert_ne!(bench.service(), Some(pid));
        assert_eq!(bench.starts(), 2, "{point}: {}", bench.log());
    }
}

#[test]
fn kill_9_with_jobs_running_is_repaired_by_a_supervisor_outside_its_tree() {
    let bench = Bench::lasting("crash");
    let id = bench.submit(HELD);
    let watcher = supervisor(&bench, id);
    let first = bench.service().unwrap();
    let _ = job_sys::process::kill(first, libc::SIGKILL);
    let mut second = 0;
    until("a supervisor starts the service again", || {
        second = bench.service().unwrap_or(first);
        second != first && alive(second)
    });
    assert_ne!(parent(second), Some(watcher));
    assert_eq!(parent(second), parent(watcher));
    assert_eq!(session(second), Some(second));
    until("the restarted service answers", || {
        bench.socket().exists() && ping(&bench.socket()).contains("Pong")
    });
    bench.let_go();
    let waited = bench.job(&["wait", &id.to_string()]);
    assert_eq!(waited.status.code(), Some(3), "{}", both(&waited));
    until("the supervisor ends", || !alive(watcher));
    assert!(
        alive(second),
        "the restarted service survives the end of the Job"
    );
    assert_eq!(bench.service(), Some(second));
}

#[test]
fn a_client_inside_a_job_never_starts_the_service_and_jobd_refuses_to_start_there() {
    let bench = Bench::lasting("inside");
    let script = format!(
        "{HELD_WAIT}; t0=$(date +%s); {job} list > inside.out 2>&1; echo $? > inside.status; t1=$(date +%s); echo $((t1 - t0)) > inside.took; {job} daemon --foreground > jobd.out 2>&1; echo $? > jobd.status",
        HELD_WAIT = HELD.trim_end_matches("; exit 3"),
        job = JOB
    );
    let id = bench.submit(&script);
    let job_id = shown(&bench, id);
    assert_eq!(job_id["id"], id);
    bench.ok(&["service", "stop"]);
    assert!(bench.record().is_none());
    bench.let_go();
    let status = bench.path("work/jobd.status");
    until("the Job's clients have run", || status.exists());
    let inside = fs::read_to_string(bench.path("work/inside.out")).unwrap();
    assert!(
        inside.contains(
            "the service is gone: this client runs inside a Job (JOB_ID names the running Job"
        ),
        "{inside}"
    );
    assert_eq!(
        fs::read_to_string(bench.path("work/inside.status"))
            .unwrap()
            .trim(),
        "125"
    );
    let took: u64 = fs::read_to_string(bench.path("work/inside.took"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!((15..=20).contains(&took), "waited {took} s");
    let jobd = fs::read_to_string(bench.path("work/jobd.out")).unwrap();
    assert!(
        jobd.contains("jobd does not start inside a Job of its own state directory"),
        "{jobd}"
    );
    assert_eq!(fs::read_to_string(&status).unwrap().trim(), "78");
    assert_eq!(bench.starts(), 1, "{}", bench.log());
}

#[test]
fn a_job_sees_its_id_and_its_client_reaches_the_service() {
    let bench = Bench::lasting("job-id");
    let script =
        format!("echo \"$JOB_ID\" > id.out; {JOB} list > list.out 2>&1; echo $? > list.status");
    let id = bench.submit(&script);
    bench.ok(&["wait", &id.to_string()]);
    assert_eq!(
        fs::read_to_string(bench.path("work/id.out"))
            .unwrap()
            .trim(),
        id.to_string()
    );
    assert_eq!(
        fs::read_to_string(bench.path("work/list.status"))
            .unwrap()
            .trim(),
        "0"
    );
}

#[test]
fn a_client_that_is_pid_1_of_its_pid_namespace_refuses_to_start_a_service() {
    let bench = Bench::lasting("pid-one");
    let probe = Command::new("unshare")
        .args(["--user", "--map-root-user", "--pid", "--fork", "true"])
        .output();
    if !probe.is_ok_and(|output| output.status.success()) {
        println!("skipped: unshare cannot make a user and PID namespace here");
        return;
    }
    let as_init = |bench: &Bench| {
        let mut command = bench.command_of(Path::new("unshare"));
        command
            .args(["--user", "--map-root-user", "--pid", "--fork"])
            .arg(JOB)
            .arg("list");
        command.output().unwrap()
    };
    let refused = as_init(&bench);
    assert_eq!(refused.status.code(), Some(125), "{}", both(&refused));
    assert!(
        errors(&refused).contains("this client is PID 1 of its PID namespace, so a service it started would end with it; run the container with an init (for example `docker run --init`) or start `jobd` as the container's main process"),
        "{}",
        both(&refused)
    );
    assert!(bench.record().is_none());
    bench.ok(&["list"]);
    let served = as_init(&bench);
    assert!(served.status.success(), "{}", both(&served));
}

#[test]
fn clients_with_and_without_xdg_runtime_dir_meet_one_service() {
    let bench = Bench::lasting("xdg");
    let client = |runtime: bool| {
        let mut command = bench.command();
        command
            .env_remove("JOB_STATE_DIR")
            .env_remove("JOB_RUNTIME_DIR")
            .env("XDG_STATE_HOME", bench.path("xdg-state"));
        if runtime {
            command.env("XDG_RUNTIME_DIR", bench.path("xdg-run"));
        }
        command.args(["list"]);
        command.output().unwrap()
    };
    let with = client(true);
    assert!(with.status.success(), "{}", both(&with));
    let without = client(false);
    assert!(without.status.success(), "{}", both(&without));
    let state = bench.path("xdg-state/job");
    let log = fs::read_to_string(state.join("service.log")).unwrap();
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("level 1 (on demand)"))
            .count(),
        1,
        "{log}"
    );
    let record: Value =
        serde_json::from_slice(&fs::read(state.join("service.json")).unwrap()).unwrap();
    assert_eq!(
        record["socket"],
        bench.path("xdg-run/job/job.sock").display().to_string()
    );
    let pid = record["pid"].as_i64().unwrap() as i32;
    let _ = job_sys::process::kill(pid, libc::SIGTERM);
    until("the first service ends", || !alive(pid));
    let first = client(false);
    assert!(first.status.success(), "{}", both(&first));
    let second = client(true);
    assert!(second.status.success(), "{}", both(&second));
    let log = fs::read_to_string(state.join("service.log")).unwrap();
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("level 1 (on demand)"))
            .count(),
        2,
        "{log}"
    );
    let record: Value =
        serde_json::from_slice(&fs::read(state.join("service.json")).unwrap()).unwrap();
    assert_eq!(
        record["socket"],
        state.join("daemon.sock").display().to_string()
    );
    let pid = record["pid"].as_i64().unwrap() as i32;
    let _ = job_sys::process::kill(pid, libc::SIGTERM);
    until("the second service ends", || !alive(pid));
}

#[test]
fn a_direct_jobd_started_during_a_start_on_demand_waits_for_it_and_yields() {
    let bench = Bench::lasting("direct-race");
    let client = bench
        .command()
        .env("JOB_FAILPOINT", "recovery-hold")
        .args(["list"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    until("the service started on demand records itself", || {
        bench.record().is_some()
    });
    let on_demand = bench.service().unwrap();
    let errors_path = bench.path("direct.err");
    let mut direct: Child = bench
        .command()
        .args(["daemon", "--foreground", "--level", "user"])
        .stdout(Stdio::null())
        .stderr(fs::File::create(&errors_path).unwrap())
        .spawn()
        .unwrap();
    until("the direct jobd waits for the start lock", || {
        fs::read_to_string(&errors_path)
            .unwrap_or_default()
            .contains("waiting for the start lock")
    });
    bench.release("recovery-hold");
    let answered = client.wait_with_output().unwrap();
    assert!(answered.status.success(), "{}", both(&answered));
    let status = direct.wait().unwrap();
    assert_eq!(status.code(), Some(125));
    let said = fs::read_to_string(&errors_path).unwrap();
    assert!(
        said.contains("another service holds the state directory"),
        "{said}"
    );
    assert_eq!(bench.service(), Some(on_demand));
    assert!(alive(on_demand));
}

#[test]
fn a_crash_after_a_supervisor_started_and_before_listening_leaves_the_start_lock_free() {
    let bench = Bench::lasting("before-listen");
    bench.ok(&["queue", "add", "one", "--parallel", "1"]);
    let first = submitted(&bench.ok(&["submit", "-q", "one", "--", "sh", "-c", &held("one")]));
    let second = submitted(&bench.ok(&["submit", "-q", "one", "--", "sh", "-c", &held("two")]));
    let first_watcher = supervisor(&bench, first);
    bench.ok(&["service", "stop"]);
    assert!(bench.record().is_none());
    fs::write(bench.path("work/one"), "").unwrap();
    until("the first Job's supervisor ends", || !alive(first_watcher));
    let crashed = bench
        .command()
        .env("JOB_FAILPOINT", "await-launch,spawn-before-listen")
        .args(["status", &second.to_string()])
        .output()
        .unwrap();
    assert_eq!(crashed.status.code(), Some(125), "{}", both(&crashed));
    assert!(
        errors(&crashed).contains("the service started on demand did not start"),
        "{}",
        both(&crashed)
    );
    let crashed_pid = bench.service().unwrap();
    let state = bench.state();
    let watcher = (|| {
        let record: Value = serde_json::from_slice(&records::bytes(&state, second)?).ok()?;
        record["shim_pid"].as_i64().map(|pid| pid as i32)
    })()
    .expect("the second Job's supervisor was started before the crash");
    assert!(alive(watcher));
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(state.join("start.lock"))
        .unwrap();
    use std::os::fd::AsRawFd;
    until("nobody keeps the start lock", || {
        let taken = job_sys::fs::lock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB).is_ok();
        if taken {
            let _ = job_sys::fs::lock(lock.as_raw_fd(), libc::LOCK_UN);
        }
        taken
    });
    assert!(alive(watcher), "the check ran while the supervisor lived");
    let mut restarted = crashed_pid;
    until("the supervisor starts the service again", || {
        restarted = bench.service().unwrap_or(crashed_pid);
        restarted != crashed_pid
            && bench.socket().exists()
            && ping(&bench.socket()).contains("Pong")
    });
    assert_ne!(parent(restarted), Some(watcher));
    fs::write(bench.path("work/two"), "").unwrap();
    let waited = bench.job(&["wait", &second.to_string()]);
    assert_eq!(waited.status.code(), Some(3), "{}", both(&waited));
}

#[test]
fn a_deliberate_stop_with_jobs_running_leaves_them_running_and_nobody_restarts_it() {
    let bench = Bench::lasting("stop");
    let id = bench.submit(HELD);
    let watcher = supervisor(&bench, id);
    let stopped = bench.ok(&["service", "stop"]);
    assert!(
        stopped.contains(&format!(
            "these Jobs go on running, without time limits or watching, until a client starts the service again: {id} (sh -c"
        )),
        "{stopped}"
    );
    assert!(stopped.contains("the service stopped"), "{stopped}");
    assert!(bench.record().is_none());
    assert!(alive(watcher));
    let doctor = bench.job(&["doctor"]);
    assert!(
        both(&doctor).contains(&format!(
            "no service runs, and these Jobs run without time limits or watching: {id}"
        )),
        "{}",
        both(&doctor)
    );
    bench.let_go();
    until("the supervisor ends", || !alive(watcher));
    assert!(bench.record().is_none(), "nobody restarted the service");
    assert_eq!(bench.starts(), 1);
    let waited = bench.job(&["wait", &id.to_string()]);
    assert_eq!(waited.status.code(), Some(3), "{}", both(&waited));
}

#[test]
fn a_restart_runs_the_binary_recorded_in_service_json_as_it_is_now() {
    let mut bench = Bench::lasting("binary");
    let installed = bench.path("bin/job");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::copy(JOB, &installed).unwrap();
    bench.program = installed.clone();
    let id = bench.submit(HELD);
    supervisor(&bench, id);
    assert_eq!(
        bench.record().unwrap()["binary"],
        installed.display().to_string()
    );
    fs::remove_file(&installed).unwrap();
    let first = bench.service().unwrap();
    let _ = job_sys::process::kill(first, libc::SIGKILL);
    let errors_file = bench.state().join(format!("jobs/{id}/shim.err"));
    until("the supervisor names the missing program", || {
        fs::read_to_string(&errors_file)
            .unwrap_or_default()
            .contains("that service.json names does not exist")
    });
    let marker = bench.path("replaced.marker");
    let staged = bench.path("bin/job.new");
    fs::write(
        &staged,
        format!(
            "#!/bin/bash\necho started >> {}\nexec -a jobd {JOB} \"$@\"\n",
            marker.display()
        ),
    )
    .unwrap();
    assert!(
        Command::new("chmod")
            .arg("755")
            .arg(&staged)
            .status()
            .unwrap()
            .success()
    );
    fs::rename(&staged, &installed).unwrap();
    until("the replaced program is started", || marker.exists());
    let mut second = first;
    until("the restarted service answers", || {
        second = bench.service().unwrap_or(first);
        second != first && bench.socket().exists() && ping(&bench.socket()).contains("Pong")
    });
    bench.let_go();
    bench.program = PathBuf::from(JOB);
    let waited = bench.job(&["wait", &id.to_string()]);
    assert_eq!(waited.status.code(), Some(3), "{}", both(&waited));
    let notes = shown(&bench, id)["result"]["notes"].to_string();
    assert!(
        notes.contains("could not restart the service that crashed")
            && notes.contains("does not exist"),
        "{notes}"
    );
}

#[test]
fn job_state_migrate_holds_the_start_lock_and_a_starting_client_says_so_and_waits() {
    let bench = Bench::lasting("migrate");
    bench.ok(&["list"]);
    bench.stop();
    let migrate = bench
        .command()
        .env("JOB_FAILPOINT", "state-hold")
        .args(["state", "migrate", "--source"])
        .arg(bench.state())
        .arg("--destination")
        .arg(bench.path("migrated"))
        .arg("--backup")
        .arg(bench.path("backup"))
        .args(["--profile", "ordinary"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    until("the migration holds the start lock", || {
        bench.note().contains("job state migrate")
    });
    let client = bench
        .command()
        .args(["list"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lock = bench.state().join("start.lock");
    until("the client waits for the start lock", || {
        waiters_on(&lock) > 0
    });
    bench.release("state-hold");
    let migrated = migrate.wait_with_output().unwrap();
    assert!(migrated.status.success(), "{}", both(&migrated));
    let answered = client.wait_with_output().unwrap();
    assert!(answered.status.success(), "{}", both(&answered));
    assert!(
        errors(&answered)
            .contains("[job] waiting for the start lock, which job state migrate (pid"),
        "{}",
        both(&answered)
    );
    let refused = bench
        .command()
        .args(["state", "backup", "--source"])
        .arg(bench.state())
        .arg("--destination")
        .arg(bench.path("second-backup"))
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{}", both(&refused));
}

#[test]
fn a_submission_repeated_after_a_crash_is_recorded_once_and_an_unkeyed_change_is_not_repeated() {
    let bench = Bench::lasting("keys");
    let first = bench
        .command()
        .env("JOB_FAILPOINT", "submit-after-publish@1")
        .args(["submit", "--", "true"])
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", both(&first));
    let job = shown(&bench, submitted(&String::from_utf8_lossy(&first.stdout)));
    assert!(
        job["idempotency_key"]
            .as_str()
            .is_some_and(|key| key.starts_with("auto:")),
        "{job}"
    );
    assert_eq!(bench.starts(), 2, "{}", bench.log());
    bench.stop();
    let listed = bench.ok(&["list", "--all", "--format", "tsv"]);
    assert_eq!(listed.lines().count(), 2, "{listed}");
    let held = submitted(&bench.ok(&["create", "--", "true"]));
    bench.stop();
    let before = bench.starts();
    let release = bench
        .command()
        .env("JOB_FAILPOINT", "request-crash@1")
        .args(["release", &held.to_string()])
        .output()
        .unwrap();
    assert_eq!(release.status.code(), Some(125), "{}", both(&release));
    assert!(
        errors(&release).contains("the service ended before it answered; the request may have been carried out, so it is not repeated"),
        "{}",
        both(&release)
    );
    assert_eq!(bench.starts(), before + 1, "{}", bench.log());
}

#[test]
fn features_that_need_a_standing_service_are_refused_at_level_1() {
    let metrics = Bench::with("refuse-metrics", "", "[metrics]\nlisten = '127.0.0.1:0'\n");
    let refused = metrics.job(&["list"]);
    assert_eq!(refused.status.code(), Some(125), "{}", both(&refused));
    assert!(
        errors(&refused).contains("[metrics] listen needs a service that keeps running; at level 1 a scraper would find no endpoint between Jobs"),
        "{}",
        both(&refused)
    );
    assert!(
        !metrics.socket().exists(),
        "a refused start leaves no socket behind"
    );
    assert_eq!(
        metrics
            .log()
            .matches("[metrics] listen needs a service that keeps running")
            .count(),
        1,
        "{}",
        metrics.log()
    );
    let checked = metrics.job(&[
        "config",
        "check",
        metrics.path("config.toml").to_str().unwrap(),
    ]);
    assert_eq!(checked.status.code(), Some(2), "{}", both(&checked));
    assert!(errors(&checked).contains("[metrics] listen needs a service that keeps running"));
    let group = Bench::with("refuse-group", "", "[socket]\ngroup = 'nobody'\n");
    let checked = group.job(&[
        "config",
        "check",
        group.path("config.toml").to_str().unwrap(),
    ]);
    assert_eq!(checked.status.code(), Some(2), "{}", both(&checked));
    assert!(
        errors(&checked)
            .contains("a shared socket needs a service that runs under one account for everyone"),
        "{}",
        both(&checked)
    );
    let managed = Bench::with(
        "refuse-managed",
        "level = 'user'\n",
        "[metrics]\nlisten = '127.0.0.1:0'\n",
    );
    let valid = managed.job(&[
        "config",
        "check",
        managed.path("config.toml").to_str().unwrap(),
    ]);
    assert!(valid.status.success(), "{}", both(&valid));
    let unanswered = managed.job(&["list"]);
    assert_eq!(unanswered.status.code(), Some(125));
    assert!(
        errors(&unanswered).contains("the daemon does not answer")
            && errors(&unanswered).contains("the configuration names the level of the service under [service], so this client does not start it"),
        "{}",
        both(&unanswered)
    );
    assert!(managed.record().is_none());
    let bench = Bench::new("refuse-system", "");
    let system = bench
        .command()
        .env("JOB_SYSTEM", "1")
        .args(["list"])
        .output()
        .unwrap();
    assert_eq!(system.status.code(), Some(125), "{}", both(&system));
    assert!(
        errors(&system).contains("the system service is not running; it is started by the system's service manager (level 3)"),
        "{}",
        both(&system)
    );
    let reload = bench.job(&["config", "reload"]);
    assert_eq!(reload.status.code(), Some(125));
    assert!(
        errors(&reload)
            .contains("the service is not running; it reads the configuration when it starts"),
        "{}",
        both(&reload)
    );
    let completed = bench.job(&["__complete", "job", ""]);
    assert!(completed.status.success(), "{}", both(&completed));
    assert!(
        bench.record().is_none(),
        "completion never starts the service"
    );
    assert!(!bench.state().join("service.log").exists());
}

#[test]
fn a_managed_jobd_never_ends_when_idle_and_doctor_names_the_missing_level() {
    let bench = Bench::new("managed", "idle = '1s'\n");
    let mut child = bench
        .command()
        .args(["daemon", "--foreground", "--level", "user"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("the managed service answers", || {
        bench.socket().exists() && ping(&bench.socket()).contains("Pong")
    });
    assert_eq!(bench.record().unwrap()["level"], "user");
    std::thread::sleep(Duration::from_millis(2500));
    assert!(child.try_wait().unwrap().is_none(), "it ended when idle");
    let doctor = bench.ok(&["doctor"]);
    assert!(
        doctor.contains("a service manager runs or has enabled jobd")
            && doctor.contains("add level = \"user\" under [service] in the configuration"),
        "{doctor}"
    );
    let host = bench.ok(&["host"]);
    assert!(
        host.contains("service: level 2 (user service), pid")
            && host.contains("it does not end when idle"),
        "{host}"
    );
    let refused = bench.job(&["service", "stop"]);
    assert_eq!(refused.status.code(), Some(2), "{}", both(&refused));
    assert!(
        errors(&refused).contains("was started by a service manager, which would start it again"),
        "{}",
        both(&refused)
    );
    let _ = job_sys::process::kill(child.id() as i32, libc::SIGTERM);
    assert!(child.wait().unwrap().success());
    assert!(bench.record().is_none());
}

#[test]
fn a_configuration_file_without_a_level_means_a_managed_service_and_no_file_means_level_1() {
    let bench = Bench::new("upgrade", "level = 'on-demand'\n");
    fs::write(
        bench.path("config.toml"),
        "schema_version = 1\nprofile = 'ordinary'\n",
    )
    .unwrap();
    let managed = bench.job(&["list"]);
    assert_eq!(managed.status.code(), Some(125), "{}", both(&managed));
    assert!(
        errors(&managed).contains("names no level under [service], so a service manager is taken to start the service and this client does not"),
        "{}",
        both(&managed)
    );
    assert!(bench.record().is_none());
    let doctor = bench.job(&["doctor"]);
    assert!(
        both(&doctor).contains("this client never starts the service, because the configuration"),
        "{}",
        both(&doctor)
    );
    let fresh = bench
        .command()
        .env_remove("JOB_CONFIG")
        .args(["list"])
        .output()
        .unwrap();
    assert!(fresh.status.success(), "{}", both(&fresh));
    assert!(
        errors(&fresh).contains("started the job service on demand"),
        "{}",
        both(&fresh)
    );
    let doctor = bench
        .command()
        .env_remove("JOB_CONFIG")
        .arg("doctor")
        .output()
        .unwrap();
    assert!(
        both(&doctor).contains(
            "this client is at level 1 (on demand), because there is no configuration file"
        ),
        "{}",
        both(&doctor)
    );
}

#[test]
fn a_client_inside_a_job_of_another_state_starts_its_own_service_and_says_where_it_lives() {
    let outer = Bench::lasting("outer");
    let inner = Bench::lasting("inner");
    let script = format!(
        "env JOB_STATE_DIR={state} JOB_RUNTIME_DIR={run} JOB_CONFIG={config} {JOB} list > inner.out 2>&1; echo $? > inner.status",
        state = inner.state().display(),
        run = inner.path("run").display(),
        config = inner.path("config.toml").display(),
    );
    let id = outer.submit(&script);
    let waited = outer.job(&["wait", &id.to_string()]);
    assert!(waited.status.success(), "{}", both(&waited));
    let said = fs::read_to_string(outer.path("work/inner.out")).unwrap();
    assert_eq!(
        fs::read_to_string(outer.path("work/inner.status"))
            .unwrap()
            .trim(),
        "0",
        "{said}"
    );
    assert!(
        said.contains(&format!(
            "note: this command runs inside Job {id} of {}",
            outer.state().display()
        )),
        "{said}"
    );
    assert_eq!(inner.starts(), 1, "{}", inner.log());
}

#[test]
fn the_hook_and_job_remote_start_the_service_by_the_same_rule() {
    let bench = Bench::lasting("hook");
    let mut hook = bench
        .command()
        .args(["hook"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"command": "cargo test"}"#)
        .unwrap();
    let answered = hook.wait_with_output().unwrap();
    let answer: Value = serde_json::from_slice(&answered.stdout).unwrap();
    assert_eq!(answer["decision"], "rewrite", "{answer}");
    assert_eq!(bench.starts(), 1);
    bench.stop();
    let probe = bench
        .command()
        .args(["remote"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut probe = probe;
    probe
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"protocol\":0,\"op\":\"Host\"}\n")
        .unwrap();
    let said = probe.wait_with_output().unwrap();
    let protocol: u32 = errors(&said)
        .split("speaks job protocol ")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .and_then(|number| number.trim().parse().ok())
        .unwrap();
    let mut remote = bench
        .command()
        .args(["remote"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    remote
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{{\"protocol\":{protocol},\"op\":\"Host\"}}\n").as_bytes())
        .unwrap();
    let hosted = remote.wait_with_output().unwrap();
    assert!(hosted.status.success(), "{}", both(&hosted));
    assert!(
        !errors(&hosted).contains("started the job service"),
        "job remote starts quietly"
    );
    assert_eq!(bench.starts(), 2, "{}", bench.log());
}

#[test]
fn a_failed_start_is_reported_with_the_service_reason_and_status_125() {
    let bench = Bench::with("failed-start", "", "profile = 'nonsense'\n");
    let _ = fs::write(
        bench.path("config.toml"),
        "schema_version = 1\n[service]\nlevel = 'on-demand'\n[cgroup]\nrequired = true\n",
    );
    let failed = bench.job(&["list"]);
    assert_eq!(failed.status.code(), Some(125), "{}", both(&failed));
    assert!(
        errors(&failed).contains("the service started on demand did not start:")
            && errors(&failed).contains("error job daemon:"),
        "{}",
        both(&failed)
    );
    assert!(bench.record().is_none());
}

#[test]
fn german_says_du() {
    let bench = Bench::lasting("german");
    let output = bench
        .command()
        .env("LC_ALL", "de_DE.UTF-8")
        .env("JOB_SYSTEM", "1")
        .args(["list"])
        .output()
        .unwrap();
    assert!(
        errors(&output).contains(
            "der Systemdienst läuft nicht; ihn startet der Dienstverwalter des Systems (Stufe 3)"
        ),
        "{}",
        both(&output)
    );
    let started = bench
        .command()
        .env("LC_ALL", "de_DE.UTF-8")
        .args(["list"])
        .output()
        .unwrap();
    assert!(
        errors(&started).contains("den job-Dienst bei Bedarf gestartet (Stufe 1)"),
        "{}",
        both(&started)
    );
}
