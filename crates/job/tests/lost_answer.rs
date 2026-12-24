#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test or a benchmark ends at the first result it does not expect"
)]
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const PATIENCE: Duration = Duration::from_secs(120);
const ASKING: Duration = Duration::from_secs(15);
const RETURNING: Duration = Duration::from_secs(5);
const SLACK: Duration = Duration::from_millis(500);
const PROTOCOL: u32 = 20;
const UNKNOWN: Option<i32> = Some(76);
const REFUSED: Option<i32> = Some(125);
const LOSSES: usize = 3;
const CONNECTIONS: usize = 5;
const HOLDING: Duration = Duration::from_secs(3);
const KEPT_ASKING: Duration = Duration::from_secs(300);
const ONCE: &str = "echo run >> runs";

struct Bench {
    base: PathBuf,
    child: Option<Child>,
}

impl Bench {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("job-lost-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("work")).unwrap();
        fs::write(
            base.join("config.toml"),
            "schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n",
        )
        .unwrap();
        Self { base, child: None }
    }

    fn serving(name: &str, failpoint: &str) -> Self {
        let mut bench = Self::new(name);
        bench.start(failpoint);
        bench
    }

    fn state(&self) -> PathBuf {
        self.base.join("state")
    }

    fn socket(&self) -> PathBuf {
        self.state().join("daemon.sock")
    }

