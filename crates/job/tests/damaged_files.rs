#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test or a benchmark ends at the first result it does not expect"
)]
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[expect(
    dead_code,
    reason = "the module is shared by several test targets, each uses a different part"
)]
mod support;

const JOB: &str = env!("CARGO_BIN_EXE_job");
const CONFIG: &str = "schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n";
const BROKEN: [&[u8]; 6] = [
    b"",
    b"{",
    b"[]",
    b"\xff\xfe\0",
    b"{\"schema_version\":99}",
    b"{\"schema_version\":1,\"boot",
];

#[derive(Clone, Copy, Debug)]
enum End {
    Clean,
    Killed,
}

struct Bench {
    base: PathBuf,
    child: Option<Child>,
}

impl Bench {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("job-beside-log-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("work")).unwrap();
        let bench = Self { base, child: None };
        bench.configure("");
        bench
    }

    fn configure(&self, extra: &str) {
        fs::write(self.base.join("config.toml"), format!("{CONFIG}{extra}")).unwrap();
    }

    fn state(&self) -> PathBuf {
        self.base.join("state")
    }

    fn blobs(&self) -> PathBuf {
        self.state().join("blobs")
    }

    fn work(&self, name: &str) -> PathBuf {
        self.base.join("work").join(name)
    }

    fn setting(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("JOB_STATE_LOG_SEGMENT", "262144")
            .env("JOB_STATE_LOG_CHECK", "1")
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.base.join("work"))
            .env("LC_ALL", "C")
            .env("JOB_SESSION", "beside")
            .env("JOB_CONFIG", self.base.join("config.toml"))
            .env("JOB_STATE_DIR", self.state())
            .env("JOB_RUNTIME_DIR", self.base.join("run"))
            .env("JOB_CGROUP_ROOT", self.base.join("absent-cgroup"))
            .current_dir(self.base.join("work"));
        command
    }

    fn command(&self) -> Command {
        self.setting(JOB)
    }

    fn errors(&self) -> String {
        fs::read_to_string(self.base.join("daemon.err")).unwrap_or_default()
    }

    fn named(&self, text: &str) {
        assert!(
            self.errors().contains(text),
            "the log of the service does not name {text}: {}",
            self.errors()
        );
    }

    fn pong(&self) -> bool {
        let Ok(mut stream) = UnixStream::connect(self.base.join("run/job.sock")) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
        let mut answer = String::new();
        writeln!(stream, "\"Ping\"").is_ok()
            && stream.read_to_string(&mut answer).is_ok()
            && answer.contains("Pong")
    }

    fn spawn(&mut self, mut command: Command) {
        let errors = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.base.join("daemon.err"))
            .unwrap();
        self.child = Some(
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(errors))
                .spawn()
                .unwrap(),
        );
    }

    fn daemon(&self) -> Command {
        let mut command = self.command();
        command.args(["daemon", "--foreground"]);
        command
    }

    fn settled(&mut self, within: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                self.child = None;
                return Some(status);
            }
            if self.pong() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.kill();
        None
    }

    fn start(&mut self) {
        let command = self.daemon();
        self.spawn(command);
        if let Some(status) = self.settled(Duration::from_secs(120)) {
            panic!("the service ended with {status}: {}", self.errors());
        }
        assert!(self.child.is_some(), "no answer: {}", self.errors());
    }

    fn refuses(&mut self) {
        let command = self.daemon();
        self.spawn(command);
        let status = self
            .settled(Duration::from_secs(120))
            .expect("a start that is refused");
        assert!(!status.success(), "{status}: {}", self.errors());
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn end(&mut self, how: End) {
        if matches!(how, End::Killed) {
            self.kill();
            return;
        }
        let mut child = self.child.take().expect("a running service");
        let _ = job_sys::process::kill(child.id() as i32, libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "{status}: {}", self.errors());
                return;
            }
            assert!(Instant::now() < deadline, "the service did not stop");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn job(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        accepted(self.job(args), args)
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(args)).unwrap()
    }

    fn marked(&self, mark: &str, args: &[&str]) -> u64 {
        let output = self.command().env("MARK", mark).args(args).output();
        number(&accepted(output.unwrap(), args))
    }

    fn park(&self, queue: &str) {
        self.ok(&["queue", "create", queue]);
        self.ok(&["queue", "pause", queue]);
    }

    fn waiting(&self, queue: &str, mark: &str, into: &str) -> (u64, String) {
        let before = stored(self);
        let id = self.marked(
            mark,
            &["submit", "-q", queue, "--", "sh", "-c", &tells(into)],
        );
        let new: Vec<String> = stored(self).difference(&before).cloned().collect();
        let [name] = new.as_slice() else {
            panic!("Job {id} stored {new:?} and not one environment");
        };
        (id, name.clone())
    }

    fn status(&self, id: u64) -> Value {
        let output = self.job(&["status", &id.to_string(), "--json"]);
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("status {id}: {}", both(&output)))
    }

    fn state_of(&self, id: u64) -> String {
        self.status(id)["state"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
    }

    fn until(&self, id: u64, wanted: &str) {
        let deadline = Instant::now() + Duration::from_secs(120);
        while self.state_of(id) != wanted {
            assert!(
                Instant::now() < deadline,
                "Job {id} is not {wanted}: {}",
                self.status(id)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn works(&self) -> u64 {
        let id = number(&self.ok(&["submit", "--", "true"]));
        self.until(id, "succeeded");
        id
    }

    fn told(&self, id: u64, into: &str, mark: &str) {
        self.until(id, "succeeded");
        assert_eq!(fs::read_to_string(self.work(into)).unwrap(), mark);
    }

    fn refused_for_its_environment(&self, id: u64, into: &str) {
        self.until(id, "failed");
        let status = self.status(id);
        let error = status["result"]["start_error"].as_str().unwrap_or_default();
        assert!(error.contains("environment"), "{status}");
        assert!(
            error.contains(&format!("job retry {id} --current-env")),
            "{status}"
        );
        assert!(
            !self.work(into).exists(),
            "Job {id} ran without its environment"
        );
    }

    fn aside(&self, name: &str) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(self.state().join("damaged"))
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|file| file.to_str()?.strip_prefix(name)?.strip_prefix('.'))
                    .is_some_and(|time| {
                        !time.is_empty() && time.bytes().all(|byte| byte.is_ascii_digit())
                    })
            })
            .collect();
        found.sort();
        found
    }

    fn moved_aside(&self, path: &str, content: &[u8]) {
        let found = self.aside(&path.replace('/', "-"));
        assert!(
            found
                .iter()
                .any(|kept| fs::read(kept).is_ok_and(|bytes| bytes == content)),
            "{path} is not kept in {found:?}: {}",
            self.errors()
        );
        self.named(&self.state().join(path).display().to_string());
        for kept in found {
            self.named(&kept.display().to_string());
        }
    }

    fn validate(&self) -> Output {
        self.job(&[
            "state",
            "validate",
            "--source",
            self.state().to_str().unwrap(),
        ])
    }

    fn graph(&self) -> Value {
        parsed(&self.state().join("objects.json"))
    }

    fn queue_id(&self, path: &str) -> u64 {
        self.json(&["queue", "show", path, "--json"])["objects"][0]["object"]["id"]
            .as_u64()
            .unwrap()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.kill();
        let _ = fs::set_permissions(self.blobs(), fs::Permissions::from_mode(0o700));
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

fn accepted(output: Output, args: &[&str]) -> String {
    assert!(output.status.success(), "{args:?}: {}", both(&output));
    String::from_utf8(output.stdout).unwrap()
}

fn number(text: &str) -> u64 {
    text.split(|c: char| !c.is_ascii_digit())
        .find(|word| !word.is_empty())
        .and_then(|word| word.parse().ok())
        .unwrap_or_else(|| panic!("no Job ID in {text:?}"))
}

fn until_there(file: &str) -> String {
    format!(
        "n=0; while [ ! -e {file} ] && [ $n -lt 4800 ]; do n=$((n+1)); sleep 0.05; done; exit 7"
    )
}

fn tells(into: &str) -> String {
    format!("printf %s \"$MARK\" > {into}")
}

fn parsed(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn names(directory: &Path) -> BTreeSet<String> {
    fs::read_dir(directory)
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn stored(bench: &Bench) -> BTreeSet<String> {
    names(&bench.blobs())
        .into_iter()
        .filter(|name| name.starts_with("blob-"))
        .collect()
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(directory) = open.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                open.push(entry.path());
            } else if kind.is_file()
                && !["daemon.lock", "start.lock", "service.json"]
                    .iter()
                    .any(|name| entry.file_name() == *name)
            {
                found.insert(entry.path(), fs::read(entry.path()).unwrap());
            }
        }
    }
    found
}

