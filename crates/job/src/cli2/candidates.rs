use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cli2::listing::state_name;
use crate::model::Job;
use crate::objects::{Graph, Kind, Node};

pub const LIMIT: usize = 200;
const LOADS: usize = 400;
const DESCRIPTION_CHARS: usize = 60;
const UNENDED: &[&str] = &[
    "held",
    "queued",
    "starting",
    "running",
    "suspended",
    "stopping",
];
const EXECUTING: &[&str] = &["starting", "running", "suspended", "stopping"];
const ENDED: &[&str] = &["succeeded", "failed", "cancelled", "lost"];

pub const JOB_KINDS: &[&str] = &[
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
];

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub kind: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub value: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

impl Candidate {
    pub fn new(value: impl Into<String>, description: impl AsRef<str>) -> Self {
        Self {
            value: value.into(),
            description: clean(description.as_ref()),
        }
    }
}

pub struct Sources<'a> {
    pub jobs: &'a BTreeMap<u64, Job>,
    pub store: &'a crate::store::Store,
    pub objects: &'a Graph,
    pub presets: &'a crate::presets::Catalog,
    pub network: &'a crate::netpolicy::Network,
    pub devices: &'a [String],
    pub tree: Option<&'a crate::cgroup::Tree>,
    pub updates: &'a BTreeMap<String, crate::resource_update::Operation>,
    pub services: &'a crate::services::Manager,
    pub integrations: &'a crate::integrations::Registry,
    pub viewer: Option<u32>,
}

fn own_only(names: Vec<String>, viewer: Option<u32>) -> Vec<String> {
    match viewer {
        None => names,
        Some(uid) => {
            let own = crate::users::describe(uid);
            names.into_iter().filter(|name| *name == own).collect()
        }
    }
}

pub fn sees(viewer: Option<u32>, job: &Job) -> bool {
    !crate::users::foreign(job.owner, viewer)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accepted {
    pub states: &'static [&'static str],
    pub terminal: bool,
}

impl Accepted {
    pub fn admits(&self, job: &Job) -> bool {
        self.states.contains(&state_name(job))
            && (!self.terminal || job.spec.declared.terminal.is_some())
            && !crate::management::carried(job)
    }

    fn scans(&self) -> bool {
        self.states.iter().any(|state| ENDED.contains(state))
    }
}

pub fn accepted(kind: &str) -> Option<Accepted> {
    let states: &'static [&'static str] = match kind {
        "job" | "explain" => UNENDED,
        "anyjob" | "target" => crate::cli2::listing::STATES,
        "ended" => ENDED,
        "held" => &["held"],
        "waiting" => &["held", "queued"],
        "running" => &["running"],
        "suspended" => &["suspended"],
        "active" | "terminal" => EXECUTING,
        "updatable" => &["running", "suspended"],
        _ => return None,
    };
    Some(Accepted {
        states,
        terminal: kind == "terminal",
    })
}

fn sequence(characters: &mut std::iter::Peekable<std::str::Chars>) {
    match characters.next() {
        Some('[') => {
            for character in characters.by_ref() {
                if ('@'..='~').contains(&character) {
                    break;
                }
            }
        }
        Some(']' | 'P' | 'X' | '^' | '_') => {
            while let Some(character) = characters.next() {
                if character == '\u{7}' {
                    break;
                }
                if character == '\u{1b}' {
                    characters.next_if_eq(&'\\');
                    break;
                }
            }
        }
        _ => {}
    }
}

pub fn clean(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\u{1b}' => sequence(&mut characters),
            '\u{9b}' => {
                for character in characters.by_ref() {
                    if ('@'..='~').contains(&character) {
                        break;
                    }
                }
            }
            character if character.is_control() => cleaned.push(' '),
            character => cleaned.push(character),
        }
    }
    cleaned.trim().to_owned()
}

fn utf8() -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .is_some_and(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("utf-8") || value.contains("utf8")
        })
}

pub fn printable(text: &str) -> String {
    let cleaned = clean(text);
    if cleaned.chars().count() <= DESCRIPTION_CHARS {
        return cleaned;
    }
    let ellipsis = if utf8() { "…" } else { "..." };
    let mut cut: String = cleaned
        .chars()
        .take(DESCRIPTION_CHARS - ellipsis.chars().count())
        .collect();
    cut.push_str(ellipsis);
    cut
}

