use std::io::{Read, Write};
mod records;

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

struct Daemon {
    child: Child,
    base: PathBuf,
    state: PathBuf,
}

impl Daemon {
    fn start(name: &str) -> Daemon {
        let base = std::env::temp_dir().join(format!("job-int-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("work")).unwrap();
        std::fs::write(
            base.join("config.toml"),
            "schema_version = 1\nprofile = 'ordinary'\n[service]\nlevel = 'user'\n",
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_job"))
            .arg("daemon")
            .env("JOB_CGROUP_ROOT", base.join("absent-cgroup"))
            .env("JOB_CONFIG", base.join("config.toml"))
            .env("JOB_STATE_DIR", base.join("state"))
            .env("LC_ALL", "C")
            .env_remove("JOB_FAILPOINT")
            .env_remove("JOB_RUNTIME_DIR")
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                std::fs::File::create(base.join("daemon.err")).unwrap(),
            ))
            .spawn()
            .unwrap();
        let mut daemon = Daemon {
            child,
            state: base.join("state"),
            base,
        };
        daemon.ready();
        daemon
    }

    fn ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "daemon exited during startup: {}",
                std::fs::read_to_string(self.base.join("daemon.err")).unwrap_or_default()
            );
            if let Ok(mut stream) = UnixStream::connect(self.state.join("daemon.sock")) {
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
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

    fn job(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_job"))
            .args(args)
            .env("JOB_STATE_DIR", &self.state)
            .env("JOB_CONFIG", self.base.join("config.toml"))
            .env("LC_ALL", "C")
            .env_remove("JOB_FAILPOINT")
            .env_remove("JOB_CLI_COMPAT")
            .env_remove("JOB_RUNTIME_DIR")
            .current_dir(self.base.join("work"))
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.job(args);
        assert!(
            output.status.success(),
            "{args:?}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn refused(&self, args: &[&str]) -> String {
        let output = self.job(args);
        assert!(
            !output.status.success(),
            "{args:?} succeeded: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8(output.stderr).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let text = self.ok(args);
        serde_json::from_str(&text).unwrap_or_else(|error| panic!("{args:?}: {error}: {text}"))
    }

    fn credential_file(&self, name: &str) -> PathBuf {
        self.base.join(name)
    }

    fn create(&self, name: &str) -> PathBuf {
        let file = self.credential_file(&format!("{name}.credential"));
        let uid = unsafe { libc::getuid() }.to_string();
        self.ok(&[
            "integration",
            "create",
            name,
            "--external",
            "--user",
            &uid,
            "--credential-file",
            file.to_str().unwrap(),
        ]);
        file
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn digest_of(file: &PathBuf) -> String {
    let text = std::fs::read_to_string(file).unwrap();
    Sha256::digest(text.trim_end().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn a_service_without_integrations_has_no_registry() {
    let daemon = Daemon::start("none");
    assert!(
        daemon
            .ok(&["integration", "list"])
            .contains("no integration is registered")
    );
    assert!(!daemon.state.join("integrations.json").exists());
}

#[test]
fn the_service_keeps_only_the_digest_of_a_credential_the_command_wrote() {
    let daemon = Daemon::start("credential");
    let file = daemon.create("scan");
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text.trim_end().len(), 64);
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o400
    );
    let registry = std::fs::read_to_string(daemon.state.join("integrations.json")).unwrap();
    assert!(registry.contains(&digest_of(&file)));
    assert!(!registry.contains(text.trim_end()));
    let shown = daemon.json(&["integration", "show", "scan", "--json"]);
    assert_eq!(
        shown["integration"]["credential_sha256_prefix"],
        digest_of(&file)[..8]
    );
    assert_eq!(shown["integration"]["bounded_by_identity"], false);
    let refused = daemon.refused(&[
        "integration",
        "create",
        "other",
        "--external",
        "--user",
        "0",
        "--credential-file",
        file.to_str().unwrap(),
    ]);
    assert!(
        refused.contains("cannot write the credential file"),
        "{refused}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
}

#[test]
fn rotation_replaces_the_file_and_the_digest() {
    let daemon = Daemon::start("rotate");
    let file = daemon.create("scan");
    let before = digest_of(&file);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    daemon.ok(&[
        "integration",
        "credential",
        "scan",
        "--rotate",
        "--credential-file",
        file.to_str().unwrap(),
    ]);
    let after = digest_of(&file);
    assert_ne!(before, after);
    let registry = std::fs::read_to_string(daemon.state.join("integrations.json")).unwrap();
    assert!(registry.contains(&after) && !registry.contains(&before));
}

#[test]
fn a_binding_stores_named_rights_and_refuses_what_it_cannot_grant() {
    let daemon = Daemon::start("bind");
    daemon.create("watch");
    let bound = daemon.json(&[
        "integration",
        "bind",
        "watch",
        "--scope",
        "root",
        "--preset",
        "observer",
        "--json",
    ]);
    assert_eq!(bound["binding"], "watch/1");
    assert_eq!(
        bound["integration"]["bindings"][0]["rights"],
        serde_json::json!(["read:lifecycle", "read:metrics"])
    );
    let unknown = daemon.refused(&[
        "integration",
        "bind",
        "watch",
        "--scope",
        "root",
        "--read",
        "everything",
    ]);
    assert!(
        unknown.contains("there is no right `read:everything`"),
        "{unknown}"
    );
    let later = daemon.refused(&[
        "integration",
        "bind",
        "watch",
        "--scope",
        "root",
        "--read",
        "output",
    ]);
    assert!(later.contains("not available in this version"), "{later}");
    let kind = daemon.refused(&["integration", "bind", "watch", "--scope", "queue:/"]);
    assert!(
        kind.contains("another kind") || kind.contains("at least one right"),
        "{kind}"
    );
    let removal = daemon.refused(&["integration", "remove", "watch"]);
    assert!(removal.contains("still has bindings"), "{removal}");
    daemon.ok(&["integration", "unbind", "watch", "watch/1"]);
    daemon.ok(&["integration", "remove", "watch"]);
    assert!(
        daemon
            .ok(&["integration", "list"])
            .contains("no integration is registered")
    );
}

#[test]
fn a_bound_queue_cannot_be_removed() {
    let daemon = Daemon::start("scope");
    daemon.ok(&["queue", "create", "builds"]);
    daemon.create("watch");
    daemon.ok(&[
        "integration",
        "bind",
        "watch",
        "--scope",
        "queue:builds",
        "--read",
        "lifecycle",
    ]);
    let refused = daemon.refused(&["queue", "remove", "builds"]);
    assert!(
        refused.contains("an integration is bound to this object"),
        "{refused}"
    );
    daemon.ok(&["integration", "unbind", "watch", "1"]);
    daemon.ok(&["queue", "remove", "builds"]);
}

#[test]
fn the_audit_journal_holds_a_digest_prefix_and_never_the_credential() {
    let daemon = Daemon::start("audit");
    let file = daemon.create("scan");
    daemon.ok(&["integration", "disable", "scan"]);
    let credential = std::fs::read_to_string(&file).unwrap();
    let digest = digest_of(&file);
    let journal = daemon.ok(&["audit", "--json"]);
    assert!(journal.contains("integration-create"), "{journal}");
    assert!(journal.contains("integration-disable"), "{journal}");
    assert!(journal.contains(&digest[..8]), "{journal}");
    assert!(!journal.contains(&digest), "{journal}");
    assert!(!journal.contains(credential.trim_end()), "{journal}");
}

fn connect(daemon: &Daemon) -> std::io::BufReader<UnixStream> {
    let stream = UnixStream::connect(daemon.state.join("integrations.sock")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    std::io::BufReader::new(stream)
}

fn greet(
    daemon: &Daemon,
    name: &str,
    credential: &str,
    role: Option<&str>,
) -> (std::io::BufReader<UnixStream>, Value) {
    use std::io::BufRead;
    let mut connection = connect(daemon);
    let mut hello = serde_json::json!({"hello": {"versions": {"min": 1, "max": 1}, "client": "test", "integration": {"name": name, "credential": credential}}});
    if let Some(role) = role {
        hello["hello"]["role"] = serde_json::json!(role);
    }
    writeln!(connection.get_mut(), "{hello}").unwrap();
    let mut line = String::new();
    connection.read_line(&mut line).unwrap();
    (connection, serde_json::from_str(&line).unwrap())
}

#[test]
fn an_integration_is_admitted_only_with_its_user_and_credential() {
    let daemon = Daemon::start("admit");
    assert!(!daemon.state.join("integrations.sock").exists());
    let file = daemon.create("scan");
    daemon.ok(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "root",
        "--preset",
        "observer",
    ]);
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    let (_, refused) = greet(&daemon, "scan", &"0".repeat(64), None);
    assert_eq!(refused["error"]["message"], "not admitted");
    let (_, unknown) = greet(&daemon, "other", &credential, None);
    assert_eq!(unknown["error"]["message"], "not admitted");
    let (mut guard, hello) = greet(&daemon, "scan", &credential, Some("guard"));
    assert_eq!(hello["hello"]["integration"]["name"], "scan");
    assert_eq!(hello["hello"]["role"], "guard");
    assert_eq!(
        hello["hello"]["bindings"][0]["rights"],
        serde_json::json!(["read:lifecycle", "read:metrics"])
    );
    assert_eq!(hello["hello"]["peer"]["uid"], unsafe { libc::getuid() });
    let (_, second) = greet(&daemon, "scan", &credential, Some("guard"));
    assert!(
        second["error"]["message"]
            .as_str()
            .unwrap()
            .contains("holds the role guard"),
        "{second}"
    );
    let (mut reader, plain) = greet(&daemon, "scan", &credential, None);
    assert!(plain["hello"].get("role").is_none(), "{plain}");
    writeln!(reader.get_mut(), "{{\"id\":7,\"op\":\"alive\"}}").unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap(),
        serde_json::json!({"re": 7, "ok": {}})
    );
    assert_eq!(
        daemon.json(&["integration", "show", "scan", "--json"])["integration"]["connected"],
        true
    );
    daemon.ok(&["integration", "disable", "scan"]);
    line.clear();
    let ended = std::io::BufRead::read_line(&mut guard, &mut line);
    assert!(matches!(ended, Ok(0)) || ended.is_err(), "{line}");
    let (_, disabled) = greet(&daemon, "scan", &credential, None);
    assert_eq!(disabled["error"]["message"], "not admitted");
    daemon.ok(&["integration", "unbind", "scan", "scan/1"]);
    daemon.ok(&["integration", "remove", "scan"]);
    assert!(!daemon.state.join("integrations.sock").exists());
}

#[test]
fn a_quiet_connection_receives_heartbeats() {
    use std::io::BufRead;
    let daemon = Daemon::start("heartbeat");
    let file = daemon.create("watch");
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    let (mut connection, hello) = greet(&daemon, "watch", &credential, None);
    assert_eq!(hello["hello"]["limits"]["heartbeat_ms"], 5000);
    let mut line = String::new();
    connection.read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["push"],
        "heartbeat"
    );
}

fn ask(connection: &mut std::io::BufReader<UnixStream>, request: Value) -> Value {
    use std::io::BufRead;
    writeln!(connection.get_mut(), "{request}").unwrap();
    loop {
        let mut line = String::new();
        connection.read_line(&mut line).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        if value.get("push").is_none() {
            return value;
        }
    }
}

#[test]
fn reading_is_bounded_by_scope_and_rights() {
    let daemon = Daemon::start("read");
    daemon.ok(&["queue", "create", "builds"]);
    daemon.ok(&["queue", "create", "other"]);
    let inside = daemon
        .ok(&["create", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let outside = daemon
        .ok(&["create", "-q", "other", "--", "secret-command"])
        .trim()
        .to_owned();
    let file = daemon.create("watch");
    daemon.ok(&[
        "integration",
        "bind",
        "watch",
        "--scope",
        "queue:builds",
        "--read",
        "lifecycle",
    ]);
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    let (mut connection, _) = greet(&daemon, "watch", &credential, None);
    let listed = ask(&mut connection, serde_json::json!({"id": 1, "op": "jobs"}));
    let rows = listed["ok"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{listed}");
    assert_eq!(rows[0]["id"].to_string(), inside);
    assert!(rows[0].get("argv").is_none(), "{listed}");
    assert!(!listed.to_string().contains("secret-command"), "{listed}");
    let hidden = ask(
        &mut connection,
        serde_json::json!({"id": 2, "op": "job", "args": {"id": outside.parse::<u64>().unwrap()}}),
    );
    assert_eq!(hidden["ok"], serde_json::json!({"missing": "job"}));
    let shown = ask(
        &mut connection,
        serde_json::json!({"id": 3, "op": "job", "args": {"id": inside.parse::<u64>().unwrap()}}),
    );
    assert_eq!(shown["ok"]["row"]["state"], "held", "{shown}");
    assert!(shown["ok"].get("job").is_none(), "{shown}");
    let probing = ask(
        &mut connection,
        serde_json::json!({"id": 4, "op": "jobs", "args": {"filter": {"text": "secret"}}}),
    );
    assert!(
        probing["error"]["message"]
            .as_str()
            .unwrap()
            .contains("read:spec"),
        "{probing}"
    );
    let elsewhere = ask(
        &mut connection,
        serde_json::json!({"id": 5, "op": "jobs", "args": {"filter": {"subtree": "other"}}}),
    );
    assert!(
        elsewhere["error"]["message"]
            .as_str()
            .unwrap()
            .contains("outside the scope"),
        "{elsewhere}"
    );
    let tree = ask(&mut connection, serde_json::json!({"id": 6, "op": "tree"}));
    let paths: Vec<&str> = tree["ok"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|node| node["path"].as_str())
        .collect();
    assert_eq!(paths, vec!["builds"], "{tree}");
    let processes = ask(
        &mut connection,
        serde_json::json!({"id": 7, "op": "processes", "args": {"id": inside.parse::<u64>().unwrap()}}),
    );
    assert!(
        processes["error"]["message"]
            .as_str()
            .unwrap()
            .contains("read:processes"),
        "{processes}"
    );
    daemon.ok(&[
        "integration",
        "bind",
        "watch",
        "--scope",
        "queue:builds",
        "--read",
        "spec",
    ]);
    let full = ask(
        &mut connection,
        serde_json::json!({"id": 8, "op": "job", "args": {"id": inside.parse::<u64>().unwrap()}}),
    );
    assert_eq!(
        full["ok"]["row"]["argv"],
        serde_json::json!(["true"]),
        "{full}"
    );
}

#[test]
fn a_subscription_sees_only_its_scope() {
    use std::io::BufRead;
    let daemon = Daemon::start("subscribe");
    daemon.ok(&["queue", "create", "builds"]);
    daemon.ok(&["queue", "create", "other"]);
    let file = daemon.create("watch");
    daemon.ok(&[
        "integration",
        "bind",
        "watch",
        "--scope",
        "queue:builds",
        "--read",
        "lifecycle",
    ]);
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    let (mut connection, _) = greet(&daemon, "watch", &credential, None);
    let snapshot = ask(
        &mut connection,
        serde_json::json!({"id": 1, "op": "subscribe"}),
    );
    let nodes = snapshot["ok"]["snapshot"]["tree"]["nodes"]
        .as_array()
        .unwrap();
    assert_eq!(nodes.len(), 1, "{snapshot}");
    assert!(
        snapshot["ok"]["snapshot"].get("totals").is_none(),
        "{snapshot}"
    );
    daemon.ok(&["create", "-q", "other", "--", "secret-command"]);
    let inside = daemon
        .ok(&["create", "-q", "builds", "--", "true"])
        .trim()
        .parse::<u64>()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(Instant::now() < deadline, "no change for the Job in scope");
        let mut line = String::new();
        connection.read_line(&mut line).unwrap();
        assert!(!line.contains("secret-command"), "{line}");
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["push"] == "job" {
            assert_eq!(value["row"]["id"], inside, "{line}");
            assert!(value["row"].get("argv").is_none(), "{line}");
            break;
        }
    }
}

#[test]
fn the_host_report_names_each_integration_and_its_connection() {
    let daemon = Daemon::start("host");
    assert!(!daemon.ok(&["host"]).contains("integrations:"));
    let file = daemon.create("watch");
    assert!(
        daemon
            .ok(&["host"])
            .contains("integrations: 1 registered, 0 connected")
    );
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    let (_connection, _) = greet(&daemon, "watch", &credential, None);
    let host = daemon.ok(&["host"]);
    assert!(
        host.contains("integrations: 1 registered, 1 connected"),
        "{host}"
    );
    assert!(host.contains("watch  external"), "{host}");
}

#[test]
fn the_doctor_checks_what_integrations_need_only_when_one_is_registered() {
    let daemon = Daemon::start("doctor");
    let before = daemon.job(&["doctor"]);
    assert!(!String::from_utf8_lossy(&before.stdout).contains("SO_PEERPIDFD"));
    daemon.create("watch");
    let after = daemon.job(&["doctor"]);
    let text = String::from_utf8_lossy(&after.stdout);
    assert!(text.contains("SO_PEERPIDFD"), "{text}");
}

fn status(daemon: &Daemon, id: &str) -> Value {
    let output = daemon.job(&["status", id, "--json"]);
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stderr)))
}

fn until(daemon: &Daemon, id: &str, wanted: &[&str]) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let found = status(daemon, id);
        let state = found["state"].as_str().unwrap_or("").to_lowercase();
        if wanted.iter().any(|wanted| state == *wanted) {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "Job {id} never reached {wanted:?}: {found}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn guard_request(connection: &mut std::io::BufReader<UnixStream>, job: &str) -> Value {
    use std::io::BufRead;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(Instant::now() < deadline, "no guard request for Job {job}");
        let mut line = String::new();
        connection.read_line(&mut line).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["push"] == "guard_request" && value["job"] == job.parse::<u64>().unwrap() {
            return value;
        }
    }
}

fn guarded(name: &str, rule: &str, timeout: &str) -> (Daemon, String) {
    let daemon = Daemon::start(name);
    daemon.ok(&["queue", "create", "builds"]);
    let file = daemon.create("scan");
    daemon.ok(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "queue:builds",
        "--read",
        "lifecycle,spec",
        "--guard",
        "pre-start",
        "--timeout",
        timeout,
        "--on-failure",
        rule,
    ]);
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    (daemon, credential)
}

#[test]
fn a_guard_binding_names_its_timeout_and_failure_rule() {
    let daemon = Daemon::start("guard-bind");
    daemon.create("scan");
    let missing = daemon.refused(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "root",
        "--guard",
        "pre-start",
    ]);
    assert!(missing.contains("there is no default"), "{missing}");
    let short = daemon.refused(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "root",
        "--guard",
        "pre-start",
        "--timeout",
        "500ms",
        "--on-failure",
        "hold",
    ]);
    assert!(short.contains("between 1 second and 1 hour"), "{short}");
    let bound = daemon.json(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "root",
        "--guard",
        "pre-start",
        "--timeout",
        "30s",
        "--on-failure",
        "refuse",
        "--json",
    ]);
    assert_eq!(
        bound["integration"]["bindings"][0]["guard"]["on_failure"], "refuse",
        "{bound}"
    );
    assert_eq!(
        bound["integration"]["bindings"][0]["guard"]["outstanding"], 16,
        "{bound}"
    );
}

