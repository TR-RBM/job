#![allow(
    dead_code,
    reason = "the module is shared by several test targets, each uses a different part"
)]

use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static DUMPS: AtomicU64 = AtomicU64::new(0);

pub fn dumped(state: &Path) -> PathBuf {
    let number = DUMPS.fetch_add(1, Ordering::Relaxed);
    let target = std::env::temp_dir().join(format!("job-records-{}-{number}", std::process::id()));
    let _ = std::fs::remove_dir_all(&target);
    let output = Command::new(env!("CARGO_BIN_EXE_job"))
        .args(["state", "dump", "--source"])
        .arg(state)
        .arg("--destination")
        .arg(&target)
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    target
}

pub fn bytes(state: &Path, id: impl Display) -> Option<Vec<u8>> {
    let target = dumped(state);
    let bytes = std::fs::read(target.join("jobs").join(id.to_string()).join("job.json")).ok();
    let _ = std::fs::remove_dir_all(&target);
    bytes
}

pub fn record(state: &Path, id: impl Display) -> serde_json::Value {
    serde_json::from_slice(&bytes(state, id).unwrap()).unwrap()
}

pub fn attempt(state: &Path, id: impl Display, attempt: u64) -> Option<serde_json::Value> {
    let target = dumped(state);
    let bytes = std::fs::read(
        target
            .join("jobs")
            .join(id.to_string())
            .join("attempts")
            .join(attempt.to_string())
            .join("job.json"),
    )
    .ok();
    let _ = std::fs::remove_dir_all(&target);
    serde_json::from_slice(&bytes?).ok()
}

pub fn reservations(state: &Path) -> Vec<serde_json::Value> {
    let target = dumped(state);
    let found = std::fs::read_dir(target.join("idempotency"))
        .into_iter()
        .flatten()
        .map(|entry| {
            serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap()).unwrap()
        })
        .collect();
    let _ = std::fs::remove_dir_all(&target);
    found
}

pub fn given(state: &Path, id: impl Display, record: &[u8]) {
    let records = state.join("failpoint-records");
    std::fs::create_dir_all(&records).unwrap();
    std::fs::write(records.join(format!("{id}.json")), record).unwrap();
}

pub fn env(state: &Path, id: impl Display) -> serde_json::Value {
    let target = dumped(state);
    let bytes = std::fs::read(target.join("jobs").join(id.to_string()).join("env.json"));
    let _ = std::fs::remove_dir_all(&target);
    serde_json::from_slice(&bytes.unwrap()).unwrap()
}