pub fn job_note(job: &Job) -> String {
    format!(
        "{}  {}",
        state_name(job),
        crate::estimate::command_text(&job.spec.argv)
    )
}

pub fn job(job: &Job) -> Candidate {
    Candidate::new(job.id.to_string(), job_note(job))
}

fn jobs(sources: &Sources, prefix: &str, accepted: Accepted) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = sources
        .jobs
        .values()
        .rev()
        .filter(|known| {
            sees(sources.viewer, known)
                && known.id.to_string().starts_with(prefix)
                && accepted.admits(known)
        })
        .take(LIMIT)
        .map(job)
        .collect();
    if accepted.scans() && found.len() < LIMIT {
        let mut ids = sources.store.job_ids();
        ids.retain(|id| !sources.jobs.contains_key(id) && id.to_string().starts_with(prefix));
        for id in ids.into_iter().rev().take(LOADS) {
            if found.len() == LIMIT {
                break;
            }
            if let Some(stored) = sources.store.load_job(id)
                && sees(sources.viewer, &stored)
                && accepted.admits(&stored)
            {
                found.push(job(&stored));
            }
        }
    }
    found
}

fn recent(sources: &Sources) -> Vec<Job> {
    let mut known: Vec<Job> = sources
        .jobs
        .values()
        .rev()
        .filter(|job| sees(sources.viewer, job))
        .take(LIMIT)
        .cloned()
        .collect();
    let mut ids = sources.store.job_ids();
    ids.retain(|id| !sources.jobs.contains_key(id));
    known.extend(
        ids.into_iter()
            .rev()
            .take(LIMIT.saturating_sub(known.len()))
            .filter_map(|id| sources.store.load_job(id))
            .filter(|job| sees(sources.viewer, job)),
    );
    known
}

pub fn object_note(node: &Node) -> String {
    let mut note = match node.kind {
        Kind::Queue => "queue",
        Kind::Group => "group",
    }
    .to_owned();
    if node.paused {
        note.push_str(", paused");
    }
    if node.closed {
        note.push_str(", closed");
    }
    note
}

pub fn objects(graph: &Graph, kinds: &[Kind]) -> Vec<Candidate> {
    graph
        .nodes
        .values()
        .filter(|node| kinds.contains(&node.kind))
        .map(|node| Candidate::new(graph.path(node.id), object_note(node)))
        .collect()
}

fn labels(sources: &Sources) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = Vec::new();
    let mut add = |pairs: BTreeMap<String, String>, note: String| {
        for (key, value) in pairs {
            found.push(Candidate::new(format!("{key}={value}"), &note));
        }
    };
    for node in sources.objects.nodes.values() {
        if let Some(pairs) = node
            .config
            .get(crate::cli2::labels::CONFIG_KEY)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
        {
            add(
                pairs,
                format!("{} {}", object_note(node), sources.objects.path(node.id)),
            );
        }
    }
    for known in recent(sources) {
        add(
            known.spec.declared.labels.clone(),
            format!("job {}", known.id),
        );
    }
    found
}

fn hosts(sources: &Sources) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = Vec::new();
    for node in sources.objects.nodes.values() {
        if let Some(remote) = node
            .config
            .get("on")
            .and_then(|value| serde_json::from_value::<crate::model::Remote>(value.clone()).ok())
        {
            found.push(Candidate::new(
                remote.target,
                format!("{} {}", object_note(node), sources.objects.path(node.id)),
            ));
        }
    }
    for known in sources
        .jobs
        .values()
        .rev()
        .filter(|job| sees(sources.viewer, job))
    {
        if let Some(remote) = &known.spec.declared.on {
            found.push(Candidate::new(
                remote.target.clone(),
                format!("job {}", known.id),
            ));
        }
    }
    found
}

fn profiles(catalog: &crate::presets::Catalog) -> Vec<Candidate> {
    catalog
        .profiles
        .iter()
        .map(|profile| {
            let mut parts: Vec<String> = profile.values.keys().cloned().collect();
            if let Some(class) = &profile.scheduling_class {
                parts.push(format!("class {class}"));
            }
            Candidate::new(
                format!("{}@{}", profile.name, profile.revision),
                parts.join(", "),
            )
        })
        .collect()
}