fn nothing_is_aside(bench: &Bench) {
    assert!(
        !bench.state().join("damaged").exists(),
        "{:?}",
        names(&bench.state().join("damaged"))
    );
    for directory in [bench.state(), bench.blobs()] {
        let aside: Vec<String> = names(&directory)
            .into_iter()
            .filter(|name| name.starts_with("damaged"))
            .collect();
        assert!(aside.is_empty(), "{aside:?}");
    }
}

fn locked(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(fs::read(path).is_err(), "this test does not run as root");
}

fn an_environment_is_damaged(name: &str, how: End) {
    let mut bench = Bench::new(name);
    bench.start();
    bench.park("parked");
    let kinds = [
        "whole", "flipped", "empty", "cut", "foreign", "locked", "absent",
    ];
    let jobs: Vec<(u64, String)> = kinds
        .iter()
        .map(|kind| bench.waiting("parked", &format!("value-of-{kind}"), kind))
        .collect();
    bench.end(how);
    let foreign = fs::read(bench.blobs().join(&jobs[0].1)).unwrap();
    let mut damaged = BTreeMap::new();
    for (kind, (_, blob)) in kinds.iter().zip(&jobs) {
        let path = bench.blobs().join(blob);
        let mut bytes = fs::read(&path).unwrap();
        match *kind {
            "flipped" => {
                let middle = bytes.len() / 2;
                bytes[middle] ^= 1;
            }
            "empty" => bytes.clear(),
            "cut" => bytes.truncate(3),
            "foreign" => bytes.clone_from(&foreign),
            "locked" => {
                locked(&path);
                continue;
            }
            "absent" => {
                fs::remove_file(&path).unwrap();
                continue;
            }
            _ => continue,
        }
        fs::write(&path, &bytes).unwrap();
        damaged.insert(format!("damaged-{blob}"), bytes);
    }
    bench.start();
    for (kind, (id, _)) in kinds.iter().zip(&jobs) {
        assert_eq!(bench.state_of(*id), "queued", "{kind}");
    }
    assert_eq!(stored(&bench), BTreeSet::from([jobs[0].1.clone()]));
    let hidden = format!("damaged-{}", jobs[5].1);
    assert!(names(&bench.blobs()).contains(&hidden));
    bench.named(&hidden);
    for (name, bytes) in &damaged {
        assert_eq!(&fs::read(bench.blobs().join(name)).unwrap(), bytes);
        bench.named(name);
    }
    assert!(!bench.errors().contains("value-of-"), "{}", bench.errors());
    bench.works();
    bench.ok(&["queue", "resume", "parked"]);
    bench.told(jobs[0].0, "whole", "value-of-whole");
    for (kind, (id, _)) in kinds.iter().zip(&jobs).skip(1) {
        bench.refused_for_its_environment(*id, kind);
    }
    for (at, mark) in [
        (1, "value-of-flipped"),
        (2, "another-value"),
        (6, "value-of-absent"),
    ] {
        let id = jobs[at].0;
        bench.marked(mark, &["retry", &id.to_string(), "--current-env"]);
        bench.told(id, kinds[at], mark);
    }
    bench.end(how);
    bench.start();
    for (id, _) in &jobs {
        bench.ok(&["remove", &id.to_string()]);
    }
    bench.end(how);
    bench.start();
    for (name, bytes) in &damaged {
        assert_eq!(&fs::read(bench.blobs().join(name)).unwrap(), bytes);
    }
    bench.works();
}

#[test]
fn after_a_kill_a_damaged_environment_stops_only_the_job_that_needs_it() {
    an_environment_is_damaged("environment-killed", End::Killed);
}

#[test]
fn after_a_clean_stop_a_damaged_environment_stops_only_the_job_that_needs_it() {
    an_environment_is_damaged("environment-clean", End::Clean);
}

#[test]
fn a_damaged_environment_of_an_ended_job_stops_nothing() {
    let mut bench = Bench::new("environment-ended");
    bench.start();
    let args = ["submit", "--", "sh", "-c", "exit 3"];
    let id = bench.marked("ended", &args);
    bench.until(id, "failed");
    bench.end(End::Clean);
    for blob in stored(&bench) {
        fs::write(bench.blobs().join(blob), b"nothing").unwrap();
    }
    bench.start();
    assert_eq!(bench.state_of(id), "failed");
    bench.works();
    let retried = bench.job(&["retry", &id.to_string()]);
    assert!(!retried.status.success());
    assert!(
        both(&retried).contains("--current-env"),
        "{}",
        both(&retried)
    );
}

fn an_environment_is_stored_again(name: &str, how: End) {
    let mut bench = Bench::new(name);
    bench.start();
    bench.park("parked");
    let (first, blob) = bench.waiting("parked", "shared", "first");
    let second = bench.marked(
        "shared",
        &["submit", "-q", "parked", "--", "sh", "-c", &tells("second")],
    );
    bench.end(how);
    fs::write(bench.blobs().join(&blob), b"damaged").unwrap();
    for _ in 0..2 {
        bench.start();
        assert!(!bench.blobs().join(&blob).exists());
        bench.end(how);
    }
    bench.start();
    let args = ["submit", "--", "sh", "-c", &tells("third")];
    let third = bench.marked("shared", &args);
    bench.told(third, "third", "shared");
    assert!(bench.blobs().join(&blob).exists());
    bench.ok(&["remove", &third.to_string()]);
    assert!(
        bench.blobs().join(&blob).exists(),
        "two waiting Jobs still need this environment"
    );
    bench.end(how);
    bench.start();
    assert!(bench.blobs().join(&blob).exists());
    bench.ok(&["queue", "resume", "parked"]);
    bench.told(first, "first", "shared");
    bench.told(second, "second", "shared");
    for id in [first, second] {
        bench.ok(&["remove", &id.to_string()]);
    }
    assert!(!bench.blobs().join(&blob).exists());
    let aside = bench.blobs().join(format!("damaged-{blob}"));
    assert_eq!(fs::read(aside).unwrap(), b"damaged");
}

#[test]
fn after_kills_an_environment_stored_again_serves_every_job_that_still_needs_it() {
    an_environment_is_stored_again("again-killed", End::Killed);
}

#[test]
fn after_clean_stops_an_environment_stored_again_serves_every_job_that_still_needs_it() {
    an_environment_is_stored_again("again-clean", End::Clean);
}

#[test]
fn an_environment_put_back_by_hand_is_used_again() {
    let mut bench = Bench::new("put-back");
    bench.start();
    bench.park("parked");
    let (id, blob) = bench.waiting("parked", "put-back", "told");
    bench.end(End::Clean);
    let path = bench.blobs().join(&blob);
    let good = fs::read(&path).unwrap();
    fs::write(&path, &good[..good.len() - 1]).unwrap();
    for _ in 0..2 {
        bench.start();
        bench.end(End::Clean);
    }
    fs::write(&path, &good).unwrap();
    bench.start();
    bench.ok(&["queue", "resume", "parked"]);
    bench.told(id, "told", "put-back");
}

#[test]
fn a_second_damaged_copy_of_an_environment_gets_a_name_of_its_own() {
    let mut bench = Bench::new("second-copy");
    bench.start();
    bench.park("parked");
    let (_, blob) = bench.waiting("parked", "copies", "first");
    for content in ["one", "two", "three"] {
        bench.end(End::Killed);
        fs::write(bench.blobs().join(&blob), content).unwrap();
        bench.start();
        let into = tells(content);
        bench.marked(
            "copies",
            &["submit", "-q", "parked", "--", "sh", "-c", &into],
        );
        assert!(bench.blobs().join(&blob).exists());
    }
    for (name, content) in [
        (format!("damaged-{blob}"), "one"),
        (format!("damaged-{blob}.1"), "two"),
        (format!("damaged-{blob}.2"), "three"),
    ] {
        let kept = fs::read_to_string(bench.blobs().join(&name));
        assert_eq!(kept.unwrap(), content, "{name}");
    }
}

