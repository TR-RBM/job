#![expect(
    clippy::unwrap_used,
    reason = "a test or a benchmark ends at the first result it does not expect"
)]
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Daemon {
    child: Child,
    base: std::path::PathBuf,
}

impl Daemon {
    fn start(name: &str) -> Daemon {
        let base = std::env::temp_dir().join(format!("job-mcp-{}-{name}", std::process::id()));
        std::fs::create_dir_all(base.join("work")).unwrap();
        std::fs::write(
            base.join("config.toml"),
            "schema_version = 1\nprofile = 'ordinary'\n",
        )
        .unwrap();
        let child = Daemon::command(&base)
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Daemon { child, base };
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            assert!(Instant::now() < deadline, "daemon did not become ready");
            if let Ok(mut stream) = UnixStream::connect(daemon.base.join("state/daemon.sock")) {
                let mut response = String::new();
                if writeln!(stream, "\"Ping\"").is_ok()
                    && stream.read_to_string(&mut response).is_ok()
                    && response.contains("Pong")
                {
                    return daemon;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn command(base: &std::path::Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_job"));
        command
            .env("JOB_CGROUP_ROOT", base.join("absent-cgroup"))
            .env("JOB_CONFIG", base.join("config.toml"))
            .env("JOB_STATE_DIR", base.join("state"))
            .env("LC_ALL", "C")
            .env_remove("LANG")
            .env_remove("LC_MESSAGES")
            .env_remove("JOB_CLI_COMPAT")
            .current_dir(base.join("work"));
        command
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[test]
fn mcp_lists_reading_routes_as_tools_and_answers_a_call() {
    let daemon = Daemon::start("tools");
    let held = Daemon::command(&daemon.base)
        .args(["create", "--", "true"])
        .output()
        .unwrap();
    let held = String::from_utf8_lossy(&held.stdout).trim().to_owned();
    let mut server = Daemon::command(&daemon.base)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut ask = |id: u64, method: &str, params: Value| -> Value {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], id, "{answer}");
        answer
    };
    let started = ask(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
    );
    assert_eq!(
        started["result"]["protocolVersion"], "2025-06-18",
        "{started}"
    );
    let listed = ask(2, "tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(
        names.contains(&"job_list") && names.contains(&"queue_show"),
        "{names:?}"
    );
    assert!(
        !names.contains(&"job_cancel") && !names.contains(&"job_run"),
        "{names:?}"
    );
    assert!(
        tools
            .iter()
            .filter(|tool| tool["name"] != "run")
            .all(|tool| tool["annotations"]["readOnlyHint"] == true)
    );
    let shown = ask(
        3,
        "tools/call",
        json!({"name": "job_list", "arguments": {}}),
    );
    assert_eq!(shown["result"]["isError"], false, "{shown}");
    assert_eq!(
        shown["result"]["structuredContent"]["exit_status"], 0,
        "{shown}"
    );
    assert!(
        shown["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("held") && text.contains(&held)),
        "{shown}"
    );
    let missing = ask(
        4,
        "tools/call",
        json!({"name": "job_show", "arguments": {"name": "999999"}}),
    );
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    assert!(names.contains(&"run"), "{names:?}");
    let ran = ask(
        6,
        "tools/call",
        json!({"name": "run", "arguments": {"argv": ["sh", "-c", "echo routed-by-argv"], "wait_seconds": 60}}),
    );
    assert_eq!(
        ran["result"]["structuredContent"]["exit_status"], 0,
        "{ran}"
    );
    assert!(
        ran["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("routed-by-argv")),
        "{ran}"
    );
    let refused = ask(
        7,
        "tools/call",
        json!({"name": "run", "arguments": {"argv": "echo one line"}}),
    );
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let unknown = ask(5, "resources/templates/list", json!({}));
    assert_eq!(unknown["error"]["code"], -32601, "{unknown}");
    drop(input);
    assert!(server.wait().unwrap().success());
}
