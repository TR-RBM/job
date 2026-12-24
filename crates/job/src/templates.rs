use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use crate::filter::mask;
use crate::query::is_error_line;
use crate::store::Store;

pub const SUCCESSFUL_RUNS: usize = 3;

pub fn key_hash(key: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn dir(store: &Store, key: &str) -> PathBuf {
    store.root.join("templates").join(key_hash(key))
}

/// The form in which an error line of a successful run is kept: the one an answer asks for. The digits
/// masked in it are part of no error word.
///
pub fn kept(line: &str, terminal: bool) -> Option<String> {
    is_error_line(line).then(|| {
        if terminal {
            mask(&crate::terminal::printable(line))
        } else {
            mask(line)
        }
    })
}

/// Keeps the lines of a successful run and drops those of the oldest run beyond `SUCCESSFUL_RUNS`. A Job
/// removed in the meantime leaves nothing: its directory is moved away before its lines are removed.
///
pub fn remember(store: &Store, key: &str, id: u64, mut lines: Vec<String>) {
    let dir = dir(store, key);
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    lines.sort_unstable();
    lines.dedup();
    let written = dir.join(format!("{id}.txt"));
    let unfinished = dir.join("unfinished");
    let _ = fs::write(&unfinished, lines.join("\n"));
    if !store.job_dir(id).exists() {
        let _ = fs::remove_file(&unfinished);
        return;
    }
    let _ = fs::rename(&unfinished, &written);
    if !store.job_dir(id).exists() {
        let _ = fs::remove_file(&written);
    }
    let mut ids: Vec<u64> = fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.strip_suffix(".txt")?.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    ids.sort_unstable();
    let excess = ids.len().saturating_sub(SUCCESSFUL_RUNS);
    for old in &ids[..excess] {
        let _ = fs::remove_file(dir.join(format!("{old}.txt")));
    }
}

pub fn known(store: &Store, key: &str) -> HashSet<String> {
    let Ok(entries) = fs::read_dir(dir(store, key)) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|kind| kind == "txt"))
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .flat_map(|text| text.lines().map(str::to_string).collect::<Vec<_>>())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_three_successful_runs_are_remembered() {
        let root = std::env::temp_dir().join(format!("job-templates-test-{}", std::process::id()));
        let store = Store::open(root).unwrap();
        for id in 1..=4u64 {
            fs::create_dir_all(store.job_dir(id)).unwrap();
            let line = format!("error only in run {}", "x".repeat(id as usize));
            assert_eq!(kept("an ordinary line", false), None);
            remember(
                &store,
                "make @ /repo",
                id,
                kept(&line, false).into_iter().collect(),
            );
        }
        let known = known(&store, "make @ /repo");
        assert!(!known.contains("error only in run x"));
        assert!(known.contains("error only in run xxxx"));
        assert_eq!(known.len(), 3);
    }
}