#[test]
fn a_damaged_environment_that_cannot_be_renamed_is_named_and_left() {
    let mut bench = Bench::new("fixed-name");
    bench.start();
    bench.park("parked");
    let (id, blob) = bench.waiting("parked", "fixed", "told");
    bench.end(End::Killed);
    fs::write(bench.blobs().join(&blob), b"damaged").unwrap();
    fs::set_permissions(bench.blobs(), fs::Permissions::from_mode(0o500)).unwrap();
    bench.start();
    bench.named(&blob);
    assert_eq!(names(&bench.blobs()), BTreeSet::from([blob.clone()]));
    assert_eq!(
        fs::read(bench.blobs().join(&blob)).unwrap(),
        b"damaged",
        "a damaged file is never changed"
    );
    bench.ok(&["queue", "resume", "parked"]);
    bench.refused_for_its_environment(id, "told");
    fs::set_permissions(bench.blobs(), fs::Permissions::from_mode(0o700)).unwrap();
    bench.end(End::Killed);
    bench.start();
    let aside = format!("damaged-{blob}");
    assert!(names(&bench.blobs()).contains(&aside));
}

fn the_secret_is_damaged(name: &str, many: usize, damage: impl Fn(&Path)) {
    let mut bench = Bench::new(name);
    bench.start();
    bench.park("parked");
    let jobs: Vec<(u64, String)> = (0..many)
        .map(|at| bench.waiting("parked", &format!("mark-{at}"), &format!("told-{at}")))
        .collect();
    bench.end(End::Clean);
    let secret = bench.state().join("store.secret");
    let original = fs::read(&secret).unwrap();
    damage(&secret);
    let left = fs::read(&secret).ok();
    let was_there = secret.exists();
    bench.start();
    bench.named("store.secret");
    let made = fs::read(&secret).unwrap();
    assert_eq!(made.len(), 32);
    assert_ne!(made, original);
    let mode = fs::metadata(&secret).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let aside = bench.state().join("damaged-store.secret");
    assert_eq!(aside.exists(), was_there);
    if let Some(left) = left {
        assert_eq!(fs::read(&aside).unwrap(), left);
    }
    assert!(stored(&bench).is_empty());
    for (_, blob) in &jobs {
        assert!(bench.blobs().join(format!("damaged-{blob}")).exists());
    }
    bench.works();
    let (since, _) = bench.waiting("parked", "since", "told-since");
    bench.end(End::Clean);
    bench.named("damaged-store.secret.old");
    fs::write(bench.state().join("damaged-store.secret.old"), &original).unwrap();
    bench.start();
    assert_eq!(fs::read(&secret).unwrap(), made);
    bench.ok(&["queue", "resume", "parked"]);
    bench.told(since, "told-since", "since");
    for (at, (id, _)) in jobs.iter().enumerate() {
        bench.told(*id, &format!("told-{at}"), &format!("mark-{at}"));
    }
}

#[test]
fn without_its_secret_the_service_starts_and_keeps_every_environment() {
    the_secret_is_damaged("secret-absent", 40, |path| fs::remove_file(path).unwrap());
}

#[test]
fn a_secret_of_another_length_is_set_aside() {
    for (name, length) in [
        ("secret-empty", 0),
        ("secret-short", 31),
        ("secret-long", 33),
    ] {
        the_secret_is_damaged(name, 1, |path| fs::write(path, vec![7u8; length]).unwrap());
    }
}

#[test]
fn a_secret_that_cannot_be_read_is_set_aside() {
    the_secret_is_damaged("secret-locked", 1, locked);
}

#[test]
fn an_interrupted_replacement_of_the_secret_is_finished() {
    let mut bench = Bench::new("secret-interrupted");
    bench.start();
    bench.park("parked");
    bench.waiting("parked", "mark", "told");
    bench.end(End::Clean);
    let secret = bench.state().join("store.secret");
    let aside = bench.state().join("damaged-store.secret");
    fs::write(&aside, b"first").unwrap();
    fs::remove_file(&secret).unwrap();
    fs::write(bench.state().join("new-store.secret.tmp"), b"half").unwrap();
    bench.start();
    assert_eq!(fs::read(&secret).unwrap().len(), 32);
    assert_eq!(fs::read(&aside).unwrap(), b"first");
    assert!(!bench.state().join("new-store.secret.tmp").exists());
    bench.end(End::Clean);
    fs::write(&secret, b"second").unwrap();
    bench.start();
    let kept: BTreeSet<Vec<u8>> = names(&bench.state())
        .iter()
        .filter(|name| name.starts_with("damaged-store.secret"))
        .map(|name| fs::read(bench.state().join(name)).unwrap())
        .collect();
    assert!(kept.contains(&b"first"[..]), "{kept:?}");
    assert!(kept.contains(&b"second"[..]), "{kept:?}");
    bench.works();
}

#[test]
fn a_secret_that_can_be_read_again_brings_its_environments_back() {
    let mut bench = Bench::new("secret-again");
    bench.start();
    bench.park("parked");
    let (id, _) = bench.waiting("parked", "again", "told");
    bench.end(End::Clean);
    let secret = bench.state().join("store.secret");
    locked(&secret);
    bench.start();
    bench.end(End::Clean);
    let aside = bench.state().join("damaged-store.secret");
    fs::set_permissions(&aside, fs::Permissions::from_mode(0o600)).unwrap();
    for _ in 0..2 {
        bench.start();
        bench.end(End::Clean);
    }
    bench.start();
    bench.ok(&["queue", "resume", "parked"]);
    bench.told(id, "told", "again");
}

#[test]
fn a_start_after_an_unannounced_replacement_of_the_secret_names_it() {
    for (name, usable) in [("secret-usable", true), ("secret-unusable", false)] {
        let mut bench = Bench::new(name);
        bench.start();
        bench.park("parked");
        let (id, blob) = bench.waiting("parked", "mark", "told");
        bench.end(End::Clean);
        let secret = bench.state().join("store.secret");
        let aside = bench.state().join("damaged-store.secret");
        fs::rename(&secret, &aside).unwrap();
        if !usable {
            fs::write(&aside, b"short").unwrap();
        }
        fs::write(&secret, [7u8; 32]).unwrap();
        bench.start();
        if usable {
            assert_eq!(stored(&bench), BTreeSet::from([blob]));
            bench.ok(&["queue", "resume", "parked"]);
            bench.told(id, "told", "mark");
        } else {
            bench.named("damaged-store.secret");
        }
    }
}

#[test]
fn an_environment_that_can_be_read_again_is_used_again() {
    let mut bench = Bench::new("read-again");
    bench.start();
    bench.park("parked");
    let (id, blob) = bench.waiting("parked", "again", "told");
    bench.end(End::Killed);
    locked(&bench.blobs().join(&blob));
    bench.start();
    bench.end(End::Killed);
    let aside = bench.blobs().join(format!("damaged-{blob}"));
    fs::set_permissions(&aside, fs::Permissions::from_mode(0o600)).unwrap();
    bench.start();
    assert!(!aside.exists());
    bench.named(&format!("is used again as blobs/{blob}"));
    bench.ok(&["queue", "resume", "parked"]);
    bench.told(id, "told", "again");
}

#[test]
fn an_environment_damaged_while_the_service_runs_is_stored_again_by_the_next_job() {
    let mut bench = Bench::new("damaged-running");
    bench.start();
    bench.park("parked");
    let (first, blob) = bench.waiting("parked", "shared", "first");
    let path = bench.blobs().join(&blob);
    let aside = |number: &str| bench.blobs().join(format!("damaged-{blob}{number}"));
    fs::write(&path, b"one").unwrap();
    let args = ["submit", "--", "sh", "-c", &tells("second")];
    let second = bench.marked("shared", &args);
    bench.told(second, "second", "shared");
    assert_eq!(fs::read(aside("")).unwrap(), b"one");
    bench.named(&format!("damaged-{blob}"));

    fs::write(&path, b"two").unwrap();
    bench.ok(&["queue", "resume", "parked"]);
    bench.refused_for_its_environment(first, "first");
    assert_eq!(fs::read(aside(".1")).unwrap(), b"two");
    bench.named(&format!("damaged-{blob}.1"));
    bench.marked("shared", &["retry", &first.to_string(), "--current-env"]);
    bench.told(first, "first", "shared");

    fs::remove_file(&path).unwrap();
    let args = ["submit", "--", "sh", "-c", &tells("third")];
    let third = bench.marked("shared", &args);
    bench.told(third, "third", "shared");
    for id in [first, second, third] {
        bench.ok(&["remove", &id.to_string()]);
    }
    assert!(!path.exists());
}

