#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test ends at the first result it does not expect"
)]
use std::fs;
use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const JOB: &str = env!("CARGO_BIN_EXE_job");
const BOUND: Duration = Duration::from_secs(20);

struct Mute {
    base: PathBuf,
    _listener: UnixListener,
}

impl Mute {
    fn new(name: &str) -> Self {
        let base = Self::base(name);
        fs::write(
            base.join("config.toml"),
            "schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n",
        )
        .unwrap();
        Self::listening(base)
    }

    fn unconfigured(name: &str) -> Self {
        Self::listening(Self::base(name))
    }

    fn base(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("job-cl-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("state")).unwrap();
        fs::create_dir_all(base.join("home")).unwrap();
        base
    }

    fn listening(base: PathBuf) -> Self {
        let listener = UnixListener::bind(base.join("state/daemon.sock")).unwrap();
        Self {
            base,
            _listener: listener,
        }
    }

    fn socket(&self) -> PathBuf {
        self.base.join("state/daemon.sock")
    }

    fn job(&self) -> Command {
        let mut command = Command::new(JOB);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("LC_ALL", "C")
            .env("JOB_SESSION", "answer-limits")
            .env("HOME", self.base.join("home"))
            .env("XDG_CONFIG_HOME", self.base.join("home/.config"))
            .env("JOB_CONFIG", self.base.join("config.toml"))
            .env("JOB_STATE_DIR", self.base.join("state"))
            .env("JOB_CGROUP_ROOT", self.base.join("absent-cgroup"))
            .current_dir(&self.base);
        command
    }
}

struct Full {
    mute: Mute,
    _queued: std::os::unix::net::UnixStream,
}

impl Full {
    fn new(name: &str) -> Self {
        use std::os::fd::AsRawFd;
        let base = Mute::base(name);
        fs::write(
            base.join("config.toml"),
            "schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n",
        )
        .unwrap();
        let path = base.join("state/daemon.sock");
        let held = UnixListener::bind(&path).unwrap();
        // SAFETY: listen takes an open descriptor and a plain integer; a backlog of 0 lets one connection wait.
        assert_eq!(unsafe { libc::listen(held.as_raw_fd(), 0) }, 0);
        let queued = std::os::unix::net::UnixStream::connect(&path).unwrap();
        Self {
            mute: Mute {
                base,
                _listener: held,
            },
            _queued: queued,
        }
    }
}

impl Drop for Mute {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn bounded(mut command: Command) -> (Option<Output>, Duration) {
    let started = Instant::now();
    let mut child: Child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while started.elapsed() < BOUND {
        if child.try_wait().unwrap().is_some() {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            child
                .stdout
                .take()
                .unwrap()
                .read_to_end(&mut stdout)
                .unwrap();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_end(&mut stderr)
                .unwrap();
            let status = child.wait().unwrap();
            return (
                Some(Output {
                    status,
                    stdout,
                    stderr,
                }),
                started.elapsed(),
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    (None, started.elapsed())
}

fn both(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn doctor_reports_a_service_that_accepts_and_never_answers() {
    let mute = Mute::new("doctor");
    let mut command = mute.job();
    command
        .env("JOB_ANSWER_WITHIN", "1s")
        .args(["doctor", "--json"]);
    let (output, took) = bounded(command);
    let output = output.unwrap_or_else(|| {
        panic!(
            "job doctor was still waiting for {} after {took:?}",
            mute.socket().display()
        )
    });
    assert!(
        took < Duration::from_secs(10),
        "{took:?}: {}",
        both(&output)
    );
    silent_in_report(&output, "1s");
}

fn silent_in_report(output: &Output, limit: &str) {
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", both(output)));
    let check = |name: &str| {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == name)
            .unwrap_or_else(|| panic!("no check {name} in {report}"))
            .clone()
    };
    let daemon = check("daemon");
    assert_eq!(daemon["status"], "fail", "{daemon}");
    assert!(
        daemon
            .to_string()
            .contains(&format!("did not answer within {limit}")),
        "{daemon}"
    );
    assert_eq!(check("health")["status"], "warn", "{report}");
}

#[test]
fn doctor_without_a_configuration_tells_a_silent_service_from_none() {
    let mute = Mute::unconfigured("doctor-default");
    let mut command = mute.job();
    command
        .env_remove("JOB_CONFIG")
        .env_remove("XDG_CONFIG_HOME")
        .args(["doctor", "--json"]);
    let (output, took) = bounded(command);
    let output = output.unwrap_or_else(|| panic!("job doctor was still waiting after {took:?}"));
    assert!(
        took >= Duration::from_secs(15) && took < Duration::from_secs(25),
        "{took:?}: {}",
        both(&output)
    );
    silent_in_report(&output, "15s");
}

#[test]
fn doctor_and_the_rust_client_give_up_on_a_full_backlog() {
    let full = Full::new("backlog");
    let mut command = full.mute.job();
    command
        .env("JOB_ANSWER_WITHIN", "1s")
        .args(["doctor", "--json"]);
    let (output, took) = bounded(command);
    let output = output.unwrap_or_else(|| panic!("job doctor was still connecting after {took:?}"));
    assert!(
        took < Duration::from_secs(10),
        "{took:?}: {}",
        both(&output)
    );
    silent_in_report(&output, "1s");
    let started = Instant::now();
    let result = std::thread::spawn({
        let socket = full.mute.socket();
        move || {
            job_client::Client::connect_within(&socket, "answer-limits", Duration::from_millis(500))
                .err()
                .map(|error| error.to_string())
        }
    });
    while !result.is_finished() {
        assert!(started.elapsed() < BOUND, "connect_within still connecting");
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = started.elapsed();
    let error = result.join().unwrap();
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert!(
        error.is_some_and(|error| error.contains("timed out")),
        "{took:?}"
    );
}

#[test]
fn a_submission_gives_up_after_the_answer_limit_and_says_it_may_have_been_carried_out() {
    let mute = Mute::new("submit");
    let mut command = mute.job();
    command
        .env("JOB_ANSWER_WITHIN", "1s")
        .args(["submit", "--", "true"]);
    let (output, took) = bounded(command);
    let output = output.unwrap_or_else(|| panic!("job submit was still waiting after {took:?}"));
    assert!(
        took < Duration::from_secs(10),
        "{took:?}: {}",
        both(&output)
    );
    assert_eq!(output.status.code(), Some(76), "{}", both(&output));
    let text = both(&output);
    assert!(text.contains("did not answer within 1s"), "{text}");
    assert!(text.contains("JOB_ANSWER_WITHIN"), "{text}");
    assert!(text.contains("may have been carried out"), "{text}");
    assert!(text.contains("--idempotency-key auto:"), "{text}");
}

#[test]
fn a_read_gives_up_after_the_answer_limit_and_says_nothing_changed() {
    let mute = Mute::new("read");
    let mut command = mute.job();
    command.env("JOB_ANSWER_WITHIN", "500ms").args(["queue"]);
    let (output, took) = bounded(command);
    let output = output.unwrap_or_else(|| panic!("job queue was still waiting after {took:?}"));
    assert!(
        took >= Duration::from_millis(500) && took < Duration::from_secs(3),
        "{took:?}: {}",
        both(&output)
    );
    assert_eq!(output.status.code(), Some(125), "{}", both(&output));
    let text = both(&output);
    assert!(text.contains("did not answer within 500ms"), "{text}");
    assert!(text.contains("nothing was changed"), "{text}");
}

#[test]
fn an_answer_limit_that_is_no_duration_is_refused_before_anything_is_sent() {
    let mute = Mute::new("refused");
    for (value, words) in [
        ("soon", &["submit", "--", "true"][..]),
        ("0", &["submit", "--", "true"][..]),
        ("-1s", &["submit", "--", "true"][..]),
        ("soon", &["wait", "1"][..]),
        ("soon", &["queue"][..]),
    ] {
        let mut command = mute.job();
        command.env("JOB_ANSWER_WITHIN", value).args(words);
        let (output, took) = bounded(command);
        let output =
            output.unwrap_or_else(|| panic!("job {words:?} with {value} still ran after {took:?}"));
        assert!(took < Duration::from_secs(5), "{words:?}: {took:?}");
        assert_eq!(
            output.status.code(),
            Some(125),
            "{value}: {}",
            both(&output)
        );
        let text = both(&output);
        assert!(text.contains("JOB_ANSWER_WITHIN"), "{value}: {text}");
        assert!(text.contains("above 0"), "{value}: {text}");
    }
}

#[test]
fn a_rust_client_gives_up_on_a_service_that_never_greets() {
    let mute = Mute::new("rust-client");
    let started = Instant::now();
    let result = job_client::Client::connect_within(
        &mute.socket(),
        "answer-limits",
        Duration::from_millis(500),
    );
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
    match result {
        Err(job_client::Error::Io(error)) => {
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a mute socket greeted"),
    }
}

struct Daemon {
    base: PathBuf,
    child: Child,
}

impl Daemon {
    fn start(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("job-cl-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("config.toml"),
            "schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n",
        )
        .unwrap();
        let child = Command::new(JOB)
            .arg("daemon")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("LC_ALL", "C")
            .env("JOB_CONFIG", base.join("config.toml"))
            .env("JOB_STATE_DIR", base.join("state"))
            .env("JOB_CGROUP_ROOT", base.join("absent-cgroup"))
            .current_dir(&base)
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                fs::File::create(base.join("daemon.err")).unwrap(),
            ))
            .spawn()
            .unwrap();
        let mut daemon = Self { base, child };
        let started = Instant::now();
        while daemon.greet("connects-ready").is_none() {
            assert!(
                daemon.child.try_wait().unwrap().is_none(),
                "the service ended"
            );
            assert!(started.elapsed() < BOUND, "the service did not answer");
            std::thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    fn greet(&self, client: &str) -> Option<String> {
        let mut stream =
            std::os::unix::net::UnixStream::connect(self.base.join("state/daemon.sock")).ok()?;
        stream.set_read_timeout(Some(BOUND)).ok()?;
        std::io::Write::write_all(
            &mut stream,
            format!(
                "{{\"hello\":{{\"versions\":{{\"min\":1,\"max\":1}},\"client\":\"{client}\"}}}}\n"
            )
            .as_bytes(),
        )
        .ok()?;
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(stream), &mut line).ok()?;
        line.contains("\"hello\"").then_some(line)
    }

    fn lines(&self, client: &str, at_least: usize) -> usize {
        let needle = format!("{client} connected");
        let count = || {
            fs::read_to_string(self.base.join("daemon.err"))
                .unwrap()
                .lines()
                .filter(|line| line.contains(&needle))
                .count()
        };
        let started = Instant::now();
        let mut found = count();
        while found < at_least && started.elapsed() < BOUND {
            std::thread::sleep(Duration::from_millis(20));
            found = count();
        }
        std::thread::sleep(Duration::from_millis(200));
        count()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[test]
fn the_service_logs_the_connects_of_one_client_once_per_hour_and_counts_the_rest() {
    let daemon = Daemon::start("connects");
    for _ in 0..50 {
        assert!(daemon.greet("connects-probe 1").is_some());
    }
    assert_eq!(daemon.lines("connects-probe 1", 1), 1);
}

#[test]
fn the_service_logs_every_connect_of_a_name_past_the_names_it_keeps() {
    let daemon = Daemon::start("connects-cap");
    for n in 0..256 {
        assert!(daemon.greet(&format!("cap-{n}")).is_some());
    }
    for _ in 0..3 {
        assert!(daemon.greet("cap-past").is_some());
    }
    assert_eq!(daemon.lines("cap-past", 3), 3);
}

#[test]
fn a_submission_the_service_does_not_take_is_not_carried_out() {
    let mute = Mute::new("send");
    let mut command = mute.job();
    let words: Vec<String> = (0..12)
        .map(|n| format!("{n}{}", "x".repeat(100_000)))
        .collect();
    command
        .env("JOB_ANSWER_WITHIN", "1s")
        .args(["submit", "--", "true"])
        .args(&words);
    let (output, took) = bounded(command);
    let output = output.unwrap_or_else(|| panic!("job submit was still sending after {took:?}"));
    assert!(took < Duration::from_secs(10), "{took:?}");
    let text = both(&output);
    assert_eq!(output.status.code(), Some(125), "{text}");
    assert!(
        text.contains("did not take the request within 1s"),
        "{text}"
    );
    assert!(text.contains("nothing was changed"), "{text}");
    assert!(!text.contains("--idempotency-key"), "{text}");
}

#[test]
fn a_change_without_a_key_says_it_may_have_been_carried_out() {
    let mute = Mute::new("cancel");
    let mut command = mute.job();
    command
        .env("JOB_ANSWER_WITHIN", "500ms")
        .args(["cancel", "1"]);
    let (output, took) = bounded(command);
    let output = output.unwrap_or_else(|| panic!("job cancel was still waiting after {took:?}"));
    let text = both(&output);
    assert!(took < Duration::from_secs(5), "{took:?}: {text}");
    assert_eq!(output.status.code(), Some(125), "{text}");
    assert!(text.contains("did not answer within 500ms"), "{text}");
    assert!(text.contains("may have been carried out"), "{text}");
}

struct Peer {
    base: PathBuf,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Peer {
    fn new(
        name: &str,
        script: impl FnOnce(std::os::unix::net::UnixStream) + Send + 'static,
    ) -> Self {
        let base = Mute::base(name);
        let listener = UnixListener::bind(base.join("state/daemon.sock")).unwrap();
        let thread = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            script(stream);
        });
        Self {
            base,
            thread: Some(thread),
        }
    }

    fn socket(&self) -> PathBuf {
        self.base.join("state/daemon.sock")
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
        drop(self.thread.take());
    }
}

fn greet(
    stream: &mut std::os::unix::net::UnixStream,
    heartbeat_ms: u64,
) -> std::io::BufReader<std::os::unix::net::UnixStream> {
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
    std::io::Write::write_all(
        stream,
        format!("{{\"hello\":{{\"limits\":{{\"heartbeat_ms\":{heartbeat_ms}}}}}}}\n").as_bytes(),
    )
    .unwrap();
    reader
}

fn timed_out(result: Result<serde_json::Value, job_client::Error>) {
    match result {
        Err(job_client::Error::Io(error)) => {
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
        }
        Err(other) => panic!("{other}"),
        Ok(value) => panic!("answered {value}"),
    }
}

#[test]
fn a_rust_client_bounds_a_request_by_its_whole_answer_not_by_each_line() {
    let peer = Peer::new("rust-lines", |mut stream| {
        let _reader = greet(&mut stream, 60_000);
        for _ in 0..40 {
            if std::io::Write::write_all(&mut stream, b"{\"re\":999,\"ok\":{}}\n").is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let mut client =
        job_client::Client::connect_within(&peer.socket(), "answer-limits", Duration::from_secs(1))
            .unwrap();
    let started = Instant::now();
    timed_out(client.totals());
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(1) && took < Duration::from_secs(3),
        "{took:?}"
    );
    timed_out(client.totals());
}

#[test]
fn a_rust_client_bounds_a_request_the_service_does_not_read() {
    let peer = Peer::new("rust-send", |mut stream| {
        let _reader = greet(&mut stream, 60_000);
        std::thread::sleep(Duration::from_secs(8));
    });
    let mut client = job_client::Client::connect_within(
        &peer.socket(),
        "answer-limits",
        Duration::from_millis(500),
    )
    .unwrap();
    let started = Instant::now();
    let prefix = "x".repeat(4 << 20);
    match client.names("jobs", &prefix) {
        Err(job_client::Error::Io(error)) => {
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
        }
        Err(other) => panic!("{other}"),
        Ok(names) => panic!("answered {names:?}"),
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}");
    timed_out(client.totals());
}

#[test]
fn a_rust_subscription_waits_for_a_pushed_line_at_most_the_heartbeat_and_the_limit() {
    let peer = Peer::new("rust-push", |mut stream| {
        let mut reader = greet(&mut stream, 300);
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
        std::io::Write::write_all(&mut stream, b"{\"re\":1,\"ok\":{}}\n").unwrap();
        std::thread::sleep(Duration::from_secs(8));
    });
    let client = job_client::Client::connect_within(
        &peer.socket(),
        "answer-limits",
        Duration::from_millis(500),
    )
    .unwrap();
    let (_, mut subscription) = client.subscribe(serde_json::json!({})).unwrap();
    let started = Instant::now();
    timed_out(subscription.pushed());
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(800) && took < Duration::from_secs(3),
        "{took:?}"
    );
}