#[test]
fn a_job_starts_only_after_its_guard_allowed_it() {
    let (daemon, credential) = guarded("guard-allow", "hold", "30s");
    let (mut guard, _) = greet(&daemon, "scan", &credential, Some("guard"));
    let id = daemon
        .ok(&["submit", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let request = guard_request(&mut guard, &id);
    assert_eq!(
        request["spec"]["argv"],
        serde_json::json!(["true"]),
        "{request}"
    );
    let waiting = status(&daemon, &id);
    assert_eq!(waiting["state"], "Queued", "{waiting}");
    let answer = ask(
        &mut guard,
        serde_json::json!({"id": 1, "op": "decide", "args": {"request": request["request"], "answer": "allow"}}),
    );
    assert_eq!(answer["ok"]["outcome"], "accepted", "{answer}");
    until(&daemon, &id, &["succeeded"]);
    let stale = ask(
        &mut guard,
        serde_json::json!({"id": 2, "op": "decide", "args": {"request": request["request"], "answer": "allow"}}),
    );
    assert_eq!(stale["ok"]["outcome"], "stale", "{stale}");
}

#[test]
fn a_refusal_ends_the_job_unstarted_with_the_finding() {
    let (daemon, credential) = guarded("guard-refuse", "hold", "30s");
    let (mut guard, _) = greet(&daemon, "scan", &credential, Some("guard"));
    let id = daemon
        .ok(&["submit", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let request = guard_request(&mut guard, &id);
    let answer = ask(
        &mut guard,
        serde_json::json!({"id": 1, "op": "decide", "args": {
        "request": request["request"], "answer": "deny", "on_deny": "refuse",
        "finding": {"summary": "input matched rule EICAR_Test_File", "evidence": "scan:7f3a"}}}),
    );
    assert_eq!(answer["ok"]["outcome"], "accepted", "{answer}");
    let ended = until(&daemon, &id, &["failed"]);
    assert_eq!(ended["stop"]["kind"], "GuardRefused", "{ended}");
    assert!(
        ended["stop"]["line"]
            .as_str()
            .unwrap()
            .contains("EICAR_Test_File"),
        "{ended}"
    );
    assert!(ended["started_ms"].is_null(), "{ended}");
    let journal = daemon.ok(&["audit", "--json"]);
    assert!(journal.contains("guard-decision"), "{journal}");
}

#[test]
fn a_hold_keeps_the_job_waiting_until_the_guard_allows_it() {
    let (daemon, credential) = guarded("guard-hold", "hold", "30s");
    let (mut guard, _) = greet(&daemon, "scan", &credential, Some("guard"));
    let id = daemon
        .ok(&["submit", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let request = guard_request(&mut guard, &id);
    ask(
        &mut guard,
        serde_json::json!({"id": 1, "op": "decide", "args": {"request": request["request"], "answer": "deny", "on_deny": "hold"}}),
    );
    std::thread::sleep(Duration::from_millis(500));
    let held = status(&daemon, &id);
    assert_eq!(held["state"], "Queued", "{held}");
    assert!(held.to_string().contains("held by guard scan/1"), "{held}");
    ask(
        &mut guard,
        serde_json::json!({"id": 2, "op": "decide", "args": {"request": request["request"], "answer": "allow"}}),
    );
    until(&daemon, &id, &["succeeded"]);
}

#[test]
fn silence_applies_the_failure_rule_of_the_binding() {
    let (refusing, _) = guarded("guard-silent-refuse", "refuse", "1s");
    let id = refusing
        .ok(&["submit", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let ended = until(&refusing, &id, &["failed"]);
    assert_eq!(ended["stop"]["kind"], "GuardUnavailable", "{ended}");
    let (degraded, _) = guarded("guard-silent-degraded", "allow-degraded", "1s");
    let id = degraded
        .ok(&["submit", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let done = until(&degraded, &id, &["succeeded"]);
    assert!(done.to_string().contains("degraded"), "{done}");
}

#[test]
fn a_person_overrides_one_guard_hold_and_the_guard_answer_becomes_stale() {
    let (daemon, credential) = guarded("guard-override", "hold", "30s");
    let (mut guard, _) = greet(&daemon, "scan", &credential, Some("guard"));
    let id = daemon
        .ok(&["submit", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let request = guard_request(&mut guard, &id);
    ask(
        &mut guard,
        serde_json::json!({"id": 1, "op": "decide", "args": {"request": request["request"], "answer": "deny", "on_deny": "hold"}}),
    );
    let wrong = daemon.refused(&["release", "--guard", "other", &id]);
    assert!(wrong.contains("holds no attempt"), "{wrong}");
    daemon.ok(&["release", "--guard", "scan", &id]);
    until(&daemon, &id, &["succeeded"]);
    let late = ask(
        &mut guard,
        serde_json::json!({"id": 2, "op": "decide", "args": {"request": request["request"], "answer": "deny", "on_deny": "refuse"}}),
    );
    assert_eq!(late["ok"]["outcome"], "stale", "{late}");
    let journal = daemon.ok(&["audit", "--json"]);
    assert!(journal.contains("guard-override"), "{journal}");
}

fn guarded_with(name: &str, rule: &str, timeout: &str, outstanding: &str) -> (Daemon, String) {
    let daemon = Daemon::start(name);
    daemon.ok(&["queue", "create", "builds"]);
    let file = daemon.create("scan");
    daemon.ok(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "queue:builds",
        "--read",
        "lifecycle",
        "--guard",
        "pre-start",
        "--timeout",
        timeout,
        "--on-failure",
        rule,
        "--outstanding",
        outstanding,
    ]);
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    (daemon, credential)
}

fn submit(daemon: &Daemon) -> String {
    daemon
        .ok(&["submit", "-q", "builds", "--", "true"])
        .trim()
        .to_owned()
}

#[test]
fn requests_beyond_the_bound_wait_unasked_and_their_deadline_runs_from_the_ask() {
    let (daemon, credential) = guarded_with("guard-bound", "refuse", "30s", "1");
    let (mut guard, _) = greet(&daemon, "scan", &credential, Some("guard"));
    let first = submit(&daemon);
    let second = submit(&daemon);
    let asked = guard_request(&mut guard, &first);
    let waiting = status(&daemon, &second);
    assert!(waiting.to_string().contains("not yet asked"), "{waiting}");
    std::thread::sleep(Duration::from_millis(2500));
    ask(
        &mut guard,
        serde_json::json!({"id": 1, "op": "decide", "args": {"request": asked["request"], "answer": "allow"}}),
    );
    until(&daemon, &first, &["succeeded"]);
    let next = guard_request(&mut guard, &second);
    let given = next["deadline_ms"].as_u64().unwrap() - next["asked_ms"].as_u64().unwrap();
    assert_eq!(given, 30_000, "{next}");
    let answer = ask(
        &mut guard,
        serde_json::json!({"id": 2, "op": "decide", "args": {"request": next["request"], "answer": "allow"}}),
    );
    assert_eq!(answer["ok"]["outcome"], "accepted", "{answer}");
    until(&daemon, &second, &["succeeded"]);
}

#[test]
fn a_held_request_leaves_the_bound_to_the_next_one() {
    let (daemon, credential) = guarded_with("guard-held-bound", "hold", "30s", "1");
    let (mut guard, _) = greet(&daemon, "scan", &credential, Some("guard"));
    let first = submit(&daemon);
    let second = submit(&daemon);
    let asked = guard_request(&mut guard, &first);
    ask(
        &mut guard,
        serde_json::json!({"id": 1, "op": "decide", "args": {"request": asked["request"], "answer": "deny", "on_deny": "hold"}}),
    );
    let next = guard_request(&mut guard, &second);
    ask(
        &mut guard,
        serde_json::json!({"id": 2, "op": "decide", "args": {"request": next["request"], "answer": "allow"}}),
    );
    until(&daemon, &second, &["succeeded"]);
    let held = status(&daemon, &first);
    assert_eq!(held["state"], "Queued", "{held}");
}

#[test]
fn a_guard_cannot_decide_a_request_of_another_integration() {
    let (daemon, credential) = guarded_with("guard-foreign", "hold", "30s", "16");
    let other_file = daemon.create("other");
    daemon.ok(&[
        "integration",
        "bind",
        "other",
        "--scope",
        "queue:builds",
        "--guard",
        "pre-start",
        "--timeout",
        "30s",
        "--on-failure",
        "hold",
    ]);
    let other_credential = std::fs::read_to_string(&other_file)
        .unwrap()
        .trim_end()
        .to_owned();
    let (mut guard, _) = greet(&daemon, "scan", &credential, Some("guard"));
    let (mut other, _) = greet(&daemon, "other", &other_credential, Some("guard"));
    let id = submit(&daemon);
    let asked = guard_request(&mut guard, &id);
    let foreign = ask(
        &mut other,
        serde_json::json!({"id": 1, "op": "decide", "args": {"request": asked["request"], "answer": "allow"}}),
    );
    assert_eq!(foreign["ok"]["outcome"], "stale", "{foreign}");
    let waiting = status(&daemon, &id);
    assert_eq!(waiting["state"], "Queued", "{waiting}");
}

#[test]
fn an_override_names_the_binding_when_several_hold() {
    let (daemon, credential) = guarded_with("guard-two-holds", "hold", "30s", "16");
    daemon.ok(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "root",
        "--guard",
        "pre-start",
        "--timeout",
        "30s",
        "--on-failure",
        "hold",
    ]);
    let (mut guard, _) = greet(&daemon, "scan", &credential, Some("guard"));
    let id = submit(&daemon);
    let one = guard_request(&mut guard, &id);
    let two = guard_request(&mut guard, &id);
    for (number, request) in [(1, &one), (2, &two)] {
        ask(
            &mut guard,
            serde_json::json!({"id": number, "op": "decide", "args": {"request": request["request"], "answer": "deny", "on_deny": "hold"}}),
        );
    }
    let ambiguous = daemon.refused(&["release", "--guard", "scan", &id]);
    assert!(ambiguous.contains("several bindings"), "{ambiguous}");
    daemon.ok(&["release", "--guard", "scan/1", &id]);
    daemon.ok(&["release", "--guard", "scan/2", &id]);
    until(&daemon, &id, &["succeeded"]);
}

#[test]
fn rotation_and_disabling_close_live_connections() {
    use std::io::BufRead;
    let daemon = Daemon::start("guard-rotate-live");
    daemon.ok(&["queue", "create", "builds"]);
    let file = daemon.create("scan");
    daemon.ok(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "queue:builds",
        "--read",
        "lifecycle",
    ]);
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    let closed = |connection: &mut std::io::BufReader<UnixStream>| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let mut line = String::new();
            match connection.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => assert!(Instant::now() < deadline, "still open: {line}"),
            }
        }
    };
    let (mut first, _) = greet(&daemon, "scan", &credential, None);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    daemon.ok(&[
        "integration",
        "credential",
        "scan",
        "--rotate",
        "--credential-file",
        file.to_str().unwrap(),
    ]);
    closed(&mut first);
    let rotated = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    let (mut second, hello) = greet(&daemon, "scan", &rotated, None);
    assert!(hello.get("hello").is_some(), "{hello}");
    daemon.ok(&["integration", "disable", "scan"]);
    closed(&mut second);
}

#[test]
fn an_overlong_request_line_ends_the_connection() {
    use std::io::BufRead;
    let (daemon, credential) = guarded_with("guard-long-line", "hold", "30s", "16");
    let (mut connection, _) = greet(&daemon, "scan", &credential, None);
    let long = vec![b'a'; 4_194_305];
    let _ = connection.get_mut().write_all(&long);
    let mut line = String::new();
    connection.read_line(&mut line).unwrap();
    assert!(line.contains("line_bytes_in"), "{line}");
}

#[test]
fn a_node_counts_nothing_set_outside_the_scope() {
    let daemon = Daemon::start("tree-scope");
    daemon.ok(&[
        "group",
        "create",
        "dev",
        "--max-running",
        "5",
        "--mem",
        "1G",
    ]);
    daemon.ok(&["queue", "create", "dev/a", "--max-running", "2"]);
    daemon.ok(&["queue", "create", "dev/b"]);
    daemon.ok(&["create", "-q", "dev/b", "--", "true"]);
    let file = daemon.create("watch");
    daemon.ok(&[
        "integration",
        "bind",
        "watch",
        "--scope",
        "queue:dev/a",
        "--read",
        "lifecycle",
    ]);
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    let (mut connection, _) = greet(&daemon, "watch", &credential, None);
    let tree = ask(&mut connection, serde_json::json!({"id": 1, "op": "tree"}));
    let nodes = tree["ok"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1, "{tree}");
    let limits = nodes[0]["use"]["running"]["limits"].as_array().unwrap();
    let own = limits.iter().find(|limit| limit["limit"] == 2).unwrap();
    let group = limits.iter().find(|limit| limit["limit"] == 5).unwrap();
    assert!(own.get("count").is_some(), "{tree}");
    assert!(group.get("count").is_none(), "{tree}");
    for budget in nodes[0]["use"]["budgets"].as_array().unwrap() {
        assert!(budget.get("reserved").is_none(), "{tree}");
    }
    let listed = ask(&mut connection, serde_json::json!({"id": 2, "op": "jobs"}));
    assert!(
        listed["ok"]["matching"].get("ended_not_searched").is_none(),
        "{listed}"
    );
    assert!(listed["ok"].get("reading").is_none(), "{listed}");
}

fn reading_files(name: &str, rights: &str) -> (Daemon, String, String) {
    let daemon = Daemon::start(name);
    daemon.ok(&["queue", "create", "builds"]);
    let work = daemon.base.join("work");
    std::fs::write(work.join("input.txt"), b"hello").unwrap();
    std::fs::create_dir_all(work.join("sub/deeper")).unwrap();
    std::fs::write(work.join("sub/deeper/x.bin"), b"xyz").unwrap();
    std::os::unix::fs::symlink(work.join("input.txt"), work.join("link")).unwrap();
    std::fs::write(daemon.base.join("outside.txt"), b"secret").unwrap();
    let id = daemon
        .ok(&["create", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let file = daemon.create("scan");
    daemon.ok(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "queue:builds",
        "--read",
        rights,
    ]);
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    (daemon, credential, id)
}

fn ask_for_descriptor(
    connection: &mut std::io::BufReader<UnixStream>,
    request: Value,
) -> (Value, Option<std::fs::File>) {
    use std::os::fd::{AsRawFd, FromRawFd};
    writeln!(connection.get_mut(), "{request}").unwrap();
    let stream = connection.get_ref();
    let mut line = Vec::new();
    let mut descriptor = None;
    while !line.ends_with(b"\n") {
        let mut buffer = [0u8; 65536];
        let mut iov = libc::iovec {
            iov_base: buffer.as_mut_ptr().cast(),
            iov_len: buffer.len(),
        };
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
        let mut control = vec![0u8; space];
        let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
        header.msg_iov = &mut iov;
        header.msg_iovlen = 1;
        header.msg_control = control.as_mut_ptr().cast();
        header.msg_controllen = space as _;
        let read =
            unsafe { libc::recvmsg(stream.as_raw_fd(), &mut header, libc::MSG_CMSG_CLOEXEC) };
        assert!(read > 0, "the connection ended");
        unsafe {
            let first = libc::CMSG_FIRSTHDR(&header);
            if !first.is_null() && (*first).cmsg_type == libc::SCM_RIGHTS {
                let fd = std::ptr::read_unaligned(libc::CMSG_DATA(first).cast::<libc::c_int>());
                descriptor = Some(std::fs::File::from_raw_fd(fd));
            }
        }
        line.extend_from_slice(&buffer[..read as usize]);
    }
    (serde_json::from_slice(&line).unwrap(), descriptor)
}

#[test]
fn a_file_beneath_the_working_directory_is_lent_as_a_descriptor_and_journalled() {
    let (daemon, credential, id) = reading_files("open-file", "lifecycle,files");
    let (mut connection, _) = greet(&daemon, "scan", &credential, None);
    let job: u64 = id.parse().unwrap();
    let (answer, file) = ask_for_descriptor(
        &mut connection,
        serde_json::json!({"id": 1, "op": "open", "args": {"job": job, "path": "input.txt"}}),
    );
    assert_eq!(answer["ok"]["size"], 5, "{answer}");
    let mut text = String::new();
    file.expect("a descriptor")
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "hello");
    let journal = daemon.ok(&["audit", "--json"]);
    assert!(journal.contains("integration-open"), "{journal}");
}

#[test]
fn open_refuses_parents_links_absolute_paths_and_missing_rights() {
    let (daemon, credential, id) = reading_files("open-refused", "lifecycle,files");
    let (mut connection, _) = greet(&daemon, "scan", &credential, None);
    let job: u64 = id.parse().unwrap();
    for (number, path) in [
        (1, "../outside.txt"),
        (2, "link"),
        (3, "/etc/hostname"),
        (4, "sub"),
    ] {
        let (answer, file) = ask_for_descriptor(
            &mut connection,
            serde_json::json!({"id": number, "op": "open", "args": {"job": job, "path": path}}),
        );
        assert!(answer.get("error").is_some(), "{path}: {answer}");
        assert!(file.is_none(), "{path}");
    }
    let (daemon, credential, id) = reading_files("open-unread", "lifecycle");
    let (mut connection, _) = greet(&daemon, "scan", &credential, None);
    let (answer, file) = ask_for_descriptor(
        &mut connection,
        serde_json::json!({"id": 1, "op": "open", "args": {"job": id.parse::<u64>().unwrap(), "path": "input.txt"}}),
    );
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains("read:files"),
        "{answer}"
    );
    assert!(file.is_none());
}

#[test]
fn the_program_is_opened_as_the_start_would_find_it() {
    let (daemon, credential, id) = reading_files("open-program", "lifecycle,files");
    let (mut connection, _) = greet(&daemon, "scan", &credential, None);
    let (answer, file) = ask_for_descriptor(
        &mut connection,
        serde_json::json!({"id": 1, "op": "open", "args": {"job": id.parse::<u64>().unwrap(), "program": true}}),
    );
    let path = answer["ok"]["path"].as_str().unwrap_or("");
    assert!(path.ends_with("/true"), "{answer}");
    assert!(file.is_some());
}

#[test]
fn a_listing_names_files_beneath_the_working_directory_and_follows_no_link() {
    let (daemon, credential, id) = reading_files("files-list", "lifecycle,files");
    let (mut connection, _) = greet(&daemon, "scan", &credential, None);
    let listed = ask(
        &mut connection,
        serde_json::json!({"id": 1, "op": "files", "args": {"job": id.parse::<u64>().unwrap()}}),
    );
    let entries = listed["ok"]["entries"].as_array().unwrap();
    let kind = |path: &str| {
        entries
            .iter()
            .find(|entry| entry["path"] == path)
            .map(|entry| entry["type"].as_str().unwrap().to_owned())
    };
    assert_eq!(kind("input.txt").as_deref(), Some("file"), "{listed}");
    assert_eq!(
        kind("sub/deeper/x.bin").as_deref(),
        Some("file"),
        "{listed}"
    );
    assert_eq!(kind("link").as_deref(), Some("link"), "{listed}");
    assert!(!listed.to_string().contains("outside.txt"), "{listed}");
    let bounded = ask(
        &mut connection,
        serde_json::json!({"id": 2, "op": "files", "args": {"job": id.parse::<u64>().unwrap(), "limit": 1}}),
    );
    assert_eq!(bounded["ok"]["truncated"], true, "{bounded}");
}

#[test]
fn the_environment_needs_its_own_right() {
    let (daemon, credential, id) = reading_files("environment", "lifecycle,environment");
    let (mut connection, _) = greet(&daemon, "scan", &credential, None);
    let saved = ask(
        &mut connection,
        serde_json::json!({"id": 1, "op": "environment", "args": {"job": id.parse::<u64>().unwrap()}}),
    );
    assert!(saved["ok"]["variables"].is_array(), "{saved}");
    let (daemon, credential, id) = reading_files("environment-refused", "lifecycle");
    let (mut connection, _) = greet(&daemon, "scan", &credential, None);
    let refused = ask(
        &mut connection,
        serde_json::json!({"id": 1, "op": "environment", "args": {"job": id.parse::<u64>().unwrap()}}),
    );
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("read:environment"),
        "{refused}"
    );
}

fn acting(name: &str, act: &str) -> (Daemon, std::io::BufReader<UnixStream>) {
    let daemon = Daemon::start(name);
    daemon.ok(&["queue", "create", "builds"]);
    let file = daemon.create("scan");
    daemon.ok(&[
        "integration",
        "bind",
        "scan",
        "--scope",
        "queue:builds",
        "--read",
        "lifecycle",
        "--act",
        act,
    ]);
    let credential = std::fs::read_to_string(&file)
        .unwrap()
        .trim_end()
        .to_owned();
    let (connection, _) = greet(&daemon, "scan", &credential, None);
    (daemon, connection)
}

fn act(connection: &mut std::io::BufReader<UnixStream>, number: u64, args: Value) -> Value {
    let answer = ask(
        connection,
        serde_json::json!({"id": number, "op": "act", "args": args}),
    );
    answer["ok"].clone()
}

#[test]
fn an_integration_hold_keeps_a_job_waiting_past_a_plain_release() {
    let (daemon, mut connection) = acting("act-hold", "hold,report");
    let id = daemon
        .ok(&["create", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let job: u64 = id.parse().unwrap();
    let held = act(
        &mut connection,
        1,
        serde_json::json!({"request": "h1", "action": "hold", "job": job, "attempt": 1,
                           "finding": {"summary": "input matched rule X", "evidence": "scan:1"}}),
    );
    assert_eq!(held["outcome"], "accepted", "{held}");
    daemon.ok(&["release", &id]);
    std::thread::sleep(Duration::from_millis(500));
    let waiting = status(&daemon, &id);
    assert_eq!(waiting["state"], "Queued", "{waiting}");
    assert!(
        waiting
            .to_string()
            .contains("held by integration scan/1: input matched rule X"),
        "{waiting}"
    );
    daemon.ok(&["release", "--guard", "scan", &id]);
    until(&daemon, &id, &["succeeded"]);
    let journal = daemon.ok(&["audit", "--json"]);
    assert!(journal.contains("integration-action"), "{journal}");
}

#[test]
fn an_action_names_its_attempt_and_a_repeated_request_acts_once() {
    let (daemon, mut connection) = acting("act-attempt", "hold,report");
    let id = daemon
        .ok(&["create", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let job: u64 = id.parse().unwrap();
    let stale = act(
        &mut connection,
        1,
        serde_json::json!({"request": "s1", "action": "hold", "job": job, "attempt": 2}),
    );
    assert_eq!(stale["reason"], "stale_attempt", "{stale}");
    let first = act(
        &mut connection,
        2,
        serde_json::json!({"request": "r1", "action": "report", "job": job, "attempt": 1, "text": "looked at it"}),
    );
    let again = act(
        &mut connection,
        3,
        serde_json::json!({"request": "r1", "action": "report", "job": job, "attempt": 1, "text": "looked at it"}),
    );
    assert_eq!(first, again);
    let record = String::from_utf8(records::bytes(&daemon.state, &id).unwrap()).unwrap();
    assert_eq!(record.matches("looked at it").count(), 1, "{record}");
    let shown = status(&daemon, &id);
    assert_eq!(shown["state"], "Held", "{shown}");
}

#[test]
fn an_action_the_binding_does_not_grant_or_job_does_not_carry_out_is_refused() {
    let (daemon, mut connection) = acting("act-refused", "report");
    let id = daemon
        .ok(&["create", "-q", "builds", "--", "true"])
        .trim()
        .to_owned();
    let job: u64 = id.parse().unwrap();
    let cancel = act(
        &mut connection,
        1,
        serde_json::json!({"request": "c1", "action": "cancel", "job": job, "attempt": 1}),
    );
    assert_eq!(cancel["reason"], "not_granted", "{cancel}");
    let network = act(
        &mut connection,
        2,
        serde_json::json!({"request": "n1", "action": "network-off", "job": job, "attempt": 1}),
    );
    assert_eq!(network["reason"], "unsupported", "{network}");
    let hold = act(
        &mut connection,
        3,
        serde_json::json!({"request": "h1", "action": "hold", "job": job, "attempt": 1}),
    );
    assert_eq!(hold["reason"], "not_granted", "{hold}");
}

#[test]
fn a_running_attempt_is_cancelled_through_the_command_path() {
    let (daemon, mut connection) = acting("act-cancel", "cancel");
    let id = daemon
        .ok(&["submit", "-q", "builds", "--", "sleep", "30"])
        .trim()
        .to_owned();
    let job: u64 = id.parse().unwrap();
    until(&daemon, &id, &["running"]);
    let cancelled = act(
        &mut connection,
        1,
        serde_json::json!({"request": "c1", "action": "cancel", "job": job, "attempt": 1}),
    );
    assert_eq!(cancelled["outcome"], "accepted", "{cancelled}");
    until(&daemon, &id, &["cancelled", "failed"]);
}
