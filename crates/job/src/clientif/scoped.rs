use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::args::Args;
use crate::daemon::Shared;
use crate::integrations::Right;

pub struct Grant {
    pub scope: u64,
    pub rights: Vec<Right>,
}

const LIFECYCLE: &[&str] = &[
    "id",
    "revision",
    "attempt",
    "state",
    "queue",
    "queue_id",
    "submitted_ms",
    "waiting_since_ms",
    "admitted_ms",
    "started_ms",
    "finished_ms",
    "suspended",
    "wall_limit_ms",
    "termination_deadline_ms",
    "predicted_start_ms",
    "waited_for",
    "stop_kind",
    "exit_code",
    "signal",
    "start_error",
    "on",
];

const SPEC: &[&str] = &[
    "actor_uid",
    "session",
    "labels",
    "argv",
    "argv_truncated",
    "priority",
    "priority_source",
    "reserved",
    "memory_max",
    "network",
    "terminal",
];

const METRICS: &[&str] = &["usage", "cgroup", "confirmed"];

struct Tree {
    parents: BTreeMap<u64, Option<u64>>,
    paths: BTreeMap<u64, String>,
}

fn tree(shared: &Shared) -> (Tree, Vec<Value>, u64, u64) {
    let (nodes, now, seq) = super::tree::nodes(shared, None);
    let mut parents = BTreeMap::new();
    let mut paths = BTreeMap::new();
    for node in &nodes {
        if let Some(id) = node.pointer("/object/id").and_then(Value::as_u64) {
            parents.insert(id, node.pointer("/object/parent").and_then(Value::as_u64));
            paths.insert(
                id,
                node.get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            );
        }
    }
    (Tree { parents, paths }, nodes, now, seq)
}

impl Tree {
    fn rights(&self, object: Option<u64>, grants: &[Grant]) -> BTreeSet<Right> {
        let mut rights = BTreeSet::new();
        let mut at = object;
        let mut steps = 0;
        while let Some(id) = at {
            for grant in grants.iter().filter(|grant| grant.scope == id) {
                rights.extend(grant.rights.iter().copied());
            }
            at = self.parents.get(&id).copied().flatten();
            steps += 1;
            if steps > self.parents.len() {
                break;
            }
        }
        rights
    }
}

