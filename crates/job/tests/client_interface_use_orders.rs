#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test or a benchmark ends at the first result it does not expect"
)]
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const HELLO: &str =
    "{\"hello\":{\"versions\":{\"min\":1,\"max\":1},\"client\":\"use-orders-test 1\"}}";
const ACTIVE: [&str; 4] = ["starting", "running", "suspended", "stopping"];
const MIB: u64 = 1 << 20;

struct Daemon {
    child: Child,
    base: PathBuf,
    state: PathBuf,
    work: PathBuf,
}

impl Daemon {
    fn start(name: &str) -> Daemon {
        let base =
            std::env::temp_dir().join(format!("job-use-orders-{}-{name}", std::process::id()));
        let state = base.join("state");
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(
            base.join("config.toml"),
            "schema_version = 1\nprofile = 'ordinary'\n",
        )
        .unwrap();
        let child = Self::spawn(&base);
        let mut daemon = Daemon {
            child,
            base,
            state,
            work,
        };
        daemon.ready();
        daemon
    }

    fn spawn(base: &std::path::Path) -> Child {
        Command::new(env!("CARGO_BIN_EXE_job"))
            .arg("daemon")
            .env("JOB_CGROUP_ROOT", base.join("absent-cgroup"))
            .env("JOB_CONFIG", base.join("config.toml"))
            .env("JOB_STATE_DIR", base.join("state"))
            .env("LC_ALL", "C")
            .env_remove("LANG")
            .env_remove("LC_MESSAGES")
            .env_remove("JOB_CLI_COMPAT")
            .env_remove("JOB_CLIENT_INDEX_ENDED")
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                std::fs::File::create(base.join("daemon.err")).unwrap(),
            ))
            .spawn()
            .unwrap()
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn restart(&mut self) {
        self.stop();
        self.child = Self::spawn(&self.base);
        self.ready();
    }

    fn stream(&self) -> Option<UnixStream> {
        let stream = UnixStream::connect(self.state.join("daemon.sock")).ok()?;
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        Some(stream)
    }

    fn ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(600);
        while Instant::now() < deadline {
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "daemon exited during startup: {}",
                std::fs::read_to_string(self.base.join("daemon.err")).unwrap_or_default()
            );
            if let Some(mut stream) = self.stream() {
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
        self.job_in("C", args)
    }

    fn job_in(&self, locale: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_job"))
            .args(args)
            .env("LC_ALL", locale)
            .env_remove("LANG")
            .env_remove("LC_MESSAGES")
            .env_remove("JOB_CLI_COMPAT")
            .env("JOB_STATE_DIR", &self.state)
            .env("JOB_SESSION", "use-orders")
            .current_dir(&self.work)
            .output()
            .unwrap()
    }

    fn work(&self) -> String {
        self.work.display().to_string()
    }

    fn wait_file(&self, name: &str) {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !self.work.join(name).exists() {
            assert!(Instant::now() < deadline, "{name} did not appear");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some((mut client, _)) = self.stream().map(|_| Client::greet(self)) {
            let ids = client.ok(
                "jobs",
                json!({"ids_only": true, "filter": {"states": ["held", "queued", "starting", "running", "suspended", "stopping"]}}),
            );
            for id in ids["ids"].as_array().into_iter().flatten() {
                let _ = self.job(&["cancel", &id.to_string()]);
            }
        }
        self.stop();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
}

impl Client {
    fn greet(daemon: &Daemon) -> (Client, Value) {
        let writer = daemon.stream().unwrap();
        let mut client = Client {
            reader: BufReader::new(writer.try_clone().unwrap()),
            writer,
            next: 1,
        };
        client.send(HELLO);
        let greeting = client.line().expect("no greeting");
        (client, greeting)
    }

    fn send(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.write_all(b"\n").unwrap();
    }

    fn line(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => {
                Some(serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}")))
            }
            Err(error) => panic!("{error}"),
        }
    }

    fn ask(&mut self, op: &str, args: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"id": id, "op": op, "args": args}).to_string());
        let answer = self.line().expect("no answer");
        assert_eq!(answer["re"], id, "{answer}");
        answer
    }

    fn ok(&mut self, op: &str, args: Value) -> Value {
        let answer = self.ask(op, args);
        assert!(answer.get("error").is_none(), "{answer}");
        answer["ok"].clone()
    }

    fn refused(&mut self, op: &str, args: Value) -> String {
        let answer = self.ask(op, args.clone());
        let text = answer["error"]["message"].as_str().unwrap_or_default();
        assert!(!text.is_empty(), "{op} {args}: {answer}");
        text.to_owned()
    }

    fn command(&mut self, daemon: &Daemon, words: &[&str]) -> Value {
        let answer = self.ok(
            "command",
            json!({"words": words, "cwd": daemon.work(), "session": "use-orders"}),
        );
        assert_eq!(answer["exit_status"], 0, "{words:?}: {answer}");
        answer
    }

    fn submit(&mut self, daemon: &Daemon, options: &[&str], program: &[&str]) -> u64 {
        let mut words = vec!["submit"];
        words.extend_from_slice(options);
        words.push("--");
        words.extend_from_slice(program);
        self.command(daemon, &words)["data"]["id"].as_u64().unwrap()
    }

    fn until(&mut self, id: u64, wanted: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let row = self.ok("job", json!({"id": id}))["row"].clone();
            if wanted.iter().any(|state| row["state"] == *state) {
                return;
            }
            assert!(Instant::now() < deadline, "Job {id} stayed {row}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

fn ids(rows: &Value) -> Vec<u64> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_u64().unwrap())
        .collect()
}

