use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::objects::{Graph, Kind, Node, Operation};
use crate::store::Store;

const FILE: &str = "changes.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Staged {
    pub line: String,
    pub kind: Kind,
    pub operation: Operation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    pub path: String,
    pub node: Node,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Touched {
    pub id: u64,
    pub kind: Kind,
    pub before: Option<Placed>,
    pub after: Option<Placed>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub id: u64,
    pub at_ms: u64,
    pub person: String,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mandate: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub comment: String,
    pub lines: Vec<String>,
    pub touched: Vec<Touched>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undoes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_by: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<DomainPart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_rolled_back: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_sent_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainPart {
    pub domain: String,
    pub before: job_domain::Version,
    pub after: job_domain::Version,
    pub patch: job_domain::Patch,
    pub inverse: job_domain::Patch,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diff: Vec<String>,
}

pub fn domain_lines(parts: &[DomainPart]) -> Vec<String> {
    parts
        .iter()
        .flat_map(|part| {
            part.diff
                .iter()
                .map(move |line| format!("{}: {line}", part.domain))
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct DomainStaged {
    pub domain: String,
    pub line: String,
    pub patch: job_domain::Patch,
    pub version: job_domain::Version,
    pub grammar: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    pub next_id: u64,
    pub changes: Vec<Change>,
}

fn path(store: &Store) -> PathBuf {
    store.root.join(FILE)
}

pub fn load(store: &Store) -> History {
    std::fs::read(path(store))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save(store: &Store, history: &History) -> Result<(), String> {
    let path = path(store);
    let next = path.with_extension("json.next");
    let bytes = serde_json::to_vec_pretty(history).map_err(|error| error.to_string())?;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&next)
        .and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&next, &path))
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn same(left: &Node, right: &Node) -> bool {
    left.parent == right.parent
        && left.name == right.name
        && left.config == right.config
        && left.paused == right.paused
        && left.closed == right.closed
}

fn placed(graph: &Graph, id: u64) -> Option<Placed> {
    graph.nodes.get(&id).map(|node| Placed {
        path: graph.path(id),
        node: node.clone(),
    })
}

pub fn touched(before: &Graph, after: &Graph) -> Vec<Touched> {
    let mut ids: Vec<u64> = before
        .nodes
        .keys()
        .chain(after.nodes.keys())
        .copied()
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids.into_iter()
        .filter_map(|id| {
            let (old, new) = (before.nodes.get(&id), after.nodes.get(&id));
            let moved = match (old, new) {
                (Some(old), Some(new)) => !same(old, new) || before.path(id) != after.path(id),
                (None, None) => false,
                _ => true,
            };
            moved.then(|| Touched {
                id,
                kind: old.or(new).map_or(Kind::Queue, |node| node.kind),
                before: placed(before, id),
                after: placed(after, id),
            })
        })
        .collect()
}

fn parent_path(path: &str) -> Option<String> {
    path.rsplit_once('/').map(|(parent, _)| parent.to_owned())
}

pub fn inverse(touched: &Touched) -> Vec<(Kind, Operation)> {
    let kind = touched.kind;
    match (&touched.before, &touched.after) {
        (None, Some(after)) => vec![(
            kind,
            Operation::Remove {
                path: after.path.clone(),
            },
        )],
        (Some(before), None) => {
            let mut operations = vec![(
                kind,
                Operation::Create {
                    path: before.path.clone(),
                    config: before.node.config.clone(),
                },
            )];
            if before.node.paused {
                operations.push((
                    kind,
                    Operation::Pause {
                        path: before.path.clone(),
                        paused: true,
                    },
                ));
            }
            if before.node.closed {
                operations.push((
                    kind,
                    Operation::Close {
                        path: before.path.clone(),
                        closed: true,
                    },
                ));
            }
            operations
        }
        (Some(before), Some(after)) => {
            let mut operations = Vec::new();
            let mut path = after.path.clone();
            if parent_path(&before.path) != parent_path(&after.path)
                && let Some(parent) = parent_path(&before.path)
            {
                path = format!("{parent}/{}", after.node.name);
                operations.push((
                    kind,
                    Operation::Move {
                        path: after.path.clone(),
                        parent,
                    },
                ));
            }
            if before.node.name != after.node.name {
                operations.push((
                    kind,
                    Operation::Rename {
                        path: path.clone(),
                        name: before.node.name.clone(),
                    },
                ));
                path = before.path.clone();
            }
            let changed: BTreeMap<String, Value> = before
                .node
                .config
                .iter()
                .filter(|(key, value)| after.node.config.get(*key) != Some(*value))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if !changed.is_empty() {
                operations.push((
                    kind,
                    Operation::Set {
                        path: path.clone(),
                        config: changed,
                    },
                ));
            }
            let added: Vec<String> = after
                .node
                .config
                .keys()
                .filter(|key| !before.node.config.contains_key(*key))
                .cloned()
                .collect();
            if !added.is_empty() {
                operations.push((
                    kind,
                    Operation::Unset {
                        path: path.clone(),
                        keys: added,
                    },
                ));
            }
            if before.node.paused != after.node.paused {
                operations.push((
                    kind,
                    Operation::Pause {
                        path: path.clone(),
                        paused: before.node.paused,
                    },
                ));
            }
            if before.node.closed != after.node.closed {
                operations.push((
                    kind,
                    Operation::Close {
                        path,
                        closed: before.node.closed,
                    },
                ));
            }
            operations
        }
        (None, None) => Vec::new(),
    }
}

pub fn current(graph: &Graph, touched: &Touched) -> bool {
    match &touched.after {
        Some(after) => graph
            .nodes
            .get(&touched.id)
            .is_some_and(|node| same(node, &after.node) && graph.path(touched.id) == after.path),
        None => touched
            .before
            .as_ref()
            .is_some_and(|before| graph.resolve(&before.path).is_err()),
    }
}

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Queue => "queue",
        Kind::Group => "group",
    }
}

pub fn diff_lines(touched: &[Touched]) -> Vec<String> {
    let mut lines = Vec::new();
    for one in touched {
        let word = kind_word(one.kind);
        match (&one.before, &one.after) {
            (None, Some(after)) => {
                lines.push(format!("+ {word} {}", after.path));
                for (key, value) in &after.node.config {
                    lines.push(format!(
                        "+   {}  {}",
                        crate::objects::setting_name(key),
                        crate::objects::setting_value(key, value)
                    ));
                }
            }
            (Some(before), None) => lines.push(format!("- {word} {}", before.path)),
            (Some(before), Some(after)) => {
                if before.path != after.path {
                    lines.push(format!("~ {word} {} is now {}", before.path, after.path));
                } else {
                    lines.push(format!("~ {word} {}", after.path));
                }
                let mut keys: Vec<&String> = before
                    .node
                    .config
                    .keys()
                    .chain(after.node.config.keys())
                    .collect();
                keys.sort();
                keys.dedup();
                for key in keys {
                    let shown = |value: Option<&Value>| {
                        value.map_or_else(
                            || "not set".to_owned(),
                            |value| crate::objects::setting_value(key, value),
                        )
                    };
                    let (old, new) = (before.node.config.get(key), after.node.config.get(key));
                    if old != new {
                        lines.push(format!(
                            "    {}  {} → {}",
                            crate::objects::setting_name(key),
                            shown(old),
                            shown(new)
                        ));
                    }
                }
                for (name, old, new) in [
                    ("submissions closed", before.node.closed, after.node.closed),
                    ("starts paused", before.node.paused, after.node.paused),
                ] {
                    if old != new {
                        lines.push(format!("    {name}  {old} → {new}"));
                    }
                }
            }
            (None, None) => {}
        }
    }
    lines
}

pub fn staged_verb(target: &[String]) -> bool {
    matches!(
        target,
        [kind, verb, ..]
            if matches!(kind.as_str(), "queue" | "group")
                && matches!(
                    verb.as_str(),
                    "create" | "set" | "unset" | "rename" | "move" | "close" | "open" | "remove" | "rm"
                )
    )
}

pub fn summary(change: &Change) -> String {
    let who = match change.mandate {
        Some(mandate) => format!("{} through mandate {mandate}", change.person),
        None => change.person.clone(),
    };
    let objects = change.touched.len()
        + change
            .domains
            .iter()
            .flat_map(|part| part.patch.iter())
            .filter(|operation| !matches!(operation, job_domain::Operation::Test { .. }))
            .count();
    let mut line = format!(
        "change {}  by {who}  {objects} object{}",
        change.id,
        if objects == 1 { "" } else { "s" }
    );
    if let Some(undone) = change.undoes {
        line.push_str(&format!("  undoes change {undone}"));
    }
    if let Some(by) = change.undone_by {
        line.push_str(&format!("  undone by change {by}"));
    }
    if change.confirm_until_ms.is_some() {
        line.push_str("  waits for confirm");
    }
    if let Some(reason) = &change.not_rolled_back {
        line.push_str(&format!("  could not be rolled back: {reason}"));
    }
    if !change.comment.is_empty() {
        line.push_str(&format!("  \"{}\"", change.comment));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_change_is_the_first_word_that_is_not_an_option_or_its_value() {
        let words =
            |text: &str| -> Vec<String> { text.split_whitespace().map(str::to_owned).collect() };
        assert_eq!(
            first_operand(&words("3 --confirmed 10")),
            Some(&"3".to_owned())
        );
        assert_eq!(
            first_operand(&words("--confirmed 10 3")),
            Some(&"3".to_owned())
        );
        assert_eq!(
            first_operand(&words("--accept cut-off --confirmed 5 12")),
            Some(&"12".to_owned())
        );
        assert_eq!(first_operand(&words("--confirmed 10")), None);
    }

    #[test]
    fn an_undo_without_its_new_words_reads_as_before() {
        let old: Call = serde_json::from_value(serde_json::json!({"Undo": {"id": 3}})).unwrap();
        assert_eq!(
            old,
            Call::Undo {
                id: 3,
                confirm_minutes: None,
                accept: Vec::new()
            }
        );
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            serde_json::json!({"Undo": {"id": 3}})
        );
    }

    #[test]
    fn a_domain_change_counts_the_objects_its_patch_changes() {
        let path = job_domain::Pointer::root().child("interface").child("eth0");
        let version = job_domain::Version {
            counter: 1,
            digest: String::new(),
        };
        let change = Change {
            id: 5,
            at_ms: 0,
            person: "admin".to_owned(),
            session: "1".to_owned(),
            mandate: None,
            comment: String::new(),
            lines: Vec::new(),
            touched: Vec::new(),
            confirm_until_ms: None,
            undoes: None,
            undone_by: None,
            domains: vec![DomainPart {
                domain: "network".to_owned(),
                before: version.clone(),
                after: version,
                patch: vec![
                    job_domain::Operation::Test {
                        path: path.clone(),
                        value: Value::from(1),
                    },
                    job_domain::Operation::Remove { path },
                ],
                inverse: Vec::new(),
                diff: Vec::new(),
            }],
            not_rolled_back: None,
            rollback_sent_ms: None,
        };
        assert!(summary(&change).starts_with("change 5  by admin  1 object"));
    }

    #[test]
    fn a_change_is_undone_by_its_inverse_and_only_while_nothing_later_touched_it() {
        let before = Graph::fresh();
        let mut after = before.clone();
        let mut config = BTreeMap::new();
        config.insert("max_running".to_owned(), Value::from(4));
        let id = after.create("builds", Kind::Queue, config).unwrap();
        let created = touched(&before, &after);
        assert_eq!(created.len(), 1);
        assert_eq!(
            inverse(&created[0]),
            [(
                Kind::Queue,
                Operation::Remove {
                    path: "builds".to_owned()
                }
            )]
        );
        let mut later = after.clone();
        let mut two = BTreeMap::new();
        two.insert("max_running".to_owned(), Value::from(2));
        later
            .change(
                Kind::Queue,
                &Operation::Set {
                    path: "builds".to_owned(),
                    config: two,
                },
            )
            .unwrap();
        let changed = touched(&after, &later);
        assert_eq!(changed[0].id, id);
        assert_eq!(
            inverse(&changed[0]),
            [(
                Kind::Queue,
                Operation::Set {
                    path: "builds".to_owned(),
                    config: BTreeMap::from([("max_running".to_owned(), Value::from(4))]),
                }
            )]
        );
        assert!(current(&later, &changed[0]));
        assert!(!current(&later, &created[0]));
        assert!(
            diff_lines(&changed)
                .iter()
                .any(|line| line.contains("4 → 2"))
        );
        assert!(staged_verb(&["queue".to_owned(), "set".to_owned()]));
        assert!(!staged_verb(&["queue".to_owned(), "pause".to_owned()]));
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Call {
    Candidate,
    Diff,
    Commit {
        comment: String,
        confirm_minutes: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        accept: Vec<String>,
    },
    Discard,
    Confirm,
    Cancel,
    List,
    Show {
        id: u64,
    },
    Undo {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm_minutes: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        accept: Vec<String>,
    },
}

impl Call {
    pub fn read_only(&self) -> bool {
        matches!(
            self,
            Call::Candidate | Call::Diff | Call::List | Call::Show { .. }
        )
    }

    pub fn audited(&self) -> Option<(&'static str, String)> {
        match self {
            Call::Commit { .. } => Some(("configuration-commit", String::new())),
            Call::Discard => Some(("configuration-discard", String::new())),
            Call::Confirm => Some(("configuration-confirm", String::new())),
            Call::Cancel => Some(("configuration-cancel", String::new())),
            Call::Undo { id, .. } => Some(("change-undo", id.to_string())),
            _ => None,
        }
    }
}

pub fn staged_of(words: &[String]) -> Result<Option<Staged>, String> {
    let Some(out) = crate::grammar::translated(words)? else {
        return Ok(None);
    };
    if !staged_verb(&out) {
        return Ok(None);
    }
    let kind = if out[0] == "group" {
        Kind::Group
    } else {
        Kind::Queue
    };
    let (operation, _) = crate::object_operation_of(&out[1..])?;
    Ok(Some(Staged {
        line: words
            .iter()
            .filter(|word| *word != "force")
            .cloned()
            .collect::<Vec<_>>()
            .join(" "),
        kind,
        operation,
    }))
}

const VALUED: [&str; 3] = ["--comment", "--confirmed", "--accept"];

fn first_operand(args: &[String]) -> Option<&String> {
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if VALUED.contains(&word.as_str()) {
            words.next();
        } else if !word.starts_with("--") {
            return Some(word);
        }
    }
    None
}

pub fn command(area: &str, rest: &[String]) -> Result<std::process::ExitCode, String> {
    crate::commands::check(&[area], rest)?;
    let verb = rest.first().map(String::as_str).unwrap_or("list");
    let args = rest.get(1..).unwrap_or_default();
    let value = |name: &str| {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    };
    let id = || -> Result<u64, String> {
        first_operand(args)
            .and_then(|word| word.parse().ok())
            .ok_or_else(|| format!("{area} {verb} needs the number of a change"))
    };
    let minutes = || -> Result<Option<u64>, String> {
        value("--confirmed")
            .map(|minutes| {
                minutes
                    .parse::<u64>()
                    .ok()
                    .filter(|minutes| *minutes > 0)
                    .ok_or_else(|| {
                        format!("--confirmed takes whole minutes above 0, not {minutes}")
                    })
            })
            .transpose()
    };
    let accept = || -> Vec<String> {
        args.windows(2)
            .filter(|pair| pair[0] == "--accept")
            .map(|pair| pair[1].clone())
            .collect()
    };
    let call = match (area, verb) {
        ("config", "candidate") => Call::Candidate,
        ("config", "diff") => Call::Diff,
        ("config", "discard") => Call::Discard,
        ("config", "keep") => Call::Confirm,
        ("config", "cancel") => Call::Cancel,
        ("config", "commit") => Call::Commit {
            comment: value("--comment").unwrap_or_default(),
            confirm_minutes: minutes()?,
            accept: accept(),
        },
        ("change", "list" | "ls") => Call::List,
        ("change", "show") => Call::Show { id: id()? },
        ("change", "undo") => Call::Undo {
            id: id()?,
            confirm_minutes: minutes()?,
            accept: accept(),
        },
        (_, other) => return Err(format!("{area} has no action {other}")),
    };
    match crate::cli2::ask(crate::cli2::Call::History { call })? {
        crate::cli2::Answer::History { lines } => {
            for line in lines {
                println!("{line}");
            }
            Ok(std::process::ExitCode::SUCCESS)
        }
        other => Err(format!("unexpected answer {other:?}")),
    }
}