#[test]
fn a_job_waits_while_its_environment_cannot_be_read_for_the_moment() {
    let mut bench = Bench::new("unread");
    bench.start();
    bench.park("short");
    bench.park("long");
    let (short, blob) = bench.waiting("short", "short", "told-short");
    let (long, other) = bench.waiting("long", "long", "told-long");
    let path = bench.blobs().join(&blob);
    locked(&path);
    bench.ok(&["queue", "resume", "short"]);
    let deadline = Instant::now() + Duration::from_secs(120);
    while !bench.errors().contains("stays queued") {
        assert!(Instant::now() < deadline, "{}", bench.status(short));
        std::thread::sleep(Duration::from_millis(1));
    }
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    bench.told(short, "told-short", "short");
    let path = bench.blobs().join(&other);
    locked(&path);
    bench.ok(&["queue", "resume", "long"]);
    bench.refused_for_its_environment(long, "told-long");
    let status = bench.status(long);
    let error = status["result"]["start_error"].as_str().unwrap();
    assert!(error.contains("cannot be read"), "{status}");
    assert!(path.exists(), "a file that may be whole stays");
}

fn dumped(bench: &Bench, name: &str) -> (PathBuf, Output) {
    let target = bench.base.join(name);
    let output = bench.job(&[
        "state",
        "dump",
        "--source",
        bench.state().to_str().unwrap(),
        "--destination",
        target.to_str().unwrap(),
    ]);
    (target, output)
}

#[test]
fn reading_a_damaged_environment_from_outside_changes_nothing_and_is_silent() {
    let mut bench = Bench::new("outside");
    bench.start();
    bench.park("parked");
    let (damaged, blob) = bench.waiting("parked", "value-damaged", "damaged");
    let (good, _) = bench.waiting("parked", "value-good", "good");
    bench.end(End::Killed);
    fs::write(bench.blobs().join(&blob), b"nothing").unwrap();
    let before = files(&bench.state());
    let (target, output) = dumped(&bench, "dumped");
    assert!(output.status.success(), "{}", both(&output));
    assert!(output.stderr.is_empty(), "{}", both(&output));
    assert_eq!(files(&bench.state()), before);
    let environment = |id: u64| target.join(format!("jobs/{id}/env.json"));
    let kept = fs::read_to_string(environment(good));
    assert!(kept.unwrap().contains("value-good"));
    assert!(target.join(format!("jobs/{damaged}/job.json")).exists());
    assert!(!environment(damaged).exists());

    fs::remove_file(bench.state().join("store.secret")).unwrap();
    let before = files(&bench.state());
    let (target, output) = dumped(&bench, "dumped-without-secret");
    assert!(output.status.success(), "{}", both(&output));
    assert!(target.join(format!("jobs/{good}/job.json")).exists());
    assert_eq!(files(&bench.state()), before);
}

#[test]
fn validation_from_outside_still_refuses_a_waiting_job_without_its_environment() {
    let mut bench = Bench::new("strict-environment");
    bench.start();
    bench.park("parked");
    let (_, blob) = bench.waiting("parked", "value", "told");
    bench.end(End::Clean);
    assert!(bench.validate().status.success());
    fs::write(bench.blobs().join(&blob), b"nothing").unwrap();
    let before = files(&bench.state());
    let refused = bench.validate();
    assert!(!refused.status.success());
    assert!(
        both(&refused).contains("invalid environment record"),
        "{}",
        both(&refused)
    );
    assert_eq!(files(&bench.state()), before);
}

#[test]
fn validation_from_outside_refuses_a_damaged_environment_of_an_ended_job() {
    let mut bench = Bench::new("strict-ended");
    bench.start();
    let ended = bench.ok(&["submit", "--", "true"]);
    bench.ok(&["wait", ended.trim()]);
    bench.end(End::Clean);
    assert!(bench.validate().status.success());
    let blob = names(&bench.blobs())
        .into_iter()
        .find(|name| name.starts_with("blob-"))
        .unwrap();
    fs::write(bench.blobs().join(&blob), b"nothing").unwrap();
    let before = files(&bench.state());
    let refused = bench.validate();
    assert!(!refused.status.success());
    assert!(both(&refused).contains(&blob), "{}", both(&refused));
    assert_eq!(files(&bench.state()), before);
}

#[test]
fn a_leftover_of_a_failed_write_does_not_block_the_next_environment() {
    let mut bench = Bench::new("leftover-environment");
    bench.start();
    bench.park("parked");
    let (id, blob) = bench.waiting("parked", "leftover", "first");
    let content = fs::read(bench.blobs().join(&blob)).unwrap();
    bench.ok(&["cancel", &id.to_string()]);
    bench.ok(&["remove", &id.to_string()]);
    assert!(!bench.blobs().join(&blob).exists());

    let unfinished = bench.blobs().join(format!("new-{blob}.tmp"));
    fs::write(&unfinished, &content[..content.len() / 2]).unwrap();
    let args = ["submit", "--", "sh", "-c", &tells("second")];
    let id = bench.marked("leftover", &args);
    bench.told(id, "second", "leftover");
    assert!(!unfinished.exists());
    assert_eq!(fs::read(bench.blobs().join(&blob)).unwrap(), content);
    bench.ok(&["remove", &id.to_string()]);
    assert!(!bench.blobs().join(&blob).exists());

    fs::write(bench.blobs().join(&blob), &content).unwrap();
    let args = ["submit", "--", "sh", "-c", &tells("third")];
    let id = bench.marked("leftover", &args);
    bench.told(id, "third", "leftover");
    bench.ok(&["remove", &id.to_string()]);
    assert!(!bench.blobs().join(&blob).exists());
}

fn leftovers(name: &str, directory: &str, planted: impl Fn(u64) -> String, many: u64) {
    let mut bench = Bench::new(name);
    bench.start();
    let place = bench.state().join(directory);
    for at in 1..=many {
        fs::write(place.join(planted(at)), b"half").unwrap();
    }
    let long = format!(": {}", "a".repeat(8192));
    let ids: Vec<u64> = (0..40)
        .map(|_| {
            let id = number(&bench.ok(&["submit", "--", "sh", "-c", &long]));
            bench.until(id, "succeeded");
            id
        })
        .collect();
    let log = names(&bench.state().join("log"));
    let count = |prefix: &str| log.iter().filter(|name| name.starts_with(prefix)).count();
    assert_eq!(count("snap-"), 1, "{}", bench.errors());
    assert!(count("seg-") <= 4, "{}: {}", count("seg-"), bench.errors());
    let archive = names(&bench.state().join("archive"));
    assert!(
        archive.iter().any(|name| name.starts_with("arc-")),
        "{}",
        bench.errors()
    );
    for stop in [End::Killed, End::Clean, End::Killed] {
        bench.end(stop);
        bench.start();
        for id in &ids {
            assert_eq!(bench.state_of(*id), "succeeded", "Job {id}, {stop:?}");
        }
    }
    assert_eq!(bench.works(), ids.iter().max().unwrap() + 1);
}

#[test]
fn leftovers_of_archive_segments_block_no_end_of_a_job() {
    leftovers(
        "leftover-archive",
        "archive",
        |at| format!("new-arc-{at:010}.seg.tmp"),
        50,
    );
}

#[test]
fn leftovers_of_archive_hints_block_no_snapshot() {
    leftovers(
        "leftover-hint",
        "archive",
        |at| format!("new-arc-{at:010}.hint.tmp"),
        50,
    );
}

#[test]
fn leftovers_of_log_segments_do_not_end_the_service() {
    leftovers(
        "leftover-segment",
        "log",
        |at| format!("new-{at:020}.tmp"),
        4000,
    );
}

#[test]
fn leftovers_of_snapshots_block_no_snapshot() {
    leftovers(
        "leftover-snapshot",
        "log",
        |at| format!("new-snap-{at:020}.tmp"),
        4000,
    );
}

