#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test or a benchmark ends at the first result it does not expect"
)]
use std::io::{Read, Write};
mod records;

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BASH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../completions/job.bash");
const FISH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../completions/job.fish");
const ZSH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../completions/job.zsh");
const BASH_DRIVER: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/bash-completion-driver.bash"
);
const ZSH_DRIVER: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/zsh-completion-driver.zsh"
);
const SYNTAX: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/reference/syntax.md"
);

struct Daemon {
    child: Child,
    base: PathBuf,
    state: PathBuf,
    work: PathBuf,
}

impl Daemon {
    fn start(name: &str) -> Daemon {
        Daemon::start_with(name, "")
    }

    fn start_with(name: &str, config: &str) -> Daemon {
        let base = std::env::temp_dir().join(format!("job-cli-{}-{name}", std::process::id()));
        let state = base.join("state");
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(
            base.join("config.toml"),
            format!(
                "schema_version = 1\nprofile = 'ordinary'\n{config}\n[service]\nlevel = 'user'\n"
            ),
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_job"))
            .arg("daemon")
            .env("JOB_CGROUP_ROOT", base.join("absent-cgroup"))
            .env("JOB_CONFIG", base.join("config.toml"))
            .env("JOB_STATE_DIR", &state)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Daemon {
            child,
            base,
            state,
            work,
        };
        daemon.ready();
        daemon
    }

    fn ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "daemon exited during startup"
            );
            if let Ok(mut stream) = UnixStream::connect(self.state.join("daemon.sock")) {
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut response = String::new();
                if writeln!(stream, "\"Ping\"").is_ok()
                    && stream.read_to_string(&mut response).is_ok()
                    && response.contains("Pong")
                {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("daemon did not become ready");
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = plain(args);
        command
            .env("JOB_STATE_DIR", &self.state)
            .env("JOB_CONFIG", self.base.join("config.toml"))
            .env("JOB_SESSION", "cli-contract")
            .current_dir(&self.work);
        command
    }

    fn job(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn job_in(&self, directory: &Path, args: &[&str]) -> Output {
        self.command(args).current_dir(directory).output().unwrap()
    }

    fn restart(&mut self, failpoint: &str) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(self.state.join("daemon.sock"));
        self.child = Command::new(env!("CARGO_BIN_EXE_job"))
            .arg("daemon")
            .env("JOB_CGROUP_ROOT", self.base.join("absent-cgroup"))
            .env("JOB_CONFIG", self.base.join("config.toml"))
            .env("JOB_STATE_DIR", &self.state)
            .env("JOB_FAILPOINT", failpoint)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.ready();
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.job(args);
        assert!(
            output.status.success(),
            "{args:?}: {} {}",
            out(&output),
            err(&output)
        );
        out(&output)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let listed = self.job(&["list", "--state", "running,stopping", "--format", "tsv"]);
        for line in String::from_utf8_lossy(&listed.stdout).lines().skip(1) {
            if let Some(id) = line.split('\t').next() {
                let _ = self.job(&["signal", "-s", "KILL", id]);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn plain(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_job"));
    command
        .args(args)
        .env("LC_ALL", "C")
        .env_remove("LANG")
        .env_remove("LC_MESSAGES")
        .env_remove("JOB_CLI_COMPAT")
        .env(
            "JOB_STATE_DIR",
            std::env::temp_dir().join(format!("job-cli-{}-absent", std::process::id())),
        )
        .env("JOB_CONFIG", offline_config());
    command
}

fn offline_config() -> PathBuf {
    static WRITTEN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    WRITTEN
        .get_or_init(|| {
            let path =
                std::env::temp_dir().join(format!("job-cli-{}-offline.toml", std::process::id()));
            std::fs::write(
                &path,
                "schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n",
            )
            .unwrap();
            path
        })
        .clone()
}

fn offline(args: &[&str]) -> Output {
    plain(args).output().unwrap()
}

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn err(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"))
}

fn complete(script: &str, words: &str, state: &std::path::Path) -> Vec<String> {
    complete_with(script, words, state, &[])
}

fn lines(output: &Output) -> Vec<String> {
    assert!(output.status.success(), "{}", err(output));
    out(output)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn complete_with(
    script: &str,
    words: &str,
    state: &std::path::Path,
    env: &[(&str, &str)],
) -> Vec<String> {
    let output = Command::new("bash")
        .args([BASH_DRIVER, script, words])
        .env("JOB_BINARY", env!("CARGO_BIN_EXE_job"))
        .env("JOB_STATE_DIR", state)
        .env("LC_ALL", "C")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    lines(&output)
}

fn complete_zsh_with(words: &str, state: &std::path::Path, env: &[(&str, &str)]) -> Vec<String> {
    let output = Command::new("zsh")
        .args(["-f", ZSH_DRIVER, ZSH, words])
        .env("JOB_BINARY", env!("CARGO_BIN_EXE_job"))
        .env("JOB_STATE_DIR", state)
        .env("LC_ALL", "C")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    lines(&output)
}

fn shell_installed(shell: &str) -> bool {
    Command::new(shell)
        .args(["-c", "true"])
        .output()
        .is_ok_and(|output| output.status.success())
}

fn complete_fish(words: &str, state: &std::path::Path, env: &[(&str, &str)]) -> Vec<String> {
    let binary = std::path::Path::new(env!("CARGO_BIN_EXE_job"));
    let path = format!(
        "{}:{}",
        binary.parent().unwrap().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new("fish")
        .args([
            "--no-config",
            "-c",
            "source $argv[1]; complete -C $argv[2]",
            FISH,
            words,
        ])
        .env("PATH", path)
        .env("JOB_STATE_DIR", state)
        .env("LC_ALL", "C")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    lines(&output)
}

fn candidates(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.split('\t').next().unwrap_or_default().to_owned())
        .collect()
}

#[test]
fn contract_top_level_help_fits_one_screen() {
    let bare = offline(&[]);
    assert_eq!(bare.status.code(), Some(125));
    assert!(out(&bare).is_empty());
    for args in [&["help"][..], &["--help"], &["-h"]] {
        let output = offline(args);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        let text = out(&output);
        assert_eq!(text.trim_end(), err(&bare).trim_end());
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() <= 24, "{} lines", lines.len());
        assert!(lines.iter().all(|line| line.chars().count() <= 80));
        assert_eq!(lines[0], "job - a process and workload manager for Linux");
        assert_eq!(
            lines[2],
            "Usage: job AREA {NAME} ACTION {KEYWORD VALUE ...} {-- PROGRAM ...}"
        );
        for area in ["job,", "queue,", "service,", "system,", "image,", "group"] {
            assert!(text.contains(area), "{area}");
        }
        assert_eq!(
            lines[lines.len() - 1],
            "See 'job help AREA' or 'job AREA --help'."
        );
        for hidden in ["daemon", "shim", "remote", "hook", "classify", "policy"] {
            assert!(!text.contains(hidden), "{hidden}");
        }
    }
}

#[test]
fn contract_help_is_translated_and_complete() {
    let german = plain(&["help"])
        .env("LC_ALL", "de_DE.UTF-8")
        .output()
        .unwrap();
    let text = out(&german);
    assert!(text.starts_with("job - ein Prozess- und Workload-Manager für Linux\n"));
    assert!(text.contains("Aufruf: job AREA"));
    let run = plain(&["run", "--help"])
        .env("LC_ALL", "de_DE.UTF-8")
        .output()
        .unwrap();
    assert!(out(&run).contains("einen Befehl ausführen und auf ihn warten"));
    assert!(out(&run).contains("Rückgabewert:"));
    let missing = offline(&["__complete", "untranslated"]);
    if !out(&missing).is_empty() {
        eprintln!(
            "not yet translated, due before a release:\n{}",
            out(&missing)
        );
    }
    let long = offline(&["help", "--all"]);
    assert!(long.status.success());
    assert!(out(&long).starts_with("usage:\n  job run [options] -- COMMAND..."));
    assert!(out(&long).lines().count() > 100);
}

#[test]
fn contract_command_help_needs_no_service() {
    let cases: [(&[&str], &str); 9] = [
        (
            &["run", "--help"],
            "Usage: job run [OPTIONS] -- COMMAND [ARG...]",
        ),
        (
            &["run", "--queue", "builds", "-h", "--", "true"],
            "Usage: job run [OPTIONS] -- COMMAND [ARG...]",
        ),
        (
            &["queue", "set", "--help"],
            "Usage: job queue set [OPTIONS] PATH",
        ),
        (
            &["group", "set", "--help"],
            "Usage: job group set [OPTIONS] PATH",
        ),
        (&["wait", "5", "--help"], "Usage: job wait [OPTIONS] ID"),
        (&["logs", "-h"], "Usage: job logs [OPTIONS] ID"),
        (
            &["help", "queue", "set"],
            "Usage: job queue set [OPTIONS] PATH",
        ),
        (&["completion", "--help"], "Usage: job completion SHELL"),
        (&["explain", "--help"], "Usage: job explain [OPTIONS] ID"),
    ];
    for (args, usage) in cases {
        let output = offline(args);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {}", err(&output));
        let text = out(&output);
        assert!(text.contains(usage), "{args:?}: {text}");
        assert!(text.contains("Exit status:"), "{args:?}");
        assert!(text.contains("-h, --help"), "{args:?}");
    }
    let run = out(&offline(&["run", "--help"]));
    for line in [
        "  0    the Job succeeded",
        "  N    the exit status of the Job itself; 128+S when signal S ended it",
        "  1    the Job was cancelled or stopped by the service",
        "  75   the deadline passed while the Job was pending or running, or the service stayed unavailable",
        "  125  service failure, lost Job, start error or usage error",
    ] {
        assert!(run.contains(line), "{line}");
    }
    for command in ["run", "submit", "create"] {
        let text = out(&offline(&[command, "--help"]));
        assert_eq!(text.matches("\n  76   ").count(), 1, "{command}: {text}");
    }
    for command in ["wait", "edit", "release", "cancel"] {
        let text = out(&offline(&[command, "--help"]));
        assert!(!text.contains("\n  76   "), "{command}: {text}");
    }
    let manual = std::fs::read_to_string(MANUAL).unwrap();
    assert_eq!(manual.matches("\n.It 76\n").count(), 1);
    let after = offline(&["run", "--", "true", "--help"]);
    assert_eq!(after.status.code(), Some(125));
    assert!(err(&after).contains("daemon"));
    let value = offline(&["run", "--shell", "-h", "--", "true"]);
    assert_eq!(value.status.code(), Some(125));
    assert!(!out(&value).contains("Usage:"));
}

#[test]
fn contract_unknown_options_have_one_message() {
    let commands: [&[&str]; 32] = [
        &["history"],
        &["wait"],
        &["logs"],
        &["retry"],
        &["suspend"],
        &["continue"],
        &["remove"],
        &["queue", "cancel"],
        &["group", "cancel"],
        &["queue", "suspend"],
        &["group", "continue"],
        &["queue", "remove"],
        &["attempts"],
        &["explain"],
        &["signal"],
        &["status"],
        &["show"],
        &["list"],
        &["host"],
        &["run"],
        &["submit"],
        &["create"],
        &["edit"],
        &["queue", "create"],
        &["queue", "set"],
        &["queue", "show"],
        &["queue", "list"],
        &["group", "set"],
        &["group", "rename"],
        &["group", "update"],
        &["update"],
        &["release"],
    ];
    for path in commands {
        let name = path.join(" ");
        let mut args = path.to_vec();
        args.extend(["--no-such-option", "7"]);
        let output = offline(&args);
        assert_eq!(output.status.code(), Some(125), "{name}");
        assert_eq!(
            err(&output),
            format!(
                "job: unknown option `--no-such-option` for job {name}; see job {name} --help\n"
            )
        );
        assert_eq!(out(&output), "");
    }
    let missing = offline(&["wait", "7", "--timeout"]);
    assert_eq!(
        err(&missing),
        "job: option `--timeout` of job wait needs a value; see job wait --help\n"
    );
    let ends = offline(&["remove", "--", "7"]);
    assert_eq!(
        err(&ends),
        "job: job remove takes no `--`; see job remove --help\n"
    );
    let german = plain(&["explain", "7", "--no-such-option"])
        .env("LC_ALL", "de_DE.UTF-8")
        .output()
        .unwrap();
    assert_eq!(
        err(&german),
        "job: unbekannte Option `--no-such-option` für job explain; siehe job explain --help\n"
    );
    let compatible = plain(&["status", "7", "--no-such-option"])
        .env("JOB_CLI_COMPAT", "legacy")
        .output()
        .unwrap();
    assert!(err(&compatible).contains("unknown option `--no-such-option` for job status"));
    let ended = offline(&["wait", "--", "7"]);
    assert!(err(&ended).contains("daemon") || ended.status.code() == Some(75));
}

#[test]
fn contract_table_options_reach_the_parsers() {
    for (path, tail) in [
        (&["run"][..], &["--", "true"][..]),
        (&["submit"], &["--", "true"]),
        (&["queue", "set"], &["target"]),
        (&["group", "create"], &["target"]),
    ] {
        let mut query = vec!["__complete", "options"];
        query.extend(path);
        let listed = out(&offline(&query));
        assert!(listed.lines().count() > 20, "{path:?}: {listed}");
        for line in listed.lines() {
            let (option, arity) = line.split_once('\t').unwrap();
            if option == "--help" {
                continue;
            }
            let mut args = path.to_vec();
            args.push(option);
            if arity == "value" {
                args.push(if option == "--format" { "json" } else { "1" });
            }
            args.extend(tail);
            let output = offline(&args);
            let message = err(&output);
            for refusal in [
                "unknown option",
                "unknown setting",
                "needs a value",
                "cannot read",
            ] {
                assert!(!message.contains(refusal), "{args:?}: {message}");
            }
        }
    }
    let run = out(&offline(&["__complete", "options", "run"]));
    for option in [
        "--cpu-affinity\tvalue",
        "--numa-policy\tvalue",
        "--rlimit\tvalue",
        "--no-new-privs\tvalue",
        "--cap-drop\tvalue",
        "--seccomp-deny\tvalue",
        "--pty\tflag",
        "--queue\tvalue",
    ] {
        assert!(run.lines().any(|line| line == option), "{option}");
    }
    let set = out(&offline(&["__complete", "options", "queue", "set"]));
    for option in [
        "--job-cpu-affinity\tvalue",
        "--job-rlimit\tvalue",
        "--job-seccomp-deny\tvalue",
        "--job-memory-max\tvalue",
        "--job-io-max\tvalue",
        "--max-running\tvalue",
    ] {
        assert!(set.lines().any(|line| line == option), "{option}");
    }
}

#[test]
fn contract_completion_scripts_are_generated() {
    for (shell, path) in [("bash", BASH), ("fish", FISH), ("zsh", ZSH)] {
        let output = offline(&["completion", shell]);
        assert!(output.status.success());
        let german = plain(&["completion", shell])
            .env("LC_ALL", "de_DE.UTF-8")
            .output()
            .unwrap();
        assert_eq!(out(&output), out(&german));
        assert_eq!(
            out(&output),
            std::fs::read_to_string(path).unwrap(),
            "write {path} again with: job completion {shell}"
        );
    }
    assert!(
        Command::new("bash")
            .args(["-n", BASH])
            .status()
            .unwrap()
            .success()
    );
    let refused = offline(&["completion", "tcsh"]);
    assert_eq!(refused.status.code(), Some(125));
    assert_eq!(
        err(&refused),
        "job: job completion cannot read `tcsh`; see job completion --help\n"
    );
    let absent = std::env::temp_dir().join(format!("job-cli-{}-absent", std::process::id()));
    assert_eq!(complete(BASH, "job ru", &absent), ["run"]);
    assert_eq!(
        complete(BASH, "job queue s", &absent),
        ["show", "set", "suspend"]
    );
    assert_eq!(
        complete(BASH, "job run --net ''", &absent),
        ["default", "none"]
    );
    assert_eq!(
        complete(BASH, "job logs --stream s", &absent),
        ["stdout", "stderr"]
    );
    assert_eq!(
        complete(BASH, "job run --cap-drop sys_a", &absent),
        ["sys_admin"]
    );
    assert_eq!(
        complete(BASH, "job queue set --job-seccomp-deny ptr", &absent),
        ["ptrace"]
    );
    assert_eq!(complete(BASH, "job signal -s K", &absent), ["KILL"]);
    assert_eq!(complete(BASH, "job screenshot --p", &absent), ["--pid"]);
    assert_eq!(
        complete(BASH, "job completion ''", &absent),
        ["bash", "fish", "zsh"]
    );
    assert_eq!(complete(BASH, "job wait ''", &absent), Vec::<String>::new());
    assert!(
        std::fs::read_to_string(BASH)
            .unwrap()
            .ends_with("\ncomplete -F _job_complete job\n")
    );
    assert!(complete(BASH, "job run -- ech", &absent).contains(&"echo".to_owned()));
    assert_eq!(
        complete(BASH, "job wait -- ''", &absent),
        Vec::<String>::new()
    );
    assert_eq!(
        complete(BASH, "job run --namespaces user,", &absent),
        [
            "user,cgroup",
            "user,ipc",
            "user,mount",
            "user,pid",
            "user,uts"
        ]
    );
    assert_eq!(
        complete(BASH, "job run --namespaces inherit,", &absent),
        Vec::<String>::new()
    );
    assert_eq!(
        complete(BASH, "job run --cap-drop sys_admin,a", &absent),
        [
            "sys_admin,audit_control",
            "sys_admin,audit_read",
            "sys_admin,audit_write"
        ]
    );
    assert_eq!(
        complete(BASH, "job list --state held,held,r", &absent),
        ["held,held,running"]
    );
    assert_eq!(
        complete(BASH, "job run --namespaces user,m", &absent),
        ["user,mount"]
    );
    assert_eq!(
        complete(BASH, "job list --state held,r", &absent),
        ["held,running"]
    );
    assert_eq!(
        complete(BASH, "job run --execution-profile ''", &absent),
        ["none"]
    );
    assert_eq!(
        complete(BASH, "job profile show ''", &absent),
        Vec::<String>::new()
    );
    assert_eq!(
        complete_with(
            BASH,
            "job run --monitor ''",
            &absent,
            &[("DISPLAY", ":4711")]
        ),
        ["left", "primary", "right"]
    );
    assert_eq!(
        complete(BASH, "job run --io-max 8:0,r", &absent),
        ["8:0,rbps=", "8:0,riops="]
    );
    assert_eq!(
        complete(BASH, "job release ''", &absent),
        Vec::<String>::new()
    );
    assert_eq!(
        complete(BASH, "job run --mem ''", &absent),
        Vec::<String>::new()
    );
}

fn complete_zsh(words: &str, state: &std::path::Path) -> Vec<String> {
    complete_zsh_with(words, state, &[])
}

#[test]
fn contract_zsh_completion_offers_what_bash_offers() {
    if Command::new("zsh").arg("-fc").arg("true").output().is_err() {
        println!("skipped: zsh is not installed");
        return;
    }
    assert!(
        Command::new("zsh")
            .args(["-n", ZSH])
            .status()
            .unwrap()
            .success()
    );
    let absent = std::env::temp_dir().join(format!("job-cli-{}-zsh-absent", std::process::id()));
    for words in [
        "job ru",
        "job queue s",
        "job run --net ''",
        "job logs --stream s",
        "job run --cap-drop sys_a",
        "job queue set --job-seccomp-deny ptr",
        "job signal -s K",
        "job screenshot --p",
        "job completion ''",
        "job wait ''",
        "job release ''",
        "job run --namespaces user,m",
        "job list --state held,r",
        "job run --execution-profile ''",
        "job run --io-max 8:0,r",
    ] {
        assert_eq!(
            complete_zsh(words, &absent),
            complete(BASH, words, &absent),
            "{words}"
        );
    }
    assert_eq!(
        complete_zsh("job run --mem ''", &absent),
        ["<message SIZE: memory to reserve, for example 4G>"]
    );
    assert_eq!(
        complete_zsh("job run --memory-max ''", &absent),
        ["unlimited"]
    );
    assert_eq!(
        complete_zsh_with("job run --on ''", &absent, &[("HOME", "/nonexistent")]),
        ["<message USER@HOST: run on the job service of another host over ssh>"]
    );
    assert_eq!(complete_zsh("job --s", &absent), ["--system"]);
    assert_eq!(complete_zsh("job run --dir ''", &absent), ["<files -/>"]);
    assert_eq!(complete_zsh("job run -- ''", &absent), ["<normal 1 >"]);
}

#[test]
fn contract_dynamic_completion_is_bounded() {
    let down = Instant::now();
    for kind in [
        "job",
        "anyjob",
        "ended",
        "held",
        "waiting",
        "running",
        "suspended",
        "active",
        "updatable",
        "terminal",
        "explain",
        "target",
        "queue",
        "group",
        "object",
        "netname",
        "profile",
        "class",
        "label",
        "session",
        "device",
        "iomax",
        "ioweight",
        "iobfq",
        "attempt",
        "operation",
        "nothing",
    ] {
        let output = offline(&["__complete", kind, ""]);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(out(&output), "");
        assert_eq!(err(&output), "");
    }
    assert!(down.elapsed() < Duration::from_secs(5));
    let daemon = Daemon::start("complete");
    daemon.ok(&["group", "create", "development"]);
    daemon.ok(&["queue", "create", "--group", "development", "builds"]);
    let held = daemon.ok(&["create", "--queue", "development/builds", "--", "true"]);
    let held = held.trim();
    assert_eq!(
        daemon.ok(&["__complete", "job", ""]),
        format!("{held}\theld  true\n")
    );
    assert_eq!(candidates(&daemon.ok(&["__complete", "job", held])), [held]);
    assert_eq!(daemon.ok(&["__complete", "job", "x"]), "");
    let queues = daemon.ok(&["__complete", "queue", ""]);
    assert!(
        queues
            .lines()
            .any(|line| line == "development/builds\tqueue")
    );
    assert_eq!(
        daemon.ok(&["__complete", "queue", "dev"]),
        "development/builds\tqueue\n"
    );
    assert_eq!(
        daemon.ok(&["__complete", "group", "dev"]),
        "development\tgroup\n"
    );
    let objects = daemon.ok(&["__complete", "object", "dev"]);
    assert_eq!(objects, "development\tgroup\ndevelopment/builds\tqueue\n");
    assert_eq!(complete(BASH, "job wait ''", &daemon.state), [held]);
    assert_eq!(
        complete(BASH, "job run --queue dev", &daemon.state),
        ["development/builds"]
    );
    assert_eq!(
        complete(BASH, "job queue show dev", &daemon.state),
        ["development/builds"]
    );
    assert_eq!(
        complete(BASH, "job queue move --group dev", &daemon.state),
        ["development"]
    );
    if Command::new("zsh").arg("-fc").arg("true").output().is_ok() {
        for words in [
            "job wait ''",
            "job run --queue dev",
            "job queue show dev",
            "job queue move --group dev",
        ] {
            assert_eq!(
                complete_zsh(words, &daemon.state),
                complete(BASH, words, &daemon.state),
                "{words}"
            );
        }
    }
    for index in 0..230 {
        daemon.ok(&["queue", "create", &format!("many{index:03}")]);
    }
    let many = daemon.ok(&["__complete", "queue", "many"]);
    assert_eq!(many.lines().count(), 200);
    std::fs::create_dir_all(daemon.base.join("stalled")).unwrap();
    let stalled =
        std::os::unix::net::UnixListener::bind(daemon.base.join("stalled/daemon.sock")).unwrap();
    let started = Instant::now();
    let output = plain(&["__complete", "job", ""])
        .env("JOB_STATE_DIR", daemon.base.join("stalled"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(out(&output), "");
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert!(started.elapsed() < Duration::from_secs(3));
    drop(stalled);
}

#[test]
fn contract_list_and_show_are_aliases() {
    let daemon = Daemon::start("inspect");
    daemon.ok(&["queue", "create", "builds"]);
    let empty = daemon.ok(&["list"]);
    assert_eq!(empty, "no jobs are queued or running\n");
    let held = daemon.ok(&["create", "--queue", "builds", "--", "true"]);
    let held = held.trim();
    let other = daemon.ok(&["create", "--", "true"]);
    let other = other.trim();
    let all = daemon.ok(&["list"]);
    assert_eq!(all.lines().count(), 2);
    assert!(all.lines().all(|line| line.contains("held")));
    let builds = daemon.ok(&["list", "--queue", "builds"]);
    assert_eq!(builds.lines().count(), 1);
    assert!(builds.trim_start().starts_with(held));
    assert_eq!(daemon.ok(&["list", "-q", "/builds"]), builds);
    let listed = json(&daemon.ok(&["list", "--json"]));
    assert_eq!(listed["schema_version"], 1);
    let mut ids: Vec<String> = listed["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["job"]["id"].to_string())
        .collect();
    ids.sort();
    let mut expected = [held.to_owned(), other.to_owned()];
    expected.sort();
    assert_eq!(ids, expected);
    let enveloped = json(&daemon.ok(&["list", "--queue", "builds", "--format", "json"]));
    assert_eq!(enveloped["kind"], "list");
    assert_eq!(enveloped["data"]["jobs"][0]["job"]["id"].to_string(), held);
    let absent = daemon.job(&["list", "--queue", "nowhere"]);
    assert_eq!(absent.status.code(), Some(125));
    assert_eq!(err(&absent), "job: there is no Queue `nowhere`\n");
    let operand = daemon.job(&["list", "builds"]);
    assert_eq!(
        err(&operand),
        "job: job list takes no operand `builds`; see job list --help\n"
    );
    let status = daemon.job(&["status", held, "--json"]);
    let show = daemon.job(&["show", held, "--json"]);
    assert_eq!(show.status.code(), status.status.code());
    assert_eq!(show.stdout, status.stdout);
    let reversed = daemon.job(&["show", "--json", held]);
    assert_eq!(reversed.stdout, status.stdout);
    let text = daemon.job(&["show", held]);
    assert_eq!(text.stdout, daemon.job(&["status", held]).stdout);
    let twice = daemon.job(&["show", held, other]);
    assert_eq!(
        err(&twice),
        "job: job show takes exactly one ID; see job show --help\n"
    );
}

#[test]
fn contract_format_json_wraps_the_same_data() {
    let daemon = Daemon::start("format");
    daemon.ok(&["queue", "create", "builds"]);
    let id = daemon.ok(&["submit", "--queue", "builds", "--", "true"]);
    let id = id.trim();
    let plain_wait = daemon.job(&["wait", "--json", id]);
    assert_eq!(plain_wait.status.code(), Some(0), "{}", err(&plain_wait));
    let wait = out(&plain_wait);
    assert!(wait.starts_with("{\"error\":null,\"exit_status\":0,\"job\":{"));
    assert!(wait.ends_with(",\"outcome\":\"completed\",\"schema_version\":1}\n"));
    let wrapped = daemon.job(&["wait", "--format", "json", id]);
    assert_eq!(wrapped.status.code(), Some(0));
    assert_eq!(
        out(&wrapped),
        format!(
            "{{\"schema_version\":1,\"kind\":\"wait\",\"data\":{}}}\n",
            wait.trim_end()
        )
    );
    assert_eq!(out(&daemon.job(&["wait", "--json", id])), wait);
    assert_eq!(
        out(&daemon.job(&["wait", "--format", "json", "--json", id])),
        out(&wrapped)
    );
    assert_eq!(out(&daemon.job(&["wait", "--format", "text", id])), "");

    let history = daemon.job(&["history", id]);
    assert_eq!(history.status.code(), Some(125));
    assert!(err(&history).contains("has no record of its processes"));
    let attempts = out(&daemon.job(&["attempts", id, "--json"]));
    assert!(attempts.starts_with("{\"attempts\":[{"));
    assert!(attempts.ends_with("],\"schema_version\":1}\n"));
    assert_eq!(
        out(&daemon.job(&["attempts", id, "--format", "json"])),
        format!(
            "{{\"schema_version\":1,\"kind\":\"attempts\",\"data\":{}}}\n",
            attempts.trim_end()
        )
    );

    let show = out(&daemon.job(&["queue", "show", "builds", "--json"]));
    assert!(show.starts_with("{\n  \"objects\": [\n    {\n"));
    assert!(show.ends_with("  ],\n  \"schema_version\": 1\n}\n"));
    assert_eq!(
        out(&daemon.job(&["queue", "show", "builds", "--json"])),
        show
    );
    let wrapped = out(&daemon.job(&["queue", "show", "builds", "--format", "json"]));
    assert_eq!(wrapped.lines().count(), 1);
    assert!(wrapped.starts_with("{\"schema_version\":1,\"kind\":\"queue_show\",\"data\":{"));
    assert_eq!(json(&wrapped)["data"], json(&show));

    let status = json(&out(&daemon.job(&["status", id, "--format", "json"])));
    assert_eq!(status["schema_version"], 1);
    assert_eq!(status["kind"], "status");
    assert_eq!(status["data"]["id"].to_string(), id);
    let run = daemon.job(&["run", "--format", "json", "--", "sh", "-c", "exit 3"]);
    assert_eq!(run.status.code(), Some(3));
    let run = json(&out(&run));
    assert_eq!(run["kind"], "run");
    assert_eq!(run["data"]["outcome"], "completed");
    assert_eq!(run["data"]["exit_status"], 3);

    let usage = daemon.job(&["wait", "--format", "json", id, "--no-such-option"]);
    assert_eq!(usage.status.code(), Some(125));
    let envelope = json(&out(&usage));
    assert_eq!(envelope["kind"], "wait");
    assert_eq!(envelope["data"]["outcome"], "usage_error");
    assert_eq!(envelope["data"]["exit_status"], 125);
    assert_eq!(envelope["data"]["job"], serde_json::Value::Null);
    assert!(
        envelope["data"]["error"]
            .as_str()
            .unwrap()
            .contains("--no-such-option")
    );
    let word = json(&out(&daemon.job(&["wait", "--format", "json", "word"])));
    assert_eq!(word["data"]["outcome"], "usage_error");
    let empty = json(&out(&daemon.job(&["run", "--format", "json", "--"])));
    assert_eq!(empty["kind"], "run");
    assert_eq!(empty["data"]["outcome"], "usage_error");
    let unknown = daemon.job(&["wait", "--format", "json", "999999"]);
    assert_eq!(unknown.status.code(), Some(125));
    assert_eq!(json(&out(&unknown))["data"]["outcome"], "service_error");
    let attempts = daemon.job(&["attempts", "999999", "--format", "json"]);
    assert_eq!(attempts.status.code(), Some(125));
    let envelope = json(&out(&attempts));
    assert_eq!(envelope["kind"], "error");
    assert_eq!(envelope["data"]["command"], "attempts");
    assert_eq!(envelope["data"]["outcome"], "service_error");
    assert_eq!(envelope["data"]["exit_status"], 125);
    assert!(!err(&attempts).is_empty());
    let format = daemon.job(&["wait", "--format", "xml", id]);
    assert_eq!(format.status.code(), Some(125));
    assert_eq!(
        err(&format),
        "job: `xml` is not an output format of job wait; write text or json\n"
    );
    assert_eq!(out(&format), "");
    let literal = daemon.job(&["run", "--", "echo", "--format", "json"]);
    assert_eq!(literal.status.code(), Some(0), "{}", err(&literal));
    assert!(out(&literal).contains("--format json"));

    let down = offline(&["status", "7", "--format", "json"]);
    assert_eq!(down.status.code(), Some(125));
    let envelope = json(&out(&down));
    assert_eq!(envelope["kind"], "error");
    assert_eq!(envelope["data"]["outcome"], "service_error");
}

#[test]
fn contract_syntax_reference_is_generated() {
    let output = offline(&["help", "--syntax"]);
    assert!(output.status.success());
    let text = out(&output);
    assert_eq!(
        text,
        std::fs::read_to_string(SYNTAX).unwrap(),
        "write {SYNTAX} again with: job help --syntax"
    );
    for heading in [
        "### job run",
        "### job queue set",
        "### job group cancel",
        "### job completion",
        "### job daemon",
        "### job queue add",
    ] {
        assert!(text.lines().any(|line| line == heading), "{heading}");
    }
    assert!(!text.contains("### job shim"));
    assert!(!text.contains("### job __complete"));
    assert!(text.contains("| 75 | the change is still pending |"));
    assert!(text.contains("| 125 | service failure, lost Job, start error or usage error |"));
}

fn field(line: &str, index: usize) -> &str {
    line.split('\t').nth(index).unwrap_or("")
}

#[test]
fn cli2_list_shows_completed_jobs_as_table_json_and_tsv() {
    let daemon = Daemon::start("cli2-list");
    let done = daemon.ok(&["submit", "--", "true"]);
    let done = done.trim();
    assert_eq!(daemon.job(&["wait", done]).status.code(), Some(0));
    let failed = daemon.ok(&["submit", "--", "sh", "-c", "exit 3"]);
    let failed = failed.trim();
    assert_eq!(daemon.job(&["wait", failed]).status.code(), Some(3));
    let held = daemon.ok(&["create", "--", "true"]);
    let held = held.trim();

    let active = daemon.ok(&["list"]);
    assert_eq!(active.lines().count(), 1);
    assert!(active.trim_start().starts_with(held));

    let all = daemon.ok(&["list", "--all"]);
    let lines: Vec<&str> = all.lines().collect();
    assert_eq!(lines.len(), 4, "{all}");
    assert!(lines[0].starts_with("ID") && lines[0].contains("STATE"));
    assert!(lines[1].starts_with(done) && lines[1].contains("succeeded"));
    assert!(lines[2].starts_with(failed) && lines[2].contains("failed"));
    assert!(lines[3].starts_with(held) && lines[3].contains("held"));

    let one = daemon.job(&["list", "--state", "succeeded,failed", "--limit", "1"]);
    assert_eq!(one.status.code(), Some(0));
    assert_eq!(out(&one).lines().count(), 2);
    assert!(out(&one).lines().nth(1).unwrap().starts_with(failed));
    assert!(err(&one).contains("more Jobs match than were listed"));

    let enveloped = json(&daemon.ok(&["list", "--all", "--format", "json"]));
    assert_eq!(enveloped["kind"], "list");
    assert_eq!(enveloped["data"]["jobs"].as_array().unwrap().len(), 3);
    assert_eq!(enveloped["data"]["more"], false);
    assert_eq!(enveloped["data"]["jobs"][1]["job"]["state"], "Failed");
    let plain_json = json(&daemon.ok(&["list", "--state", "held", "--json"]));
    assert_eq!(plain_json["jobs"][0]["job"]["id"].to_string(), held);

    let tsv = daemon.ok(&["list", "--all", "--format", "tsv"]);
    let rows: Vec<&str> = tsv.lines().collect();
    assert_eq!(
        rows[0],
        "id\tattempt\tstate\tqueue\tsession\tpriority\tsubmitted_ms\tstarted_ms\tfinished_ms\texit_status\tlabels\tcommand"
    );
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|row| row.split('\t').count() == 12));
    assert_eq!(field(rows[2], 0), failed);
    assert_eq!(field(rows[2], 2), "failed");
    assert_eq!(field(rows[2], 3), "default");
    assert_eq!(field(rows[2], 9), "3");
    assert_eq!(
        json(field(rows[2], 11)),
        serde_json::json!(["sh", "-c", "exit 3"])
    );
    assert_eq!(field(rows[3], 9), "");
    let german = daemon
        .command(&["list", "--all", "--format", "tsv"])
        .env("LC_ALL", "de_DE.UTF-8")
        .output()
        .unwrap();
    assert_eq!(out(&german), tsv);
    let objects = daemon.ok(&["queue", "list", "--format", "tsv"]);
    assert_eq!(
        objects,
        "id\tpath\tkind\tpaused\tclosed\tlabels\n2\tdefault\tqueue\tfalse\tfalse\t{}\n"
    );
    let groups = daemon.ok(&["group", "list", "--format", "tsv"]);
    assert!(groups.starts_with("id\tpath\tkind\tpaused\tclosed\tlabels\n1\t/\tgroup\t"));

    let state = daemon.job(&["list", "--state", "done", "--format", "json"]);
    assert_eq!(state.status.code(), Some(125));
    assert_eq!(json(&out(&state))["data"]["outcome"], "usage_error");
    let both = daemon.job(&["list", "--all", "--state", "held"]);
    assert_eq!(
        err(&both),
        "job: --all and --state are mutually exclusive\n"
    );
    let limit = daemon.job(&["list", "--limit", "0"]);
    assert_eq!(limit.status.code(), Some(125));
    assert!(err(&limit).contains("--limit: `0` is not a number from 1 through 10000"));
    let format = daemon.job(&["list", "--format", "xml"]);
    assert_eq!(
        err(&format),
        "job: `xml` is not an output format of job list; write text, json or tsv\n"
    );
    let mixed = daemon.job(&["list", "--format", "tsv", "--json"]);
    assert_eq!(mixed.status.code(), Some(125));

    assert_eq!(candidates(&daemon.ok(&["__complete", "job", ""])), [held]);
    let mut any: Vec<String> = candidates(&daemon.ok(&["__complete", "anyjob", ""]));
    any.sort();
    let mut expected = vec![done.to_owned(), failed.to_owned(), held.to_owned()];
    expected.sort();
    assert_eq!(any, expected);
    let ended = candidates(&daemon.ok(&["__complete", "ended", ""]));
    assert!(ended.iter().any(|line| line == done));
    assert!(ended.iter().any(|line| line == failed));
    assert!(!ended.iter().any(|line| line == held));
    for words in ["job show ''", "job logs ''", "job attempts ''"] {
        let mut offered = complete(BASH, words, &daemon.state);
        offered.sort();
        assert_eq!(offered, expected, "{words}");
    }
    let mut retried = complete(BASH, "job retry ''", &daemon.state);
    retried.sort();
    let mut finished = vec![done.to_owned(), failed.to_owned()];
    finished.sort();
    assert_eq!(retried, finished);
    assert_eq!(complete(BASH, "job wait ''", &daemon.state), [held]);
}

#[test]
fn cli2_move_keeps_identity_and_waiting_credit() {
    let daemon = Daemon::start("cli2-move");
    daemon.ok(&[
        "queue",
        "create",
        "source",
        "--max-running",
        "1",
        "--aging",
        "1s",
    ]);
    daemon.ok(&["queue", "create", "target"]);
    daemon.ok(&["queue", "create", "shut"]);
    daemon.ok(&["queue", "create", "narrow", "--priority-max", "5"]);
    daemon.ok(&["queue", "close", "shut"]);
    daemon.ok(&["queue", "pause", "target"]);
    let running = daemon.ok(&["submit", "-q", "source", "--", "sleep", "600"]);
    let running = running.trim();
    let waiting = daemon.ok(&["submit", "-q", "source", "--priority", "9", "--", "true"]);
    let waiting = waiting.trim();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let credit = json(&daemon.ok(&["explain", waiting, "--json"]))["eligible_wait_ms"]
            .as_u64()
            .unwrap();
        if credit >= 200 {
            break;
        }
        assert!(Instant::now() < deadline, "no waiting credit accrued");
        std::thread::sleep(Duration::from_millis(50));
    }
    daemon.ok(&["queue", "pause", "source"]);
    let before = json(&daemon.ok(&["explain", waiting, "--json"]));
    let record = json(&daemon.ok(&["list", "--state", "queued", "--json"]));
    let record = &record["jobs"][0]["job"];
    assert!(before["eligible_wait_ms"].as_u64().unwrap() >= 200);

    let refused = daemon.job(&["move", running, "--queue", "target"]);
    assert_eq!(refused.status.code(), Some(125));
    assert_eq!(
        err(&refused),
        format!("job: Job {running} is running; only held and queued Jobs can be moved\n")
    );
    let absent = daemon.job(&["move", waiting, "--queue", "nowhere"]);
    assert_eq!(err(&absent), "job: there is no Queue `nowhere`\n");
    let closed = daemon.job(&["move", waiting, "--queue", "shut"]);
    assert_eq!(closed.status.code(), Some(125));
    assert!(
        err(&closed).contains("takes no new jobs"),
        "{}",
        err(&closed)
    );
    let bound = daemon.job(&["move", waiting, "--queue", "narrow"]);
    assert_eq!(bound.status.code(), Some(125));
    assert!(err(&bound).contains("priority"), "{}", err(&bound));
    let usage = daemon.job(&["move", waiting, "--format", "json"]);
    assert_eq!(usage.status.code(), Some(125));
    assert_eq!(json(&out(&usage))["data"]["outcome"], "usage_error");
    assert_eq!(
        json(&daemon.ok(&["explain", waiting, "--json"]))["eligible_wait_ms"],
        before["eligible_wait_ms"]
    );

    assert_eq!(
        daemon.ok(&["move", waiting, "--queue", "target"]),
        format!("Job {waiting} is in Queue target\n")
    );
    let after = json(&daemon.ok(&["explain", waiting, "--json"]));
    assert_eq!(after["eligible_wait_ms"], before["eligible_wait_ms"]);
    assert_eq!(after["state"], "Queued");
    assert_eq!(after["attempt"], before["attempt"]);
    let moved = json(&daemon.ok(&["list", "--state", "queued", "--json"]));
    let moved = &moved["jobs"][0]["job"];
    assert_eq!(moved["id"].to_string(), waiting);
    assert_eq!(moved["spec"]["queue"], "target");
    assert_eq!(moved["submitted_ms"], record["submitted_ms"]);
    assert_eq!(moved["released_ms"], record["released_ms"]);
    assert_eq!(
        moved["attempt_submitted_ms"],
        record["attempt_submitted_ms"]
    );
    assert_eq!(moved["spec"]["declared"]["priority"], 9);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        json(&daemon.ok(&["explain", waiting, "--json"]))["eligible_wait_ms"],
        before["eligible_wait_ms"]
    );

    let held = daemon.ok(&["create", "-q", "source", "--", "true"]);
    let held = held.trim();
    let wrapped = json(&daemon.ok(&["move", held, "-q", "target", "--format", "json"]));
    assert_eq!(wrapped["kind"], "move");
    assert_eq!(wrapped["data"]["state"], "Held");
    assert_eq!(wrapped["data"]["spec"]["queue"], "target");
    assert_eq!(
        daemon.ok(&["move", held, "-q", "target"]),
        format!("Job {held} is in Queue target\n")
    );

    let audit = daemon.ok(&["audit", "--action", "move"]);
    assert!(
        audit.lines().any(|line| {
            field(line, 2) == "move" && field(line, 3) == waiting && field(line, 7) == "ok"
        }),
        "{audit}"
    );
    assert!(
        audit
            .lines()
            .any(|line| { field(line, 3) == running && field(line, 7).starts_with("error: ") })
    );
    daemon.ok(&["cancel", running]);
    assert_eq!(daemon.job(&["wait", running]).status.code(), Some(1));
    let ended = daemon.job(&["move", running, "--queue", "target"]);
    assert_eq!(
        err(&ended),
        format!("job: Job {running} is cancelled; only held and queued Jobs can be moved\n")
    );
}

#[test]
fn cli2_labels_classify_jobs_queues_and_groups() {
    let daemon = Daemon::start("cli2-labels");
    daemon.ok(&["group", "create", "team", "--label", "owner=build"]);
    daemon.ok(&[
        "queue",
        "create",
        "team/fast",
        "--label",
        "tier=1",
        "--label",
        "owner=ci",
    ]);
    daemon.ok(&["queue", "create", "slow"]);
    daemon.ok(&["queue", "pause", "team/fast"]);
    let first = daemon.ok(&[
        "submit",
        "-q",
        "team/fast",
        "--label",
        "kind=build",
        "--label",
        "note=a b,c=d",
        "--",
        "true",
    ]);
    let first = first.trim();
    let second = daemon.ok(&["create", "--label", "kind=test", "--", "true"]);
    let second = second.trim();

    let status = json(&out(&daemon.job(&["show", second, "--json"])));
    assert_eq!(status["spec"]["declared"]["labels"]["kind"], "test");
    let shown = daemon.job(&["show", first]);
    assert!(
        out(&shown).contains("labels: kind=build, note=a b,c=d\n"),
        "{}",
        out(&shown)
    );
    let unlabelled = daemon.ok(&["create", "--", "true"]);
    let plain_show = daemon.job(&["show", unlabelled.trim()]);
    assert!(!out(&plain_show).contains("labels"));
    assert!(
        json(&out(&daemon.job(&["show", unlabelled.trim(), "--json"])))["spec"]["declared"]
            .get("labels")
            .is_none()
    );

    let builds = daemon.ok(&["list", "--label", "kind=build"]);
    assert_eq!(builds.lines().count(), 2);
    assert!(builds.lines().nth(1).unwrap().starts_with(first));
    assert!(builds.contains("kind=build,note=a b,c=d"));
    let both = daemon.ok(&[
        "list",
        "--label",
        "kind=build",
        "--label",
        "note=a b,c=d",
        "--format",
        "tsv",
    ]);
    assert_eq!(both.lines().count(), 2);
    assert_eq!(
        json(field(both.lines().nth(1).unwrap(), 10)),
        serde_json::json!({"kind": "build", "note": "a b,c=d"})
    );
    assert_eq!(
        daemon.ok(&["list", "--label", "kind=none"]),
        "no Jobs match\n"
    );

    let fast = json(&daemon.ok(&["queue", "show", "team/fast", "--json"]));
    assert_eq!(
        fast["objects"][0]["object"]["config"]["labels"]["tier"],
        "1"
    );
    assert!(fast["objects"][0]["effective"].get("labels").is_none());
    let queues = daemon.ok(&["queue", "list", "--label", "tier=1"]);
    assert_eq!(queues.lines().count(), 1);
    assert!(queues.contains("\tteam/fast\t"));
    let queues = json(&daemon.ok(&["queue", "list", "--label", "tier=1", "--format", "json"]));
    assert_eq!(queues["kind"], "queue_list");
    assert_eq!(queues["data"]["objects"].as_array().unwrap().len(), 1);
    let groups = daemon.ok(&["group", "list", "--label", "owner=build", "--format", "tsv"]);
    assert_eq!(groups.lines().count(), 2);
    assert_eq!(field(groups.lines().nth(1).unwrap(), 1), "team");
    assert_eq!(
        field(groups.lines().nth(1).unwrap(), 5),
        "{\"owner\":\"build\"}"
    );

    daemon.ok(&[
        "queue",
        "set",
        "team/fast",
        "--label",
        "tier=2",
        "--label",
        "extra=x",
    ]);
    daemon.ok(&["queue", "unset", "team/fast", "label-owner"]);
    let fast = json(&daemon.ok(&["queue", "show", "team/fast", "--json"]));
    assert_eq!(
        fast["objects"][0]["object"]["config"]["labels"],
        serde_json::json!({"extra": "x", "tier": "2"})
    );
    daemon.ok(&["queue", "resume", "team/fast"]);
    assert_eq!(daemon.job(&["wait", first]).status.code(), Some(0));
    let fast = json(&daemon.ok(&["queue", "show", "team/fast", "--json"]));
    assert_eq!(
        fast["objects"][0]["object"]["config"]["labels"]["tier"],
        "2"
    );
    daemon.ok(&["queue", "unset", "team/fast", "labels"]);
    let fast = json(&daemon.ok(&["queue", "show", "team/fast", "--json"]));
    assert!(
        fast["objects"][0]["object"]["config"]
            .get("labels")
            .is_none()
    );

    let long = format!("k={}", "v".repeat(256));
    let upper = daemon.job(&["submit", "--label", "Kind=x", "--", "true"]);
    assert_eq!(upper.status.code(), Some(125));
    assert!(err(&upper).contains("`Kind=x` is not a label"));
    for bad in ["novalue", "=x", long.as_str(), "k=a\tb"] {
        let refused = daemon.job(&["queue", "set", "slow", "--label", bad]);
        assert_eq!(refused.status.code(), Some(125), "{bad}");
        assert!(err(&refused).contains("is not a label"), "{bad}");
    }
    let twice = daemon.job(&["submit", "--label", "a=1", "--label", "a=2", "--", "true"]);
    assert_eq!(err(&twice), "job: label `a` is given twice\n");
    let mut many = vec!["queue".to_owned(), "set".to_owned(), "slow".to_owned()];
    for index in 0..33 {
        many.extend(["--label".to_owned(), format!("k{index}=v")]);
    }
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let refused = daemon.job(&many);
    assert_eq!(refused.status.code(), Some(125));
    assert_eq!(err(&refused), "job: an object carries at most 32 labels\n");
    daemon.ok(&many[..many.len() - 2]);
    let over = daemon.job(&["queue", "set", "slow", "--label", "one-more=v"]);
    assert!(err(&over).contains("an object carries at most 32 labels"));
    let help = daemon.ok(&["run", "--help"]);
    assert!(help.contains("it never affects scheduling or policy"));
}

fn holds_a_socket(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let sockets = std::fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .any(|target| target.to_string_lossy().starts_with("socket:"));
        if sockets {
            return;
        }
        assert!(Instant::now() < deadline, "process {pid} opened no socket");
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Attached {
    child: Child,
    stdout: std::io::BufReader<std::process::ChildStdout>,
    stderr: std::io::BufReader<std::process::ChildStderr>,
}

impl Attached {
    fn start(daemon: &Daemon, args: &[&str]) -> Attached {
        let mut child = daemon
            .command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let stderr = std::io::BufReader::new(child.stderr.take().unwrap());
        Attached {
            child,
            stdout,
            stderr,
        }
    }

    fn out_line(&mut self) -> String {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut self.stdout, &mut line).unwrap();
        line
    }

    fn err_line(&mut self) -> String {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut self.stderr, &mut line).unwrap();
        line
    }

    fn signal(&self, signal: i32) {
        assert!(job_sys::process::kill(self.child.id() as i32, signal).is_ok());
    }

    fn end(mut self) -> (std::process::ExitStatus, String, String) {
        let mut out = String::new();
        let mut err = String::new();
        self.stdout.read_to_string(&mut out).unwrap();
        self.stderr.read_to_string(&mut err).unwrap();
        (self.child.wait().unwrap(), out, err)
    }
}

fn states(daemon: &Daemon) -> Vec<(String, String)> {
    daemon
        .ok(&["list", "--all", "--format", "tsv"])
        .lines()
        .skip(1)
        .map(|line| (field(line, 0).to_owned(), field(line, 2).to_owned()))
        .collect()
}

fn state_of(daemon: &Daemon, id: &str) -> String {
    states(daemon)
        .into_iter()
        .find(|(known, _)| known == id)
        .map(|(_, state)| state)
        .unwrap_or_default()
}

fn newest(daemon: &Daemon) -> String {
    states(daemon).last().unwrap().0.clone()
}

fn settled(daemon: &Daemon, id: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let state = state_of(daemon, id);
        if ["succeeded", "failed", "cancelled", "lost"].contains(&state.as_str()) {
            return state;
        }
        assert!(Instant::now() < deadline, "job {id} stays {state}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

const IGNORES: &str = "trap '' INT TERM HUP; echo ready; sleep 600";

#[test]
fn cli2_run_forwards_the_first_interrupt_and_detaches_on_the_second() {
    use std::os::unix::process::ExitStatusExt;
    let daemon = Daemon::start("cli2-signal");
    let mut run = Attached::start(
        &daemon,
        &[
            "run",
            "--budget",
            "600s",
            "--",
            "sh",
            "-c",
            "trap 'echo caught; exit 7' INT; echo ready; i=0; while [ $i -lt 12000 ]; do sleep 0.05; i=$((i+1)); done",
        ],
    );
    assert_eq!(run.out_line(), "ready\n");
    let id = newest(&daemon);
    run.signal(libc::SIGINT);
    let (status, out, err) = run.end();
    assert_eq!(status.code(), Some(7), "{err}");
    assert_eq!(out, "caught\n");
    assert_eq!(
        err,
        format!(
            "[job] SIGINT forwarded to Job {id}; interrupt again to leave it running and return\n"
        )
    );
    assert_eq!(settled(&daemon, &id), "failed");

    let mut run = Attached::start(
        &daemon,
        &["run", "--budget", "600s", "--", "sh", "-c", IGNORES],
    );
    assert_eq!(run.out_line(), "ready\n");
    let id = newest(&daemon);
    run.signal(libc::SIGTERM);
    assert_eq!(
        run.err_line(),
        format!(
            "[job] SIGTERM forwarded to Job {id}; interrupt again to leave it running and return\n"
        )
    );
    assert_eq!(state_of(&daemon, &id), "running");
    run.signal(libc::SIGINT);
    let (status, _, err) = run.end();
    assert_eq!(status.code(), Some(75));
    assert_eq!(
        err,
        format!(
            "[job] interrupted; Job {id} goes on; wait for it with job wait {id}, cancel it with job cancel {id}\n"
        )
    );
    assert_eq!(state_of(&daemon, &id), "running");
    daemon.ok(&["cancel", &id]);

    let mut run = Attached::start(
        &daemon,
        &["run", "--budget", "600s", "--", "sh", "-c", IGNORES],
    );
    assert_eq!(run.out_line(), "ready\n");
    let id = newest(&daemon);
    run.signal(libc::SIGHUP);
    let (status, _, err) = run.end();
    assert_eq!(status.code(), Some(75));
    assert!(
        err.contains(&format!("the terminal hung up; Job {id} goes on")),
        "{err}"
    );
    assert_eq!(state_of(&daemon, &id), "running");
    daemon.ok(&["cancel", &id]);

    let mut run = Attached::start(
        &daemon,
        &[
            "run",
            "--budget",
            "600s",
            "--on-interrupt",
            "detach",
            "--",
            "sh",
            "-c",
            IGNORES,
        ],
    );
    assert_eq!(run.out_line(), "ready\n");
    let id = newest(&daemon);
    run.signal(libc::SIGTERM);
    let (status, _, err) = run.end();
    assert_eq!(status.code(), Some(75));
    assert!(err.starts_with("[job] interrupted; Job "), "{err}");
    assert_eq!(state_of(&daemon, &id), "running");
    daemon.ok(&["cancel", &id]);

    let mut run = Attached::start(
        &daemon,
        &[
            "run",
            "--budget",
            "600s",
            "--on-interrupt",
            "cancel",
            "--",
            "sh",
            "-c",
            "echo ready; sleep 600",
        ],
    );
    assert_eq!(run.out_line(), "ready\n");
    let id = newest(&daemon);
    run.signal(libc::SIGINT);
    let (status, _, err) = run.end();
    assert_eq!(status.code(), Some(1), "{err}");
    assert!(err.contains(&format!("cancelling Job {id}")), "{err}");
    assert_eq!(settled(&daemon, &id), "cancelled");

    let run = Attached::start(
        &daemon,
        &[
            "run",
            "--budget",
            "600s",
            "--json",
            "--on-interrupt",
            "detach",
            "--",
            "sh",
            "-c",
            IGNORES,
        ],
    );
    let deadline = Instant::now() + Duration::from_secs(120);
    while !states(&daemon).iter().any(|(_, state)| state == "running") {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let id = newest(&daemon);
    run.signal(libc::SIGINT);
    let (status, out, _) = run.end();
    assert_eq!(status.code(), Some(75));
    let result = json(&out);
    assert_eq!(result["outcome"], "detached");
    assert_eq!(result["exit_status"], 75);
    assert_eq!(result["job_id"].to_string(), id);
    assert_eq!(state_of(&daemon, &id), "running");

    for (command, signal) in [
        (vec!["wait", id.as_str()], libc::SIGINT),
        (vec!["logs", "--follow", id.as_str()], libc::SIGTERM),
    ] {
        let mut waiter = Attached::start(&daemon, &command);
        if command[0] == "logs" {
            assert_eq!(waiter.out_line(), "ready\n");
        } else {
            holds_a_socket(waiter.child.id());
        }
        waiter.signal(signal);
        let (status, _, _) = waiter.end();
        assert_eq!(status.signal(), Some(signal), "{command:?}");
        assert_eq!(state_of(&daemon, &id), "running", "{command:?}");
    }
    daemon.ok(&["cancel", &id]);

    let mut run = Attached::start(
        &daemon,
        &[
            "run",
            "--budget",
            "600s",
            "--",
            "sh",
            "-c",
            "i=0; while [ $i -lt 12000 ]; do echo line; sleep 0.05; i=$((i+1)); done",
        ],
    );
    assert_eq!(run.out_line(), "line\n");
    let id = newest(&daemon);
    let Attached {
        mut child,
        stdout,
        mut stderr,
    } = run;
    drop(stdout);
    let mut err = String::new();
    stderr.read_to_string(&mut err).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(75));
    assert!(
        err.contains(&format!("the output was closed; Job {id} goes on")),
        "{err}"
    );
    assert_eq!(state_of(&daemon, &id), "running");
    daemon.ok(&["cancel", &id]);

    let bad = daemon.job(&["run", "--on-interrupt", "sometimes", "--", "true"]);
    assert_eq!(bad.status.code(), Some(125));
    assert_eq!(
        crate::err(&bad),
        "job: --on-interrupt: `sometimes` is not a choice; write forward, detach or cancel\n"
    );
    let submit = daemon.job(&["submit", "--on-interrupt", "forward", "--", "true"]);
    assert!(crate::err(&submit).contains("unknown option `--on-interrupt` for job submit"));
}

#[test]
fn cli2_explain_names_the_object_that_supplies_or_blocks_a_setting() {
    let daemon = Daemon::start("cli2-explain");
    daemon.ok(&[
        "group",
        "create",
        "team",
        "--cores",
        "1",
        "--mem",
        "1G",
        "--max-running",
        "2",
    ]);
    daemon.ok(&[
        "queue",
        "create",
        "team/fast",
        "--max-running",
        "unlimited",
        "--cores",
        "4",
        "--job-cpu-request",
        "2",
        "--job-memory-max",
        "2G",
        "--aging",
        "1s",
    ]);
    let all = json(&daemon.ok(&["explain", "team/fast", "--format", "json"]));
    assert_eq!(all["kind"], "explain");
    assert_eq!(all["data"]["path"], "team/fast");
    assert_eq!(all["data"]["kind"], "queue");
    let entry = |key: &str| {
        all["data"]["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["key"] == key)
            .unwrap_or_else(|| panic!("{key}: {all}"))
            .clone()
    };
    let cores = entry("cores_milli");
    assert_eq!(cores["option"], "cores");
    assert_eq!(cores["configured"], 4000);
    assert_eq!(cores["effective"], 1000);
    assert_eq!(cores["source"], "team");
    assert_eq!(cores["takes_effect"], false);
    assert_eq!(
        cores["reasons"][0],
        "ancestor team sets a lower cores: 1000; the lower one applies"
    );
    let running = entry("max_running");
    assert_eq!(running["configured"], "unlimited");
    assert_eq!(running["effective"], 2);
    assert_eq!(
        running["reasons"][0],
        "unlimited here, but ancestor team still bounds this subtree: max-running 2"
    );
    let memory = entry("memory");
    assert_eq!(memory["configured"], serde_json::Value::Null);
    assert_eq!(memory["effective"], 1u64 << 30);
    assert_eq!(memory["source"], "team");
    assert_eq!(memory["takes_effect"], true);
    let aging = entry("aging_ms");
    assert_eq!(aging["source"], "team/fast");
    assert_eq!(aging["takes_effect"], true);
    let request = entry("job_cpu_request_milli");
    assert_eq!(
        request["reasons"][0],
        "a Job with this request is never admitted: the admission budget cores at team is 1000"
    );
    let limit = entry("job_memory_max");
    assert_eq!(limit["effective"], 2u64 << 30);
    assert!(
        limit["reasons"][0]
            .as_str()
            .unwrap()
            .starts_with("this host cannot apply memory.max:"),
        "{limit}"
    );

    let one = daemon.ok(&["explain", "team/fast", "max-running"]);
    assert_eq!(
        one,
        "Queue team/fast (#4)\nmax-running: configured unlimited; effective 2; supplied by team\n  unlimited here, but ancestor team still bounds this subtree: max-running 2\n"
    );
    let unset = daemon.ok(&["explain", "team", "job-memory-high"]);
    assert_eq!(
        unset,
        "Group team (#3)\njob-memory-high: configured not set; effective not set\n"
    );
    let german = daemon
        .command(&["explain", "team/fast", "cores", "--json"])
        .env("LC_ALL", "de_DE.UTF-8")
        .output()
        .unwrap();
    assert_eq!(json(&out(&german))["settings"][0]["key"], "cores_milli");
    let absent = daemon.job(&["explain", "nowhere"]);
    assert_eq!(absent.status.code(), Some(125));
    assert_eq!(err(&absent), "job: there is no Queue or Group `nowhere`\n");

    daemon.ok(&["queue", "create", "team/slow"]);
    let waiting = daemon.ok(&[
        "submit",
        "-q",
        "team/slow",
        "--cpu-request",
        "0.5",
        "--memory-request",
        "512M",
        "--",
        "true",
    ]);
    let waiting = waiting.trim();
    assert_eq!(daemon.job(&["wait", waiting]).status.code(), Some(0));
    daemon.ok(&["queue", "pause", "team/slow"]);
    let blocked = daemon.ok(&[
        "submit",
        "-q",
        "team/slow",
        "--cpu-request",
        "0.5",
        "--memory-request",
        "512M",
        "--",
        "true",
    ]);
    let blocked = blocked.trim();
    daemon.ok(&["group", "set", "team", "--mem", "100M"]);
    daemon.ok(&["queue", "resume", "team/slow"]);
    let deadline = Instant::now() + Duration::from_secs(120);
    let reason = loop {
        let explanation = json(&daemon.ok(&["explain", blocked, "--json"]));
        let reason = explanation["blocking_reason"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        if reason.contains("admission budget") {
            assert_eq!(explanation["state"], "Queued");
            break reason;
        }
        assert!(Instant::now() < deadline, "{explanation}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(reason, "memory admission budget 104857600 at team");
    let text = daemon.ok(&["explain", blocked]);
    assert!(
        text.contains("memory admission budget 104857600 at team"),
        "{text}"
    );
    let listed = daemon.ok(&["list", "--queue", "team/slow"]);
    assert!(
        listed.contains("waiting for memory admission budget 104857600 at team"),
        "{listed}"
    );
    let budget = daemon.ok(&["explain", "team/slow", "mem"]);
    assert!(
        budget.contains("effective 104857600; supplied by team"),
        "{budget}"
    );
}

#[test]
fn cli2_process_count_and_write_budget_have_their_own_names() {
    let daemon = Daemon::start("cli2-pids");
    let host = json(&daemon.ok(&["host", "--json"]));
    assert_eq!(host["resource_controls"]["pids.max"], false);
    assert_eq!(host["filesystem_quota"]["supported"], false);
    assert!(
        host["filesystem_quota"]["reason"]
            .as_str()
            .unwrap()
            .starts_with("the service sets no file system quota; --write-budget counts")
    );

    let refused = daemon.job(&["submit", "--pids-max", "64", "--", "true"]);
    assert_eq!(refused.status.code(), Some(125));
    assert_eq!(
        err(&refused),
        "job: requested resource control is unavailable: pids.max\n"
    );
    for bad in ["0", "many", "-1"] {
        let refused = daemon.job(&["submit", "--pids-max", bad, "--", "true"]);
        assert_eq!(
            err(&refused),
            "job: pids-max requires a positive whole number or unlimited\n",
            "{bad}"
        );
    }
    let earlier = daemon.ok(&[
        "create",
        "--pids",
        "32",
        "--write-budget",
        "1M",
        "--",
        "true",
    ]);
    let record = json(&out(&daemon.job(&["show", earlier.trim(), "--json"])));
    assert_eq!(record["spec"]["declared"]["pids"], 32);
    assert_eq!(record["spec"]["declared"]["pids_max"], 32);
    assert_eq!(record["resource_sources"]["pids_max"], "Compatibility");
    assert_eq!(record["reservation"]["vector"]["pids"], 32);
    assert_eq!(record["spec"]["declared"]["disk"], 1 << 20);
    let disk = daemon.ok(&["create", "--disk", "1M", "--", "true"]);
    let disk = json(&out(&daemon.job(&["show", disk.trim(), "--json"])));
    assert_eq!(disk["spec"]["declared"]["disk"], 1 << 20);
    let conflict = daemon.job(&["submit", "--pids", "32", "--pids-max", "64", "--", "true"]);
    assert_eq!(conflict.status.code(), Some(125));
    assert!(
        err(&conflict)
            .contains("legacy resource option conflicts with an explicit value: pids_max"),
        "{}",
        err(&conflict)
    );

    daemon.ok(&["queue", "create", "bounded", "--job-pids-max", "10"]);
    let shown = daemon.ok(&["explain", "bounded", "job-pids-max"]);
    assert!(shown.contains("job-pids-max: configured 10; effective 10; supplied by bounded"));
    assert!(
        shown.contains("this host cannot apply pids.max:"),
        "{shown}"
    );
    let inherited = daemon.job(&["submit", "-q", "bounded", "--", "true"]);
    assert_eq!(inherited.status.code(), Some(125));
    assert!(err(&inherited).contains("pids.max"));
    let subtree = daemon.job(&["group", "create", "capped", "--pids-max", "100"]);
    assert_eq!(subtree.status.code(), Some(125));
    assert!(err(&subtree).contains("pids.max"), "{}", err(&subtree));
    let help = daemon.ok(&["run", "--help"]);
    assert!(help.contains("--pids-max N|unlimited"));
    assert!(help.contains("--write-budget SIZE"));
    assert!(help.contains("earlier spelling of --write-budget"));
}

#[test]
fn cli2_structured_output_covers_control_commands_and_usage_errors() {
    let daemon = Daemon::start("cli2-format");
    daemon.ok(&["queue", "create", "builds"]);
    daemon.ok(&["group", "create", "team"]);

    let plain_id = daemon.ok(&["submit", "--json", "--", "true"]);
    assert!(plain_id.trim().parse::<u64>().is_ok(), "{plain_id}");
    let submitted = json(&daemon.ok(&["submit", "--format", "json", "--", "true"]));
    assert_eq!(submitted["kind"], "submit");
    assert_eq!(
        submitted["data"]["spec"]["argv"],
        serde_json::json!(["true"])
    );
    assert!(submitted["data"]["id"].is_u64());

    let held = daemon.ok(&["create", "-q", "builds", "--", "true"]);
    let held = held.trim();
    let released = json(&daemon.ok(&["release", held, "--format", "json"]));
    assert_eq!(released["kind"], "release");
    assert_eq!(released["data"]["id"].to_string(), held);
    assert!(released["data"]["released_ms"].is_u64());
    let quiet = daemon.ok(&["create", "--", "true"]);
    assert_eq!(daemon.ok(&["release", quiet.trim()]), "");

    let paused = json(&daemon.ok(&["queue", "pause", "builds", "--format", "json"]));
    assert_eq!(paused["kind"], "queue_pause");
    assert_eq!(paused["data"]["objects"][0]["path"], "builds");
    assert_eq!(paused["data"]["objects"][0]["object"]["paused"], true);
    let resumed = json(&daemon.ok(&["queue", "resume", "--format", "json", "builds"]));
    assert_eq!(resumed["kind"], "queue_resume");
    assert_eq!(resumed["data"]["objects"][0]["object"]["paused"], false);
    assert!(
        daemon
            .ok(&["queue", "pause", "builds"])
            .starts_with("queue builds changed: ")
    );
    assert!(
        daemon
            .ok(&["queue", "resume", "builds"])
            .starts_with("queue builds changed: ")
    );
    let group = json(&daemon.ok(&["group", "pause", "team", "--format", "json"]));
    assert_eq!(group["kind"], "group_pause");
    assert_eq!(group["data"]["objects"][0]["object"]["paused"], true);
    daemon.ok(&["group", "resume", "team"]);

    let first = daemon.ok(&["create", "--", "true"]);
    let cancelled = daemon.job(&["cancel", first.trim(), "--format", "json"]);
    let envelope = json(&out(&cancelled));
    assert_eq!(envelope["kind"], "cancel", "{envelope}");
    assert!(envelope["data"].is_object(), "{envelope}");
    let second = daemon.ok(&["create", "--", "true"]);
    let leading = daemon.job(&[
        "cancel",
        "--format",
        "json",
        "--session",
        "other",
        second.trim(),
    ]);
    assert_eq!(json(&out(&leading))["kind"], "cancel");
    let third = daemon.ok(&["create", "--", "true"]);
    let text = daemon.job(&["cancel", third.trim(), "--session", "other"]);
    assert_eq!(text.status.code(), Some(0), "{}", err(&text));
    assert!(!out(&text).trim_start().starts_with('{'));
    let unknown = daemon.job(&["cancel", "7", "--cores", "2"]);
    assert_eq!(
        err(&unknown),
        "job: unknown option `--cores` for job cancel; see job cancel --help\n"
    );
    let missing = json(&out(&daemon.job(&["cancel", "999999", "--format", "json"])));
    assert_eq!(missing["data"]["outcome"], "service_error");

    let doctor = daemon.job(&["doctor", "--format", "json"]);
    let report = json(&out(&doctor));
    assert_eq!(report["kind"], "doctor");
    assert!(report["data"]["checks"].is_array());
    assert_eq!(
        err(&daemon.job(&["doctor", "--verbose"])),
        "job: unknown option `--verbose` for job doctor; see job doctor --help\n"
    );

    let audit = json(&daemon.ok(&["audit", "--action", "create", "--format", "json"]));
    assert_eq!(audit["kind"], "audit");
    assert!(audit["data"]["entries"].as_array().unwrap().len() >= 4);
    assert_eq!(audit["data"]["entries"][0]["action"], "create");
    assert_eq!(audit["data"]["unreadable"], 0);
    let stream = daemon.ok(&["audit", "--action", "create", "--json"]);
    assert!(stream.lines().count() >= 4);
    assert!(stream.lines().all(|line| json(line)["action"] == "create"));
    assert_eq!(
        err(&daemon.job(&["audit", "--colour"])),
        "job: unknown option `--colour` for job audit; see job audit --help\n"
    );
    assert_eq!(
        err(&offline(&["state", "validate", "--colour"])),
        "job: unknown option `--colour` for job state validate; see job state validate --help\n"
    );

    let id = daemon.ok(&["create", "--", "true"]);
    let id = id.trim();
    let refusals: [&[&str]; 18] = [
        &["cancel"],
        &["release"],
        &["retry"],
        &["retry", "word"],
        &["remove"],
        &["suspend"],
        &["continue", "--timeout", "soon", id],
        &["attempts"],
        &["explain"],
        &["update"],
        &["update", id, "--cpu-limit", "much"],
        &["resource-update"],
        &["show"],
        &["move", id],
        &["queue", "show"],
        &["queue", "rename", "builds"],
        &["group", "move", "team"],
        &["audit", "--since", "yesterday"],
    ];
    for words in refusals {
        let mut args = words.to_vec();
        args.extend(["--format", "json"]);
        let output = daemon.job(&args);
        assert_eq!(output.status.code(), Some(125), "{words:?}");
        let envelope = json(&out(&output));
        assert_eq!(
            envelope["data"]["outcome"], "usage_error",
            "{words:?}: {envelope}"
        );
        assert!(!err(&output).is_empty(), "{words:?}");
    }
    let refused = json(&out(&daemon.job(&["retry", id, "--format", "json"])));
    assert_eq!(refused["data"]["outcome"], "service_error", "{refused}");
    let logs = daemon.ok(&["logs", "--help"]);
    assert!(logs.contains("--json prints a stream of records, one JSON object per line"));
}

fn piped(daemon: &Daemon, args: &[&str], input: &[u8]) -> Output {
    let mut child = daemon
        .command(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap();
    output
}

#[test]
fn cli2_run_passes_stdin_only_when_asked() {
    let daemon = Daemon::start("cli2-stdin");
    let lines = piped(
        &daemon,
        &["run", "--stdin", "--", "cat"],
        b"one\ntwo\nthree\n",
    );
    assert_eq!(lines.status.code(), Some(0), "{}", err(&lines));
    assert_eq!(out(&lines), "one\ntwo\nthree\n");
    let record = json(&daemon.ok(&["list", "--all", "--json"]));
    assert_eq!(record["jobs"][0]["job"]["spec"]["declared"]["stdin"], true);

    let payload: Vec<u8> = (0..300_000u32).map(|index| (index % 251) as u8).collect();
    let counted = piped(&daemon, &["run", "--stdin", "--", "wc", "-c"], &payload);
    assert_eq!(counted.status.code(), Some(0), "{}", err(&counted));
    assert_eq!(out(&counted).trim(), "300000");

    let without = piped(
        &daemon,
        &["run", "--", "sh", "-c", "cat; echo end"],
        b"unseen\n",
    );
    assert_eq!(without.status.code(), Some(0), "{}", err(&without));
    assert_eq!(out(&without), "end\n");
    let record = json(&daemon.ok(&["list", "--all", "--json"]));
    assert!(
        record["jobs"][2]["job"]["spec"]["declared"]
            .get("stdin")
            .is_none()
    );

    let empty = daemon
        .command(&["run", "--stdin", "--", "sh", "-c", "cat; echo end"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(empty.status.code(), Some(0), "{}", err(&empty));
    assert_eq!(out(&empty), "end\n");

    let summary = piped(
        &daemon,
        &[
            "run",
            "--stdin",
            "--json",
            "--",
            "sh",
            "-c",
            "read word; test \"$word\" = go",
        ],
        b"go\n",
    );
    assert_eq!(summary.status.code(), Some(0), "{}", err(&summary));

    let remote = daemon.job(&["run", "--stdin", "--on", "nobody@localhost", "--", "cat"]);
    assert_eq!(remote.status.code(), Some(125));
    assert_eq!(
        err(&remote),
        "job: --stdin is not carried to another host; leave out --on\n"
    );
    let submit = daemon.job(&["submit", "--stdin", "--", "cat"]);
    assert_eq!(
        err(&submit),
        "job: unknown option `--stdin` for job submit; see job submit --help\n"
    );
}

#[test]
fn cli2_records_in_the_earlier_finished_state_list_by_their_exit_status() {
    let daemon = Daemon::start("cli2-finished");
    let good = daemon.ok(&["submit", "--", "true"]);
    let good = good.trim();
    assert_eq!(daemon.job(&["wait", good]).status.code(), Some(0));
    let bad = daemon.ok(&["submit", "--", "sh", "-c", "exit 4"]);
    let bad = bad.trim();
    assert_eq!(daemon.job(&["wait", bad]).status.code(), Some(4));
    let mut daemon = daemon;
    for (id, state) in [(good, "Succeeded"), (bad, "Failed")] {
        let mut record = records::record(&daemon.state, id);
        assert_eq!(record["state"], state, "{record}");
        record["state"] = serde_json::json!("Finished");
        records::given(&daemon.state, id, record.to_string().as_bytes());
    }
    daemon.restart("state-records");
    let rows = daemon.ok(&["list", "--all", "--format", "tsv"]);
    let rows: Vec<&str> = rows.lines().skip(1).collect();
    assert_eq!((field(rows[0], 0), field(rows[0], 2)), (good, "succeeded"));
    assert_eq!((field(rows[1], 0), field(rows[1], 2)), (bad, "failed"));
    assert_eq!(field(rows[1], 9), "4");
    let failed = daemon.ok(&["list", "--state", "failed", "--format", "tsv"]);
    assert_eq!(failed.lines().count(), 2);
    let listed = json(&daemon.ok(&["list", "--all", "--json"]));
    assert_eq!(listed["jobs"][0]["job"]["state"], "Succeeded");
    assert_eq!(listed["jobs"][1]["job"]["state"], "Failed");
    assert_eq!(
        json(&out(&daemon.job(&["show", bad, "--json"])))["state"],
        "Failed"
    );
}

fn closed(daemon: &Daemon, args: &[&str]) -> (Option<i32>, String) {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = daemon
        .command(args)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    (output.status.code(), err(&output))
}

fn first_line_only(daemon: &Daemon, args: &[&str]) -> (Option<i32>, String, usize) {
    let mut child = daemon
        .command(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut first = Vec::new();
    let mut byte = [0u8; 1];
    while stdout.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
        first.push(byte[0]);
    }
    drop(stdout);
    let output = child.wait_with_output().unwrap();
    (output.status.code(), err(&output), first.len())
}

#[test]
fn contract_a_closed_output_ends_every_command_with_125_and_without_a_panic() {
    let daemon = Daemon::start("closed-output");
    daemon.ok(&["queue", "create", "parked"]);
    daemon.ok(&["queue", "pause", "parked"]);
    let long = "x".repeat(2000);
    for _ in 0..40 {
        daemon.ok(&["submit", "-q", "parked", "--", "echo", &long]);
    }
    let id = daemon.ok(&["submit", "--", "sh", "-c", "seq 1 20000"]);
    let id = id.trim();
    assert!(daemon.job(&["wait", id]).status.success());
    let commands: [&[&str]; 9] = [
        &["list", "--all", "--format", "json"],
        &["list"],
        &["status", id, "--json"],
        &["logs", id],
        &["logs", id, "--raw"],
        &["audit", "--json"],
        &["events"],
        &["host", "--json"],
        &["help", "--all"],
    ];
    for args in commands {
        let whole = daemon.job(args);
        assert!(whole.status.success(), "{args:?}: {}", err(&whole));
        assert!(!whole.stdout.is_empty(), "{args:?}");
        let (code, stderr) = closed(&daemon, args);
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
        assert_eq!(code, Some(125), "{args:?}: {stderr}");
    }
    for args in [&["list", "--all", "--json"][..], &["logs", id, "--raw"]] {
        assert!(daemon.job(args).stdout.len() > 100_000, "{args:?}");
        let (code, stderr, read) = first_line_only(&daemon, args);
        assert!(read > 0, "{args:?}");
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
        assert_eq!(code, Some(125), "{args:?}: {stderr}");
    }
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let refused = daemon
        .command(&["status", "999999"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(writer)
        .status()
        .unwrap();
    assert_eq!(refused.code(), Some(125));
    let run = daemon.job(&["run", "--", "echo", "still-works"]);
    assert_eq!(out(&run), "still-works\n");
}

#[test]
fn contract_doctor_warns_that_systemd_is_unverified() {
    let daemon = Daemon::start("doctor-systemd");
    let check = |inside: bool| {
        let mut command = daemon.command(&["doctor", "--json"]);
        if inside {
            command.env("INVOCATION_ID", "0123456789abcdef0123456789abcdef");
        } else {
            command.env_remove("INVOCATION_ID");
        }
        let report = json(&out(&command.output().unwrap()));
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == "service_manager")
            .cloned()
            .unwrap()
    };
    let inside = check(true);
    assert_eq!(inside["status"], "warn", "{inside}");
    assert!(
        inside["detail"]
            .as_str()
            .unwrap()
            .contains("this release was never run under systemd"),
        "{inside}"
    );
    assert!(
        inside["fix"]
            .as_str()
            .unwrap()
            .contains("systemctl restart jobd"),
        "{inside}"
    );
    if !std::path::Path::new("/run/systemd/system").is_dir() {
        assert_eq!(check(false)["status"], "ok");
    }
}

const IDSET_COMMANDS: [&[&str]; 10] = [
    &["cancel"],
    &["remove"],
    &["release"],
    &["retry"],
    &["suspend"],
    &["continue"],
    &["signal"],
    &["reprioritize", "--priority", "5"],
    &["move", "--queue", "default"],
    &["wait"],
];

fn idset_args<'a>(command: &[&'a str], rest: &[&'a str]) -> Vec<&'a str> {
    command.iter().chain(rest).copied().collect()
}

#[test]
fn idset_a_malformed_set_is_a_usage_error_before_the_service_is_asked() {
    for command in IDSET_COMMANDS {
        for (set, reason) in [
            (
                "10-1",
                "`10-1` is a reversed range; write the lower ID first",
            ),
            ("5-", "`5-` is an open range; write both ends, as in 5-10"),
            (
                "1,,3",
                "`1,,3` has an empty item; write IDs and ranges with one comma between them",
            ),
            (
                "0,2",
                "`0` is not a Job ID; write a positive number, a range such as 1-10 or a list such as 1,4,7-9",
            ),
            (
                "2,x",
                "`x` is not a Job ID; write a positive number, a range such as 1-10 or a list such as 1,4,7-9",
            ),
            (
                "1-10001",
                "the set names more than 10000 IDs; split it into several calls",
            ),
        ] {
            let output = offline(&idset_args(command, &[set]));
            assert_eq!(output.status.code(), Some(125), "{command:?} {set}");
            assert_eq!(out(&output), "", "{command:?} {set}");
            assert_eq!(
                err(&output),
                format!("job: {reason}\n"),
                "{command:?} {set}"
            );
        }
        let output = offline(&idset_args(command, &["1-10000", "10001"]));
        assert_eq!(
            err(&output),
            "job: the set names more than 10000 IDs; split it into several calls\n",
            "{command:?}"
        );
        let output = offline(&idset_args(command, &["3-1", "--format", "json"]));
        assert_eq!(output.status.code(), Some(125), "{command:?}");
        let envelope = json(&out(&output));
        assert_eq!(envelope["schema_version"], 1, "{command:?}");
        let data = &envelope["data"];
        assert_eq!(data["outcome"], "usage_error", "{command:?}: {envelope}");
        assert_eq!(data["exit_status"], 125, "{command:?}");
    }
    let output = plain(&["cancel", "3-1"])
        .env("LC_ALL", "de_DE.UTF-8")
        .output()
        .unwrap();
    assert_eq!(
        err(&output),
        "job: `3-1` ist ein umgekehrter Bereich; schreib die kleinere ID zuerst\n"
    );
    let output = offline(&["list", "--id", "3-1"]);
    assert_eq!(output.status.code(), Some(125));
    assert_eq!(
        err(&output),
        "job: `3-1` is a reversed range; write the lower ID first\n"
    );
}

#[test]
fn idset_a_well_formed_set_reaches_the_service() {
    for command in IDSET_COMMANDS {
        for sets in [
            &["1-10"][..],
            &["1,4,7-9"],
            &["1-3", "8", "12-14"],
            &["7", "7"],
            &["1-10000"],
        ] {
            let output = offline(&idset_args(command, sets));
            assert_eq!(output.status.code(), Some(125), "{command:?} {sets:?}");
            assert!(
                err(&output).contains("the daemon does not answer"),
                "{command:?} {sets:?}: {}",
                err(&output)
            );
        }
    }
    let unknown = offline(&["cancel", "1-3", "--cores", "2"]);
    assert_eq!(
        err(&unknown),
        "job: unknown option `--cores` for job cancel; see job cancel --help\n"
    );
    let summary = offline(&["wait", "1-3", "--summary"]);
    assert_eq!(summary.status.code(), Some(125));
    assert_eq!(
        err(&summary),
        "job: --summary shows the output of one Job; leave it out when waiting for a set\n"
    );
    let bare = offline(&["move", "1-3"]);
    assert_eq!(
        err(&bare),
        "job: job move needs --queue PATH; see job move --help\n"
    );
    let bare = offline(&["reprioritize", "1-3"]);
    assert_eq!(
        err(&bare),
        "job: job reprioritize needs --priority N; see job reprioritize --help\n"
    );
}

#[test]
fn idset_help_and_completion_name_the_set_operand() {
    for command in IDSET_COMMANDS {
        let help = out(&offline(&[command[0], "--help"]));
        assert!(
            help.contains(&format!("job {} [OPTIONS] ID[-ID][,ID...]...", command[0])),
            "{help}"
        );
        assert!(
            help.contains(
                "one Job, an inclusive range such as 1-10, or a comma list such as 1,4,7-9"
            ),
            "{help}"
        );
        if command[0] != "wait" {
            assert!(help.contains("--dry-run"), "{help}");
        }
    }
    for command in [
        "status", "show", "explain", "logs", "attempts", "attach", "edit", "update",
    ] {
        let help = out(&offline(&[command, "--help"]));
        assert!(!help.contains("ID[-ID]"), "{command}: {help}");
    }
    let german = plain(&["cancel", "--help"])
        .env("LC_ALL", "de_DE.UTF-8")
        .output()
        .unwrap();
    assert!(
        out(&german).contains("ein Job, ein Bereich mit beiden Enden wie 1-10"),
        "{}",
        out(&german)
    );
    assert!(out(&offline(&["list", "--help"])).contains("--id ID[-ID][,ID...]"));
    let daemon = Daemon::start("idset-complete");
    let first = daemon.ok(&["create", "--", "true"]);
    let second = daemon.ok(&["create", "--", "true"]);
    let held = [first.trim().to_owned(), second.trim().to_owned()];
    assert_eq!(complete(BASH, "job cancel ''", &daemon.state), held);
    assert_eq!(
        complete(BASH, &format!("job cancel {} ''", held[0]), &daemon.state),
        [held[1].clone()]
    );
    assert_eq!(complete(BASH, "job release ''", &daemon.state), held);
    assert_eq!(complete(BASH, "job list --id ''", &daemon.state), held);
}

#[test]
fn pidns_run_passes_stdin_and_keeps_the_streams_apart() {
    let daemon = Daemon::start("pidns-stdin");
    let host = json(&daemon.ok(&["host", "--json"]));
    if host["isolation_controls"]["unprivileged_user_namespaces"] != true {
        eprintln!("skipped: this host does not let a user create namespaces");
        return;
    }
    let pid = ["run", "--stdin", "--namespaces", "user,mount,pid", "--"];
    let lines = piped(
        &daemon,
        &[&pid[..], &["cat"]].concat(),
        b"one\ntwo\nthree\n",
    );
    assert_eq!(lines.status.code(), Some(0), "{}", err(&lines));
    assert_eq!(out(&lines), "one\ntwo\nthree\n");
    let payload: Vec<u8> = (0..300_000u32).map(|index| (index % 251) as u8).collect();
    let counted = piped(&daemon, &[&pid[..], &["wc", "-c"]].concat(), &payload);
    assert_eq!(counted.status.code(), Some(0), "{}", err(&counted));
    assert_eq!(out(&counted).trim(), "300000");
    let without = piped(
        &daemon,
        &[
            "run",
            "--namespaces",
            "user,mount,pid",
            "--",
            "sh",
            "-c",
            "cat; echo end $$; echo problem >&2; exit 3",
        ],
        b"unseen\n",
    );
    assert_eq!(without.status.code(), Some(3), "{}", err(&without));
    assert_eq!(out(&without), "end 2\n");
    assert!(err(&without).contains("problem"), "{}", err(&without));
    let record = json(&daemon.ok(&["list", "--all", "--json"]));
    let id = record["jobs"][2]["job"]["id"].to_string();
    let stdout = daemon.job(&["logs", &id, "--stream", "stdout", "--raw"]);
    assert_eq!(out(&stdout), "end 2\n");
    let stderr = daemon.job(&["logs", &id, "--stream", "stderr", "--raw"]);
    assert_eq!(out(&stderr), "problem\n");
}

#[test]
fn run_of_a_program_that_cannot_be_started_names_the_reason() {
    let daemon = Daemon::start("unstartable");
    let missing = daemon.job(&["run", "--", "/no-such-program-here"]);
    assert_eq!(missing.status.code(), Some(125), "{}", err(&missing));
    assert!(
        err(&missing).contains("/no-such-program-here"),
        "{}",
        err(&missing)
    );
    assert!(!err(&missing).contains("recording"), "{}", err(&missing));
    assert_eq!(out(&missing), "");
}

#[test]
fn contract_a_remote_target_that_ssh_would_read_as_an_option_is_refused() {
    for words in [
        &["run", "--on", "-oProxyCommand=true", "--", "true"][..],
        &["submit", "--on", "-p22", "--", "true"],
        &["host", "--on", "user@host name"],
        &["run", "--on", "", "--", "true"],
    ] {
        let output = offline(words);
        assert_eq!(output.status.code(), Some(125), "{words:?}");
        assert!(
            err(&output).contains("--on needs USER@HOST or HOST, not beginning with a dash"),
            "{words:?}: {}",
            err(&output)
        );
    }
}

fn running(daemon: &Daemon, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let state = state_of(daemon, id);
        if state == "running" {
            return;
        }
        assert!(Instant::now() < deadline, "job {id} stays {state}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn contract_completion_offers_the_jobs_each_command_accepts() {
    let daemon = Daemon::start("complete-states");
    daemon.ok(&["queue", "create", "paused"]);
    daemon.ok(&["queue", "pause", "paused"]);
    let id = |args: &[&str]| daemon.ok(args).trim().to_owned();
    let held = id(&["create", "--", "true"]);
    let queued = id(&["submit", "--queue", "paused", "--", "true"]);
    let sleeper = id(&["submit", "--", "sleep", "600"]);
    let terminal = id(&["submit", "--pty", "--", "sleep", "600"]);
    let done = id(&["submit", "--", "true"]);
    let failed = id(&["submit", "--", "false"]);
    assert_eq!(settled(&daemon, &done), "succeeded");
    assert_eq!(settled(&daemon, &failed), "failed");
    running(&daemon, &sleeper);
    running(&daemon, &terminal);
    assert_eq!(state_of(&daemon, &queued), "queued");
    let state = &daemon.state;
    let offered = |words: &str| {
        let mut offered = complete(BASH, words, state);
        offered.sort_by_key(|value| value.parse::<u64>().unwrap_or(u64::MAX));
        offered
    };
    let waiting = [held.as_str(), queued.as_str()];
    let executing = [sleeper.as_str(), terminal.as_str()];
    let unended = [
        held.as_str(),
        queued.as_str(),
        sleeper.as_str(),
        terminal.as_str(),
    ];
    let ended = [done.as_str(), failed.as_str()];
    let every = [
        held.as_str(),
        queued.as_str(),
        sleeper.as_str(),
        terminal.as_str(),
        done.as_str(),
        failed.as_str(),
    ];
    let mut expected: Vec<(&str, Vec<&str>)> = vec![
        ("job release ''", vec![held.as_str()]),
        ("job attach ''", vec![terminal.as_str()]),
        ("job continue ''", vec![]),
        ("job screenshot --job ''", executing.to_vec()),
    ];
    for words in ["job edit ''", "job move ''", "job reprioritize ''"] {
        expected.push((words, waiting.to_vec()));
    }
    for words in ["job suspend ''", "job signal ''", "job update ''"] {
        expected.push((words, executing.to_vec()));
    }
    for words in ["job cancel ''", "job wait ''", "job wait 1-2 ''"] {
        expected.push((words, unended.to_vec()));
    }
    for words in ["job retry ''", "job remove ''"] {
        expected.push((words, ended.to_vec()));
    }
    for words in [
        "job show ''",
        "job status ''",
        "job logs ''",
        "job log ''",
        "job attempts ''",
        "job list --id ''",
        "job events --job ''",
    ] {
        expected.push((words, every.to_vec()));
    }
    for (words, ids) in expected {
        assert_eq!(offered(words), ids, "{words}");
    }
    let explained = offered("job explain ''");
    assert_eq!(explained[..4], unended);
    assert!(
        explained.iter().any(|value| value == "paused"),
        "{explained:?}"
    );
    assert!(!explained.contains(&done));
    let audited = offered("job audit --target ''");
    assert_eq!(audited[..6], every);
    assert_eq!(
        offered(&format!("job cancel {held} ''")),
        [&queued, &sleeper, &terminal].map(|id| id.to_owned())
    );
    assert_eq!(
        offered(&format!("job release {held} ''")),
        Vec::<String>::new()
    );
    assert_eq!(
        offered(&format!("job cancel {held},''")),
        [&queued, &sleeper, &terminal].map(|other| format!("{held},{other}"))
    );
    assert_eq!(
        daemon.ok(&["__complete", "held", ""]),
        format!("{held}\theld  true\n")
    );
    assert_eq!(
        daemon.ok(&["__complete", "terminal", ""]),
        format!("{terminal}\trunning  sleep 600\n")
    );
    daemon.ok(&["retry", &failed]);
    assert_eq!(settled(&daemon, &failed), "failed");
    assert_eq!(
        offered(&format!("job logs {failed} --attempt ''")),
        ["1", "2"]
    );
    assert_eq!(
        daemon.ok(&["__complete", "attempt", "", &failed]),
        "1\tfailed  false\n2\tfailed  false\n"
    );
    assert_eq!(offered("job logs --attempt ''"), Vec::<String>::new());
    if shell_installed("zsh") {
        for (words, ids) in [
            ("job release ''", vec![held.as_str()]),
            ("job suspend ''", executing.to_vec()),
            ("job retry ''", ended.to_vec()),
            (&*format!("job log {failed} --attempt ''"), vec![]),
        ] {
            let mut zsh = complete_zsh(words, state);
            zsh.sort_by_key(|value| value.parse::<u64>().unwrap_or(u64::MAX));
            if ids.is_empty() {
                assert_eq!(zsh, ["1", "2"], "{words}");
            } else {
                assert_eq!(zsh, ids, "{words}");
            }
        }
        assert_eq!(
            complete_zsh_with("job release ''", state, &[("JOB_TEST_DESCRIPTIONS", "1")]),
            [format!("{held} -- held  true")]
        );
        assert_eq!(
            complete_zsh_with("job attach ''", state, &[("JOB_TEST_DESCRIPTIONS", "1")]),
            [format!("{terminal} -- running  sleep 600")]
        );
    }
    if shell_installed("fish") {
        assert_eq!(
            complete_fish("job attach ", state, &[]),
            [format!("{terminal}\trunning  sleep 600")]
        );
        assert_eq!(
            complete_fish("job release ", state, &[]),
            [format!("{held}\theld  true")]
        );
        let mut retried = complete_fish("job retry ", state, &[]);
        retried.sort();
        let mut finished = vec![
            format!("{done}\tsucceeded  true"),
            format!("{failed}\tfailed  false"),
        ];
        finished.sort();
        assert_eq!(retried, finished);
        assert_eq!(
            complete_fish(&format!("job logs {failed} --attempt "), state, &[]),
            ["1\tfailed  false", "2\tfailed  false"]
        );
    }
    daemon.ok(&["cancel", &sleeper]);
    daemon.ok(&["cancel", &terminal]);
}

#[test]
fn contract_completion_offers_the_values_job_knows() {
    let daemon = Daemon::start_with(
        "complete-values",
        "[[presets.classes]]\nname = 'batch'\nrevision = 1\npriority = 5\n\
         [[presets.profiles]]\nname = 'small'\nrevision = 2\nscheduling_class = 'batch@1'\n\
         [presets.profiles.values]\ncpu_request_milli = 100\n\
         [network.namespaces.lab]\ndescription = 'the test laboratory'\n\
         [network.profiles.door]\negress = 'host'\ndescription = 'one door'\n",
    );
    daemon.ok(&["queue", "create", "--label", "team=build", "builds"]);
    daemon.ok(&["queue", "set", "builds", "--on", "build@remote.invalid"]);
    daemon.ok(&[
        "create",
        "--label",
        "kind=test",
        "--session",
        "nightly",
        "--",
        "true",
    ]);
    let home = daemon.base.join("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(
        home.join(".ssh/config"),
        "Host alias-one *.wild\n  HostName example.invalid\nHost=alias-two\nMatch all\n",
    )
    .unwrap();
    let home = home.to_str().unwrap();
    let state = &daemon.state;
    let bash = |words: &str| complete_with(BASH, words, state, &[("HOME", home)]);
    assert_eq!(
        bash("job run --on ''"),
        ["alias-one", "alias-two", "build@remote.invalid"]
    );
    assert_eq!(bash("job host --on build"), ["build@remote.invalid"]);
    assert_eq!(bash("job run --label ''"), ["kind=test", "team=build"]);
    assert_eq!(bash("job list --label t"), ["team=build"]);
    assert!(bash("job run --session ''").contains(&"nightly".to_owned()));
    assert_eq!(bash("job run --execution-profile ''"), ["none", "small@2"]);
    assert_eq!(
        bash("job queue set builds --job-class ''"),
        ["none", "batch@1"]
    );
    assert_eq!(bash("job profile show ''"), ["small@2"]);
    assert_eq!(bash("job class show ''"), ["batch@1"]);
    assert_eq!(
        bash("job run --net ''"),
        ["default", "none", "ns:lab", "profile:door"]
    );
    assert_eq!(bash("job net show ''"), ["door", "lab"]);
    assert_eq!(bash("job run --net ns:"), ["ns:lab"]);
    assert_eq!(bash("job run --net profile:d"), ["profile:door"]);
    assert_eq!(bash("job run --label kind="), ["kind=test"]);
    assert_eq!(bash("job run --on build@"), ["build@remote.invalid"]);
    assert_eq!(bash("job queue set builds --job-class batch@"), ["batch@1"]);
    daemon.ok(&[
        "create",
        "--",
        "sh",
        "-c",
        "printf '\u{1b}[31mred\u{1b}]0;title\u{7}'",
    ]);
    let long = format!("echo {}", "x".repeat(100));
    daemon.ok(&["create", "--", "sh", "-c", &long]);
    let held = daemon.ok(&["__complete", "held", ""]);
    assert!(
        held.lines()
            .any(|line| line.ends_with("\theld  printf 'red'")),
        "{held:?}"
    );
    let cut = format!("\theld  echo {}...", "x".repeat(46));
    assert!(held.lines().any(|line| line.ends_with(&cut)), "{held:?}");
    let utf8 = daemon
        .command(&["__complete", "held", ""])
        .env("LC_ALL", "C.UTF-8")
        .output()
        .unwrap();
    let cut = format!("\theld  echo {}…", "x".repeat(48));
    assert!(
        out(&utf8).lines().any(|line| line.ends_with(&cut)),
        "{}",
        out(&utf8)
    );
    assert_eq!(bash("job resource-update ''"), Vec::<String>::new());
    assert_eq!(
        daemon.ok(&["__complete", "netname", ""]),
        "door\tprofile, one door\nlab\tnamespace, the test laboratory\n"
    );
    assert_eq!(
        daemon.ok(&["__complete", "class", ""]),
        "batch@1\tpriority 5\n"
    );
    assert_eq!(
        daemon.ok(&["__complete", "profile", ""]),
        "small@2\tcpu_request_milli, class batch@1\n"
    );
    assert_eq!(
        daemon.ok(&["__complete", "label", "team"]),
        "team=build\tqueue builds\n"
    );
    if shell_installed("zsh") {
        assert_eq!(
            complete_zsh_with(
                "job run --on ''",
                state,
                &[("HOME", home), ("JOB_TEST_DESCRIPTIONS", "1")]
            ),
            [
                "alias-one -- ~/.ssh/config",
                "alias-two -- ~/.ssh/config",
                "build@remote.invalid -- queue builds"
            ]
        );
        assert_eq!(
            complete_zsh_with(
                "job run --net ns''",
                state,
                &[("JOB_TEST_DESCRIPTIONS", "1")]
            ),
            ["ns:lab -- namespace, the test laboratory"]
        );
        assert_eq!(
            complete_zsh_with("job run --class ''", state, &[]),
            ["none", "batch@1"]
        );
    }
    if shell_installed("fish") {
        assert_eq!(
            complete_fish("job run --net=", state, &[]),
            Vec::<String>::new()
        );
        assert_eq!(
            complete_fish("job run --label k", state, &[]),
            ["kind=test\tjob 1"]
        );
        assert_eq!(
            complete_fish("job run --on alias", state, &[("HOME", home)]),
            ["alias-one\t~/.ssh/config", "alias-two\t~/.ssh/config"]
        );
        assert_eq!(
            complete_fish("job net show l", state, &[]),
            ["lab\tnamespace, the test laboratory"]
        );
    }
}

#[test]
fn contract_fish_completion_offers_what_bash_offers() {
    if !shell_installed("fish") {
        println!("skipped: fish is not installed");
        return;
    }
    assert!(
        Command::new("fish")
            .args(["--no-config", "-n", FISH])
            .status()
            .unwrap()
            .success()
    );
    let absent = std::env::temp_dir().join(format!("job-cli-{}-fish-absent", std::process::id()));
    for words in [
        "job ru",
        "job queue s",
        "job run --net ''",
        "job logs --stream s",
        "job run --cap-drop sys_a",
        "job signal -s K",
        "job completion ''",
        "job wait ''",
        "job release ''",
        "job run --namespaces user,m",
        "job list --state held,r",
        "job run --execution-profile ''",
        "job run --io-max 8:0,r",
    ] {
        let mut fish: Vec<String> = complete_fish(words.trim_end_matches("''"), &absent, &[])
            .iter()
            .map(|line| line.split('\t').next().unwrap_or_default().to_owned())
            .collect();
        fish.sort();
        let mut bash = complete(BASH, words, &absent);
        bash.sort();
        assert_eq!(fish, bash, "{words}");
    }
    let started = Instant::now();
    assert_eq!(
        complete_fish("job run --monitor ", &absent, &[("DISPLAY", ":4711")])
            .iter()
            .map(|line| line.split('\t').next().unwrap_or_default())
            .collect::<Vec<_>>(),
        ["left", "primary", "right"]
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        complete_fish("job run -- ech", &absent, &[])
            .iter()
            .any(|line| line.starts_with("echo\t"))
    );
    assert_eq!(
        complete_fish("job run --namespaces ", &absent, &[]),
        ["cgroup", "inherit", "ipc", "mount", "pid", "user", "uts"]
    );
    let options = complete_fish("job run --m", &absent, &[]);
    for described in [
        "--mem\tSIZE: memory to reserve, for example 4G",
        "--memory-max\tSIZE|unlimited: hard memory limit, for example 4G",
        "--monitor\tM: the monitor its windows belong on",
    ] {
        assert!(options.iter().any(|line| line == described), "{options:?}");
    }
}

#[test]
fn contract_completion_falls_back_for_an_older_service() {
    let daemon = Daemon::start("complete-older");
    let held = daemon.ok(&["create", "--", "true"]).trim().to_owned();
    let sleeper = daemon
        .ok(&["submit", "--", "sleep", "600"])
        .trim()
        .to_owned();
    running(&daemon, &sleeper);
    daemon.ok(&["queue", "create", "builds"]);
    let older = daemon.base.join("older");
    std::fs::create_dir_all(&older).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(older.join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let target = daemon.state.join("daemon.sock");
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            let Ok((client, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            client.set_nonblocking(false).unwrap();
            let mut line = String::new();
            let mut reader = std::io::BufReader::new(&client);
            if std::io::BufRead::read_line(&mut reader, &mut line).is_err() {
                continue;
            }
            let answer = if line.contains("\"Complete\"") {
                "{\"Error\":{\"message\":\"unknown variant `Complete`\"}}\n".to_owned()
            } else {
                let mut server = UnixStream::connect(&target).unwrap();
                server.write_all(line.as_bytes()).unwrap();
                let mut answer = String::new();
                std::io::BufRead::read_line(&mut std::io::BufReader::new(&server), &mut answer)
                    .unwrap();
                answer
            };
            let _ = (&client).write_all(answer.as_bytes());
        }
    });
    let older = older.to_str().unwrap().to_owned();
    let ask = |kind: &str| {
        candidates(&out(&plain(&["__complete", kind, ""])
            .env("JOB_STATE_DIR", &older)
            .output()
            .unwrap()))
    };
    assert_eq!(ask("held"), [held.as_str()]);
    assert_eq!(ask("running"), [sleeper.as_str()]);
    let mut waiting = ask("job");
    waiting.sort();
    let mut expected = vec![held.clone(), sleeper.clone()];
    expected.sort();
    assert_eq!(waiting, expected);
    assert!(ask("queue").contains(&"builds".to_owned()));
    daemon.ok(&["cancel", &sleeper]);
}

const MANUAL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../man/job.1");

fn same(daemon: &Daemon, short: &[&str], long: &[&str]) {
    let given = daemon.job(short);
    let written = daemon.job(long);
    assert_eq!(
        given.status.code(),
        written.status.code(),
        "{short:?} {long:?}"
    );
    assert_eq!(out(&given), out(&written), "{short:?} {long:?}");
    assert_eq!(err(&given), err(&written), "{short:?} {long:?}");
}

struct Names {
    commands: Vec<(String, String)>,
    options: Vec<(String, String, String)>,
}

fn names() -> Names {
    let listed = offline(&["__complete", "names"]);
    let mut names = Names {
        commands: Vec::new(),
        options: Vec::new(),
    };
    for line in lines(&listed) {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["command", path, short] => names
                .commands
                .push(((*path).to_owned(), (*short).to_owned())),
            ["option", path, long, short] => {
                names
                    .options
                    .push(((*path).to_owned(), (*long).to_owned(), (*short).to_owned()))
            }
            _ => panic!("{line}"),
        }
    }
    names
}

#[test]
fn short_names_do_what_the_long_names_do() {
    let daemon = Daemon::start("short-names");
    assert_eq!(daemon.ok(&["q", "create", "builds"]).lines().count(), 1);
    daemon.ok(&["g", "create", "tools"]);
    let held = daemon
        .ok(&["create", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    for (short, long) in [
        (&["q", "list"][..], &["queue", "list"][..]),
        (&["q", "ls"], &["queue", "list"]),
        (
            &["queue", "ls", "--format", "json"],
            &["queue", "list", "--format", "json"],
        ),
        (&["q"], &["queue"]),
        (&["q", "builds"], &["queue", "builds"]),
        (&["g", "ls"], &["group", "list"]),
        (&["g", "show", "tools"], &["group", "show", "tools"]),
        (&["ls"], &["list"]),
        (
            &["ls", "-a", "--format", "tsv"],
            &["list", "--all", "--format", "tsv"],
        ),
        (&["ls", "-q", "builds"], &["list", "--queue", "builds"]),
        (&["net", "ls"], &["net", "list"]),
        (&["cancel", "-n", &held], &["cancel", "--dry-run", &held]),
        (
            &["q", "remove", "-n", "builds"],
            &["queue", "remove", "--dry-run", "builds"],
        ),
        (
            &["q", "cancel", "-r", "-n", "builds"],
            &["queue", "cancel", "--recursive", "--dry-run", "builds"],
        ),
        (&["prio", "--help"], &["reprioritize", "--help"]),
        (&["help", "q", "ls"], &["queue", "list", "--help"]),
        (&["help", "-a"], &["help", "--all"]),
        (&["q", "frobnicate", "x"], &["queue", "frobnicate", "x"]),
    ] {
        same(&daemon, short, long);
    }
    daemon.ok(&["prio", &held, "--priority", "7"]);
    let shown = json(&out(&daemon.job(&["show", &held, "--json"])));
    assert_eq!(shown["priority_changes"][0]["after"], 7, "{shown}");
    assert_eq!(state_of(&daemon, &held), "held");
    daemon.ok(&["cancel", &held]);
    daemon.ok(&["q", "rm", "builds"]);
    assert!(!daemon.ok(&["queue", "list"]).contains("builds"));
}

#[test]
fn short_names_are_input_only_and_errors_name_the_long_form() {
    let daemon = Daemon::start("short-errors");
    for (args, expected) in [
        (
            &["q", "create", "--bogus", "x"][..],
            "job: unknown option `--bogus` for job queue create; see job queue create --help\n",
        ),
        (
            &["ls", "-q"],
            "job: option `--queue` of job list needs a value; see job list --help\n",
        ),
        (
            &["prio", "1", "--priority"],
            "job: option `--priority` of job reprioritize needs a value; see job reprioritize --help\n",
        ),
        (
            &["g", "ls", "--limit", "3"],
            "job: unknown option `--limit` for job group list; see job group list --help\n",
        ),
    ] {
        let refused = daemon.job(args);
        assert_eq!(refused.status.code(), Some(125), "{args:?}");
        assert_eq!(err(&refused), expected, "{args:?}");
    }
    let enveloped = json(&daemon.ok(&["q", "create", "builds", "--format", "json"]));
    assert_eq!(enveloped["kind"], "queue_create");
    let refused = daemon.job(&["q", "create", "--bogus", "x", "--format", "json"]);
    assert_eq!(refused.status.code(), Some(125));
    let error = json(&out(&refused));
    assert!(!error.to_string().contains("\"q\""), "{error}");
    let audit = daemon.ok(&["audit", "--json"]);
    assert!(audit.contains("object-create"), "{audit}");
}

#[test]
fn short_names_are_unambiguous_across_the_table() {
    let names = names();
    assert!(names.commands.len() > 50);
    let mut levels: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for (path, short) in &names.commands {
        let (parent, word) = path.rsplit_once(' ').unwrap_or(("", path));
        let level = levels.entry(parent.to_owned()).or_default();
        level.push(word.to_owned());
        if !short.is_empty() {
            assert!(short.len() < word.len(), "{path}: {short}");
            assert!(
                short
                    .chars()
                    .all(|character| character.is_ascii_lowercase()),
                "{path}: {short}"
            );
            level.push(short.clone());
        }
    }
    for (parent, words) in &levels {
        let mut sorted = words.clone();
        sorted.sort();
        let before = sorted.len();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            before,
            "a word is taken twice below `{parent}`: {words:?}"
        );
    }
    let shorts: Vec<(&str, &str)> = names
        .commands
        .iter()
        .filter(|(_, short)| !short.is_empty())
        .map(|(path, short)| (path.as_str(), short.as_str()))
        .collect();
    assert_eq!(
        shorts,
        [
            ("reprioritize", "prio"),
            ("list", "ls"),
            ("net list", "ls"),
            ("queue list", "ls"),
            ("queue", "q"),
            ("group list", "ls"),
            ("group", "g"),
            ("profile list", "ls"),
            ("class list", "ls"),
            ("integration list", "ls"),
        ]
    );
    for earlier in ["add", "rm", "clear", "status", "daemon"] {
        assert!(
            !shorts.iter().any(|(_, short)| *short == earlier),
            "{earlier}"
        );
    }
    let mut letters: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    for (path, long, short) in &names.options {
        assert!(
            short.len() == 2
                && short.starts_with('-')
                && short.chars().nth(1).unwrap().is_ascii_alphabetic(),
            "{path}: {short}"
        );
        assert!(long.starts_with("--"), "{path}: {long}");
        let known = letters.entry(short).or_insert(long);
        assert_eq!(*known, long, "{short} means {known} and {long}");
        let taken = names
            .options
            .iter()
            .filter(|(other, _, letter)| other == path && letter == short)
            .count();
        assert_eq!(taken, 1, "{path}: {short}");
    }
    assert_eq!(
        letters.into_iter().collect::<Vec<_>>(),
        [
            ("-a", "--all"),
            ("-f", "--follow"),
            ("-h", "--help"),
            ("-n", "--dry-run"),
            ("-o", "--output"),
            ("-q", "--queue"),
            ("-r", "--recursive"),
            ("-s", "--signal"),
        ]
    );
}

#[test]
fn short_names_are_listed_in_help_the_manual_and_the_reference() {
    let queue = out(&offline(&["queue", "list", "--help"]));
    assert!(queue.starts_with("job queue list - "), "{queue}");
    assert!(queue.contains("\nShort form: job q ls\n"), "{queue}");
    let listed = plain(&["queue", "list", "--help"])
        .env("LC_ALL", "de_DE.UTF-8")
        .output()
        .unwrap();
    assert!(
        out(&listed).contains("\nKurzform: job q ls\n"),
        "{}",
        out(&listed)
    );
    assert!(out(&offline(&["cancel", "--help"])).contains("-n, --dry-run"));
    assert!(out(&offline(&["ls", "--help"])).contains("-a, --all"));
    assert!(!out(&offline(&["run", "--help"])).contains("Short form"));
    let syntax = std::fs::read_to_string(SYNTAX).unwrap();
    assert!(syntax.contains(
        "### job queue list\n\nlist the objects of this kind.\n\nShort form: `job q ls`\n"
    ));
    assert!(syntax.contains("| `-n, --dry-run` |"));
    let manual = std::fs::read_to_string(MANUAL).unwrap();
    let section = manual
        .split("\n.Sh SHORT NAMES\n")
        .nth(1)
        .and_then(|rest| rest.split("\n.Sh ").next())
        .expect("job.1 has a section SHORT NAMES");
    let rows: Vec<&str> = section
        .lines()
        .filter(|line| line.starts_with(".It ") && line.contains(" Ta "))
        .skip(1)
        .collect();
    let names = names();
    let mut expected: Vec<String> = Vec::new();
    for (path, short) in &names.commands {
        if !short.is_empty() {
            let word = path.rsplit(' ').next().unwrap();
            let row = format!(".It Cm {word} Ta Cm {short}");
            if !expected.contains(&row) {
                expected.push(row);
            }
        }
    }
    for (_, long, short) in &names.options {
        let row = format!(".It Fl {} Ta Fl {}", &long[1..], &short[1..]);
        if !expected.contains(&row) {
            expected.push(row);
        }
    }
    let mut found: Vec<String> = rows.iter().map(|row| (*row).to_owned()).collect();
    found.sort();
    expected.sort();
    assert_eq!(found, expected);
}

#[test]
fn short_names_complete_as_the_long_names_do() {
    let absent = std::env::temp_dir().join(format!("job-cli-{}-short-absent", std::process::id()));
    for (short, long) in [
        ("job q cr", "job queue cr"),
        ("job q ''", "job queue ''"),
        ("job q ls --l", "job queue list --l"),
        ("job g ''", "job group ''"),
        ("job g ls --", "job group list --"),
        ("job prio --p", "job reprioritize --p"),
        ("job ls --s", "job list --s"),
        ("job net ls --", "job net list --"),
        ("job profile ls --", "job profile list --"),
        (
            "job q set --strict-fifo ''",
            "job queue set --strict-fifo ''",
        ),
    ] {
        let given = complete(BASH, short, &absent);
        assert!(!given.is_empty(), "{short}");
        assert_eq!(given, complete(BASH, long, &absent), "{short}");
        if shell_installed("zsh") {
            assert_eq!(complete_zsh(short, &absent), given, "zsh {short}");
        }
        if shell_installed("fish") {
            let mut fish: Vec<String> = complete_fish(short.trim_end_matches("''"), &absent, &[])
                .iter()
                .map(|line| line.split('\t').next().unwrap_or_default().to_owned())
                .collect();
            let mut bash = given.clone();
            fish.sort();
            bash.sort();
            assert_eq!(fish, bash, "fish {short}");
        }
    }
    assert_eq!(complete(BASH, "job q", &absent), ["queue"]);
    assert_eq!(complete(BASH, "job q cr", &absent), ["create"]);
    let first = complete(BASH, "job l", &absent);
    assert!(first.contains(&"list".to_owned()) && !first.contains(&"ls".to_owned()));
    if shell_installed("fish") {
        let fish = candidates(&complete_fish("job ", &absent, &[]).join("\n"));
        for short in ["q", "g", "ls", "prio"] {
            assert!(!fish.contains(&short.to_owned()), "{short}");
        }
    }
}

#[test]
fn per_user_limits_hold_a_second_running_job_and_refuse_a_second_waiting_one() {
    let daemon = Daemon::start("per-user-limits");
    daemon.ok(&[
        "queue",
        "create",
        "shared",
        "--max-running-per-user",
        "1",
        "--max-waiting-per-user",
        "1",
    ]);
    let first = daemon.ok(&["submit", "-q", "shared", "--", "sleep", "600"]);
    let first = first.trim();
    let second = daemon.ok(&["submit", "-q", "shared", "--", "true"]);
    let second = second.trim();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let explained = daemon.ok(&["explain", second, "--json"]);
        if explained.contains("max-running-per-user 1 at shared") {
            break;
        }
        assert!(Instant::now() < deadline, "{explained}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let third = daemon.job(&["submit", "-q", "shared", "--", "true"]);
    assert_eq!(third.status.code(), Some(125));
    assert!(
        err(&third).contains("max-waiting-per-user is 1"),
        "{}",
        err(&third)
    );
    let zero = daemon.job(&["queue", "set", "shared", "--max-waiting-per-user", "0"]);
    assert_ne!(zero.status.code(), Some(0));
    daemon.ok(&["cancel", first]);
}

#[test]
fn a_dynamic_job_runs_under_a_subordinate_uid_that_cannot_read_the_users_files() {
    let subuid = std::fs::read_to_string("/etc/subuid").unwrap_or_default();
    let uid = job_sys::ids::euid().to_string();
    let name = std::env::var("USER").unwrap_or_default();
    let start: Option<u64> = subuid.lines().find_map(|line| {
        let mut fields = line.split(':');
        let owner = fields.next()?;
        (owner == name || owner == uid).then(|| fields.next()?.parse().ok())?
    });
    let Some(start) = start else {
        eprintln!("skipped: no subordinate range for {name}");
        return;
    };
    let daemon = Daemon::start("as-dynamic");
    let outside_tmp =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("as-dynamic-{}", std::process::id()));
    std::fs::create_dir_all(&outside_tmp).unwrap();
    let private = outside_tmp.join("private");
    std::fs::write(&private, "secret").unwrap();
    std::fs::set_permissions(
        &private,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let hidden = daemon.job(&["run", "--as", "dynamic", "--", "true"]);
    assert_eq!(hidden.status.code(), Some(125), "{}", err(&hidden));
    let map = daemon.job_in(
        Path::new("/"),
        &["run", "--as", "dynamic", "--", "cat", "/proc/self/uid_map"],
    );
    assert_eq!(map.status.code(), Some(0), "{}", err(&map));
    let fields: Vec<u64> = out(&map)
        .split_whitespace()
        .filter_map(|word| word.parse().ok())
        .collect();
    assert_eq!(fields.len(), 3, "{}", out(&map));
    assert_eq!(fields[0], 0);
    assert!(fields[1] >= start, "{}", out(&map));
    assert_eq!(fields[2], 1);
    let read = daemon.job_in(
        Path::new("/"),
        &[
            "run",
            "--as",
            "dynamic",
            "--",
            "sh",
            "-c",
            "cat \"$1\" 2>&1; true",
            "sh",
            private.to_str().unwrap(),
        ],
    );
    assert_eq!(read.status.code(), Some(0), "{}", err(&read));
    assert!(out(&read).contains("Permission denied"), "{}", out(&read));
    assert!(!out(&read).contains("secret"));
    let probe = format!("job-as-dynamic-{}", std::process::id());
    let contained = daemon.job_in(Path::new("/"), &[
        "run",
        "--as",
        "dynamic",
        "--",
        "sh",
        "-c",
        "echo inside > \"/tmp/$1\" && cat \"/tmp/$1\" && echo x > /dev/shm/probe && if echo x > /written 2>/dev/null; then echo wrote; else echo refused; fi",
        "sh",
        &probe,
    ]);
    assert_eq!(contained.status.code(), Some(0), "{}", err(&contained));
    assert_eq!(out(&contained), "inside\nrefused\n");
    assert!(!Path::new("/tmp").join(&probe).exists());
    assert!(!Path::new("/dev/shm/probe").exists());
    let _ = std::fs::remove_file(&private);
    let _ = std::fs::remove_dir(&outside_tmp);
    let named = daemon.job(&["run", "--as", "alice", "--", "true"]);
    assert_eq!(named.status.code(), Some(125));
    let combined = daemon.job(&["run", "--as", "dynamic", "--net", "none", "--", "true"]);
    assert_ne!(combined.status.code(), Some(0));
}

#[test]
fn image_import_list_show_and_remove() {
    if Command::new("mkfs.erofs")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: mkfs.erofs is not installed");
        return;
    }
    let daemon = Daemon::start("images");
    let tree = daemon.base.join("rootfs");
    std::fs::create_dir_all(tree.join("etc")).unwrap();
    std::fs::write(tree.join("etc/motd"), "hello\n").unwrap();
    let imported = daemon.ok(&["image", "import", tree.to_str().unwrap(), "--name", "tiny"]);
    assert!(imported.starts_with("sha256:"), "{imported}");
    assert!(imported.contains("  tiny  "), "{imported}");
    assert!(imported.contains("kernel verity no"), "{imported}");
    let again = daemon.ok(&["image", "import", tree.to_str().unwrap()]);
    assert_eq!(
        again.split_whitespace().next(),
        imported.split_whitespace().next()
    );
    assert_eq!(daemon.ok(&["image", "list"]).lines().count(), 1);
    assert!(
        daemon
            .ok(&["image", "show", "tiny"])
            .contains("contents match the digest")
    );
    let digest = imported.split_whitespace().next().unwrap();
    let file = daemon
        .state
        .join("images")
        .join(format!("{}.erofs", digest.trim_start_matches("sha256:")));
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[0] ^= 1;
    std::fs::write(&file, bytes).unwrap();
    let changed = daemon.job(&["image", "show", "tiny"]);
    assert_eq!(changed.status.code(), Some(125));
    assert!(err(&changed).contains("was changed"), "{}", err(&changed));
    let short = daemon.job(&["image", "show", "abc"]);
    assert_eq!(short.status.code(), Some(125));
    assert!(
        daemon
            .ok(&["image", "remove", &digest[7..19]])
            .starts_with("removed sha256:")
    );
    assert_eq!(daemon.ok(&["image", "list"]), "");
}

#[test]
fn a_job_runs_inside_an_image_and_its_writes_stay_in_its_own_layer() {
    let tools = ["mkfs.erofs", "fsck.erofs", "newuidmap", "newgidmap"];
    let user = std::env::var("USER").unwrap_or_default();
    let ranged = std::fs::read_to_string("/etc/subuid")
        .unwrap_or_default()
        .lines()
        .any(|line| line.starts_with(&format!("{user}:")));
    if !ranged
        || tools.iter().any(|tool| {
            Command::new("sh")
                .args(["-c", &format!("command -v {tool}")])
                .output()
                .map_or(true, |found| !found.status.success())
        })
    {
        eprintln!("skipped: erofs-utils, newuidmap or a subordinate range is missing");
        return;
    }
    let daemon = Daemon::start("image-run");
    let root = daemon.base.join("image-root");
    std::fs::create_dir_all(root.join("usr/bin")).unwrap();
    std::fs::create_dir_all(root.join("usr/lib")).unwrap();
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::write(root.join("etc/marker"), "inside the image\n").unwrap();
    let bash = Command::new("sh")
        .args(["-c", "command -v bash"])
        .output()
        .unwrap();
    let bash = PathBuf::from(String::from_utf8_lossy(&bash.stdout).trim());
    std::fs::copy(&bash, root.join("usr/bin/bash")).unwrap();
    let libraries = Command::new("ldd").arg(&bash).output().unwrap();
    for line in String::from_utf8_lossy(&libraries.stdout).lines() {
        let path = line
            .split_whitespace()
            .find(|word| word.starts_with('/'))
            .map(PathBuf::from);
        if let Some(path) = path {
            let name = path.file_name().unwrap().to_owned();
            std::fs::copy(&path, root.join("usr/lib").join(name)).unwrap();
        }
    }
    for (link, target) in [("bin", "usr/bin"), ("lib", "usr/lib"), ("lib64", "usr/lib")] {
        std::os::unix::fs::symlink(target, root.join(link)).unwrap();
    }
    daemon.ok(&["image", "import", root.to_str().unwrap(), "--name", "small"]);
    let inside = daemon.job(&[
        "run",
        "--image",
        "small",
        "--",
        "/usr/bin/bash",
        "-c",
        "read -r line < /etc/marker; echo \"$line\"; echo changed > /etc/marker; echo $UID",
    ]);
    assert_eq!(inside.status.code(), Some(0), "{}", err(&inside));
    assert_eq!(out(&inside), "inside the image\n0\n");
    let again = daemon.job(&[
        "run",
        "--image",
        "small",
        "--dir",
        "/etc",
        "--",
        "/usr/bin/bash",
        "-c",
        "read -r line < marker; echo \"$line\"",
    ]);
    assert_eq!(out(&again), "inside the image\n", "{}", err(&again));
    let derived = daemon.ok(&["image", "commit", "1", "--name", "changed"]);
    assert!(
        derived.contains("  changed  ") && derived.contains("derived"),
        "{derived}"
    );
    let after = daemon.job(&[
        "run",
        "--image",
        "changed",
        "--",
        "/usr/bin/bash",
        "-c",
        "read -r line < /etc/marker; echo \"$line\"",
    ]);
    assert_eq!(out(&after), "changed\n", "{}", err(&after));
    let plain = daemon.ok(&["submit", "--", "true"]);
    let plain = plain.trim();
    daemon.ok(&["wait", plain]);
    let refused = daemon.job(&["image", "commit", plain]);
    assert_eq!(refused.status.code(), Some(125));
    let shared = daemon.base.join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("note"), "from the host\n").unwrap();
    let view = format!("{}:/work", shared.display());
    let reading = daemon.job(&[
        "run",
        "--image",
        "small",
        "--fs",
        &view,
        "--",
        "/usr/bin/bash",
        "-c",
        "read -r line < /work/note; echo \"$line\"; echo x > /work/written && echo wrote",
    ]);
    assert_eq!(out(&reading), "from the host\n", "{}", err(&reading));
    assert!(!shared.join("written").exists());
    let writable = format!("{}:/work:rw", shared.display());
    let writing = daemon.job(&[
        "run",
        "--image",
        "small",
        "--fs",
        &writable,
        "--",
        "/usr/bin/bash",
        "-c",
        "echo kept > /work/written",
    ]);
    assert_eq!(writing.status.code(), Some(0), "{}", err(&writing));
    assert_eq!(
        std::fs::read_to_string(shared.join("written")).unwrap(),
        "kept\n"
    );
    let alone = daemon.job(&["run", "--fs", &view, "--", "true"]);
    assert_eq!(alone.status.code(), Some(125));
    let combined = daemon.job(&["run", "--image", "small", "--as", "dynamic", "--", "true"]);
    assert_ne!(combined.status.code(), Some(0));
    let unknown = daemon.job(&["run", "--image", "absent", "--", "true"]);
    assert_eq!(unknown.status.code(), Some(125));
}

#[test]
fn the_audit_journal_is_linked_and_a_changed_record_is_found() {
    let daemon = Daemon::start("audit-linked");
    for name in ["one", "two", "three", "four"] {
        daemon.ok(&["queue", "create", name]);
    }
    let checked = daemon.job(&["audit", "--verify"]);
    assert_eq!(checked.status.code(), Some(0), "{}", out(&checked));
    assert!(out(&checked).starts_with("linked: "), "{}", out(&checked));
    let journal = daemon.state.join("audit/current.jsonl");
    let text = std::fs::read_to_string(&journal).unwrap();
    let wrong = daemon.job(&[
        "audit",
        "--verify",
        "--head",
        &format!("2:{}", "0".repeat(64)),
    ]);
    assert_eq!(wrong.status.code(), Some(1), "{}", out(&wrong));
    let head = out(&checked)
        .lines()
        .next()
        .and_then(|line| line.rsplit(' ').next())
        .unwrap()
        .to_owned();
    let last = text
        .lines()
        .filter_map(|line| json(line)["seq"].as_u64())
        .max()
        .unwrap();
    let right = daemon.job(&["audit", "--verify", "--head", &format!("{last}:{head}")]);
    assert_eq!(right.status.code(), Some(0), "{}", out(&right));
    let lines: Vec<&str> = text.lines().collect();
    let middle = lines.len() / 2;
    let changed: Vec<String> = lines
        .iter()
        .enumerate()
        .map(|(at, line)| {
            if at == middle {
                line.replacen("\"at_ms\":1", "\"at_ms\":2", 1)
            } else {
                (*line).to_owned()
            }
        })
        .collect();
    assert_ne!(changed[middle], lines[middle]);
    std::fs::write(&journal, changed.join("\n") + "\n").unwrap();
    let broken = daemon.job(&["audit", "--verify"]);
    assert_eq!(broken.status.code(), Some(1), "{}", out(&broken));
    assert!(out(&broken).starts_with("broken: "), "{}", out(&broken));
}

#[test]
fn a_journal_that_keeps_every_file_stays_linked_across_rotations() {
    let daemon = Daemon::start_with(
        "audit-keep-all",
        "[audit]\nkeep_files = 0\nrotate_bytes = 1500\n",
    );
    for at in 0..40 {
        daemon.ok(&["queue", "create", &format!("q{at}")]);
    }
    let files = std::fs::read_dir(daemon.state.join("audit"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name() != "current.jsonl")
        .count();
    assert!(files > 8, "{files} rotated files");
    let checked = daemon.job(&["audit", "--verify"]);
    assert_eq!(checked.status.code(), Some(0), "{}", out(&checked));
    let first = out(&checked);
    assert!(
        first.starts_with("linked: ") && first.contains("from seq 1 "),
        "{first}"
    );
}

#[test]
fn a_copied_journal_is_checked_against_a_head_kept_elsewhere() {
    let daemon = Daemon::start_with(
        "audit-copy",
        "[audit]\nkeep_files = 0\nrotate_bytes = 1500\n",
    );
    for at in 0..20 {
        daemon.ok(&["queue", "create", &format!("q{at}")]);
    }
    let local = daemon.job(&["audit", "--verify"]);
    assert_eq!(local.status.code(), Some(0), "{}", out(&local));
    let copy = daemon.state.join("witness-copy");
    std::fs::create_dir(&copy).unwrap();
    for entry in std::fs::read_dir(daemon.state.join("audit")).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
    }
    let first = out(&local).lines().next().unwrap().to_owned();
    let head = first.rsplit(' ').next().unwrap().to_owned();
    let last = first
        .split(" to seq ")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .unwrap()
        .to_owned();
    let kept = format!("{last}:{head}");
    let copied = daemon.job(&[
        "audit",
        "--verify",
        "--journal",
        copy.to_str().unwrap(),
        "--head",
        &kept,
    ]);
    assert_eq!(copied.status.code(), Some(0), "{}", out(&copied));
    assert!(out(&copied).starts_with(&first), "{}", out(&copied));
    let current = copy.join("current.jsonl");
    let text = std::fs::read_to_string(&current).unwrap();
    let shorter: Vec<&str> = text.lines().collect();
    std::fs::write(&current, shorter[..shorter.len() - 1].join("\n") + "\n").unwrap();
    let cut = daemon.job(&[
        "audit",
        "--verify",
        "--journal",
        copy.to_str().unwrap(),
        "--head",
        &kept,
    ]);
    assert_eq!(cut.status.code(), Some(1), "{}", out(&cut));
    assert!(out(&cut).starts_with("broken: "), "{}", out(&cut));
    let missing = daemon.job(&[
        "audit",
        "--verify",
        "--journal",
        daemon.state.join("no-such-journal").to_str().unwrap(),
    ]);
    assert_eq!(missing.status.code(), Some(125), "{}", out(&missing));
}

#[test]
fn an_idle_journal_writes_a_heartbeat() {
    let daemon = Daemon::start_with("audit-heartbeat", "[audit]\nheartbeat_s = 10\n");
    daemon.ok(&["queue", "create", "one"]);
    let journal = daemon.state.join("audit/current.jsonl");
    let beats = || {
        std::fs::read_to_string(&journal)
            .unwrap_or_default()
            .lines()
            .filter(|line| json(line)["action"] == "audit-heartbeat")
            .count()
    };
    assert_eq!(beats(), 0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while beats() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert_eq!(beats(), 1);
    let checked = daemon.job(&["audit", "--verify"]);
    assert_eq!(checked.status.code(), Some(0), "{}", out(&checked));
}

fn attempts(daemon: &Daemon, id: &str) -> usize {
    daemon
        .ok(&["attempts", id])
        .lines()
        .filter(|line| line.contains('\t'))
        .count()
}

#[test]
fn a_preemptible_job_makes_room_for_a_higher_priority_and_is_retried() {
    let daemon = Daemon::start("preempt");
    let host = json(&daemon.ok(&["host", "--json"]));
    let cores = (host["pool"]["cores_milli"].as_u64().unwrap() / 1000).to_string();
    daemon.ok(&["queue", "create", "work"]);
    let submit = |extra: &[&str], command: &[&str]| {
        let mut args = vec!["submit", "--queue", "work", "--cores", &cores];
        args.extend_from_slice(extra);
        args.push("--");
        args.extend_from_slice(command);
        daemon.ok(&args).trim().to_owned()
    };
    let until = |id: &str, word: &str| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let status = out(&daemon.job(&["status", id]));
            if status.contains(word) {
                break;
            }
            assert!(Instant::now() < deadline, "{word}: {status}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let held = submit(&[], &["sleep", "60"]);
    until(&held, "running");
    let blocked = submit(&["--priority", "5"], &["true"]);
    std::thread::sleep(Duration::from_secs(2));
    let status = out(&daemon.job(&["status", &blocked]));
    assert!(
        !status.contains("exit"),
        "a Job that is not preemptible is not stopped: {status}"
    );
    daemon.ok(&["cancel", &blocked]);
    daemon.ok(&["cancel", &held]);
    let mark = daemon.state.join("preempted-once");
    let script = format!("test -e {0} && exit 1; touch {0}; sleep 60", mark.display());
    let victim = submit(&["--preemptible", "--retries", "1"], &["sh", "-c", &script]);
    until(&victim, "running");
    let waiter = submit(&["--priority", "5"], &["true"]);
    until(&waiter, "exit 0");
    let deadline = Instant::now() + Duration::from_secs(30);
    while attempts(&daemon, &victim) < 3 {
        assert!(
            Instant::now() < deadline,
            "{}",
            daemon.ok(&["attempts", &victim])
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let audit = daemon.ok(&["audit", "--action", "preempt", "--json"]);
    let record = json(audit.lines().next().unwrap());
    assert_eq!(record["target"], victim.as_str());
    assert_eq!(record["params"]["for"].to_string(), waiter);
    until(&victim, "exit 1");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        attempts(&daemon, &victim),
        3,
        "the displaced attempt does not use up --retries 1: {}",
        daemon.ok(&["attempts", &victim])
    );
}

#[test]
fn jobs_that_name_the_same_hold_run_one_after_another() {
    let daemon = Daemon::start("holds");
    let started = |name: &str| daemon.base.join(name);
    let run = |hold: &str, mark: &str| {
        daemon
            .ok(&[
                "submit",
                "--device",
                hold,
                "--",
                "sh",
                "-c",
                &format!("touch {}; sleep 600", started(mark).display()),
            ])
            .trim()
            .to_owned()
    };
    let wait_for = |mark: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !started(mark).exists() {
            assert!(std::time::Instant::now() < deadline, "{mark} did not start");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let first = run("disk-a", "first");
    wait_for("first");
    let second = run("disk-a", "second");
    let other = run("disk-b", "other");
    wait_for("other");
    let status = daemon.job(&["status", &second]);
    let status = format!("{}{}", out(&status), err(&status));
    assert!(
        status.contains(&format!("disk-a held by job {first}")),
        "{status}"
    );
    assert!(!started("second").exists());
    daemon.ok(&["cancel", &first]);
    wait_for("second");
    let refused = daemon.job(&["submit", "--device", "no/slash", "--", "true"]);
    assert_eq!(refused.status.code(), Some(125));
    assert!(
        err(&refused).contains("is not the name of a hold"),
        "{}",
        err(&refused)
    );
    daemon.ok(&["cancel", &second]);
    daemon.ok(&["cancel", &other]);
}

#[test]
fn a_job_after_another_waits_for_it_and_fails_when_it_failed() {
    let daemon = Daemon::start("after");
    let marker = daemon.base.join("first-done");
    let release = daemon.base.join("first-release");
    let first = daemon.ok(&[
        "submit",
        "--",
        "sh",
        "-c",
        &format!(
            "for i in $(seq 300); do [ -e {} ] && break; sleep 0.1; done; touch {}",
            release.display(),
            marker.display()
        ),
    ]);
    let first = first.trim().to_owned();
    let second = daemon.ok(&[
        "submit",
        "--after",
        &first,
        "--",
        "sh",
        "-c",
        &format!("test -e {}", marker.display()),
    ]);
    let second = second.trim().to_owned();
    let explained = daemon.ok(&["explain", &second, "--json"]);
    assert!(
        explained.contains(&format!("waiting for Job {first} to end")),
        "{explained}"
    );
    std::fs::write(&release, b"").unwrap();
    let waited = daemon.job(&["wait", &second]);
    assert_eq!(waited.status.code(), Some(0), "{}", err(&waited));

    let failing = daemon.ok(&["submit", "--", "false"]);
    let failing = failing.trim().to_owned();
    let never = daemon.base.join("dependent-ran");
    let refused = daemon.ok(&[
        "submit",
        "--after",
        &failing,
        "--",
        "touch",
        &never.display().to_string(),
    ]);
    let refused = refused.trim().to_owned();
    let anyway = daemon.ok(&["submit", "--after-any", &failing, "--", "true"]);
    let anyway = anyway.trim().to_owned();
    let refused_wait = daemon.job(&["wait", &refused]);
    assert_ne!(refused_wait.status.code(), Some(0));
    let status = daemon.job(&["status", &refused]);
    let status = format!("{}{}", out(&status), err(&status));
    assert!(
        status.contains(&format!("Job {failing} it waits for ended failed")),
        "{status}"
    );
    assert!(!never.exists(), "the dependent command ran");
    let anyway_wait = daemon.job(&["wait", &anyway]);
    assert_eq!(anyway_wait.status.code(), Some(0), "{}", err(&anyway_wait));

    let unknown = daemon.job(&["submit", "--after", "999", "--", "true"]);
    assert_eq!(unknown.status.code(), Some(125));
    assert!(err(&unknown).contains("Job 999"), "{}", err(&unknown));
}

#[test]
fn a_failed_attempt_is_retried_up_to_the_bound_and_a_cancelled_one_is_not() {
    let daemon = Daemon::start("retries");
    let count = daemon.base.join("count");
    let script = format!(
        "n=$(cat {0} 2>/dev/null || echo 0); echo $((n+1)) > {0}; [ $n -ge 2 ]",
        count.display()
    );
    let flaky = daemon.ok(&["submit", "--retries", "3", "--", "sh", "-c", &script]);
    let flaky = flaky.trim().to_owned();
    let bounded = daemon.ok(&["submit", "--retries", "1", "--", "false"]);
    let bounded = bounded.trim().to_owned();
    let deadline = Instant::now() + Duration::from_secs(60);
    let attempts = |id: &str| -> Vec<serde_json::Value> {
        json(&daemon.ok(&["attempts", id, "--json"]))["attempts"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    loop {
        let done = |id: &str| {
            let status = daemon.job(&["status", id, "--json"]);
            let text = out(&status);
            text.contains("\"Succeeded\"") || text.contains("\"Failed\"")
        };
        if attempts(&flaky).len() == 3
            && attempts(&bounded).len() == 2
            && done(&flaky)
            && done(&bounded)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{:?} {:?}",
            attempts(&flaky),
            attempts(&bounded)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(attempts(&flaky).len(), 3);
    assert_eq!(attempts(&bounded).len(), 2);
    assert_eq!(std::fs::read_to_string(&count).unwrap().trim(), "3");
    let long = daemon.ok(&["submit", "--retries", "2", "--", "sleep", "60"]);
    let long = long.trim().to_owned();
    daemon.ok(&["cancel", &long]);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(attempts(&long).len(), 1);
}

#[test]
fn a_job_bound_to_another_is_cancelled_when_that_one_ends() {
    let daemon = Daemon::start("bound-to");
    let session = daemon.ok(&["submit", "--", "sleep", "1"]);
    let session = session.trim().to_owned();
    let helper = daemon.ok(&["submit", "--bound-to", &session, "--", "sleep", "60"]);
    let helper = helper.trim().to_owned();
    let waited = daemon.job(&["wait", &session]);
    assert_eq!(waited.status.code(), Some(0), "{}", err(&waited));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = daemon.job(&["status", &helper]);
        let text = format!("{}{}", out(&status), err(&status));
        if text.contains("cancel") {
            break;
        }
        assert!(Instant::now() < deadline, "{text}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let ended = daemon.job(&["submit", "--bound-to", &session, "--", "true"]);
    assert_eq!(ended.status.code(), Some(125));
    assert!(
        err(&ended).contains("not held, queued or running"),
        "{}",
        err(&ended)
    );
}

#[test]
fn session_services_start_bound_to_the_session_and_end_with_it() {
    let daemon = Daemon::start("session-services");
    let config = daemon.base.join("config-home");
    std::fs::create_dir_all(config.join("job/session")).unwrap();
    std::fs::write(
        config.join("job/session/helper.toml"),
        "run = [\"sleep\", \"60\"]\n",
    )
    .unwrap();
    let session = daemon.ok(&["submit", "--", "sleep", "1"]);
    let session = session.trim().to_owned();
    let started = daemon
        .command(&["session", "start", "--bound-to", &session])
        .env("XDG_CONFIG_HOME", &config)
        .output()
        .unwrap();
    assert_eq!(started.status.code(), Some(0), "{}", err(&started));
    let text = out(&started);
    let helper = text
        .trim()
        .strip_prefix("helper: Job ")
        .unwrap_or_else(|| panic!("{text}"))
        .to_owned();
    daemon.job(&["wait", &session]);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = daemon.job(&["status", &helper]);
        if format!("{}{}", out(&status), err(&status)).contains("cancel") {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(100));
    }
    let outside = daemon
        .command(&["session", "start"])
        .env_remove("JOB_ID")
        .env("XDG_CONFIG_HOME", &config)
        .output()
        .unwrap();
    assert_ne!(outside.status.code(), Some(0));
}

#[test]
fn a_job_ends_at_its_deadline_and_does_not_start_after_it() {
    let daemon = Daemon::start("deadline");
    let running = daemon.ok(&["submit", "--deadline", "+1s", "--", "sleep", "30"]);
    let running = running.trim().to_owned();
    daemon.ok(&["queue", "create", "parked"]);
    daemon.ok(&["queue", "pause", "parked"]);
    let parked = daemon.ok(&["submit", "-q", "parked", "--deadline", "+1s", "--", "true"]);
    let parked = parked.trim().to_owned();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let first = daemon.job(&["status", &running]);
        let second = daemon.job(&["status", &parked]);
        let first = format!("{}{}", out(&first), err(&first));
        let second = format!("{}{}", out(&second), err(&second));
        if first.contains("deadline")
            && second.contains("its deadline passed before it could start")
        {
            break;
        }
        assert!(Instant::now() < deadline, "{first} | {second}");
        std::thread::sleep(Duration::from_millis(200));
    }
    let wrong = daemon.job(&["submit", "--deadline", "soon", "--", "true"]);
    assert_eq!(wrong.status.code(), Some(125));
}

#[test]
fn among_equal_priorities_the_earlier_deadline_starts_first() {
    let daemon = Daemon::start("deadline-order");
    daemon.ok(&["queue", "create", "one", "--max-running", "1"]);
    daemon.ok(&["queue", "pause", "one"]);
    let marks = daemon.base.join("order");
    let record = |name: &str| format!("echo {name} >> {}", marks.display());
    let later = daemon.ok(&[
        "submit",
        "-q",
        "one",
        "--priority",
        "0",
        "--deadline",
        "+2h",
        "--",
        "sh",
        "-c",
        &record("later"),
    ]);
    let none = daemon.ok(&[
        "submit",
        "-q",
        "one",
        "--priority",
        "0",
        "--",
        "sh",
        "-c",
        &record("none"),
    ]);
    let sooner = daemon.ok(&[
        "submit",
        "-q",
        "one",
        "--priority",
        "0",
        "--deadline",
        "+1h",
        "--",
        "sh",
        "-c",
        &record("sooner"),
    ]);
    daemon.ok(&["queue", "resume", "one"]);
    for id in [&later, &none, &sooner] {
        daemon.job(&["wait", id.trim()]);
    }
    assert_eq!(
        std::fs::read_to_string(&marks).unwrap(),
        "sooner\nlater\nnone\n"
    );
}

#[test]
fn with_a_trusted_key_only_a_signed_image_is_used() {
    let tools = ["mkfs.erofs", "fsck.erofs", "newuidmap", "openssl"];
    if tools.iter().any(|tool| {
        Command::new("sh")
            .args(["-c", &format!("command -v {tool}")])
            .output()
            .map_or(true, |found| !found.status.success())
    }) {
        eprintln!("skipped: a tool is missing");
        return;
    }
    let daemon = Daemon::start("image-trust");
    let root = daemon.base.join("root");
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::write(root.join("etc/marker"), "x\n").unwrap();
    daemon.ok(&["image", "import", root.to_str().unwrap(), "--name", "plain"]);
    let key = daemon.base.join("release.pem");
    let keys = daemon.base.join("image-keys");
    std::fs::create_dir_all(&keys).unwrap();
    let openssl = |args: &[&str]| {
        assert!(
            Command::new("openssl")
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    };
    openssl(&[
        "genpkey",
        "-algorithm",
        "EC",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-out",
        key.to_str().unwrap(),
    ]);
    openssl(&[
        "pkey",
        "-in",
        key.to_str().unwrap(),
        "-pubout",
        "-out",
        keys.join("release.pub").to_str().unwrap(),
    ]);
    let unsigned = daemon.job(&["run", "--image", "plain", "--", "/bin/true"]);
    assert_eq!(unsigned.status.code(), Some(125));
    assert!(
        err(&unsigned).contains("carries no signature of a trusted key"),
        "{}",
        err(&unsigned)
    );
    let signed = daemon.ok(&["image", "sign", "plain", "--key", key.to_str().unwrap()]);
    assert!(signed.contains("now carries 1 signatures"), "{signed}");
    let accepted = daemon.job(&["run", "--image", "plain", "--", "/bin/true"]);
    assert!(!err(&accepted).contains("signature"), "{}", err(&accepted));
}

#[test]
fn an_image_is_built_from_a_recipe_and_its_steps_are_cached() {
    let tools = ["mkfs.erofs", "fsck.erofs", "newuidmap", "curl"];
    let user = std::env::var("USER").unwrap_or_default();
    let ranged = std::fs::read_to_string("/etc/subuid")
        .unwrap_or_default()
        .lines()
        .any(|line| line.starts_with(&format!("{user}:")));
    if !ranged
        || tools.iter().any(|tool| {
            Command::new("sh")
                .args(["-c", &format!("command -v {tool}")])
                .output()
                .map_or(true, |found| !found.status.success())
        })
    {
        eprintln!("skipped: a tool or a subordinate range is missing");
        return;
    }
    let daemon = Daemon::start("image-build");
    let root = daemon.base.join("base-root");
    for place in ["usr/bin", "usr/lib", "etc"] {
        std::fs::create_dir_all(root.join(place)).unwrap();
    }
    for program in ["sh", "cat", "cp", "mkdir", "dirname"] {
        let found = Command::new("sh")
            .args(["-c", &format!("command -v {program}")])
            .output()
            .unwrap();
        let path = PathBuf::from(String::from_utf8_lossy(&found.stdout).trim());
        let real = std::fs::canonicalize(&path).unwrap();
        std::fs::copy(&real, root.join("usr/bin").join(program)).unwrap();
        let libraries = Command::new("ldd").arg(&real).output().unwrap();
        for line in String::from_utf8_lossy(&libraries.stdout).lines() {
            if let Some(library) = line.split_whitespace().find(|word| word.starts_with('/')) {
                let library = PathBuf::from(library);
                let _ = std::fs::copy(
                    &library,
                    root.join("usr/lib").join(library.file_name().unwrap()),
                );
            }
        }
    }
    for (link, target) in [("bin", "usr/bin"), ("lib", "usr/lib"), ("lib64", "usr/lib")] {
        std::os::unix::fs::symlink(target, root.join(link)).unwrap();
    }
    daemon.ok(&["image", "import", root.to_str().unwrap(), "--name", "base"]);
    let payload = daemon.base.join("payload.txt");
    std::fs::write(&payload, "fetched\n").unwrap();
    let digest: String = {
        use sha2::Digest;
        sha2::Sha256::digest(b"fetched\n")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    let recipe = daemon.base.join("recipe.toml");
    std::fs::write(
        &recipe,
        format!(
            "from = \"base\"\nrun = [\"echo built > /etc/stage\", \"cat /etc/stage /opt/payload.txt > /etc/both\"]\n[[fetch]]\nurl = \"file://{}\"\nsha256 = \"{digest}\"\nto = \"/opt/payload.txt\"\n",
            payload.display()
        ),
    )
    .unwrap();
    let first = daemon.ok(&[
        "image",
        "build",
        "-f",
        recipe.to_str().unwrap(),
        "--name",
        "built",
    ]);
    assert!(!first.contains("cached"), "{first}");
    let read = daemon.job(&["run", "--image", "built", "--", "/bin/cat", "/etc/both"]);
    assert_eq!(out(&read), "built\nfetched\n", "{}", err(&read));
    let second = daemon.ok(&["image", "build", "-f", recipe.to_str().unwrap()]);
    assert_eq!(second.matches("cached").count(), 3, "{second}");
    assert_eq!(
        first.lines().last().unwrap(),
        second.lines().last().unwrap()
    );
    std::fs::write(&payload, "changed\n").unwrap();
    std::fs::write(
        &recipe,
        format!(
            "from = \"base\"\n[[fetch]]\nurl = \"file://{}\"\nsha256 = \"{}\"\nto = \"/opt/other.txt\"\n",
            payload.display(),
            digest
        ),
    )
    .unwrap();
    let mismatch = daemon.job(&["image", "build", "-f", recipe.to_str().unwrap()]);
    assert_eq!(mismatch.status.code(), Some(125));
    assert!(
        err(&mismatch).contains("the recipe says"),
        "{}",
        err(&mismatch)
    );
}

#[test]
fn contract_area_name_action_reaches_the_same_answer() {
    let area = offline(&["queue", "--help"]);
    assert_eq!(area.status.code(), Some(0));
    assert!(out(&area).contains("job queue PATH configure {KEYWORD VALUE ...}"));
    let action = offline(&["help", "queue", "configure"]);
    assert!(out(&action).contains("max-running N|unlimited"));
    let daemon = Daemon::start("grammar");
    daemon.ok(&["queue", "builds", "create"]);
    daemon.ok(&["queue", "builds", "configure", "max-running", "2"]);
    assert_eq!(
        daemon.ok(&["queue", "builds", "show", "--json"]),
        daemon.ok(&["queue", "show", "builds", "--json"])
    );
    let held = daemon.ok(&["job", "create", "held", "queue", "builds", "--", "true"]);
    let held = held.trim();
    let new = daemon.job(&["job", held, "show", "--json"]);
    let earlier = daemon.job(&["show", held, "--json"]);
    assert_eq!(new.status.code(), earlier.status.code());
    assert_eq!(new.stdout, earlier.stdout);
    daemon.ok(&["job", held, "cancel"]);
    assert!(out(&daemon.job(&["show", held])).contains("cancelled"));
    let refused = daemon.job(&["queue", "builds", "fly"]);
    assert_eq!(refused.status.code(), Some(125));
    assert!(err(&refused).starts_with("job: job queue builds does not take fly; it takes "));
}

#[test]
fn contract_completion_follows_area_name_action() {
    let daemon = Daemon::start("complete-grammar");
    daemon.ok(&["queue", "builds", "create"]);
    let bash = |words: &str| complete(BASH, words, &daemon.state);
    assert_eq!(bash("job queue builds dis"), ["disable"]);
    assert_eq!(
        bash("job queue builds disable ''"),
        ["starts", "submissions"]
    );
    assert!(bash("job queue builds configure max").contains(&"max-running".to_owned()));
    assert_eq!(bash("job service sshd res"), ["reset", "restart"]);
    assert_eq!(bash("job queue s"), ["show", "set", "suspend"]);
}

#[test]
fn contract_an_asking_route_needs_force_without_a_terminal() {
    let daemon = Daemon::start("force");
    daemon.ok(&["queue", "spare", "create"]);
    let refused = daemon.job(&["queue", "spare", "delete"]);
    assert_eq!(refused.status.code(), Some(125));
    assert_eq!(
        err(&refused),
        "job: job queue spare delete asks before it acts; add force to act without asking\n"
    );
    assert!(daemon.ok(&["queue"]).contains("spare"));
    daemon.ok(&["queue", "spare", "delete", "force"]);
    assert!(!daemon.ok(&["queue"]).contains("spare"));
}

#[test]
fn a_job_that_restarts_is_started_again_after_it_ended_until_it_ends_too_often() {
    let daemon = Daemon::start("restart");
    let attempts = |id: &str| -> usize {
        json(&daemon.ok(&["attempts", id, "--json"]))["attempts"]
            .as_array()
            .map(Vec::len)
            .unwrap_or_default()
    };
    let ended = |id: &str| {
        let text = out(&daemon.job(&["status", id, "--json"]));
        text.contains("\"Succeeded\"") || text.contains("\"Failed\"")
    };
    let always = daemon.ok(&["submit", "--restart", "always", "--", "true"]);
    let always = always.trim().to_owned();
    let failing = daemon.ok(&["submit", "--restart", "on-failure", "--", "true"]);
    let failing = failing.trim().to_owned();
    let session = daemon.ok(&["submit", "--", "sleep", "2"]);
    let session = session.trim().to_owned();
    let bound = daemon.ok(&[
        "submit",
        "--bound-to",
        &session,
        "--restart",
        "always",
        "--",
        "sleep",
        "60",
    ]);
    let bound = bound.trim().to_owned();
    let refused = daemon.job(&["submit", "--restart", "sometimes", "--", "true"]);
    assert_ne!(refused.status.code(), Some(0));
    assert!(
        err(&refused).contains("always or on-failure"),
        "{}",
        err(&refused)
    );
    let started = Instant::now();
    let deadline = started + Duration::from_secs(90);
    while !(attempts(&always) == 5 && ended(&always)) {
        assert!(Instant::now() < deadline, "{} attempts", attempts(&always));
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        started.elapsed() >= Duration::from_secs(14),
        "five attempts after {:?}: the delays are 1, 2, 4 and 8 s",
        started.elapsed()
    );
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(attempts(&always), 5);
    assert_eq!(attempts(&failing), 1);
    assert_eq!(attempts(&bound), 1);
    let stopped = daemon.ok(&["submit", "--restart", "always", "--", "true"]);
    let stopped = stopped.trim().to_owned();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ended(&stopped) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    daemon.ok(&["cancel", &stopped]);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(attempts(&stopped), 1);
}

#[test]
fn status_of_a_job_between_two_restarts_says_when_it_is_started_again() {
    let daemon = Daemon::start("restart-status");
    let id = daemon.ok(&["submit", "--restart", "always", "--", "true"]);
    let id = id.trim().to_owned();
    let deadline = Instant::now() + Duration::from_secs(30);
    let text = loop {
        let text = out(&daemon.job(&["status", &id]));
        if text.contains("started again") {
            break text;
        }
        assert!(Instant::now() < deadline, "{text}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        text.contains(&format!(
            "[job] job {id} will be started again by its restart rule in "
        )),
        "{text}"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = json(&out(&daemon.job(&["status", &id, "--json"])));
        if let Some(at) = status["restart_at_ms"].as_u64() {
            assert!(at >= status["finished_ms"].as_u64().unwrap_or(u64::MAX));
            break;
        }
        assert!(Instant::now() < deadline, "{status}");
        std::thread::sleep(Duration::from_millis(20));
    }
    daemon.ok(&["cancel", &id]);
}

#[test]
fn a_job_after_started_waits_until_the_other_runs_and_fails_when_that_one_has_ended() {
    let daemon = Daemon::start("after-started");
    let first = daemon.ok(&["create", "--", "sleep", "60"]);
    let first = first.trim().to_owned();
    let second = daemon.ok(&["submit", "--after-started", &first, "--", "true"]);
    let second = second.trim().to_owned();
    std::thread::sleep(Duration::from_secs(2));
    let waiting = daemon.job(&["status", &second]);
    let text = format!("{}{}", out(&waiting), err(&waiting));
    assert!(
        text.contains(&format!("waiting for Job {first} to run")),
        "{text}"
    );
    daemon.ok(&["release", &first]);
    let waited = daemon.job(&["wait", &second, "--timeout", "60s"]);
    assert_eq!(waited.status.code(), Some(0), "{}", err(&waited));
    daemon.ok(&["cancel", &first]);
    let third = daemon.ok(&["submit", "--after-started", &first, "--", "true"]);
    let third = third.trim().to_owned();
    let waited = daemon.job(&["wait", &third, "--timeout", "60s"]);
    assert_ne!(waited.status.code(), Some(0));
    let status = daemon.job(&["status", &third]);
    let text = format!("{}{}", out(&status), err(&status));
    assert!(text.contains("--after-started"), "{text}");
    let refused = daemon.job(&["submit", "--after-started", "x", "--", "true"]);
    assert!(
        err(&refused).contains("--after-started takes"),
        "{}",
        err(&refused)
    );
}