fn holding(megabytes: u64, marker: &str) -> String {
    format!(
        "import time\nb = b'x' * ({megabytes} << 20)\nopen('{marker}', 'w').close()\ntime.sleep(600)\n"
    )
}

const BUSY: [&str; 5] = ["timeout", "600", "sh", "-c", "while :; do :; done"];

struct Mixed {
    daemon: Daemon,
    client: Client,
    big: u64,
    small: u64,
    busy: u64,
    idle: Vec<u64>,
    still: Vec<u64>,
    all: BTreeSet<u64>,
}

fn mixed(name: &str) -> Mixed {
    let daemon = Daemon::start(name);
    let (mut client, greeting) = Client::greet(&daemon);
    let capabilities = greeting["hello"]["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("jobs_use_orders")));
    assert!(!capabilities.contains(&json!("cgroup")));
    client.command(&daemon, &["queue", "create", "one", "--max-running", "1"]);
    let ended = client.submit(&daemon, &[], &["true"]);
    client.until(ended, &["succeeded"]);
    let first_idle = client.submit(&daemon, &["--queue", "one"], &["sleep", "600"]);
    let small_script = holding(32, "small.ready");
    let small = client.submit(
        &daemon,
        &["--label", "kind=memory"],
        &["python3", "-c", &small_script],
    );
    let busy = client.submit(&daemon, &[], &BUSY);
    let big_script = holding(160, "big.ready");
    let big = client.submit(
        &daemon,
        &["--label", "kind=memory"],
        &["python3", "-c", &big_script],
    );
    let second_idle = client.submit(&daemon, &[], &["sleep", "600"]);
    let queued = client.submit(&daemon, &["--queue", "one"], &["sleep", "601"]);
    let held = client.command(&daemon, &["create", "--", "true"])["data"]["id"]
        .as_u64()
        .unwrap();
    for id in [first_idle, small, busy, big, second_idle] {
        client.until(id, &["running"]);
    }
    daemon.wait_file("small.ready");
    daemon.wait_file("big.ready");
    client.until(queued, &["queued"]);
    let all: BTreeSet<u64> = [
        ended,
        first_idle,
        small,
        busy,
        big,
        second_idle,
        queued,
        held,
    ]
    .into_iter()
    .collect();
    Mixed {
        daemon,
        client,
        big,
        small,
        busy,
        idle: vec![first_idle, second_idle],
        still: vec![ended, queued, held],
        all,
    }
}

fn ranked(answer: &Value, field: &str) -> Vec<(u64, Value)> {
    let rows = answer["rows"].as_array().unwrap();
    let figures = answer["figures"].as_array().unwrap();
    assert_eq!(rows.len(), figures.len(), "{answer}");
    let mut keys = Vec::new();
    for (row, figure) in rows.iter().zip(figures) {
        assert_eq!(row["id"], figure["id"], "{answer}");
        let id = row["id"].as_u64().unwrap();
        let active = ACTIVE.iter().any(|state| row["state"] == *state);
        match figure[field].as_u64() {
            Some(_) => {
                assert_eq!(figure["source"], "processes", "{figure}");
                assert!(figure["at_ms"].as_u64().is_some(), "{figure}");
            }
            None => {
                let word = figure[field].as_str().unwrap();
                assert_eq!(
                    word,
                    if active { "unknown" } else { "not_applicable" },
                    "{figure}"
                );
                assert_eq!(figure["source"], Value::Null, "{figure}");
                assert_eq!(figure["at_ms"], Value::Null, "{figure}");
            }
        }
        keys.push(match figure[field].as_u64() {
            Some(value) => (0, u64::MAX - value, id),
            None => (1, id, 0),
        });
    }
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(keys, sorted, "{answer}");
    rows.iter()
        .zip(figures)
        .map(|(row, figure)| (row["id"].as_u64().unwrap(), figure[field].clone()))
        .collect()
}

#[test]
fn use_orders_rank_running_jobs_by_memory_and_cpu_and_put_the_rest_after_by_id() {
    let mut mixed = mixed("rank");
    let client = &mut mixed.client;
    let memory = client.ok("jobs", json!({"order": "memory", "limit": 1000}));
    assert_eq!(memory["order"], "memory");
    assert_eq!(memory["matching"]["total"], mixed.all.len());
    assert_eq!(memory["reading"]["jobs"], 5);
    assert_eq!(memory["reading"]["out_of_time"], 0);
    assert!(memory["reading"].get("window_ms").is_none());
    let listed = ranked(&memory, "memory");
    assert_eq!(listed[0].0, mixed.big);
    assert_eq!(listed[1].0, mixed.small);
    assert!(listed[0].1.as_u64().unwrap() >= 160 * MIB, "{memory}");
    assert!(listed[1].1.as_u64().unwrap() >= 32 * MIB, "{memory}");
    let tail: Vec<u64> = listed[5..].iter().map(|(id, _)| *id).collect();
    assert_eq!(tail, mixed.still);
    assert_eq!(
        listed.iter().map(|(id, _)| *id).collect::<BTreeSet<_>>(),
        mixed.all
    );
    let started = Instant::now();
    let cpu = client.ok("jobs", json!({"order": "cpu", "limit": 1000}));
    assert!(started.elapsed() >= Duration::from_millis(250));
    assert_eq!(cpu["reading"]["window_ms"], 250);
    let listed = ranked(&cpu, "cores_milli");
    assert_eq!(listed[0].0, mixed.busy, "{cpu}");
    assert!(listed[0].1.as_u64().unwrap() > 0, "{cpu}");
    let idle: Vec<u64> = listed
        .iter()
        .filter(|(id, _)| mixed.idle.contains(id))
        .map(|(id, figure)| {
            assert_eq!(*figure, json!(0), "{cpu}");
            *id
        })
        .collect();
    assert_eq!(idle, mixed.idle);
    let tail: Vec<u64> = listed[5..].iter().map(|(id, _)| *id).collect();
    assert_eq!(tail, mixed.still);
    for figure in cpu["figures"].as_array().unwrap().iter().take(5) {
        let since = figure["since_ms"].as_u64().unwrap();
        let at = figure["at_ms"].as_u64().unwrap();
        assert!(at >= since + 200, "{figure}");
    }
    let labelled = client.ok(
        "jobs",
        json!({"order": "memory", "filter": {"labels": {"kind": "memory"}}}),
    );
    assert_eq!(ids(&labelled["rows"]), vec![mixed.big, mixed.small]);
    assert_eq!(labelled["reading"]["jobs"], 2);
}

#[test]
fn use_orders_page_through_one_reading_and_expire_with_it() {
    let mut mixed = mixed("pages");
    let client = &mut mixed.client;
    for (order, field) in [("memory", "memory"), ("cpu", "cores_milli")] {
        let mut page = client.ok("jobs", json!({"order": order, "limit": 3}));
        let reading = page["reading"].clone();
        let mut seen: Vec<(u64, Value)> = Vec::new();
        let mut figures: Vec<Value> = Vec::new();
        loop {
            assert_eq!(page["reading"], reading, "{order}");
            assert_eq!(page["offset"], seen.len(), "{order}");
            seen.extend(ranked(&page, field));
            figures.extend(page["figures"].as_array().unwrap().iter().cloned());
            if page["after"].is_null() {
                break;
            }
            page = client.ok(
                "jobs",
                json!({"order": order, "limit": 3, "cursor": page["after"]}),
            );
        }
        let whole = json!({
            "rows": seen.iter().map(|(id, _)| json!({"id": id, "state": if mixed.still.contains(id) { "held" } else { "running" }})).collect::<Vec<_>>(),
            "figures": figures,
        });
        ranked(&whole, field);
        assert_eq!(
            seen.iter().map(|(id, _)| *id).collect::<BTreeSet<_>>(),
            mixed.all,
            "{order}"
        );
        assert_eq!(seen.len(), mixed.all.len(), "{order}");
        let mut backward = ids(&page["rows"]);
        let mut before = page["before"].clone();
        while !before.is_null() {
            let earlier = client.ok(
                "jobs",
                json!({"order": order, "limit": 3, "cursor": before, "direction": "backward"}),
            );
            assert_eq!(earlier["reading"], reading, "{order}");
            let mut rows = ids(&earlier["rows"]);
            rows.extend(backward);
            backward = rows;
            before = earlier["before"].clone();
        }
        assert_eq!(
            backward,
            seen.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            "{order}"
        );
        let other = if order == "memory" { "cpu" } else { "memory" };
        let said = client.refused("jobs", json!({"order": other, "cursor": page["before"]}));
        assert!(said.contains("another order or filter"), "{said}");
        let placed = client.ok(
            "jobs",
            json!({"order": order, "limit": 2, "at": mixed.small}),
        );
        assert_eq!(placed["found"], true);
        assert!(ids(&placed["rows"]).contains(&mixed.small));
        assert!(placed["reading"]["at_ms"].as_u64() >= reading["at_ms"].as_u64());
        assert_ne!(placed["reading"], reading);
    }
    let first = client.ok("jobs", json!({"order": "memory", "limit": 2}));
    for _ in 0..32 {
        client.ok("jobs", json!({"order": "memory", "limit": 1}));
    }
    let evicted = client.ok(
        "jobs",
        json!({"order": "memory", "limit": 2, "cursor": first["after"]}),
    );
    assert_eq!(evicted["cursor_expired"], true);
    assert_eq!(evicted["rows"], json!([]));
    assert_eq!(evicted["figures"], json!([]));
    assert_eq!(evicted["reading"], Value::Null);
    let kept = client.ok("jobs", json!({"order": "memory", "limit": 2}));
    mixed.daemon.restart();
    let (mut client, _) = Client::greet(&mixed.daemon);
    let expired = client.ok(
        "jobs",
        json!({"order": "memory", "limit": 2, "cursor": kept["after"]}),
    );
    assert_eq!(expired["cursor_expired"], true);
}

#[test]
fn use_orders_answer_ids_only_counts_only_and_refuse_the_subscription_page() {
    let mut mixed = mixed("forms");
    let client = &mut mixed.client;
    let named = client.ok("jobs", json!({"order": "memory", "ids_only": true}));
    let named: Vec<u64> = ids(&json!(
        named["ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| json!({"id": id}))
            .collect::<Vec<_>>()
    ));
    assert_eq!(named[..2], [mixed.big, mixed.small]);
    assert_eq!(named[5..], mixed.still[..]);
    let counts = client.ok("jobs", json!({"order": "cpu", "limit": 0}));
    assert_eq!(counts["reading"], Value::Null);
    assert_eq!(counts["figures"], json!([]));
    assert_eq!(counts["rows"], json!([]));
    assert_eq!(counts["matching"]["total"], mixed.all.len());
    let said = client.refused("subscribe", json!({"rows": {"order": "memory"}}));
    assert!(
        said.contains("ask for the orders memory and cpu with jobs"),
        "{said}"
    );
    let said = client.refused("jobs", json!({"order": "rss"}));
    assert!(said.contains("memory, cpu"), "{said}");
    let plain = client.ok("jobs", json!({"order": "id"}));
    assert!(plain.get("figures").is_none());
    assert!(plain.get("reading").is_none());
}

#[test]
fn use_orders_in_job_list_as_text_tsv_and_json() {
    let mixed = mixed("list");
    let daemon = &mixed.daemon;
    let output = daemon.job(&["list", "--order", "memory"]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("ID  STATE    MEMORY"), "{text}");
    assert!(lines[1].starts_with(&format!("{} ", mixed.big)), "{text}");
    assert!(lines[1].contains("MiB"), "{text}");
    assert!(lines[2].starts_with(&format!("{} ", mixed.small)), "{text}");
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(
        said.contains("resident memory of the Job's processes"),
        "{said}"
    );
    let output = daemon.job(&["list", "--order", "cpu", "--format", "tsv"]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<Vec<&str>> = text
        .lines()
        .map(|line| line.split('\t').collect())
        .collect();
    assert_eq!(lines[0][12..], ["cores_milli", "read_at_ms", "source"]);
    assert_eq!(lines[1][0], mixed.busy.to_string(), "{text}");
    assert_eq!(lines[1][14], "processes", "{text}");
    assert_eq!(lines.len(), 1 + 7, "{text}");
    let output = daemon.job(&[
        "list", "--order", "memory", "--all", "--limit", "6", "--json",
    ]);
    assert!(output.status.success(), "{output:?}");
    let listing: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listing["order"], "memory");
    assert_eq!(listing["more"], true);
    assert_eq!(listing["reading"]["jobs"], 5);
    let listed: Vec<u64> = listing["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["job"]["id"].as_u64().unwrap())
        .collect();
    assert_eq!(listed[..2], [mixed.big, mixed.small]);
    assert_eq!(listed[5], mixed.still[2]);
    assert_eq!(listing["figures"][5]["memory"], "not_applicable");
    let output = daemon.job(&["list", "--order", "rss"]);
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("--order"));
}

fn listed_ids(listing: &Value) -> Vec<u64> {
    listing["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["job"]["id"].as_u64().unwrap())
        .collect()
}

#[test]
fn use_orders_in_job_list_keep_every_running_job_when_others_outnumber_the_limit() {
    let daemon = Daemon::start("small-limit");
    let (mut client, _) = Client::greet(&daemon);
    let mut ended = Vec::new();
    for _ in 0..4 {
        ended.push(client.submit(&daemon, &[], &["true"]));
    }
    for id in &ended {
        client.until(*id, &["succeeded"]);
    }
    let held = client.command(&daemon, &["create", "--", "true"])["data"]["id"]
        .as_u64()
        .unwrap();
    let script = holding(32, "running.ready");
    let running = client.submit(&daemon, &[], &["python3", "-c", &script]);
    client.until(running, &["running"]);
    daemon.wait_file("running.ready");
    let json = |limit: &str| -> Value {
        let output = daemon.job(&[
            "list", "--order", "memory", "--all", "--limit", limit, "--json",
        ]);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let small = json("3");
    assert_eq!(listed_ids(&small), vec![running, ended[3], held], "{small}");
    assert_eq!(small["reading"]["jobs"], 1, "{small}");
    assert_eq!(small["more"], true, "{small}");
    assert!(small["figures"][0]["memory"].as_u64().unwrap() >= 32 * MIB);
    let one = json("1");
    assert_eq!(listed_ids(&one), vec![running], "{one}");
    let whole = json("10");
    let mut expected = vec![running];
    expected.extend(&ended);
    expected.push(held);
    assert_eq!(listed_ids(&whole), expected, "{whole}");
    assert_eq!(whole["more"], false, "{whole}");
    let output = daemon.job_in("de_DE.UTF-8", &["list", "--order", "cpu"]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let line = text
        .lines()
        .find(|line| line.starts_with(&format!("{running} ")))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.contains(",0") || line.contains(",1"), "{text}");
    assert!(!line.contains("0."), "{text}");
    assert!(text.lines().next().unwrap().contains("ZUSTAND"), "{text}");
    let output = daemon.job_in("de_DE.UTF-8", &["list", "--order", "memory"]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.lines().next().unwrap().contains("SPEICHER"), "{text}");
}