#[test]
fn a_damaged_ledger_is_set_aside_and_started_anew() {
    let mut bench = Bench::new("ledgers");
    bench.start();
    bench.works();
    for (round, content) in BROKEN.iter().enumerate() {
        bench.end(if round % 2 == 0 {
            End::Killed
        } else {
            End::Clean
        });
        for name in ["scheduling.json", "pressure.json"] {
            fs::write(bench.state().join(name), content).unwrap();
        }
        bench.start();
        for name in ["scheduling.json", "pressure.json"] {
            assert_eq!(bench.aside(name).len(), round + 1, "{name}");
            bench.moved_aside(name, content);
        }
        bench.works();
    }
    let kept = bench.state().join("damaged");
    let mode = fs::metadata(&kept).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    bench.end(End::Clean);
    let hidden = bench.state().join("scheduling.json");
    fs::write(&hidden, b"{}").unwrap();
    locked(&hidden);
    bench.start();
    let aside = bench.aside("scheduling.json");
    assert_eq!(aside.len(), BROKEN.len() + 1);
    for path in aside {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    bench.works();
    bench.end(End::Clean);
    let validated = bench.validate();
    assert!(validated.status.success(), "{}", both(&validated));
    assert_eq!(names(&kept).len(), 2 * BROKEN.len() + 1);
}

fn receipt(operation: &str) -> Value {
    json!({
        "schema_version": 1, "actor_uid": job_sys::ids::uid(), "requested_ms": 17,
        "plan": {
            "operation": operation, "target": {"Job": {"id": 1}}, "object_id": null,
            "members": [{"id": 1, "attempt": 1}], "boot_id": "an-earlier-boot",
            "path": "/sys/fs/cgroup/gone", "device": 1, "inode": 2, "patch": {},
            "allow_oom": false, "before": {}, "after": {}, "config_before": null,
            "config_after": null, "steps": []
        },
        "phase": "Applied", "completed_steps": 0, "error": null
    })
}

#[test]
fn of_many_receipts_only_the_damaged_and_foreign_ones_are_set_aside() {
    let mut bench = Bench::new("receipts");
    bench.start();
    let removed = bench.works();
    bench.ok(&["remove", &removed.to_string()]);
    let cancelled = number(&bench.ok(&["create", "--", "true"]));
    bench.ok(&["cancel", &cancelled.to_string()]);
    bench.end(End::Killed);
    let state = bench.state();
    let write = |path: &str, content: &[u8]| {
        let path = state.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    };
    let cancellation = names(&state.join("cancellations"))
        .into_iter()
        .find(|name| name.ends_with(".json"))
        .unwrap();
    let torn = fs::read(state.join("cancellations").join(&cancellation)).unwrap();
    let update = "0123456789abcdef0123456789abcdef";
    let kept = format!("resource-updates/{update}.json");
    write(&kept, receipt(update).to_string().as_bytes());
    let process = json!({"pid": 1, "start_ticks": 1, "boot_id": vec![7u8; 16]});
    let link = json!({"name": "kept", "holder": process, "relay": process, "rate": null});
    write("links/kept.json", link.to_string().as_bytes());
    let whole = [
        format!("cancellations/{cancellation}"),
        format!("removals/job-{removed}.json"),
        kept,
        "links/kept.json".to_owned(),
    ];
    let good: Vec<Vec<u8>> = whole
        .iter()
        .map(|path| fs::read(state.join(path)).unwrap())
        .collect();
    let half = &torn[..torn.len() / 2];
    let other = receipt(&"a".repeat(32)).to_string();
    let bad: Vec<(String, &[u8])> = vec![
        (format!("cancellations/{}.json", "b".repeat(64)), half),
        (format!("cancellations/{}.json", "c".repeat(64)), &torn),
        ("cancellations/notes.txt".to_owned(), b"a note"),
        (format!("resource-updates/{}.json", "d".repeat(32)), b""),
        (
            format!("resource-updates/{}.json", "e".repeat(32)),
            other.as_bytes(),
        ),
        (format!("resource-updates/{update}.json.bak"), b"a copy"),
        ("removals/job-9.json".to_owned(), b"{\"schema_version\":1"),
        ("links/broken.json".to_owned(), b"\xff"),
        ("links/copy.json".to_owned(), b"{}"),
    ];
    for (path, content) in &bad {
        write(path, content);
    }
    let renamed = "links/renamed.json";
    write(renamed, link.to_string().as_bytes());
    let unfinished = [
        "cancellations/half.tmp-1-1",
        "resource-updates/half.tmp-1-1",
    ];
    for path in unfinished {
        write(path, b"half");
    }
    bench.start();
    for (path, content) in &bad {
        assert!(!state.join(path).exists(), "{path}");
        bench.moved_aside(path, content);
    }
    assert!(!state.join(renamed).exists());
    bench.moved_aside(renamed, link.to_string().as_bytes());
    assert_eq!(names(&state.join("damaged")).len(), bad.len() + 1);
    for (path, content) in whole.iter().zip(&good) {
        assert_eq!(&fs::read(state.join(path)).unwrap(), content, "{path}");
    }
    bench.ok(&["resource-update", update, "--json"]);
    assert!(bench.works() > cancelled);
}

#[test]
fn the_number_of_a_removed_job_is_not_given_again_when_its_receipt_is_damaged() {
    let mut bench = Bench::new("removal-receipt");
    bench.start();
    let kept = bench.works();
    let removed = bench.works();
    bench.ok(&["remove", &removed.to_string()]);
    bench.end(End::Clean);
    let path = format!("removals/job-{removed}.json");
    fs::write(bench.state().join(&path), b"{").unwrap();
    bench.start();
    bench.moved_aside(&path, b"{");
    assert_eq!(bench.works(), removed + 1);
    assert_eq!(bench.state_of(kept), "succeeded");
}

#[test]
fn two_unfinished_resource_updates_do_not_keep_the_service_from_starting() {
    let mut bench = Bench::new("two-updates");
    bench.start();
    bench.works();
    bench.end(End::Killed);
    let directory = bench.state().join("resource-updates");
    fs::create_dir_all(&directory).unwrap();
    let written: Vec<Vec<u8>> = ["a", "b"]
        .iter()
        .map(|digit| {
            let mut update = receipt(&digit.repeat(32));
            update["phase"] = json!("Pending");
            let bytes = update.to_string().into_bytes();
            fs::write(directory.join(format!("{}.json", digit.repeat(32))), &bytes).unwrap();
            bytes
        })
        .collect();
    bench.start();
    bench.works();
    let aside: Vec<Vec<u8>> = files(&bench.state().join("damaged"))
        .into_values()
        .collect();
    assert!(!aside.is_empty());
    assert!(aside.iter().all(|kept| written.contains(kept)));
    assert_eq!(aside.len() + names(&directory).len(), written.len());
}

fn damaged_objects(bench: &Bench, copy: Option<&[u8]>) {
    fs::write(bench.state().join("objects.json"), b"{\"nodes\":").unwrap();
    let kept = bench.state().join("objects.json.good");
    match copy {
        Some(bytes) => fs::write(kept, bytes).unwrap(),
        None => {
            let _ = fs::remove_file(kept);
        }
    }
}

#[test]
fn damaged_queues_come_back_from_their_copy() {
    for how in [End::Killed, End::Clean] {
        let mut bench = Bench::new(&format!("objects-copy-{how:?}"));
        bench.start();
        bench.ok(&["group", "create", "team"]);
        bench.ok(&["queue", "create", "team/build", "--max-running", "3"]);
        bench.ok(&["queue", "pause", "team/build"]);
        let (id, _) = bench.waiting("team/build", "queue", "told");
        let show = ["queue", "show", "team/build", "--json"];
        let before = bench.json(&show)["objects"][0]["object"].clone();
        let copy = bench.state().join("objects.json.good");
        assert_eq!(parsed(&copy), bench.graph());
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode(&copy), mode(&bench.state().join("objects.json")));
        bench.end(how);
        let kept = fs::read(&copy).unwrap();
        damaged_objects(&bench, Some(&kept));
        bench.start();
        bench.moved_aside("objects.json", b"{\"nodes\":");
        assert_eq!(bench.json(&show)["objects"][0]["object"], before);
        assert_eq!(bench.state_of(id), "queued");
        bench.ok(&["queue", "resume", "team/build"]);
        bench.told(id, "told", "queue");
    }
}

fn node(graph: &Value, id: u64) -> &Value {
    &graph["nodes"][id.to_string()]
}

fn recovered(bench: &Bench, id: u64) {
    let graph = bench.graph();
    let found = node(&graph, id);
    assert_eq!(found["name"], format!("recovered-{id}"), "{graph}");
    assert_eq!(found["kind"], "queue", "{graph}");
    assert_eq!(found["paused"], true, "{graph}");
    assert_eq!(found["closed"], true, "{graph}");
    assert!(graph["next_id"].as_u64().unwrap() > id, "{graph}");
}