fn kept(row: &Value, rights: &BTreeSet<Right>) -> Value {
    let Value::Object(fields) = row else {
        return Value::Null;
    };
    let mut allowed: Vec<&str> = LIFECYCLE.to_vec();
    if rights.contains(&Right::ReadSpec) {
        allowed.extend(SPEC);
    }
    if rights.contains(&Right::ReadMetrics) {
        allowed.extend(METRICS);
    }
    Value::Object(
        fields
            .iter()
            .filter(|(name, _)| allowed.contains(&name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<Map<String, Value>>(),
    )
}

fn scoped_node(tree: &Tree, node: &mut Value, grants: &[Grant]) {
    let metrics = tree
        .rights(node.pointer("/object/id").and_then(Value::as_u64), grants)
        .contains(&Right::ReadMetrics);
    let inside = |id: Option<u64>| tree.rights(id, grants).contains(&Right::ReadLifecycle);
    let Some(usage) = node.get_mut("use") else {
        return;
    };
    for (list, owner, counted) in [
        ("/running/limits", "/set_by/id", "count"),
        ("/budgets", "/set_by/id", "reserved"),
        ("/domains", "/object_id", "counters"),
    ] {
        let Some(Value::Array(entries)) = usage.pointer_mut(list) else {
            continue;
        };
        for entry in entries.iter_mut() {
            let owner_id = entry.pointer(owner).and_then(Value::as_u64);
            let owned_inside = inside(owner_id);
            let metrics_there =
                metrics && tree.rights(owner_id, grants).contains(&Right::ReadMetrics);
            let shown = owned_inside && (metrics_there || counted != "counters");
            if !shown && let Some(fields) = entry.as_object_mut() {
                fields.remove(counted);
            }
        }
    }
}

pub fn rights_for(shared: &Shared, queue: Option<u64>, grants: &[Grant]) -> BTreeSet<Right> {
    let (tree, _, _, _) = tree(shared);
    tree.rights(queue, grants)
}

fn missing() -> String {
    json!({"missing": "job"}).to_string()
}

pub fn tree_answer(shared: &Shared, grants: &[Grant]) -> Result<String, String> {
    let (tree, nodes, now, seq) = tree(shared);
    let nodes: Vec<Value> = nodes
        .into_iter()
        .filter(|node| {
            tree.rights(node.pointer("/object/id").and_then(Value::as_u64), grants)
                .contains(&Right::ReadLifecycle)
        })
        .map(|mut node| {
            scoped_node(&tree, &mut node, grants);
            node
        })
        .collect();
    Ok(json!({"seq": seq, "now_ms": now, "nodes": nodes}).to_string())
}

pub fn jobs_answer(shared: &Shared, args: &Args, grants: &[Grant]) -> Result<String, String> {
    let (tree, _, _, _) = tree(shared);
    let readable: Vec<&Grant> = grants
        .iter()
        .filter(|grant| grant.rights.contains(&Right::ReadLifecycle))
        .collect();
    let mut args = args.clone();
    let mut filter = match args.remove("filter") {
        None => Map::new(),
        Some(Value::Object(filter)) => filter,
        Some(_) => return Err(super::message("the filter of jobs is not an object")),
    };
    let subtree = match filter.get("subtree") {
        Some(Value::String(path)) => {
            let wanted = path.trim_matches('/');
            let id = tree
                .paths
                .iter()
                .find(|(_, known)| known.trim_matches('/') == wanted)
                .map(|(id, _)| *id)
                .ok_or_else(missing_scope)?;
            if !tree
                .rights(Some(id), grants)
                .contains(&Right::ReadLifecycle)
            {
                return Err(missing_scope());
            }
            id
        }
        Some(_) => {
            return Err(super::message(
                "`subtree` in the filter of jobs is not a string",
            ));
        }
        None => match readable.as_slice() {
            [only] => only.scope,
            _ => {
                return Err(crate::integrations::message(
                    "the bindings of this integration cover several parts of the tree; name one with filter.subtree",
                ));
            }
        },
    };
    let rights = tree.rights(Some(subtree), grants);
    if !rights.contains(&Right::ReadSpec)
        && ["labels", "session", "actor_uid", "text"]
            .iter()
            .any(|member| filter.contains_key(*member))
    {
        return Err(crate::integrations::message(
            "filtering by labels, session, actor or text needs the right read:spec",
        ));
    }
    if !rights.contains(&Right::ReadMetrics)
        && args
            .get("order")
            .and_then(Value::as_str)
            .is_some_and(|order| order == "memory" || order == "cpu")
    {
        return Err(crate::integrations::message(
            "the orders memory and cpu need the right read:metrics",
        ));
    }
    filter.insert(
        "subtree".to_owned(),
        Value::String(tree.paths.get(&subtree).cloned().unwrap_or_default()),
    );
    args.insert("filter".to_owned(), Value::Object(filter));
    let answer = super::jobs::answer(shared, &args, None)?;
    let mut value: Value = serde_json::from_str(&answer).map_err(|error| error.to_string())?;
    if let Some(matching) = value.get_mut("matching").and_then(Value::as_object_mut) {
        matching.remove("ended_not_searched");
    }
    if let Some(fields) = value.as_object_mut() {
        fields.remove("reading");
    }
    if let Some(Value::Array(rows)) = value.get_mut("rows") {
        for row in rows.iter_mut() {
            let rights = tree.rights(row.get("queue_id").and_then(Value::as_u64), grants);
            *row = kept(row, &rights);
        }
    }
    Ok(value.to_string())
}

fn missing_scope() -> String {
    crate::integrations::message("that part of the tree is outside the scope of this integration")
}

pub fn job_answer(shared: &Shared, args: &Args, grants: &[Grant]) -> Result<String, String> {
    let answer = super::record::answer(shared, args)?;
    let mut value: Value = serde_json::from_str(&answer).map_err(|error| error.to_string())?;
    if value.get("missing").is_some() {
        return Ok(missing());
    }
    let (tree, _, _, _) = tree(shared);
    let rights = tree.rights(
        value.pointer("/row/queue_id").and_then(Value::as_u64),
        grants,
    );
    if !rights.contains(&Right::ReadLifecycle) {
        return Ok(missing());
    }
    let row = kept(value.get("row").unwrap_or(&Value::Null), &rights);
    let mut kept_answer = json!({
        "seq": value.get("seq").cloned().unwrap_or(Value::Null),
        "now_ms": value.get("now_ms").cloned().unwrap_or(Value::Null),
        "row": row,
    });
    if rights.contains(&Right::ReadSpec) {
        kept_answer["job"] = value.get_mut("job").map(Value::take).unwrap_or(Value::Null);
        kept_answer["predicted_start_ms"] = value
            .get_mut("predicted_start_ms")
            .map(Value::take)
            .unwrap_or(Value::Null);
    }
    if rights.contains(&Right::ReadMetrics) {
        kept_answer["confirmed"] = value
            .get_mut("confirmed")
            .map(Value::take)
            .unwrap_or(Value::Null);
        kept_answer["live"] = value
            .get_mut("live")
            .map(Value::take)
            .unwrap_or(Value::Null);
    }
    Ok(kept_answer.to_string())
}

pub fn processes_answer(shared: &Shared, args: &Args, grants: &[Grant]) -> Result<String, String> {
    let id = super::args::needed(args, "processes", "id")?;
    let mut ask = Map::new();
    ask.insert("id".to_owned(), json!(id));
    let record = super::record::answer(shared, &ask)?;
    let value: Value = serde_json::from_str(&record).map_err(|error| error.to_string())?;
    if value.get("missing").is_some() {
        return Ok(missing());
    }
    let (tree, _, _, _) = tree(shared);
    let rights = tree.rights(
        value.pointer("/row/queue_id").and_then(Value::as_u64),
        grants,
    );
    if !rights.contains(&Right::ReadLifecycle) {
        return Ok(missing());
    }
    if !rights.contains(&Right::ReadProcesses) {
        return Err(crate::integrations::message(
            "reading the processes of a Job needs the right read:processes",
        ));
    }
    super::processes::answer(shared, args)
}

pub struct Subscription {
    partial: bool,
    written: u64,
    jobs: BTreeSet<u64>,
    objects: BTreeSet<u64>,
}

pub fn subscribe(
    shared: &Shared,
    args: &Args,
    grants: &[Grant],
) -> Result<(String, Subscription), String> {
    if args.contains_key("after") || args.contains_key("interest") {
        return Err(crate::integrations::message(
            "an integration subscribes without after and interest; it receives a snapshot and then every change in its scope",
        ));
    }
    let partial = !crate::service::unfinished::ended_read();
    let seq = {
        let gathered = super::jobs::gathered(shared, |seen, _| super::changes::begin(seen.objects));
        gathered.seq
    };
    let (tree, nodes, now, _) = tree(shared);
    let nodes: Vec<Value> = nodes
        .into_iter()
        .filter(|node| {
            tree.rights(node.pointer("/object/id").and_then(Value::as_u64), grants)
                .contains(&Right::ReadLifecycle)
        })
        .map(|mut node| {
            scoped_node(&tree, &mut node, grants);
            node
        })
        .collect();
    let rows = match args.get("rows") {
        None => Map::new(),
        Some(Value::Object(rows)) => rows.clone(),
        Some(_) => {
            return Err(super::message(
                "`rows` in the arguments of subscribe must be an object with order, filter and limit",
            ));
        }
    };
    let page: Value = serde_json::from_str(&jobs_answer(shared, &rows, grants)?)
        .map_err(|error| error.to_string())?;
    let jobs = page
        .get("rows")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("id").and_then(Value::as_u64))
                .collect()
        })
        .unwrap_or_default();
    let objects = nodes
        .iter()
        .filter_map(|node| node.pointer("/object/id").and_then(Value::as_u64))
        .collect();
    let answer = json!({"snapshot": {
        "seq": seq,
        "started_ms": crate::operations::health::start(),
        "now_ms": now,
        "tree": {"nodes": nodes},
        "page": page,
    }});
    Ok((
        answer.to_string(),
        Subscription {
            partial,
            written: seq,
            jobs,
            objects,
        },
    ))
}

