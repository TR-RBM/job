use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::guard::Finding;
use super::messages::with;

pub const RETENTION_MS: u64 = 7 * 24 * 3600 * 1000;
pub const MOST_REPORT: usize = 1024;
pub const MOST_REQUEST: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Hold,
    Report,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub kind: Kind,
    pub integration: u64,
    pub binding: String,
    pub request: String,
    pub attempt: u64,
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<Finding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifted: Option<super::guard::Override>,
}

pub fn gate(marks: &[Mark], attempt: u64) -> Result<(), String> {
    match marks
        .iter()
        .find(|mark| mark.kind == Kind::Hold && mark.attempt == attempt && mark.lifted.is_none())
    {
        Some(mark) => Err(with(
            "held by integration {binding}{finding}",
            &[
                ("binding", mark.binding.clone()),
                (
                    "finding",
                    mark.finding
                        .as_ref()
                        .map(|finding| format!(": {}", finding.summary))
                        .unwrap_or_default(),
                ),
            ],
        )),
        None => Ok(()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Done {
    pub request: String,
    pub at_ms: u64,
    pub answer: serde_json::Value,
}

fn file(root: &Path, integration: u64) -> PathBuf {
    root.join("integrations")
        .join(format!("actions-{integration}.jsonl"))
}

pub fn index(root: &Path, integration: u64, now: u64) -> BTreeMap<String, Done> {
    let text = std::fs::read_to_string(file(root, integration)).unwrap_or_default();
    text.lines()
        .filter_map(|line| serde_json::from_str::<Done>(line).ok())
        .filter(|done| now.saturating_sub(done.at_ms) <= RETENTION_MS)
        .map(|done| (done.request.clone(), done))
        .collect()
}

pub fn remember(root: &Path, integration: u64, done: &Done) -> std::io::Result<()> {
    let path = file(root, integration);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let line = serde_json::to_string(done).map_err(std::io::Error::other)? + "\n";
    out.write_all(line.as_bytes())?;
    out.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hold(attempt: u64, lifted: bool) -> Mark {
        Mark {
            kind: Kind::Hold,
            integration: 1,
            binding: "scan/1".to_owned(),
            request: "r".to_owned(),
            attempt,
            at_ms: 0,
            text: None,
            finding: None,
            lifted: lifted.then_some(super::super::guard::Override { uid: 0, ms: 0 }),
        }
    }

    #[test]
    fn a_hold_stops_only_its_own_attempt_until_lifted() {
        assert!(gate(&[hold(1, false)], 1).is_err());
        assert!(gate(&[hold(1, false)], 2).is_ok());
        assert!(gate(&[hold(1, true)], 1).is_ok());
    }

    #[test]
    fn the_index_keeps_requests_within_its_retention() {
        let root = std::env::temp_dir().join(format!("job-actions-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let old = Done {
            request: "old".to_owned(),
            at_ms: 0,
            answer: serde_json::json!({"outcome": "accepted"}),
        };
        let new = Done {
            request: "new".to_owned(),
            at_ms: RETENTION_MS + 10,
            answer: serde_json::json!({"outcome": "accepted"}),
        };
        remember(&root, 3, &old).unwrap();
        remember(&root, 3, &new).unwrap();
        let kept = index(&root, 3, RETENTION_MS + 20);
        assert!(kept.contains_key("new"));
        assert!(!kept.contains_key("old"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