#[test]
fn without_a_copy_every_queue_a_job_needs_comes_back_under_its_number() {
    for (name, copy) in [
        ("objects-none", None),
        ("objects-broken-copy", Some(&b"\0"[..])),
        ("objects-empty-copy", Some(&b""[..])),
    ] {
        let mut bench = Bench::new(name);
        bench.start();
        for queue in ["parked", "earlier", "busy", "last"] {
            bench.ok(&["queue", "create", queue]);
        }
        bench.ok(&["queue", "pause", "parked"]);
        let [parked, earlier, busy, last] =
            ["parked", "earlier", "busy", "last"].map(|queue| bench.queue_id(queue));
        let (waiting, _) = bench.waiting("parked", "waiting", "told");
        let retried = number(&bench.ok(&["submit", "-q", "earlier", "--", "sh", "-c", "exit 1"]));
        bench.until(retried, "failed");
        bench.ok(&[
            "retry",
            &retried.to_string(),
            "--hold",
            "--queue",
            "default",
        ]);
        let running =
            number(&bench.ok(&["submit", "-q", "busy", "--", "sh", "-c", &until_there("go")]));
        bench.until(running, "running");
        let held = number(&bench.ok(&["create", "-q", "last", "--", "true"]));
        bench.end(End::Killed);
        damaged_objects(&bench, copy);
        bench.start();
        bench.moved_aside("objects.json", b"{\"nodes\":");
        for id in [parked, busy, last] {
            recovered(&bench, id);
        }
        let graph = bench.graph();
        assert!(
            node(&graph, earlier).is_object() || graph["retired"][earlier.to_string()].is_object(),
            "{graph}"
        );
        assert_eq!(bench.state_of(waiting), "queued");
        assert_eq!(bench.state_of(retried), "held");
        assert_eq!(bench.state_of(running), "running");
        assert_eq!(bench.state_of(held), "held");
        fs::write(bench.work("go"), b"").unwrap();
        bench.until(running, "failed");
        assert_eq!(bench.status(running)["result"]["exit_code"], 7);
        assert!(
            !bench
                .job(&["submit", "-q", &format!("recovered-{parked}"), "--", "true"])
                .status
                .success(),
            "a recovered Queue takes no new Job"
        );
        bench.ok(&["queue", "resume", &format!("recovered-{parked}")]);
        bench.told(waiting, "told", "waiting");
        bench.ok(&["queue", "create", "parked"]);
        assert!(bench.queue_id("parked") > last);
        bench.works();
    }
}

#[test]
fn a_proxy_password_of_a_lost_queue_is_kept() {
    let mut bench = Bench::new("objects-password");
    bench.start();
    let proxied = |bench: &Bench, verb: &str, queue: &str, secret: &str| {
        let net = format!("socks5://user:{secret}@127.0.0.1:9");
        bench.ok(&["queue", verb, queue, "--net", &net]);
    };
    proxied(&bench, "create", "lost", "one");
    let secrets = bench.state().join("net-secrets");
    let before = files(&secrets);
    assert_eq!(before.len(), 1);
    bench.end(End::Killed);
    damaged_objects(&bench, None);
    bench.start();
    bench.ok(&["queue", "create", "other"]);
    assert_eq!(files(&secrets), before);
    for (verb, secret) in [("create", "two"), ("set", "three")] {
        proxied(&bench, verb, "later", secret);
        let after = files(&secrets);
        assert_eq!(after.len(), 2);
        assert!(
            before
                .iter()
                .all(|(path, kept)| after.get(path) == Some(kept))
        );
    }
}

#[test]
fn jobs_of_the_default_queue_wait_when_its_settings_were_lost() {
    for (name, both) in [("default-damaged", false), ("default-gone", true)] {
        let mut bench = Bench::new(name);
        bench.start();
        bench.ok(&["queue", "pause", "default"]);
        let (id, _) = bench.waiting("default", "default", "told");
        bench.end(End::Killed);
        damaged_objects(&bench, None);
        if both {
            fs::remove_file(bench.state().join("objects.json")).unwrap();
        }
        bench.start();
        assert_eq!(node(&bench.graph(), 2)["paused"], true);
        assert_eq!(bench.state_of(id), "queued");
        bench.named("job queue resume default");
        bench.ok(&["queue", "resume", "default"]);
        bench.told(id, "told", "default");
        bench.end(End::Killed);
        bench.start();
        assert_eq!(node(&bench.graph(), 2)["paused"], false);
    }
}

#[test]
fn without_any_queue_file_a_bound_number_is_not_given_again() {
    let mut bench = Bench::new("objects-bound");
    bench.start();
    for queue in ["one", "two", "bound"] {
        bench.ok(&["queue", "create", queue]);
    }
    let bound = bench.queue_id("bound");
    integration(&bench);
    bench.ok(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "queue:bound",
        "--preset",
        "observer",
    ]);
    bench.end(End::Killed);
    for name in ["objects.json", "objects.json.good"] {
        fs::remove_file(bench.state().join(name)).unwrap();
    }
    bench.start();
    bench.ok(&["queue", "create", "fresh"]);
    assert!(bench.queue_id("fresh") > bound, "{}", bench.graph());
}

#[test]
fn a_copy_older_than_the_newest_queue_is_completed() {
    let mut bench = Bench::new("objects-old-copy");
    bench.start();
    bench.park("old");
    let copy = fs::read(bench.state().join("objects.json.good")).unwrap();
    let old = bench.queue_id("old");
    bench.park("new");
    let new = bench.queue_id("new");
    let (first, _) = bench.waiting("old", "one", "first");
    let (second, _) = bench.waiting("new", "two", "second");
    bench.end(End::Killed);
    damaged_objects(&bench, Some(&copy));
    bench.start();
    assert_eq!(bench.queue_id("old"), old);
    recovered(&bench, new);
    bench.ok(&["queue", "resume", "old"]);
    bench.ok(&["queue", "resume", &format!("recovered-{new}")]);
    bench.told(first, "first", "one");
    bench.told(second, "second", "two");
}

#[test]
fn after_queues_were_lost_a_start_that_reads_every_job_retires_those_of_ended_jobs() {
    let mut bench = Bench::new("objects-ended");
    bench.start();
    bench.ok(&["queue", "create", "ended"]);
    let ended = bench.queue_id("ended");
    let id = number(&bench.ok(&["submit", "-q", "ended", "--", "true"]));
    bench.until(id, "succeeded");
    bench.end(End::Clean);
    fs::write(bench.state().join("next-id"), b"1").unwrap();
    damaged_objects(&bench, None);
    bench.start();
    let graph = bench.graph();
    assert!(graph["retired"][ended.to_string()].is_object(), "{graph}");
    assert!(node(&graph, ended).is_null(), "{graph}");
    assert_eq!(bench.state_of(id), "succeeded");
    bench.works();
    bench.end(End::Clean);
    let validated = bench.validate();
    assert!(validated.status.success(), "{}", both(&validated));
}

#[test]
fn after_queues_were_lost_every_later_start_works_and_no_number_is_given_again() {
    let mut bench = Bench::new("objects-later");
    bench.start();
    bench.ok(&["queue", "create", "ended"]);
    let ended = bench.queue_id("ended");
    let id = number(&bench.ok(&["submit", "-q", "ended", "--", "true"]));
    bench.until(id, "succeeded");
    bench.end(End::Killed);
    damaged_objects(&bench, None);
    bench.start();
    bench.ok(&["queue", "create", "fresh"]);
    assert_ne!(
        bench.queue_id("fresh"),
        ended,
        "the ended Job would now belong to a new Queue"
    );
    bench.end(End::Clean);
    fs::write(bench.state().join("next-id"), b"1").unwrap();
    bench.start();
    assert_eq!(bench.state_of(id), "succeeded");
    bench.works();
}

#[test]
fn an_unfinished_change_of_a_lost_queue_does_not_keep_the_service_from_starting() {
    let mut bench = Bench::new("objects-update");
    bench.start();
    bench.park("changed");
    let queue = bench.queue_id("changed");
    let (id, _) = bench.waiting("changed", "changed", "told");
    bench.end(End::Killed);
    let operation = "f".repeat(32);
    let mut update = receipt(&operation);
    update["phase"] = json!("Verified");
    update["plan"]["target"] = json!({"Object": {"kind": "queue", "path": "changed"}});
    update["plan"]["object_id"] = json!(queue);
    update["plan"]["members"] = json!([]);
    update["plan"]["config_before"] = json!({"cpu_weight": 100});
    update["plan"]["config_after"] = json!({"cpu_weight": 200});
    let directory = bench.state().join("resource-updates");
    fs::create_dir_all(&directory).unwrap();
    fs::write(
        directory.join(format!("{operation}.json")),
        update.to_string(),
    )
    .unwrap();
    damaged_objects(&bench, None);
    bench.start();
    recovered(&bench, queue);
    bench.ok(&["queue", "resume", &format!("recovered-{queue}")]);
    bench.told(id, "told", "changed");
}