impl Subscription {
    pub fn pump(&mut self, shared: &Shared, grants: &[Grant]) -> Result<Vec<String>, &'static str> {
        if self.partial && crate::service::unfinished::ended_read() {
            return Err("caught_up");
        }
        let mut out = Vec::new();
        let (tree, _, _, _) = tree(shared);
        loop {
            let lines = match super::changes::since(self.written, 256) {
                super::changes::Since::Gone => return Err("slow"),
                super::changes::Since::Lines(lines) if lines.is_empty() => break,
                super::changes::Since::Lines(lines) => lines,
            };
            for (seq, line, _) in lines {
                self.written = seq;
                let Ok(mut value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                match value.get("push").and_then(Value::as_str) {
                    Some("job") => {
                        let id = value.pointer("/row/id").and_then(Value::as_u64);
                        let rights = tree.rights(
                            value.pointer("/row/queue_id").and_then(Value::as_u64),
                            grants,
                        );
                        if rights.contains(&Right::ReadLifecycle) {
                            let row = kept(value.get("row").unwrap_or(&Value::Null), &rights);
                            value["row"] = row;
                            self.jobs.extend(id);
                            out.push(value.to_string());
                        } else if let Some(id) = id.filter(|id| self.jobs.remove(id)) {
                            out.push(json!({"push": "job_removed", "seq": seq, "at_ms": value.get("at_ms"), "id": id, "reason": "out_of_scope"}).to_string());
                        }
                    }
                    Some("job_removed")
                        if value
                            .get("id")
                            .and_then(Value::as_u64)
                            .is_some_and(|id| self.jobs.remove(&id)) =>
                    {
                        out.push(value.to_string());
                    }
                    Some("object") => {
                        let id = value.pointer("/node/object/id").and_then(Value::as_u64);
                        if tree.rights(id, grants).contains(&Right::ReadLifecycle) {
                            self.objects.extend(id);
                            if let Some(node) = value.get_mut("node") {
                                scoped_node(&tree, node, grants);
                            }
                            out.push(value.to_string());
                        } else if let Some(id) = id.filter(|id| self.objects.remove(id)) {
                            out.push(json!({"push": "object_removed", "seq": seq, "at_ms": value.get("at_ms"), "id": id, "reason": "out_of_scope"}).to_string());
                        }
                    }
                    Some("object_removed")
                        if value
                            .get("id")
                            .and_then(Value::as_u64)
                            .is_some_and(|id| self.objects.remove(&id)) =>
                    {
                        out.push(value.to_string());
                    }
                    _ => {}
                }
            }
        }
        Ok(out)
    }
}