    fn start(&mut self, failpoint: &str) {
        let mut command = self.command(&["daemon"]);
        command
            .env("JOB_CGROUP_ROOT", self.base.join("absent-cgroup"))
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.base.join("daemon.err"))
                    .unwrap(),
            ));
        if !failpoint.is_empty() {
            command.env("JOB_FAILPOINT", failpoint);
        }
        self.child = Some(command.spawn().unwrap());
        let deadline = Instant::now() + PATIENCE;
        while !answers(&self.socket()) {
            let ended = self.child.as_mut().unwrap().try_wait().unwrap();
            assert!(
                ended.is_none() && Instant::now() < deadline,
                "the service did not start: {}",
                self.errors()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn errors(&self) -> String {
        fs::read_to_string(self.base.join("daemon.err")).unwrap_or_default()
    }

    fn ended(&mut self) {
        let mut child = self.child.take().unwrap();
        let deadline = Instant::now() + PATIENCE;
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the service did not end");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill(&mut self) {
        self.child.as_mut().unwrap().kill().unwrap();
        self.ended();
    }

    fn stop(&mut self) {
        let pid = self.child.as_ref().unwrap().id();
        job_sys::process::kill(pid.try_into().unwrap(), libc::SIGTERM).unwrap();
        self.ended();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_job"));
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.base.join("work"))
            .env("LC_ALL", "C")
            .env("JOB_SESSION", "lost-answer")
            .env("JOB_CONFIG", self.base.join("config.toml"))
            .env("JOB_STATE_DIR", self.state())
            .current_dir(self.base.join("work"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn through(&self, front: &Front, args: &[&str]) -> Command {
        let mut command = self.command(args);
        command.env("JOB_RUNTIME_DIR", &front.directory);
        command
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = finish(self.command(args).spawn().unwrap());
        assert!(output.status.success(), "{args:?}: {}", both(&output));
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn record(&self, id: &str) -> Value {
        let output = finish(self.command(&["show", id, "--json"]).spawn().unwrap());
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", both(&output)))
    }

    fn ids(&self) -> Vec<String> {
        self.ok(&["list", "--all", "--format", "tsv"])
            .lines()
            .skip(1)
            .map(|line| line.split('\t').next().unwrap().to_owned())
            .collect()
    }

    fn jobs(&self) -> usize {
        self.ids().len()
    }

    fn runs(&self) -> usize {
        fs::read_to_string(self.base.join("work/runs"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn front(&self, name: &str, target: Option<PathBuf>, rule: Rule) -> Front {
        Front::open(&self.base.join(name), target, rule)
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[derive(Clone, Copy)]
enum Fate {
    Answer,
    Lose,
    Cut,
    Unread,
    Held,
    Aged,
    Partly,
    Refuse,
    Gone,
}

type Rule = fn(usize) -> Fate;

struct Front {
    directory: PathBuf,
    asked: Arc<Mutex<Vec<Value>>>,
    unread: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Front {
    fn open(directory: &Path, target: Option<PathBuf>, rule: Rule) -> Self {
        fs::create_dir_all(directory).unwrap();
        let socket = directory.join("job.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let unread = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (asked, stop) = (Arc::clone(&asked), Arc::clone(&stop));
            let unread = Arc::clone(&unread);
            std::thread::spawn(move || {
                let mut number = 0;
                while !stop.load(Ordering::Relaxed) {
                    if events(&listener, 50) == 0 {
                        continue;
                    }
                    let (stream, _) = listener.accept().unwrap();
                    if events(&stream, 10_000) & (libc::POLLIN | libc::POLLHUP) != libc::POLLIN {
                        continue;
                    }
                    let fate = rule(number);
                    number += 1;
                    if matches!(fate, Fate::Held) {
                        std::thread::sleep(HOLDING);
                    }
                    if matches!(fate, Fate::Unread | Fate::Held) {
                        unread.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if matches!(fate, Fate::Partly) {
                        let mut few = [0u8; 64];
                        let _ = (&stream).read(&mut few);
                        continue;
                    }
                    let mut line = String::new();
                    BufReader::new(&stream).read_line(&mut line).unwrap();
                    asked
                        .lock()
                        .unwrap()
                        .push(serde_json::from_str(&line).unwrap());
                    if matches!(fate, Fate::Aged) {
                        std::thread::sleep(KEPT_ASKING + HOLDING);
                        continue;
                    }
                    if matches!(fate, Fate::Gone) {
                        fs::remove_file(&socket).unwrap();
                        return;
                    }
                    if matches!(fate, Fate::Refuse) {
                        let _ = writeln!(
                            &stream,
                            "{}",
                            json!({"Error": {"message": "refused for the test"}})
                        );
                        continue;
                    }
                    let Some(target) = target.clone() else {
                        continue;
                    };
                    if matches!(fate, Fate::Answer) {
                        std::thread::spawn(move || {
                            let _ = (&stream).write_all(&relayed(&target, &line));
                        });
                        continue;
                    }
                    let answer = relayed(&target, &line);
                    if matches!(fate, Fate::Cut) {
                        let _ = (&stream).write_all(&answer[..answer.len() / 2]);
                    }
                }
            })
        };
        Self {
            directory: directory.to_path_buf(),
            asked,
            unread,
            stop,
            thread: Some(thread),
        }
    }

    fn submissions(&self) -> Vec<Value> {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|wire| submission(wire).is_some())
            .cloned()
            .collect()
    }
}

impl Drop for Front {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn submission(wire: &Value) -> Option<&Value> {
    let request = &wire["Versioned"]["request"];
    request.get("Submit").or_else(|| request.get("Create"))
}

fn events(socket: &impl AsRawFd, limit_ms: i32) -> i16 {
    let mut watched = [libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    let _ = job_sys::process::poll(&mut watched, limit_ms);
    watched[0].revents
}

fn relayed(target: &Path, line: &str) -> Vec<u8> {
    let mut stream = UnixStream::connect(target).unwrap();
    stream.write_all(line.as_bytes()).unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).unwrap();
    answer
}

fn answers(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut answer = String::new();
    writeln!(stream, "\"Ping\"").is_ok()
        && stream.read_to_string(&mut answer).is_ok()
        && answer.contains("Pong")
}

fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + PATIENCE;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the client did not end");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn timed(mut command: Command) -> (Output, Duration) {
    let since = Instant::now();
    let output = finish(command.spawn().unwrap());
    (output, since.elapsed())
}

fn both(output: &Output) -> String {
    format!(
        "{} {}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn errors(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn printed(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn automatic(key: &Value) -> bool {
    key.as_str()
        .and_then(|key| key.strip_prefix("auto:"))
        .is_some_and(|hex| {
            hex.len() == 32
                && hex
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

fn named_key(text: &str) -> String {
    let at = text
        .find("auto:")
        .unwrap_or_else(|| panic!("no automatic key in {text:?}"));
    let hex: String = text[at + 5..]
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect();
    format!("auto:{hex}")
}

fn crash(name: &str, point: &str, stale: bool, wanted: i32, args: &[&str]) -> (Bench, Output) {
    let mut bench = Bench::serving(name, point);
    let client = bench.command(args).spawn().unwrap();
    bench.ended();
    if !stale {
        fs::remove_file(bench.socket()).unwrap();
    }
    std::thread::sleep(Duration::from_millis(700));
    bench.start("");
    let output = finish(client);
    assert_eq!(output.status.code(), Some(wanted), "{}", both(&output));
    assert!(
        !errors(&output).contains("no new Job was added"),
        "{}",
        both(&output)
    );
    let ids = bench.ids();
    assert_eq!(ids.len(), 1, "{}", both(&output));
    let key = &bench.record(&ids[0])["idempotency_key"];
    assert!(automatic(key), "{key}");
    (bench, output)
}

#[test]
fn a_submission_the_service_recorded_before_it_crashed_runs_once() {
    let (bench, output) = crash(
        "submit-published",
        "submit-after-publish@1",
        true,
        0,
        &["submit", "--", "sh", "-c", ONCE],
    );
    assert_eq!(printed(&output), "1");
    bench.ok(&["wait", "1"]);
    assert_eq!(bench.runs(), 1);
}

#[test]
fn a_submission_whose_key_alone_was_recorded_before_the_crash_runs_once() {
    let (bench, output) = crash(
        "submit-indexed",
        "submit-after-index@1",
        false,
        0,
        &["submit", "--", "sh", "-c", ONCE],
    );
    let id = printed(&output);
    bench.ok(&["wait", &id]);
    assert_eq!(bench.runs(), 1);
}

#[test]
fn a_run_whose_service_crashed_ends_with_the_status_of_the_one_job() {
    for (failpoint, stale) in [
        ("submit-after-publish@1", false),
        ("submit-after-index@1", true),
    ] {
        let (bench, output) = crash(
            &format!("run-{stale}"),
            failpoint,
            stale,
            7,
            &[
                "run",
                "--",
                "sh",
                "-c",
                "echo run >> runs; echo said; exit 7",
            ],
        );
        assert_eq!(printed(&output), "said");
        assert_eq!(bench.runs(), 1);
    }
}

#[test]
fn a_create_whose_service_crashed_leaves_one_held_job() {
    for (failpoint, stale) in [
        ("submit-after-publish@1", true),
        ("submit-after-index@1", false),
    ] {
        let (bench, output) = crash(
            &format!("create-{stale}"),
            failpoint,
            stale,
            0,
            &["create", "--", "sh", "-c", ONCE],
        );
        assert_eq!(bench.record(&printed(&output))["state"], "Held");
        assert_eq!(bench.runs(), 0);
    }
}

#[test]
fn many_submissions_across_a_crash_are_each_recorded_and_run_once() {
    const CLIENTS: usize = 24;
    let mut bench = Bench::serving("many", "submit-after-publish@8");
    let clients: Vec<Child> = (0..CLIENTS)
        .map(|number| {
            bench
                .command(&[
                    "submit",
                    "--",
                    "sh",
                    "-c",
                    &format!("echo {number} >> runs"),
                ])
                .spawn()
                .unwrap()
        })
        .collect();
    bench.ended();
    bench.start("");
    let outputs: Vec<Output> = clients.into_iter().map(finish).collect();
    for output in &outputs {
        assert!(output.status.success(), "{}", both(output));
    }
    let ids: BTreeSet<String> = outputs.iter().map(printed).collect();
    assert_eq!(ids.len(), CLIENTS);
    assert_eq!(bench.jobs(), CLIENTS);
    for id in &ids {
        bench.ok(&["wait", id]);
    }
    let text = fs::read_to_string(bench.base.join("work/runs")).unwrap();
    let mut ran: Vec<usize> = text.lines().map(|line| line.parse().unwrap()).collect();
    ran.sort_unstable();
    assert_eq!(ran, (0..CLIENTS).collect::<Vec<_>>());
}

#[test]
fn a_submission_is_asked_again_with_the_same_key_until_an_answer_arrives() {
    let bench = Bench::serving("again", "");
    let rules: [(&str, Rule, usize); 3] = [
        (
            "twice",
            |number| {
                if number < 2 { Fate::Lose } else { Fate::Answer }
            },
            3,
        ),
        (
            "cut",
            |number| {
                if number < 1 { Fate::Cut } else { Fate::Answer }
            },
            2,
        ),
        (
            "unread",
            |number| {
                if number < 2 {
                    Fate::Unread
                } else {
                    Fate::Answer
                }
            },
            1,
        ),
    ];
    for (index, (name, rule, read)) in rules.into_iter().enumerate() {
        let front = bench.front(name, Some(bench.socket()), rule);
        let output = finish(
            bench
                .through(&front, &["submit", "--", "sh", "-c", ONCE])
                .spawn()
                .unwrap(),
        );
        assert_eq!(output.status.code(), Some(0), "{name}: {}", both(&output));
        bench.ok(&["wait", &printed(&output)]);
        assert_eq!(bench.jobs(), index + 1, "{name}");
        assert_eq!(bench.runs(), index + 1, "{name}");
        let wires = front.submissions();
        assert_eq!(wires.len(), read, "{name}");
        assert!(wires.iter().all(|wire| *wire == wires[0]), "{name}");
        assert!(
            automatic(&submission(&wires[0]).unwrap()["idempotency_key"]),
            "{name}: {}",
            wires[0]
        );
    }
}

#[test]
fn two_equal_submissions_have_keys_of_their_own_and_stay_two_jobs() {
    let bench = Bench::serving("equal", "");
    let ids: Vec<String> = (0..2)
        .map(|_| {
            let output = finish(
                bench
                    .command(&["submit", "--", "sh", "-c", ONCE])
                    .spawn()
                    .unwrap(),
            );
            assert!(output.status.success(), "{}", both(&output));
            assert_eq!(errors(&output), "");
            printed(&output)
        })
        .collect();
    let keys: Vec<Value> = ids
        .iter()
        .map(|id| bench.record(id)["idempotency_key"].clone())
        .collect();
    assert!(keys.iter().all(automatic), "{keys:?}");
    assert_ne!(keys[0], keys[1]);
    for id in &ids {
        bench.ok(&["wait", id]);
    }
    assert_eq!(bench.jobs(), 2);
    assert_eq!(bench.runs(), 2);
}

#[test]
fn a_submission_that_stays_unanswered_ends_with_76_and_names_its_key() {
    struct Case {
        name: &'static str,
        args: &'static [&'static str],
        rule: Rule,
        locale: &'static str,
        read: usize,
    }
    fn case(name: &'static str, args: &'static [&'static str], rule: Rule, read: usize) -> Case {
        Case {
            name,
            args,
            rule,
            locale: "C",
            read,
        }
    }
    let bench = Bench::new("unknown");
    let lose: Rule = |_| Fate::Lose;
    let mut cases = vec![
        case("submit", &["submit", "--", "true"], lose, LOSSES),
        case("run", &["run", "--", "true"], lose, LOSSES),
        case(
            "submit-json",
            &["submit", "--format", "json", "--", "true"],
            lose,
            LOSSES,
        ),
        case(
            "create-json",
            &["create", "--format", "json", "--", "true"],
            lose,
            LOSSES,
        ),
        case(
            "run-json",
            &["run", "--format", "json", "--", "true"],
            lose,
            LOSSES,
        ),
        case(
            "named",
            &["submit", "--idempotency-key", "nightly.1", "--", "true"],
            lose,
            LOSSES,
        ),
        case("gone", &["submit", "--", "true"], |_| Fate::Gone, 1),
        case(
            "then-unread",
            &["submit", "--", "true"],
            |number| if number < 1 { Fate::Lose } else { Fate::Unread },
            1,
        ),
        case(
            "then-refused",
            &["submit", "--format", "json", "--", "true"],
            |number| if number < 1 { Fate::Lose } else { Fate::Refuse },
            2,
        ),
    ];
    cases.push(Case {
        name: "german",
        locale: "de_DE.UTF-8",
        ..case("", &["submit", "--", "true"], lose, LOSSES)
    });
    let said: Vec<(&str, String)> = std::thread::scope(|scope| {
        let clients: Vec<_> = cases
            .iter()
            .map(|case| {
                let bench = &bench;
                scope.spawn(move || {
                    let front = bench.front(case.name, None, case.rule);
                    let mut command = bench.through(&front, case.args);
                    command.env("LC_ALL", case.locale);
                    let (output, took) = timed(command);
                    let context = format!("{} after {took:?}: {}", case.name, both(&output));
                    assert_eq!(output.status.code(), UNKNOWN, "{context}");
                    let wires = front.submissions();
                    assert!(wires.iter().all(|wire| *wire == wires[0]), "{context}");
                    let key = submission(&wires[0]).unwrap()["idempotency_key"].clone();
                    if case.name == "named" {
                        assert_eq!(key, "nightly.1");
                    } else {
                        assert!(automatic(&key), "{context}: {key}");
                    }
                    let key = key.as_str().unwrap().to_owned();
                    assert_eq!(wires.len(), case.read, "{context}");
                    if matches!(case.name, "gone" | "then-unread") {
                        assert!(
                            took >= ASKING - SLACK && took < 2 * ASKING,
                            "{context}: the client asks for {ASKING:?}"
                        );
                    } else {
                        assert!(took < ASKING - SLACK, "{context}");
                    }
                    let text = errors(&output);
                    assert!(
                        text.contains(&key) && text.contains("--idempotency-key"),
                        "{context}"
                    );
                    if case.args.contains(&"json") {
                        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
                        let data = &document["data"];
                        if case.args[0] == "run" {
                            assert_eq!(document["kind"], "run", "{document}");
                            assert_eq!(data["job"], Value::Null, "{document}");
                        } else {
                            assert_eq!(document["kind"], "error", "{document}");
                            assert_eq!(data["command"], case.args[0], "{document}");
                        }
                        assert_eq!(data["outcome"], "unknown", "{document}");
                        assert_eq!(data["exit_status"], 76, "{document}");
                        assert!(
                            data["error"]
                                .as_str()
                                .is_some_and(|text| text.contains(&key)),
                            "{document}"
                        );
                    } else {
                        assert_eq!(printed(&output), "", "{context}");
                    }
                    (case.name, text.replace(&key, "KEY"))
                })
            })
            .collect();
        clients
            .into_iter()
            .map(|client| client.join().unwrap())
            .collect()
    });
    let of = |name: &str| &said.iter().find(|(case, _)| *case == name).unwrap().1;
    assert_ne!(of("submit"), of("german"), "the message has a translation");
}

#[test]
fn asking_with_the_key_of_the_message_returns_the_job_that_was_recorded() {
    let bench = Bench::serving("key", "");
    let front = bench.front("front", Some(bench.socket()), |_| Fate::Lose);
    let (output, _) = timed(bench.through(&front, &["submit", "--", "sh", "-c", ONCE]));
    assert_eq!(output.status.code(), UNKNOWN, "{}", both(&output));
    assert_eq!(bench.jobs(), 1);
    let key = named_key(&errors(&output));
    let id = bench.ok(&["submit", "--idempotency-key", &key, "--", "sh", "-c", ONCE]);
    assert_eq!(bench.record(&id)["idempotency_key"], key.as_str());
    bench.ok(&["wait", &id]);
    assert_eq!(bench.jobs(), 1);
    assert_eq!(bench.runs(), 1);
}

#[test]
fn the_kernel_tells_a_request_that_was_read_from_one_that_was_not() {
    let bench = Bench::new("kernel");
    let socket = bench.base.join("own.sock");
    for (read, wanted) in [
        (Some(64), Ok(0)),
        (Some(10), Err(io::ErrorKind::ConnectionReset)),
        (Some(0), Err(io::ErrorKind::ConnectionReset)),
        (None, Err(io::ErrorKind::ConnectionReset)),
    ] {
        let listener = UnixListener::bind(&socket).unwrap();
        let mut client = UnixStream::connect(&socket).unwrap();
        client.write_all(&[b'x'; 64]).unwrap();
        if let Some(count) = read {
            let (mut stream, _) = listener.accept().unwrap();
            stream.read_exact(&mut vec![0; count]).unwrap();
        }
        drop(listener);
        fs::remove_file(&socket).unwrap();
        let ended = client.read(&mut [0; 8]).map_err(|error| error.kind());
        assert_eq!(ended, wanted, "{read:?}");
    }
}

fn surely_not_carried_out(name: &str, output: &Output, took: Duration, within: Duration) {
    let context = format!("{name} after {took:?}: {}", both(output));
    assert_eq!(output.status.code(), REFUSED, "{context}");
    assert!(
        !both(output).contains("may have been carried out"),
        "{context}"
    );
    assert!(took < within, "{context}");
}

#[test]
fn a_request_the_service_never_read_whole_is_not_called_carried_out() {
    let bench = Bench::new("unread");
    let unread = bench.front("unread", None, |_| Fate::Unread);
    let (output, took) =
        timed(bench.through(&unread, &["submit", "--format", "json", "--", "true"]));
    surely_not_carried_out("unread", &output, took, ASKING - SLACK);
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["data"]["outcome"], "service_error", "{document}");
    assert_eq!(document["data"]["exit_status"], 125, "{document}");

    let partly = bench.front("partly", None, |_| Fate::Partly);
    let mut command = bench.through(&partly, &["submit", "--", "true"]);
    for number in 0..8 {
        command.env(format!("BULK_{number}"), "x".repeat(100_000));
    }
    let (output, took) = timed(command);
    surely_not_carried_out("partly", &output, took, ASKING - SLACK);
}

#[test]
fn a_connection_a_failed_start_never_accepted_ends_the_client_at_once() {
    let bench = Bench::new("backlog");
    fs::create_dir_all(bench.state()).unwrap();
    let listener = UnixListener::bind(bench.socket()).unwrap();
    let client = bench.command(&["submit", "--", "true"]).spawn().unwrap();
    let deadline = Instant::now() + PATIENCE;
    while events(&listener, 100) == 0 {
        assert!(Instant::now() < deadline, "the client did not connect");
    }
    std::thread::sleep(Duration::from_millis(300));
    fs::remove_file(bench.socket()).unwrap();
    let since = Instant::now();
    drop(listener);
    let output = finish(client);
    surely_not_carried_out("backlog", &output, since.elapsed(), RETURNING - SLACK);
}

#[test]
fn a_refusal_without_a_lost_answer_stays_125_and_is_not_repeated() {
    let bench = Bench::new("refused");
    let front = bench.front("front", None, |_| Fate::Refuse);
    let (output, took) = timed(bench.through(&front, &["run", "--format", "json", "--", "true"]));
    surely_not_carried_out("refused", &output, took, ASKING - SLACK);
    assert!(
        errors(&output).contains("refused for the test"),
        "{}",
        both(&output)
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["data"]["outcome"], "service_error", "{document}");
    assert_eq!(front.submissions().len(), 1);
}

#[test]
fn another_change_whose_answer_is_lost_is_asked_once_and_stays_125() {
    let bench = Bench::new("unkeyed");
    let front = bench.front("front", None, |_| Fate::Lose);
    let (output, took) = timed(bench.through(&front, &["cancel", "7"]));
    assert_eq!(output.status.code(), REFUSED, "{}", both(&output));
    assert!(
        errors(&output).contains("the request may have been carried out, so it is not repeated"),
        "{}",
        both(&output)
    );
    assert!(took < ASKING - SLACK, "{took:?}");
    assert_eq!(front.asked.lock().unwrap().len(), 1);
}

#[test]
fn a_submission_waits_for_a_crashed_service_that_comes_back() {
    let mut bench = Bench::serving("back", "");
    bench.kill();
    assert!(bench.state().join("service.json").is_file());
    let client = bench
        .command(&["submit", "--", "sh", "-c", ONCE])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    bench.start("");
    let output = finish(client);
    assert_eq!(output.status.code(), Some(0), "{}", both(&output));
    bench.ok(&["wait", &printed(&output)]);
    assert_eq!(bench.jobs(), 1);
    assert_eq!(bench.runs(), 1);
}

fn start_ticks() -> u64 {
    let stat = fs::read_to_string("/proc/self/stat").unwrap();
    let (_, rest) = stat.rsplit_once(')').unwrap();
    rest.split_whitespace().nth(19).unwrap().parse().unwrap()
}

#[test]
fn only_a_service_that_crashed_is_waited_for_and_for_five_seconds() {
    let mut bench = Bench::serving("absent", "");
    let file = bench.state().join("service.json");
    let text = fs::read_to_string(&file).unwrap();
    bench.stop();
    assert!(!file.exists(), "a clean stop removes service.json");
    let mut dead: Value = serde_json::from_str(&text).unwrap();
    dead["socket"] = json!(bench.base.join("nowhere.sock"));
    let mut reused = dead.clone();
    reused["pid"] = json!(std::process::id());
    reused["start_ticks"] = json!(start_ticks() + 1);
    let mut living = reused.clone();
    living["start_ticks"] = json!(start_ticks());
    let cases = [
        ("crashed", Some(dead.to_string()), true),
        ("reused", Some(reused.to_string()), true),
        ("living", Some(living.to_string()), false),
        ("stopped", None, false),
        ("empty", Some(String::new()), false),
        ("damaged", Some("{\"version\": 1".to_owned()), false),
    ];
    std::thread::scope(|scope| {
        for (name, content, waits) in &cases {
            let bench = &bench;
            scope.spawn(move || {
                let state = bench.base.join(format!("state-{name}"));
                fs::create_dir(&state).unwrap();
                if let Some(content) = content {
                    fs::write(state.join("service.json"), content).unwrap();
                }
                let mut command = bench.command(&["submit", "--", "true"]);
                command.env("JOB_STATE_DIR", &state);
                let (output, took) = timed(command);
                let within = if *waits {
                    ASKING - SLACK
                } else {
                    RETURNING - SLACK
                };
                surely_not_carried_out(name, &output, took, within);
                assert!(
                    *waits || errors(&output).contains("the daemon does not answer"),
                    "{name}: {}",
                    both(&output)
                );
                assert_eq!(took >= RETURNING - SLACK, *waits, "{name}: {took:?}");
            });
        }
    });
}

#[test]
fn a_submission_through_job_remote_is_asked_again_too() {
    let bench = Bench::serving("remote", "");
    let front = bench.front("front", Some(bench.socket()), |number| {
        if number < 1 { Fate::Lose } else { Fate::Answer }
    });
    let mut remote = bench
        .through(&front, &["remote"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let envelope = json!({"protocol": PROTOCOL, "op": {"Submit": {
        "argv": ["sh", "-c", ONCE],
        "dir": null,
        "declared": {"devices": []},
        "session": "far",
        "send": false
    }}});
    writeln!(remote.stdin.take().unwrap(), "{envelope}").unwrap();
    let output = finish(remote);
    assert_eq!(output.status.code(), Some(0), "{}", both(&output));
    let submitted: Value = serde_json::from_slice(&output.stdout).unwrap();
    let id = submitted["id"].to_string();
    bench.ok(&["wait", &id]);
    assert_eq!(bench.jobs(), 1);
    assert_eq!(bench.runs(), 1);
    let key = &bench.record(&id)["idempotency_key"];
    assert!(automatic(key), "{key}");
}

fn dead_service(state: &Path, socket: &Path) {
    let mut ended = Command::new("true").spawn().unwrap();
    let pid = ended.id();
    ended.wait().unwrap();
    fs::create_dir_all(state).unwrap();
    fs::write(
        state.join("service.json"),
        json!({
            "version": 1, "pid": pid, "start_ticks": 1, "started_ms": 1,
            "socket": socket, "socket_source": "state", "binary": "/bin/true", "level": "user"
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn a_crashed_service_whose_starts_fail_slowly_is_not_asked_five_times() {
    let bench = Bench::new("slow");
    let front = bench.front("front", None, |_| Fate::Held);
    dead_service(&bench.state(), &front.directory.join("job.sock"));
    let (output, took) = timed(bench.through(&front, &["submit", "--", "true"]));
    let least = RETURNING - SLACK;
    surely_not_carried_out("slow", &output, took, 4 * HOLDING);
    assert!(took >= least, "{took:?}");
    let unread = front.unread.load(Ordering::Relaxed);
    assert!((2..CONNECTIONS).contains(&unread), "{unread} connections");
}

struct Unwritable(PathBuf);

impl Unwritable {
    fn archive(bench: &Bench) -> Option<Self> {
        if job_sys::ids::euid() == 0 {
            eprintln!("skipped: root writes into a directory without write permission");
            return None;
        }
        let archive = bench.state().join("archive");
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o500)).unwrap();
        Some(Self(archive))
    }
}

impl Drop for Unwritable {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

#[test]
fn a_submission_is_taken_once_while_an_ended_job_cannot_be_filed() {
    let mut bench = Bench::serving("unfiled", "");
    let Some(archive) = Unwritable::archive(&bench) else {
        return;
    };
    let first = bench.ok(&["submit", "--", "true"]);
    bench.ok(&["wait", &first]);
    bench.stop();
    bench.start("");
    assert_eq!(bench.jobs(), 1);
    let second = bench.ok(&["submit", "--", "sh", "-c", ONCE]);
    bench.ok(&["wait", &second]);
    drop(archive);
    bench.kill();
    bench.start("");
    assert_eq!(bench.jobs(), 2);
    for id in [&first, &second] {
        assert_eq!(bench.record(id)["state"], "Succeeded");
    }
    assert_eq!(bench.runs(), 1);
}

#[test]
fn a_key_finds_its_job_while_the_archive_takes_no_ended_job() {
    let bench = Bench::serving("untaken", "");
    let Some(_archive) = Unwritable::archive(&bench) else {
        return;
    };
    let args = [
        "submit",
        "--idempotency-key",
        "nightly.1",
        "--",
        "sh",
        "-c",
        ONCE,
    ];
    let first = bench.ok(&args);
    bench.ok(&["wait", &first]);
    let second = bench.ok(&args);
    bench.ok(&["wait", &second]);
    assert_eq!(second, first);
    assert_eq!(bench.runs(), 1);
}

#[test]
fn a_key_whose_job_cannot_be_read_adds_no_second_one() {
    let bench = Bench::serving("unreadable", "");
    let args = [
        "submit",
        "--idempotency-key",
        "nightly.1",
        "--",
        "sh",
        "-c",
        ONCE,
    ];
    let first = bench.ok(&args);
    bench.ok(&["wait", &first]);
    let segment = bench.state().join("archive/arc-0000000001.seg");
    let away = bench.base.join("away.seg");
    let deadline = Instant::now() + PATIENCE;
    while !segment.exists() {
        assert!(Instant::now() < deadline, "the Job was not filed");
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::rename(&segment, &away).unwrap();
    let (output, _) = timed(bench.command(&args));
    assert_eq!(output.status.code(), REFUSED, "{}", both(&output));
    assert!(
        errors(&output).contains("its record cannot be read"),
        "{}",
        both(&output)
    );
    fs::rename(&away, &segment).unwrap();
    assert_eq!(bench.ok(&args), first);
    assert_eq!(bench.jobs(), 1);
    assert_eq!(bench.runs(), 1);
}

#[test]
#[ignore = "waits five minutes, the time a client repeats an automatic key"]
fn a_submission_older_than_its_key_is_promised_is_not_sent_again() {
    let bench = Bench::new("aged");
    let front = bench.front("front", None, |_| Fate::Aged);
    let output = bench
        .through(&front, &["submit", "--", "true"])
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap();
    assert_eq!(output.status.code(), UNKNOWN, "{}", both(&output));
    assert_eq!(front.submissions().len(), 1);
    let text = errors(&output);
    named_key(&text);
    assert!(
        text.contains("job list --all") && !text.contains("--idempotency-key"),
        "{text}"
    );
}