#[test]
fn a_copy_that_cannot_be_written_fails_no_change() {
    let mut bench = Bench::new("no-copy");
    bench.start();
    let copy = bench.state().join("objects.json.good");
    let _ = fs::remove_file(&copy);
    fs::create_dir(&copy).unwrap();
    fs::write(copy.join("something"), b"").unwrap();
    bench.ok(&["queue", "create", "first"]);
    bench.end(End::Killed);
    bench.start();
    bench.queue_id("first");
    fs::remove_dir_all(&copy).unwrap();
    bench.ok(&["queue", "create", "second"]);
    assert_eq!(parsed(&copy), bench.graph());
    bench.end(End::Killed);
    fs::write(&copy, b"damaged").unwrap();
    bench.start();
    bench.queue_id("second");
    nothing_is_aside(&bench);
}

const PRESETS: &str = "[[presets.classes]]\nname = 'interactive'\nrevision = 1\npriority = 100\n[[presets.profiles]]\nname = 'small'\nrevision = 1\nscheduling_class = 'interactive@1'\n[presets.profiles.values]\ncpu_request_milli = 100\n";

#[test]
fn damaged_presets_come_back_from_the_copy_or_from_the_jobs_that_use_them() {
    for with_copy in [true, false] {
        let mut bench = Bench::new(&format!("presets-{with_copy}"));
        bench.configure(PRESETS);
        bench.start();
        bench.park("parked");
        let id = bench.marked(
            "preset",
            &[
                "submit",
                "-q",
                "parked",
                "--execution-profile",
                "small@1",
                "--",
                "sh",
                "-c",
                &tells("told"),
            ],
        );
        let before = bench.status(id)["preset_snapshot"].clone();
        assert!(before.is_object(), "{before}");
        bench.end(End::Killed);
        bench.configure("");
        let path = bench.state().join("presets.json");
        let copy = bench.state().join("presets.json.good");
        let whole = parsed(&path);
        assert_eq!(parsed(&copy), whole);
        fs::write(&path, b"{\"schema_version\":1,").unwrap();
        if !with_copy {
            fs::write(&copy, b"[]").unwrap();
        }
        bench.start();
        bench.moved_aside("presets.json", b"{\"schema_version\":1,");
        assert_eq!(bench.status(id)["preset_snapshot"], before);
        assert_eq!(parsed(&path)["definitions"], whole["definitions"]);
        bench.ok(&["queue", "resume", "parked"]);
        bench.told(id, "told", "preset");
        bench.end(End::Clean);
        let validated = bench.validate();
        assert!(validated.status.success(), "{}", both(&validated));
    }
}

fn integration(bench: &Bench) {
    let uid = job_sys::ids::uid().to_string();
    let credential = bench.base.join("scan.credential");
    bench.ok(&[
        "integration",
        "create",
        "scan",
        "--external",
        "--user",
        &uid,
        "--credential-file",
        credential.to_str().unwrap(),
    ]);
}

#[test]
fn a_copy_of_the_integrations_that_fell_behind_is_written_again_at_a_start() {
    let mut bench = Bench::new("integrations-behind");
    bench.start();
    integration(&bench);
    let path = bench.state().join("integrations.json");
    let copy = bench.state().join("integrations.json.good");
    let behind = fs::read(&copy).unwrap();
    bench.ok(&["integration", "remove", "scan"]);
    bench.end(End::Killed);
    fs::write(&copy, behind).unwrap();
    bench.start();
    assert_eq!(fs::read(&copy).unwrap(), fs::read(&path).unwrap());
    bench.end(End::Killed);
    fs::write(&path, b"{").unwrap();
    bench.start();
    let listed = bench.ok(&["integration", "list"]);
    assert!(listed.contains("no integration is registered"), "{listed}");
}

#[test]
fn damaged_integrations_come_back_from_the_copy_or_start_empty() {
    for with_copy in [true, false] {
        let mut bench = Bench::new(&format!("integrations-{with_copy}"));
        bench.start();
        integration(&bench);
        let show = ["integration", "show", "scan", "--json"];
        let before = bench.json(&show)["integration"].clone();
        bench.end(End::Killed);
        let path = bench.state().join("integrations.json");
        let copy = bench.state().join("integrations.json.good");
        assert_eq!(parsed(&copy), parsed(&path));
        fs::write(&path, b"{\"schema_version\":77}").unwrap();
        if !with_copy {
            fs::remove_file(&copy).unwrap();
        }
        bench.start();
        bench.moved_aside("integrations.json", b"{\"schema_version\":77}");
        if with_copy {
            assert_eq!(bench.json(&show)["integration"], before);
        } else {
            let listed = bench.ok(&["integration", "list"]);
            assert!(listed.contains("no integration is registered"), "{listed}");
        }
        bench.works();
    }
}

#[test]
fn a_damaged_result_of_an_unfinished_job_is_decided_by_its_supervisor_or_its_exit() {
    let mut bench = Bench::new("results");
    bench.start();
    let submit = |file: &str| number(&bench.ok(&["submit", "--", "sh", "-c", &until_there(file)]));
    let (alive, over) = (submit("later"), submit("now"));
    for id in [alive, over] {
        bench.until(id, "running");
    }
    let supervisor = bench.status(over)["shim_pid"].as_u64().unwrap();
    bench.end(End::Killed);
    fs::write(bench.work("now"), b"").unwrap();
    let result = |id: u64| format!("jobs/{id}/run/result.json");
    let deadline = Instant::now() + Duration::from_secs(120);
    while !bench.state().join(result(over)).exists()
        || fs::read_to_string(format!("/proc/{supervisor}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z"))
    {
        assert!(Instant::now() < deadline, "the supervisor does not end");
        std::thread::sleep(Duration::from_millis(10));
    }
    for id in [alive, over] {
        fs::write(bench.state().join(result(id)), b"{\"exit_code\":").unwrap();
    }
    bench.start();
    for id in [alive, over] {
        bench.moved_aside(&result(id), b"{\"exit_code\":");
    }
    assert_eq!(bench.state_of(alive), "running");
    bench.until(over, "failed");
    fs::write(bench.work("later"), b"").unwrap();
    bench.until(alive, "failed");
    for id in [alive, over] {
        assert_eq!(bench.status(id)["result"]["exit_code"], 7);
    }
}

#[test]
fn foreign_files_beside_the_journals_are_named_and_left_where_they_are() {
    let mut bench = Bench::new("journals");
    bench.start();
    bench.works();
    bench.end(End::Clean);
    let foreign = ["audit/notes.txt", "events/copy of current.jsonl"];
    for path in foreign {
        fs::write(bench.state().join(path), b"mine").unwrap();
    }
    fs::create_dir(bench.state().join("audit/old")).unwrap();
    for how in [End::Killed, End::Clean] {
        bench.start();
        for path in foreign {
            assert_eq!(fs::read(bench.state().join(path)).unwrap(), b"mine");
            bench.named(Path::new(path).file_name().unwrap().to_str().unwrap());
        }
        assert!(bench.state().join("audit/old").is_dir());
        bench.works();
        bench.end(how);
    }
    nothing_is_aside(&bench);
    let refused = bench.validate();
    assert!(!refused.status.success());
    assert!(
        both(&refused).contains("invalid audit journal"),
        "{}",
        both(&refused)
    );
}

#[test]
fn a_history_with_unreadable_lines_keeps_its_good_lines_in_order() {
    let mut bench = Bench::new("history");
    bench.start();
    for _ in 0..3 {
        bench.works();
    }
    bench.end(End::Clean);
    let path = bench.state().join("history.jsonl");
    let good = fs::read(&path).unwrap();
    let lines: Vec<&[u8]> = good.split_inclusive(|byte| *byte == b'\n').collect();
    assert_eq!(lines.len(), 3);
    let broken = [
        lines[0],
        b"{\"job_id\":\n",
        lines[1],
        b"\xff\xfe\n",
        lines[2],
        b"{\"torn",
    ]
    .concat();
    fs::write(&path, &broken).unwrap();
    bench.start();
    bench.moved_aside("history.jsonl", &broken);
    assert_eq!(fs::read(&path).unwrap(), good);
    bench.works();
    assert!(fs::read(&path).unwrap().starts_with(&good));
    bench.end(End::Clean);
    let validated = bench.validate();
    assert!(validated.status.success(), "{}", both(&validated));
}