fn classes(catalog: &crate::presets::Catalog) -> Vec<Candidate> {
    catalog
        .classes
        .iter()
        .map(|class| {
            Candidate::new(
                format!("{}@{}", class.name, class.revision),
                format!("priority {}", class.priority),
            )
        })
        .collect()
}

fn networks(network: &crate::netpolicy::Network, kind: &str) -> Vec<Candidate> {
    let note = |what: &str, description: &Option<String>| match description {
        Some(text) => format!("{what}, {text}"),
        None => what.to_owned(),
    };
    let (namespace, profile) = match kind {
        "net" => ("ns:", "profile:"),
        _ => ("", ""),
    };
    let mut found = Vec::new();
    if kind != "netprofile" {
        found.extend(network.namespaces.iter().map(|(name, known)| {
            Candidate::new(
                format!("{namespace}{name}"),
                note("namespace", &known.description),
            )
        }));
    }
    if kind != "netns" {
        found.extend(network.profiles.iter().map(|(name, known)| {
            Candidate::new(
                format!("{profile}{name}"),
                note("profile", &known.description),
            )
        }));
    }
    found
}

fn io_devices(tree: Option<&crate::cgroup::Tree>, kind: &str) -> Vec<Candidate> {
    crate::io_policy::capabilities(tree)
        .into_iter()
        .filter(|device| match kind {
            "iomax" => device.io_max,
            "ioweight" => device.io_weight,
            _ => device.io_bfq_weight,
        })
        .map(|device| {
            let separator = if kind == "iomax" { "," } else { "=" };
            let note = match &device.scheduler {
                Some(scheduler) => format!("{}  {scheduler}", device.name),
                None => device.name.clone(),
            };
            Candidate::new(format!("{}{separator}", device.device), note)
        })
        .collect()
}

fn attempts(sources: &Sources, id: Option<u64>) -> Vec<Candidate> {
    let Some(id) = id else {
        return Vec::new();
    };
    let owner = sources
        .jobs
        .get(&id)
        .cloned()
        .or_else(|| sources.store.load_job(id));
    if owner.is_none_or(|job| !sees(sources.viewer, &job)) {
        return Vec::new();
    }
    let Ok(mut listed) = crate::attempts::list(sources.store, id) else {
        return Vec::new();
    };
    if let Some(current) = sources.jobs.get(&id) {
        for attempt in &mut listed {
            if attempt.attempt == current.attempt {
                *attempt = current.clone();
            }
        }
    }
    listed
        .iter()
        .rev()
        .map(|attempt| Candidate::new(attempt.attempt.to_string(), job_note(attempt)))
        .collect()
}

fn operations(updates: &BTreeMap<String, crate::resource_update::Operation>) -> Vec<Candidate> {
    updates
        .iter()
        .map(|(name, operation)| {
            let target = match &operation.plan.target {
                crate::resource_update::Target::Job { id } => format!("job {id}"),
                crate::resource_update::Target::Object { path, .. } => path.clone(),
            };
            let phase = format!("{:?}", operation.phase).to_lowercase();
            Candidate::new(name.clone(), format!("{phase}  {target}"))
        })
        .collect()
}

pub fn answer(query: &Query, sources: &Sources) -> Vec<Candidate> {
    let prefix = query.prefix.as_str();
    let mut found = match query.kind.as_str() {
        "queue" => objects(sources.objects, &[Kind::Queue]),
        "group" => objects(sources.objects, &[Kind::Group]),
        "object" => objects(sources.objects, &[Kind::Group, Kind::Queue]),
        "profile" => profiles(sources.presets),
        "class" => classes(sources.presets),
        "net" | "netns" | "netprofile" | "netname" => networks(sources.network, &query.kind),
        "host" => hosts(sources),
        "label" => labels(sources),
        "session" => recent(sources)
            .into_iter()
            .map(|known| Candidate::new(known.spec.session, ""))
            .collect(),
        "device" => sources
            .devices
            .iter()
            .map(|device| Candidate::new(device.clone(), ""))
            .collect(),
        "iomax" | "ioweight" | "iobfq" => io_devices(sources.tree, &query.kind),
        "attempt" => attempts(sources, query.job),
        "operation" => operations(sources.updates),
        "service" => sources
            .services
            .entries
            .keys()
            .map(|name| Candidate::new(name.clone(), "service"))
            .collect(),
        "image" => crate::images::named(&sources.store.root)
            .into_iter()
            .map(|(name, hex)| {
                let short: String = hex.chars().take(12).collect();
                Candidate::new(name, format!("image {short}"))
            })
            .collect(),
        "change" if sources.viewer.is_none() => crate::management::history::load(sources.store)
            .changes
            .into_iter()
            .rev()
            .take(50)
            .map(|change| {
                Candidate::new(
                    change.id.to_string(),
                    crate::management::history::summary(&change),
                )
            })
            .collect(),
        "mandate" if sources.viewer.is_none() => crate::management::mandate::load(sources.store)
            .mandates
            .into_iter()
            .rev()
            .filter(|mandate| mandate.revoked_ms.is_none())
            .map(|mandate| {
                Candidate::new(
                    mandate.id.to_string(),
                    format!("session Job {}, by {}", mandate.session, mandate.person),
                )
            })
            .collect(),
        "integration" if sources.viewer.is_none() => sources
            .integrations
            .integrations
            .values()
            .map(|integration| Candidate::new(integration.name.clone(), "integration"))
            .collect(),
        "key" => own_only(
            crate::elevate::list(sources.store)
                .into_iter()
                .map(|(user, _)| user)
                .collect(),
            sources.viewer,
        )
        .into_iter()
        .map(|user| Candidate::new(user, "enrolled key"))
        .collect(),
        "user" => own_only(crate::users::people(), sources.viewer)
            .into_iter()
            .map(|user| Candidate::new(user, "user"))
            .collect(),
        "system_image" | "image_package" | "partition" | "package" if sources.viewer.is_none() => {
            crate::slots::named(&query.kind, prefix, query.name.as_deref())
                .into_iter()
                .map(|(name, description)| Candidate::new(name, description))
                .collect()
        }
        kind => match accepted(kind) {
            Some(accepted) => {
                let mut found = jobs(sources, prefix, accepted);
                if matches!(kind, "explain" | "target") {
                    found.extend(objects(sources.objects, &[Kind::Group, Kind::Queue]));
                }
                found
            }
            None => Vec::new(),
        },
    };
    found.retain(|candidate| {
        candidate.value.starts_with(prefix)
            && !candidate.value.is_empty()
            && !candidate
                .value
                .chars()
                .any(|character| character.is_control() || character.is_whitespace())
    });
    let mut seen = std::collections::BTreeSet::new();
    found.retain(|candidate| seen.insert(candidate.value.clone()));
    found.truncate(LIMIT);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(id: u64, owner: Option<u32>) -> Job {
        serde_json::from_value(serde_json::json!({
            "id": id, "attempt": 1, "queue_id": crate::objects::DEFAULT_QUEUE, "policy": "ordinary",
            "state": "Queued", "submitted_ms": id, "released_ms": id, "owner": owner,
            "spec": {"argv": ["true"], "cwd": "/", "session": "test", "declared": {"devices": []}},
            "key": "test", "backend": "Watch", "log": "/unused", "usage": crate::model::Usage::default(),
            "reservation": {"vector": {"cores_milli": 0, "memory": 0, "pids": 0}, "disk": 0, "devices": [],
                "cores_source": "Declared", "memory_source": "Unset", "disk_source": "Unset"}
        }))
        .unwrap()
    }

    #[test]
    fn a_restricted_viewer_sees_only_its_own_jobs_and_the_owner_sees_all() {
        let jobs = [owned(1, Some(1000)), owned(2, Some(1001)), owned(3, None)];
        let seen = |viewer: Option<u32>| -> Vec<u64> {
            jobs.iter()
                .filter(|job| sees(viewer, job))
                .map(|job| job.id)
                .collect()
        };
        assert_eq!(seen(Some(1000)), vec![1]);
        assert_eq!(seen(Some(1001)), vec![2]);
        assert_eq!(seen(None), vec![1, 2, 3]);
    }
}