#[test]
fn an_interrupted_rewrite_of_the_history_is_finished() {
    let mut bench = Bench::new("history-interrupted");
    bench.start();
    bench.works();
    bench.end(End::Clean);
    let path = bench.state().join("history.jsonl");
    let rewritten = bench.state().join("history.jsonl.good");
    let good = fs::read(&path).unwrap();
    assert!(!good.is_empty());
    fs::rename(&path, &rewritten).unwrap();
    bench.start();
    assert_eq!(fs::read(&path).unwrap(), good);
    assert!(!rewritten.exists());
    bench.end(End::Clean);
    fs::write(&rewritten, b"left over").unwrap();
    bench.start();
    assert_eq!(fs::read(&path).unwrap(), good);
    assert!(!rewritten.exists());
}

#[test]
fn every_file_beside_the_log_may_be_damaged_at_once() {
    let mut bench = Bench::new("everything");
    bench.start();
    bench.park("parked");
    let queue = bench.queue_id("parked");
    let (id, blob) = bench.waiting("parked", "all", "told");
    bench.end(End::Killed);
    let broken = [
        "scheduling.json",
        "pressure.json",
        "objects.json",
        "presets.json",
        "integrations.json",
    ];
    for name in broken {
        fs::write(bench.state().join(name), b"\0\0\0").unwrap();
        fs::write(bench.state().join(format!("{name}.good")), b"\0\0\0").unwrap();
    }
    fs::write(bench.blobs().join(&blob), b"\0\0\0").unwrap();
    bench.start();
    for name in broken {
        bench.moved_aside(name, b"\0\0\0");
    }
    recovered(&bench, queue);
    bench.ok(&["queue", "resume", &format!("recovered-{queue}")]);
    bench.refused_for_its_environment(id, "told");
    bench.ok(&["queue", "open", &format!("recovered-{queue}")]);
    bench.marked("all", &["retry", &id.to_string(), "--current-env"]);
    bench.told(id, "told", "all");
    let before = names(&bench.state().join("damaged"));
    bench.end(End::Killed);
    bench.start();
    assert_eq!(names(&bench.state().join("damaged")), before);
    bench.end(End::Clean);
    let backup = bench.base.join("backup");
    bench.ok(&[
        "state",
        "backup",
        "--source",
        bench.state().to_str().unwrap(),
        "--destination",
        backup.to_str().unwrap(),
    ]);
    assert!(backup.is_dir());
}

#[test]
fn undamaged_files_are_never_set_aside() {
    let mut bench = Bench::new("whole");
    bench.configure(PRESETS);
    bench.start();
    nothing_is_aside(&bench);
    bench.ok(&["group", "create", "team"]);
    bench.park("team/parked");
    bench.waiting("team/parked", "value", "told");
    bench.ok(&[
        "run",
        "--execution-profile",
        "small@1",
        "--",
        "sh",
        "-c",
        "true",
    ]);
    let cancelled = number(&bench.ok(&["submit", "--", "sleep", "600"]));
    bench.until(cancelled, "running");
    bench.ok(&["cancel", &cancelled.to_string()]);
    bench.until(cancelled, "cancelled");
    let removed = bench.works();
    bench.ok(&["remove", &removed.to_string()]);
    let running = number(&bench.ok(&["submit", "--", "sleep", "600"]));
    bench.until(running, "running");
    for how in [End::Killed, End::Clean, End::Clean, End::Killed] {
        bench.end(how);
        bench.start();
        nothing_is_aside(&bench);
        assert_eq!(bench.state_of(running), "running");
    }
    assert!(!bench.errors().contains("damaged"), "{}", bench.errors());
    bench.ok(&["cancel", &running.to_string()]);
}

#[test]
fn a_damaged_schema_or_unfinished_removal_still_refuses_the_start() {
    for path in ["schema.json", "removals/pending.json"] {
        let mut bench = Bench::new(&format!("strict-{}", path.replace('/', "-")));
        bench.start();
        let id = bench.works();
        bench.ok(&["remove", &id.to_string()]);
        bench.end(End::Clean);
        let damaged = bench.state().join(path);
        let before = fs::read(&damaged).ok();
        fs::write(&damaged, b"{").unwrap();
        bench.refuses();
        assert_eq!(fs::read(&damaged).unwrap(), b"{");
        nothing_is_aside(&bench);
        match before {
            Some(bytes) => fs::write(&damaged, bytes).unwrap(),
            None => fs::remove_file(&damaged).unwrap(),
        }
        bench.start();
        assert_eq!(bench.works(), id + 1);
    }
}

#[test]
fn a_start_without_free_descriptors_sets_nothing_aside() {
    let mut bench = Bench::new("descriptors");
    bench.start();
    bench.park("parked");
    let (id, _) = bench.waiting("parked", "value", "told");
    let cancelled = number(&bench.ok(&["create", "--", "true"]));
    bench.ok(&["cancel", &cancelled.to_string()]);
    let removed = bench.works();
    bench.ok(&["remove", &removed.to_string()]);
    bench.end(End::Clean);
    let mut refused = 0;
    for limit in 4..=40 {
        let mut command = bench.setting("sh");
        command.args([
            "-c",
            "ulimit -n \"$0\"; exec \"$1\" daemon --foreground",
            &limit.to_string(),
            JOB,
        ]);
        bench.spawn(command);
        if bench.settled(Duration::from_secs(5)).is_some() {
            refused += 1;
        }
        bench.kill();
        nothing_is_aside(&bench);
    }
    assert!(refused > 4, "only {refused} starts met the limit");
    bench.start();
    bench.ok(&["queue", "resume", "parked"]);
    bench.told(id, "told", "value");
}

fn overwritten(service: &mut support::Service, damage: impl Fn(&Path)) {
    service.child.kill().unwrap();
    service.child.wait().unwrap();
    damage(&service.root.join("state"));
    service.child = support::Service::spawn(&service.root, &service.cgroup);
    service.ready();
}

#[test]
#[ignore = "requires a writable delegated cgroup; run through job"]
fn a_running_job_of_a_limited_queue_goes_on_after_its_queue_was_lost() {
    let mut service = support::Service::start("lost-queue");
    service.ok(&["queue", "create", "limited", "--cpu-weight", "43"]);
    let script = format!("touch ready; {}", until_there("go"));
    let id = service.ok(&["submit", "-q", "limited", "--", &script]);
    service.wait_file("ready");
    let before = service.status(&id);
    overwritten(&mut service, |state| {
        fs::write(state.join("objects.json"), b"{").unwrap();
        let _ = fs::remove_file(state.join("objects.json.good"));
    });
    let after = service.status(&id);
    assert_eq!(after["state"], "Running", "{after}");
    assert_eq!(after["shim_pid"], before["shim_pid"]);
    assert_eq!(after["workload_cgroup"], before["workload_cgroup"]);
    fs::write(service.root.join("go"), b"").unwrap();
    service.cli(&["wait", &id]);
    let ended = service.status(&id);
    assert_eq!(ended["result"]["exit_code"], 7, "{ended}");
}

#[test]
#[ignore = "requires a writable delegated cgroup; run through job"]
fn a_running_job_goes_on_after_the_record_of_its_resource_update_was_lost() {
    let mut service = support::Service::start("lost-update");
    let id = service.ok(&["submit", "--", "touch ready; sleep 600"]);
    service.wait_file("ready");
    let update = ["update", &id, "--cpu-weight", "200"];
    let preview = service.ok(&[&update[..], &["--dry-run", "--json"]].concat());
    let preview: Value = serde_json::from_str(&preview).unwrap();
    let plan = &preview["plan"];
    let name = format!("{}.json", plan["operation"].as_str().unwrap());
    overwritten(&mut service, |state| {
        for step in plan["steps"].as_array().unwrap() {
            let file =
                Path::new(plan["path"].as_str().unwrap()).join(step["file"].as_str().unwrap());
            fs::write(file, step["write"].as_str().unwrap()).unwrap();
        }
        let directory = state.join("resource-updates");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(&name), b"{\"schema_version\":1,").unwrap();
    });
    assert_eq!(service.status(&id)["state"], "Running");
    let aside = names(&service.root.join("state/damaged"));
    assert!(
        aside
            .iter()
            .any(|kept| kept.starts_with(&format!("resource-updates-{name}."))),
        "{aside:?}"
    );
    service.ok(&["cancel", &id]);
}
