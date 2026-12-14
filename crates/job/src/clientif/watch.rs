use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::daemon::{Claimed, Shared};
use crate::streams::Source as Recorded;
use crate::streams::reader::Reader;

use super::{message, send};

pub const WATCHES: usize = 8;
pub const ROWS: u64 = 1000;
pub const EVERY: Duration = Duration::from_millis(1000);
pub const ENTRIES: usize = 200;
const COMMAND: usize = 80;
const WIDE: usize = 4096;
const PIECES: usize = 64;
const STREAMS: [&str; 6] = [
    "all",
    "stdout",
    "stderr",
    "terminal",
    "combined",
    "diagnostic",
];

pub type Pushes = Arc<Mutex<VecDeque<String>>>;

#[derive(Clone, Debug, PartialEq)]
pub enum Table {
    Jobs(Map<String, Value>),
    Queues,
    Output(Output),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub id: u64,
    pub attempt: Option<u64>,
    pub streams: Option<Vec<String>>,
}

pub enum Chunk {
    Text(String, Vec<u8>),
    Gap(u64),
}

pub struct Piece {
    pub chunks: Vec<Chunk>,
    pub ended: bool,
    pub error: Option<String>,
}

pub trait Tail {
    fn more(&mut self) -> Result<Piece, String>;
}

pub type Cells = Map<String, Value>;

#[derive(Debug, PartialEq)]
pub struct Read {
    pub rows: Vec<(String, Cells)>,
    pub total: u64,
}

pub trait Source {
    fn read(&mut self, table: &Table, limit: u64) -> Result<Read, String>;
    fn want(&mut self, ids: &BTreeSet<u64>);
    fn samples(&mut self, ids: &BTreeSet<u64>) -> HashMap<u64, Value>;
    fn follow(&mut self, output: &Output) -> Result<Box<dyn Tail>, String>;
    fn allowed(&mut self, line: &[String]) -> Result<(), String>;
}

struct Grown {
    tail: Box<dyn Tail>,
    partial: BTreeMap<String, Vec<u8>>,
    number: u64,
    ended: Option<String>,
}

struct Own {
    id: u64,
    table: Table,
    limit: u64,
    seq: u64,
    rows: BTreeMap<String, Cells>,
    interest: BTreeSet<String>,
    cpu: HashMap<u64, (u64, u64)>,
    read: Instant,
    told: Instant,
    grown: Option<Grown>,
}

pub struct Watches {
    own: Vec<Own>,
    domain: BTreeMap<u64, Forwarded>,
    pushes: Pushes,
}

fn words_of(args: &Map<String, Value>) -> Vec<String> {
    args.get("words")
        .and_then(Value::as_array)
        .map(|words| {
            words
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn keys_of(value: Option<&Value>) -> BTreeSet<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|key| match key {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .collect()
}

pub fn line_of(table: &Table) -> Vec<String> {
    let words: &[&str] = match table {
        Table::Jobs(_) => &["job"],
        Table::Queues => &["queue"],
        Table::Output(output) => {
            return vec!["job".to_owned(), output.id.to_string(), "output".to_owned()];
        }
    };
    words.iter().map(|word| (*word).to_owned()).collect()
}

pub fn table_of(words: &[String]) -> Result<Table, String> {
    let Some((last, line)) = words.split_last() else {
        return Err(message(
            "a watch needs the words of a line that ends in view",
        ));
    };
    if last != "view" {
        return Err(message(
            "a watch needs the words of a line that ends in view",
        ));
    }
    match line.first().map(String::as_str) {
        Some("queue") if line.len() == 1 => Ok(Table::Queues),
        Some("job") if line.get(2).map(String::as_str) == Some("output") => {
            output_args(&line[1..]).map(Table::Output)
        }
        Some("job") => jobs_args(&line[1..]).map(Table::Jobs),
        _ => Err(message("this line declares no view")),
    }
}

fn jobs_args(words: &[String]) -> Result<Map<String, Value>, String> {
    let mut args = Map::new();
    let mut filter = Map::new();
    let mut states = Vec::new();
    let mut labels = Map::new();
    let mut at = 0;
    while at < words.len() {
        let value = words.get(at + 1).cloned();
        let Some(value) = value else {
            return Err(message("`{word}` needs a value").replace("{word}", &words[at]));
        };
        match words[at].as_str() {
            "state" => states.push(Value::from(value)),
            "queue" => {
                filter.insert("subtree".to_owned(), Value::from(value));
            }
            "order" => {
                args.insert("order".to_owned(), Value::from(value));
            }
            "label" => {
                let (key, text) = value.split_once('=').unwrap_or((&value, ""));
                labels.insert(key.to_owned(), Value::from(text));
            }
            other => {
                return Err(message(
                    "a Job view takes state, queue, order and label, not `{word}`",
                )
                .replace("{word}", other));
            }
        }
        at += 2;
    }
    if !states.is_empty() {
        filter.insert("states".to_owned(), Value::Array(states));
    }
    if !labels.is_empty() {
        filter.insert("labels".to_owned(), Value::Object(labels));
    }
    if !filter.is_empty() {
        args.insert("filter".to_owned(), Value::Object(filter));
    }
    Ok(args)
}

fn output_args(words: &[String]) -> Result<Output, String> {
    let id = words
        .first()
        .and_then(|word| word.parse().ok())
        .ok_or_else(|| message("an output view needs the number of a Job"))?;
    let mut output = Output {
        id,
        attempt: None,
        streams: None,
    };
    let mut at = 2;
    while at < words.len() {
        let word = words[at].as_str();
        if word == "follow" {
            at += 1;
            continue;
        }
        let Some(value) = words.get(at + 1) else {
            return Err(message("`{word}` needs a value").replace("{word}", word));
        };
        match word {
            "stream" if STREAMS.contains(&value.as_str()) => {
                output.streams = (value != "all").then(|| vec![value.clone()]);
            }
            "stream" => {
                return Err(
                    message("`stream` takes {streams}").replace("{streams}", &STREAMS.join(", "))
                );
            }
            "attempt" => {
                output.attempt = Some(
                    value
                        .parse()
                        .map_err(|_| message("`attempt` needs a whole number"))?,
                );
            }
            other => {
                return Err(message(
                    "an output view takes follow, stream and attempt, not `{word}`",
                )
                .replace("{word}", other));
            }
        }
        at += 2;
    }
    Ok(output)
}

pub fn printable(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text
        .rsplit('\r')
        .find(|part| !part.is_empty())
        .unwrap_or("");
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => {
                let width = out.chars().count();
                out.push_str(&" ".repeat(8 - width % 8));
            }
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

impl Grown {
    fn entry(&mut self, stream: &str, line: String) -> (String, Cells) {
        self.number += 1;
        let mut cells = Cells::new();
        cells.insert("number".to_owned(), Value::from(self.number));
        cells.insert("stream".to_owned(), Value::from(stream));
        cells.insert("line".to_owned(), Value::from(line));
        (self.number.to_string(), cells)
    }

    fn take(&mut self, piece: Piece) -> Vec<(String, Cells)> {
        let mut entries = Vec::new();
        for chunk in piece.chunks {
            match chunk {
                Chunk::Gap(bytes) => {
                    entries.push(self.entry("gap", format!("{bytes} bytes not kept")));
                }
                Chunk::Text(stream, bytes) => {
                    let mut held = self.partial.remove(&stream).unwrap_or_default();
                    for byte in bytes {
                        if byte != b'\n' {
                            held.push(byte);
                        }
                        if byte == b'\n' || held.len() >= WIDE {
                            entries.push(self.entry(&stream, printable(&held)));
                            held.clear();
                        }
                    }
                    if !held.is_empty() {
                        self.partial.insert(stream, held);
                    }
                }
            }
        }
        if piece.ended {
            for (stream, held) in std::mem::take(&mut self.partial) {
                entries.push(self.entry(&stream, printable(&held)));
            }
            self.ended = Some(
                piece
                    .error
                    .unwrap_or_else(|| message("the output of the Job is complete")),
            );
        }
        entries
    }

    fn grow(&mut self, pieces: usize) -> Result<Vec<(String, Cells)>, String> {
        let mut entries = Vec::new();
        for _ in 0..pieces {
            let piece = self.tail.more()?;
            let quiet = piece.chunks.is_empty();
            entries.extend(self.take(piece));
            if quiet || self.ended.is_some() {
                break;
            }
        }
        Ok(entries)
    }
}

pub fn sampled(entries: Vec<(String, Cells)>) -> (Vec<(String, Cells)>, u64, u64) {
    let count = entries.len();
    if count <= ENTRIES {
        return (entries, 0, 1);
    }
    let every = count.div_ceil(ENTRIES);
    let kept: Vec<(String, Cells)> = entries
        .into_iter()
        .enumerate()
        .filter(|(at, _)| (count - 1 - at).is_multiple_of(every))
        .map(|(_, entry)| entry)
        .collect();
    let left_out = (count - kept.len()) as u64;
    (kept, left_out, every as u64)
}

pub fn job_rows(answer: &Value) -> Read {
    let rows = answer
        .get("rows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row.get("id")?.as_u64()?;
            let command: String = row
                .get("argv")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(COMMAND)
                .collect();
            let mut cells = Map::new();
            cells.insert("id".to_owned(), Value::from(id.to_string()));
            for field in ["state", "queue"] {
                cells.insert(
                    field.to_owned(),
                    row.get(field).cloned().unwrap_or(Value::Null),
                );
            }
            cells.insert("command".to_owned(), Value::from(command));
            Some((id.to_string(), cells))
        })
        .collect();
    let total = answer
        .pointer("/matching/total")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Read { rows, total }
}

pub fn queue_rows(nodes: &[Value]) -> Read {
    let rows: Vec<(String, Cells)> = nodes
        .iter()
        .filter_map(|node| {
            let path = node.get("path")?.as_str()?;
            if path.is_empty() {
                return None;
            }
            let depth = |state: &str| {
                node.pointer(&format!("/depth/{state}"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            };
            let object = node.get("object");
            let flag = |name: &str| {
                object
                    .and_then(|object| object.get(name))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            };
            let state: Vec<&str> = [
                ("paused", "suspended"),
                ("closed", "closed"),
                ("draining", "draining"),
            ]
            .into_iter()
            .filter(|(name, _)| flag(name))
            .map(|(_, word)| word)
            .collect();
            let mut cells = Map::new();
            cells.insert("name".to_owned(), Value::from(path));
            cells.insert(
                "kind".to_owned(),
                object
                    .and_then(|object| object.get("kind"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            cells.insert(
                "running".to_owned(),
                Value::from(depth("starting") + depth("running") + depth("stopping")),
            );
            cells.insert("queued".to_owned(), Value::from(depth("queued")));
            cells.insert("held".to_owned(), Value::from(depth("held")));
            cells.insert(
                "max-running".to_owned(),
                node.pointer("/use/running/limits/0/limit")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            cells.insert(
                "state".to_owned(),
                Value::from(if state.is_empty() {
                    "open".to_owned()
                } else {
                    state.join(", ")
                }),
            );
            Some((path.to_owned(), cells))
        })
        .collect();
    let total = rows.len() as u64;
    Read { rows, total }
}

pub fn changed(before: &Cells, after: &Cells) -> Cells {
    after
        .iter()
        .filter(|(field, value)| before.get(*field) != Some(*value))
        .map(|(field, value)| (field.clone(), value.clone()))
        .collect()
}

pub fn cpu_percent(before: Option<(u64, u64)>, cpu_ms: u64, at_ms: u64) -> Option<f64> {
    let (was_ms, was_at) = before?;
    let spent = cpu_ms.checked_sub(was_ms)?;
    let passed = at_ms.checked_sub(was_at).filter(|passed| *passed > 0)?;
    Some((spent as f64 * 1000.0 / passed as f64).round() / 10.0)
}

fn snapshot_line(id: u64, read: &Read) -> String {
    let rows: Vec<Value> = read
        .rows
        .iter()
        .map(|(key, cells)| json!({"key": key, "cells": cells, "staged": false, "changed": []}))
        .collect();
    json!({"re": id, "ok": {"snapshot": {"seq": 0, "total": read.total.max(read.rows.len() as u64), "rows": rows}}})
        .to_string()
}

fn refused(id: u64, text: &str) -> String {
    json!({"re": id, "error": {"message": text}}).to_string()
}

impl Own {
    fn entries(&mut self, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        let Some(grown) = self.grown.as_mut() else {
            return lines;
        };
        if now.duration_since(self.read) >= EVERY && grown.ended.is_none() {
            self.read = now;
            match grown.grow(PIECES) {
                Ok(entries) if !entries.is_empty() => {
                    let (entries, left_out, sample) = sampled(entries);
                    let entries: Vec<Value> = entries
                        .into_iter()
                        .map(|(key, cells)| json!({"key": key, "cells": cells}))
                        .collect();
                    lines.push(
                        json!({"watch": self.id, "push": "entries", "entries": entries,
                            "left_out": left_out, "sample": sample})
                        .to_string(),
                    );
                }
                Ok(_) => {}
                Err(text) => grown.ended = Some(text),
            }
        }
        if let Some(reason) = &grown.ended {
            lines.push(json!({"watch": self.id, "push": "ended", "reason": reason}).to_string());
        } else if lines.is_empty() && now.duration_since(self.told) >= EVERY {
            lines.push(
                json!({"watch": self.id, "push": "heartbeat", "at_ms": crate::shim::now_ms()})
                    .to_string(),
            );
        }
        if !lines.is_empty() {
            self.told = now;
        }
        lines
    }

    fn pushes(&mut self, source: &mut dyn Source, now: Instant) -> Vec<String> {
        if self.grown.is_some() {
            return self.entries(now);
        }
        let mut lines = Vec::new();
        if now.duration_since(self.read) >= EVERY {
            self.read = now;
            match source.read(&self.table, self.limit) {
                Ok(read) => {
                    let fresh: BTreeMap<String, Cells> = read.rows.into_iter().collect();
                    let gone: Vec<String> = self
                        .rows
                        .keys()
                        .filter(|key| !fresh.contains_key(*key))
                        .cloned()
                        .collect();
                    for key in gone {
                        self.seq += 1;
                        lines.push(
                            json!({"watch": self.id, "push": "gone", "seq": self.seq, "key": key})
                                .to_string(),
                        );
                    }
                    for (key, cells) in &fresh {
                        let cells = match self.rows.get(key) {
                            Some(before) => changed(before, cells),
                            None => cells.clone(),
                        };
                        if cells.is_empty() {
                            continue;
                        }
                        self.seq += 1;
                        let changed: Vec<&String> = cells.keys().collect();
                        lines.push(
                            json!({"watch": self.id, "push": "row", "seq": self.seq,
                                "row": {"key": key, "cells": cells, "staged": false, "changed": changed}})
                            .to_string(),
                        );
                    }
                    self.rows = fresh;
                }
                Err(text) => {
                    lines.push(
                        json!({"watch": self.id, "push": "ended", "reason": text}).to_string(),
                    );
                }
            }
            if matches!(self.table, Table::Jobs(_)) {
                let ids: BTreeSet<u64> = self
                    .interest
                    .iter()
                    .filter_map(|key| key.parse().ok())
                    .collect();
                let samples = source.samples(&ids);
                let mut sampled = Vec::new();
                let mut at = 0;
                for id in &ids {
                    let Some(sample) = samples.get(id) else {
                        continue;
                    };
                    let at_ms = sample.get("cpu_at_ms").and_then(Value::as_u64).unwrap_or(0);
                    at = at.max(at_ms);
                    let cpu_ms = sample.get("cpu_ms").and_then(Value::as_u64);
                    let cpu = cpu_ms.and_then(|cpu_ms| {
                        let rate = cpu_percent(self.cpu.get(id).copied(), cpu_ms, at_ms);
                        self.cpu.insert(*id, (cpu_ms, at_ms));
                        rate
                    });
                    sampled.push(json!({"key": id.to_string(), "cells": {
                        "cpu": cpu,
                        "memory": sample.get("memory").filter(|memory| memory.is_u64()),
                    }}));
                }
                self.cpu.retain(|id, _| ids.contains(id));
                if !sampled.is_empty() {
                    lines.push(
                        json!({"watch": self.id, "push": "sampled", "at_ms": at, "rows": sampled})
                            .to_string(),
                    );
                }
            }
        }
        if lines.is_empty() && now.duration_since(self.told) >= EVERY {
            lines.push(
                json!({"watch": self.id, "push": "heartbeat", "at_ms": crate::shim::now_ms()})
                    .to_string(),
            );
        }
        if !lines.is_empty() {
            self.told = now;
        }
        lines
    }
}

impl Watches {
    pub fn new() -> Watches {
        Watches {
            own: Vec::new(),
            domain: BTreeMap::new(),
            pushes: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn count(&self) -> usize {
        self.own.len() + self.domain.len()
    }

    fn holds(&self, id: u64) -> bool {
        self.domain.contains_key(&id) || self.own.iter().any(|own| own.id == id)
    }

    pub fn watch(
        &mut self,
        source: &mut dyn Source,
        domain: Option<(&Shared, &Claimed)>,
        id: u64,
        args: &Map<String, Value>,
    ) -> String {
        if self.holds(id) {
            self.end(id, domain);
        }
        if self.count() >= WATCHES {
            return refused(
                id,
                &message("at most {limit} views watch on one channel; close one")
                    .replace("{limit}", &WATCHES.to_string()),
            );
        }
        let words = words_of(args);
        let limit = args
            .get("rows")
            .and_then(|rows| rows.get("limit"))
            .and_then(Value::as_u64)
            .unwrap_or(ROWS);
        if limit > ROWS {
            return refused(
                id,
                &message("a view holds at most {limit} rows").replace("{limit}", &ROWS.to_string()),
            );
        }
        let interest = keys_of(args.get("interest"));
        if let Some((shared, claimed)) = domain {
            return match forward(
                shared,
                claimed,
                &words,
                args.get("rows"),
                &interest,
                args.get("points").and_then(Value::as_u64),
            ) {
                Ok((snapshot, forwarded)) => {
                    self.domain.insert(id, forwarded);
                    json!({"re": id, "ok": {"snapshot": snapshot}}).to_string()
                }
                Err(text) => refused(id, &text),
            };
        }
        let table = match table_of(&words) {
            Ok(table) => table,
            Err(text) => return refused(id, &text),
        };
        if let Err(text) = source.allowed(&line_of(&table)) {
            return refused(id, &text);
        }
        let mut grown = None;
        let read = match &table {
            Table::Output(output) => {
                let mut followed = match source.follow(output) {
                    Ok(tail) => Grown {
                        tail,
                        partial: BTreeMap::new(),
                        number: 0,
                        ended: None,
                    },
                    Err(text) => return refused(id, &text),
                };
                let mut rows = VecDeque::new();
                for _ in 0..PIECES {
                    let entries = match followed.grow(PIECES) {
                        Ok(entries) => entries,
                        Err(text) => return refused(id, &text),
                    };
                    let quiet = entries.is_empty();
                    for entry in entries {
                        rows.push_back(entry);
                        if rows.len() as u64 > limit {
                            rows.pop_front();
                        }
                    }
                    if quiet || followed.ended.is_some() {
                        break;
                    }
                }
                let total = followed.number;
                grown = Some(followed);
                Read {
                    rows: rows.into(),
                    total,
                }
            }
            table => match source.read(table, limit) {
                Ok(read) => read,
                Err(text) => return refused(id, &text),
            },
        };
        let line = snapshot_line(id, &read);
        let now = Instant::now();
        self.own.push(Own {
            id,
            table,
            limit,
            seq: 0,
            rows: if grown.is_some() {
                BTreeMap::new()
            } else {
                read.rows.into_iter().collect()
            },
            interest,
            cpu: HashMap::new(),
            read: now,
            told: now,
            grown,
        });
        line
    }

    pub fn interest(
        &mut self,
        _domain: Option<(&Shared, &Claimed)>,
        id: u64,
        args: &Map<String, Value>,
    ) -> String {
        let of = args.get("of").and_then(Value::as_u64).unwrap_or(0);
        let keys = keys_of(args.get("keys"));
        if let Some(forwarded) = self.domain.get_mut(&of) {
            forward_interest(forwarded, &keys);
        } else if let Some(own) = self.own.iter_mut().find(|own| own.id == of) {
            own.interest = keys;
        } else {
            return refused(id, &message("no view watches with that id"));
        }
        json!({"re": id, "ok": {}}).to_string()
    }

    pub fn end(&mut self, of: u64, _domain: Option<(&Shared, &Claimed)>) -> bool {
        if let Some(forwarded) = self.domain.remove(&of) {
            forward_end(&forwarded);
            return true;
        }
        let before = self.own.len();
        self.own.retain(|own| own.id != of);
        self.own.len() < before
    }

    pub fn tick(
        &mut self,
        source: &mut dyn Source,
        domain: Option<(&Shared, &Claimed)>,
        writer: &mut UnixStream,
    ) -> io::Result<()> {
        if let Some((shared, claimed)) = domain {
            let mut gone = Vec::new();
            for (&of, forwarded) in &mut self.domain {
                if !forward_tick(shared, claimed, of, forwarded, &self.pushes) {
                    gone.push(of);
                }
            }
            for of in gone {
                self.domain.remove(&of);
            }
        }
        let queued: Vec<String> = self
            .pushes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .collect();
        for line in queued {
            if let Some(of) = serde_json::from_str::<Value>(&line)
                .ok()
                .filter(|pushed| pushed.get("push").and_then(Value::as_str) == Some("ended"))
                .and_then(|pushed| pushed.get("watch").and_then(Value::as_u64))
            {
                self.domain.remove(&of);
            }
            send(writer, &line)?;
        }
        let mut refused = Vec::new();
        for own in &self.own {
            if let Err(reason) = source.allowed(&line_of(&own.table)) {
                send(
                    writer,
                    &json!({"watch": own.id, "push": "ended", "reason": reason}).to_string(),
                )?;
                refused.push(own.id);
            }
        }
        self.own.retain(|own| !refused.contains(&own.id));
        let now = Instant::now();
        let wanted: BTreeSet<u64> = self
            .own
            .iter()
            .filter(|own| matches!(own.table, Table::Jobs(_)))
            .flat_map(|own| own.interest.iter().filter_map(|key| key.parse().ok()))
            .collect();
        source.want(&wanted);
        let mut ended = Vec::new();
        for own in &mut self.own {
            for line in own.pushes(source, now) {
                if line.contains("\"push\":\"ended\"") {
                    ended.push(own.id);
                }
                send(writer, &line)?;
            }
        }
        self.own.retain(|own| !ended.contains(&own.id));
        Ok(())
    }

    pub fn close(&mut self, _domain: Option<(&Shared, &Claimed)>) {
        for (_, forwarded) in std::mem::take(&mut self.domain) {
            forward_end(&forwarded);
        }
        self.own.clear();
    }
}

pub struct Served<'a> {
    pub shared: &'a Arc<Shared>,
    pub uid: u32,
    pub mandate: Option<u64>,
    pub sampler: &'a mut Option<super::sample::Watch>,
}

impl Served<'_> {
    fn own(&self, ids: &BTreeSet<u64>) -> BTreeSet<u64> {
        let viewer = crate::users::restricted(self.uid);
        ids.iter()
            .copied()
            .filter(|id| !self.shared.foreign(*id, viewer))
            .collect()
    }
}

impl Source for Served<'_> {
    fn read(&mut self, table: &Table, limit: u64) -> Result<Read, String> {
        match table {
            Table::Jobs(args) => {
                let mut args = args.clone();
                args.insert(
                    "limit".to_owned(),
                    Value::from(limit.min(super::jobs::PAGE)),
                );
                let answer =
                    super::jobs::answer(self.shared, &args, crate::users::restricted(self.uid))?;
                let answer: Value = serde_json::from_str(&answer).map_err(|e| e.to_string())?;
                Ok(job_rows(&answer))
            }
            Table::Queues => {
                let (nodes, _, _) =
                    super::tree::nodes(self.shared, crate::users::restricted(self.uid));
                let mut read = queue_rows(&nodes);
                read.rows.truncate(limit as usize);
                Ok(read)
            }
            Table::Output(_) => Err(message("an output view is followed, not read")),
        }
    }

    fn follow(&mut self, output: &Output) -> Result<Box<dyn Tail>, String> {
        if self
            .shared
            .foreign(output.id, crate::users::restricted(self.uid))
        {
            return Err(crate::users::foreign_job(output.id));
        }
        let (job, loaded) = match super::record::chosen(self.shared, output.id, output.attempt) {
            super::record::Chosen::Absent(_) => {
                return Err(message("there is no Job {id}").replace("{id}", &output.id.to_string()));
            }
            super::record::Chosen::Attempt { job, loaded, .. } => (job, loaded),
        };
        let reader =
            Reader::open(&loaded.store, output.id, Some(job.attempt)).map_err(|error| {
                message("the recorded output of Job {id} cannot be read: {error}")
                    .replace("{id}", &output.id.to_string())
                    .replace("{error}", &error.to_string())
            })?;
        Ok(Box::new(Followed {
            id: output.id,
            reader,
            streams: output.streams.clone(),
        }))
    }

    fn allowed(&mut self, line: &[String]) -> Result<(), String> {
        let carried = super::route::checked(line, true)?;
        match self.mandate {
            Some(mandate) => super::route::within(self.shared, mandate, &carried),
            None => Ok(()),
        }
    }

    fn want(&mut self, ids: &BTreeSet<u64>) {
        let ids = self.own(ids);
        match self.sampler.as_ref() {
            Some(sampler) => {
                *sampler
                    .interest
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = ids;
            }
            None if !ids.is_empty() => {
                *self.sampler = super::sample::watch(self.shared, self.uid, ids);
            }
            None => {}
        }
    }

    fn samples(&mut self, ids: &BTreeSet<u64>) -> HashMap<u64, Value> {
        let Some(board) = super::sample::board() else {
            return HashMap::new();
        };
        self.own(ids)
            .iter()
            .filter_map(|id| {
                let entry = board.live.get(id)?;
                Some((*id, serde_json::from_str(&entry.body).ok()?))
            })
            .collect()
    }
}

struct Followed {
    id: u64,
    reader: Reader,
    streams: Option<Vec<String>>,
}

impl Tail for Followed {
    fn more(&mut self) -> Result<Piece, String> {
        let batch = self.reader.read().map_err(|error| {
            message("the recorded output of Job {id} cannot be read: {error}")
                .replace("{id}", &self.id.to_string())
                .replace("{error}", &error.to_string())
        })?;
        let chunks = batch
            .records
            .into_iter()
            .filter_map(|record| match record.source {
                Recorded::Gap => Some(Chunk::Gap(record.gap_counts().1)),
                Recorded::End => None,
                source => {
                    let name = super::output::name(source);
                    let wanted = self
                        .streams
                        .as_ref()
                        .is_none_or(|streams| streams.iter().any(|stream| stream == name));
                    wanted.then(|| Chunk::Text(name.to_owned(), record.bytes))
                }
            })
            .collect();
        Ok(Piece {
            chunks,
            ended: batch.complete,
            error: batch.error,
        })
    }
}

const QUEUED_LIMIT: usize = 10_000;

pub struct Forwarded {
    known: crate::daemon::management_domains::Known,
    token: String,
    words: Vec<String>,
    interest: Option<Vec<String>>,
    area: String,
    action: String,
}

fn queue(pushes: &Pushes, of: u64, mut push: Value) -> bool {
    let mut queued = pushes
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if queued.len() >= QUEUED_LIMIT {
        queued.push_back(
            json!({"watch": of, "push": "ended", "reason": message("the view fell more than {limit} lines behind; open it again").replace("{limit}", &QUEUED_LIMIT.to_string())})
                .to_string(),
        );
        return false;
    }
    push["watch"] = json!(of);
    queued.push_back(push.to_string());
    true
}

fn forward(
    shared: &Shared,
    claimed: &Claimed,
    words: &[String],
    rows: Option<&Value>,
    interest: &BTreeSet<String>,
    points: Option<u64>,
) -> Result<(Value, Forwarded), String> {
    let rows: job_domain::Window = serde_json::from_value(
        rows.cloned()
            .unwrap_or_else(|| json!({"offset": 0, "limit": ROWS})),
    )
    .map_err(|error| error.to_string())?;
    let points = points.map(job_domain::Points::try_from).transpose()?;
    let started = crate::daemon::management_domains::watch_open(
        shared,
        words,
        claimed,
        rows,
        interest.iter().cloned().collect(),
        points,
    )?;
    let forwarded = Forwarded {
        known: started.known,
        token: started.token,
        words: words.to_vec(),
        interest: None,
        area: started.area,
        action: started.action,
    };
    Ok((started.snapshot, forwarded))
}

fn forward_interest(forwarded: &mut Forwarded, keys: &BTreeSet<String>) {
    forwarded.interest = Some(keys.iter().cloned().collect());
}

fn forward_end(forwarded: &Forwarded) {
    let _ = crate::daemon::management_domains::watch_next(
        &forwarded.known,
        &forwarded.token,
        None,
        true,
    );
}

fn forward_tick(
    shared: &Shared,
    claimed: &Claimed,
    of: u64,
    forwarded: &mut Forwarded,
    pushes: &Pushes,
) -> bool {
    if let Err(reason) = crate::daemon::management_domains::mandate_allows(
        shared,
        claimed.mandate,
        &forwarded.area,
        &forwarded.action,
    ) {
        forward_end(forwarded);
        queue(pushes, of, json!({"push": "ended", "reason": reason}));
        return false;
    }
    let interest = forwarded.interest.take();
    match crate::daemon::management_domains::watch_next(
        &forwarded.known,
        &forwarded.token,
        interest,
        false,
    ) {
        Ok((lines, persons)) => {
            if !persons.is_empty() {
                crate::durability::audit::domain_read(
                    claimed.uid,
                    Some(claimed.person.as_str()),
                    Some(claimed.session.as_str()),
                    &forwarded.words,
                    &persons,
                );
            }
            follow_pushes(forwarded, of, lines, pushes)
        }
        Err(reason) => {
            queue(pushes, of, json!({"push": "ended", "reason": reason}));
            false
        }
    }
}

fn follow_pushes(forwarded: &Forwarded, of: u64, lines: Vec<Value>, pushes: &Pushes) -> bool {
    for line in lines {
        let ended = line.get("push").and_then(Value::as_str) == Some("ended");
        if !queue(pushes, of, line) {
            forward_end(forwarded);
            return false;
        }
        if ended {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn a_domain_watch_ends_when_the_channel_queue_holds_ten_thousand_lines() {
        let pushes: Pushes = Arc::new(Mutex::new(VecDeque::new()));
        for n in 0..QUEUED_LIMIT {
            assert!(queue(&pushes, 4, json!({"push": "heartbeat", "at_ms": n})));
        }
        assert!(!queue(&pushes, 4, json!({"push": "heartbeat", "at_ms": 0})));
        let queued = pushes.lock().map(|q| q.clone()).unwrap_or_default();
        assert_eq!(queued.len(), QUEUED_LIMIT + 1);
        let last: Value =
            serde_json::from_str(queued.back().map_or("", String::as_str)).unwrap_or_default();
        assert_eq!(
            (last["watch"].as_u64(), last["push"].as_str()),
            (Some(4), Some("ended"))
        );
        let first: Value =
            serde_json::from_str(queued.front().map_or("", String::as_str)).unwrap_or_default();
        assert_eq!(first["watch"], 4);
    }

    type Asked = Arc<Mutex<Vec<job_domain::Request>>>;

    fn fake_domain(tag: &str, connections: usize) -> Option<(std::path::PathBuf, Asked)> {
        let directory =
            std::env::temp_dir().join(format!("job-forward-{tag}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&directory);
        let socket = directory.join("domain.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = std::os::unix::net::UnixListener::bind(&socket).ok()?;
        let asked: Asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        std::thread::spawn(move || {
            for _ in 0..connections {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut handle = |request: job_domain::Request| {
                    if let Ok(mut seen) = seen.lock() {
                        seen.push(request);
                    }
                    job_domain::Answer::Pushed {
                        pushes: job_domain::PushList::default(),
                        persons: Vec::new(),
                    }
                };
                let _ = job_domain::serve_connection(stream, &mut handle);
            }
        });
        Some((socket, asked))
    }

    fn forwarded_at(socket: &std::path::Path, token: &str) -> Forwarded {
        Forwarded {
            known: crate::daemon::management_domains::Known {
                name: "firewall".to_owned(),
                socket: socket.to_path_buf(),
                areas: vec!["firewall".to_owned()],
                queues: None,
                submits: Vec::new(),
                job: Some(7),
                phase: "running".to_owned(),
            },
            token: token.to_owned(),
            words: words("firewall zone show view"),
            interest: None,
            area: "firewall zone".to_owned(),
            action: "show".to_owned(),
        }
    }

    fn ended_tokens(asked: &Asked, count: usize) -> Vec<String> {
        for _ in 0..200 {
            let found: Vec<String> = asked
                .lock()
                .map(|seen| {
                    seen.iter()
                        .filter_map(|request| match request {
                            job_domain::Request::WatchNext {
                                watch, end: true, ..
                            } => Some(watch.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if found.len() >= count {
                return found;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Vec::new()
    }

    #[test]
    fn two_connections_watching_the_same_id_end_each_their_own_domain_watch() {
        let Some((socket, asked)) = fake_domain("two", 2) else {
            return;
        };
        let mut first = Watches::new();
        let mut second = Watches::new();
        first.domain.insert(1, forwarded_at(&socket, "w-first"));
        second.domain.insert(1, forwarded_at(&socket, "w-second"));
        assert!(first.end(1, None));
        assert!(!first.holds(1));
        assert!(second.holds(1));
        assert_eq!(ended_tokens(&asked, 1), vec!["w-first".to_owned()]);
        second.close(None);
        assert_eq!(
            ended_tokens(&asked, 2),
            vec!["w-first".to_owned(), "w-second".to_owned()]
        );
    }

    #[test]
    fn a_domain_watch_that_overflows_the_queue_is_ended_at_the_domain_too() {
        let Some((socket, asked)) = fake_domain("overflow", 1) else {
            return;
        };
        let pushes: Pushes = Arc::new(Mutex::new(VecDeque::new()));
        for n in 0..QUEUED_LIMIT {
            queue(&pushes, 9, json!({"push": "heartbeat", "at_ms": n}));
        }
        let forwarded = forwarded_at(&socket, "w-full");
        assert!(!follow_pushes(
            &forwarded,
            9,
            vec![json!({"push": "heartbeat", "at_ms": 1})],
            &pushes
        ));
        assert_eq!(ended_tokens(&asked, 1), vec!["w-full".to_owned()]);
        let mut fresh: Pushes = Arc::new(Mutex::new(VecDeque::new()));
        assert!(follow_pushes(
            &forwarded,
            9,
            vec![json!({"push": "heartbeat", "at_ms": 2})],
            &fresh
        ));
        fresh = Arc::new(Mutex::new(VecDeque::new()));
        assert!(!follow_pushes(
            &forwarded,
            9,
            vec![json!({"push": "ended", "reason": "gone"})],
            &fresh
        ));
    }

    struct Fake {
        reads: Vec<Read>,
        samples: HashMap<u64, Value>,
    }

    impl Source for Fake {
        fn read(&mut self, _table: &Table, _limit: u64) -> Result<Read, String> {
            if self.reads.len() > 1 {
                Ok(self.reads.remove(0))
            } else {
                self.reads
                    .first()
                    .map(|read| Read {
                        rows: read.rows.clone(),
                        total: read.total,
                    })
                    .ok_or_else(|| "nothing".to_owned())
            }
        }

        fn want(&mut self, _ids: &BTreeSet<u64>) {}

        fn samples(&mut self, ids: &BTreeSet<u64>) -> HashMap<u64, Value> {
            self.samples
                .iter()
                .filter(|(id, _)| ids.contains(id))
                .map(|(id, value)| (*id, value.clone()))
                .collect()
        }

        fn follow(&mut self, _output: &Output) -> Result<Box<dyn Tail>, String> {
            Err("no output".to_owned())
        }

        fn allowed(&mut self, _line: &[String]) -> Result<(), String> {
            Ok(())
        }
    }

    struct Bound(crate::management::mandate::Mandate);

    impl Source for Bound {
        fn read(&mut self, _table: &Table, _limit: u64) -> Result<Read, String> {
            Ok(Read {
                rows: Vec::new(),
                total: 0,
            })
        }

        fn want(&mut self, _ids: &BTreeSet<u64>) {}

        fn samples(&mut self, _ids: &BTreeSet<u64>) -> HashMap<u64, Value> {
            HashMap::new()
        }

        fn follow(&mut self, _output: &Output) -> Result<Box<dyn Tail>, String> {
            Err("no output".to_owned())
        }

        fn allowed(&mut self, line: &[String]) -> Result<(), String> {
            let carried = super::super::route::checked(line, true)?;
            let current = self.0.current(crate::shim::now_ms(), true);
            super::super::route::covered(&self.0, current, &carried)
        }
    }

    struct Pieces(Arc<Mutex<VecDeque<Piece>>>);

    impl Tail for Pieces {
        fn more(&mut self) -> Result<Piece, String> {
            Ok(self.0.lock().unwrap().pop_front().unwrap_or(Piece {
                chunks: Vec::new(),
                ended: false,
                error: None,
            }))
        }
    }

    struct Printed(Arc<Mutex<VecDeque<Piece>>>);

    impl Source for Printed {
        fn read(&mut self, _table: &Table, _limit: u64) -> Result<Read, String> {
            Err("followed".to_owned())
        }

        fn want(&mut self, _ids: &BTreeSet<u64>) {}

        fn samples(&mut self, _ids: &BTreeSet<u64>) -> HashMap<u64, Value> {
            HashMap::new()
        }

        fn follow(&mut self, _output: &Output) -> Result<Box<dyn Tail>, String> {
            Ok(Box::new(Pieces(self.0.clone())))
        }

        fn allowed(&mut self, _line: &[String]) -> Result<(), String> {
            Ok(())
        }
    }

    fn text(stream: &str, text: &str) -> Chunk {
        Chunk::Text(stream.to_owned(), text.as_bytes().to_vec())
    }

    fn piece(chunks: Vec<Chunk>, ended: bool) -> Piece {
        Piece {
            chunks,
            ended,
            error: None,
        }
    }

    #[test]
    fn an_output_line_is_its_own_words_and_any_other_is_refused() {
        assert_eq!(
            table_of(&words("job 42 output follow stream stderr attempt 2 view")),
            Ok(Table::Output(Output {
                id: 42,
                attempt: Some(2),
                streams: Some(vec!["stderr".to_owned()]),
            }))
        );
        assert_eq!(
            table_of(&words("job 42 output stream all view")),
            Ok(Table::Output(Output {
                id: 42,
                attempt: None,
                streams: None,
            }))
        );
        assert!(table_of(&words("job 42 output grep x view")).is_err());
        assert!(table_of(&words("job 42 output stream view")).is_err());
        assert!(table_of(&words("job 42 output stream pipes view")).is_err());
        assert!(table_of(&words("job x output view")).is_err());
    }

    #[test]
    fn printable_keeps_what_a_terminal_would_show_last() {
        assert_eq!(printable(b"\x1b[1;31mred\x1b[0m done"), "red done");
        assert_eq!(printable(b"10%\r50%\r100%\r"), "100%");
        assert_eq!(printable(b"\x1b]0;title\x07a\tb\x01"), "a       b");
    }

    #[test]
    fn many_lines_in_one_push_are_sampled_and_the_last_is_kept() {
        let entries: Vec<(String, Cells)> = (1..=1000u64)
            .map(|n| (n.to_string(), Cells::new()))
            .collect();
        let (kept, left_out, sample) = sampled(entries);
        assert_eq!(sample, 5);
        assert_eq!(kept.len(), ENTRIES);
        assert_eq!(left_out, 800);
        assert_eq!(kept.last().unwrap().0, "1000");
        let few: Vec<(String, Cells)> = (1..=3u64).map(|n| (n.to_string(), Cells::new())).collect();
        assert_eq!(sampled(few).1, 0);
    }

    #[test]
    fn an_output_view_opens_at_its_last_lines_then_pushes_entries_until_it_ends() {
        let pieces = Arc::new(Mutex::new(VecDeque::from([
            piece(vec![text("stdout", "one\ntwo\nthr")], false),
            piece(
                vec![text("stdout", "ee\n"), text("stderr", "warn\n")],
                false,
            ),
        ])));
        let mut printed = Printed(pieces.clone());
        let mut watches = Watches::new();
        let args = json!({"words": ["job", "42", "output", "follow", "view"], "rows": {"offset": 0, "limit": 2}});
        let answer: Value =
            serde_json::from_str(&watches.watch(&mut printed, None, 7, args.as_object().unwrap()))
                .unwrap();
        let rows = answer["ok"]["snapshot"]["rows"].as_array().unwrap();
        assert_eq!(answer["ok"]["snapshot"]["total"], 4);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["key"], "3");
        assert_eq!(rows[0]["cells"]["line"], "three");
        assert_eq!(rows[1]["cells"]["stream"], "stderr");
        pieces.lock().unwrap().extend([
            piece(vec![text("stdout", "four\n"), Chunk::Gap(512)], false),
            piece(vec![text("stdout", "fi")], true),
        ]);
        watches.own[0].read -= EVERY;
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        watches.tick(&mut printed, None, &mut ours).unwrap();
        let pushed = lines(&mut theirs);
        assert_eq!(pushed[0]["push"], "entries");
        assert_eq!(pushed[0]["left_out"], 0);
        let entries = pushed[0]["entries"].as_array().unwrap();
        let shown: Vec<&str> = entries
            .iter()
            .map(|entry| entry["cells"]["line"].as_str().unwrap())
            .collect();
        assert_eq!(shown, ["four", "512 bytes not kept", "fi"]);
        assert_eq!(entries[1]["cells"]["stream"], "gap");
        assert_eq!(entries[2]["key"], "7");
        assert_eq!(pushed[1]["push"], "ended");
        assert!(watches.own.is_empty());
    }

    #[test]
    fn a_quiet_output_view_sends_heartbeats() {
        let pieces = Arc::new(Mutex::new(VecDeque::new()));
        let mut printed = Printed(pieces);
        let mut watches = Watches::new();
        let args = json!({"words": ["job", "42", "output", "view"]});
        watches.watch(&mut printed, None, 3, args.as_object().unwrap());
        watches.own[0].read -= EVERY;
        watches.own[0].told -= EVERY;
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        watches.tick(&mut printed, None, &mut ours).unwrap();
        let pushed = lines(&mut theirs);
        assert_eq!(pushed.len(), 1);
        assert_eq!(pushed[0]["push"], "heartbeat");
    }

    fn row(id: u64, state: &str) -> (String, Cells) {
        let cells =
            json!({"id": id.to_string(), "state": state, "queue": "builds", "command": "make"});
        (id.to_string(), cells.as_object().unwrap().clone())
    }

    fn lines(stream: &mut UnixStream) -> Vec<Value> {
        use std::io::Read;
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut text = String::new();
        let mut buffer = [0u8; 65536];
        while let Ok(read) = stream.read(&mut buffer) {
            if read == 0 {
                break;
            }
            text.push_str(&String::from_utf8_lossy(&buffer[..read]));
        }
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn a_line_of_job_or_queue_ending_in_view_is_a_table_and_any_other_is_refused() {
        assert_eq!(table_of(&words("queue view")), Ok(Table::Queues));
        let Ok(Table::Jobs(args)) =
            table_of(&words("job state running queue builds order cpu view"))
        else {
            panic!("not a Job table");
        };
        assert_eq!(
            Value::Object(args),
            json!({"order": "cpu", "filter": {"states": ["running"], "subtree": "builds"}})
        );
        assert!(table_of(&words("job state running")).is_err());
        assert!(table_of(&words("job limit 5 view")).is_err());
        assert!(table_of(&words("printer view")).is_err());
    }

    #[test]
    fn rows_come_from_the_jobs_and_tree_answers() {
        let read = job_rows(&json!({"matching": {"total": 7}, "rows": [
            {"id": 812, "state": "running", "queue": "builds/linux", "argv": ["cargo", "build"]}]}));
        assert_eq!(read.total, 7);
        assert_eq!(read.rows[0].0, "812");
        assert_eq!(read.rows[0].1["command"], "cargo build");
        let read = queue_rows(&[
            json!({"path": "", "object": {"kind": "group"}}),
            json!({"path": "builds", "object": {"kind": "queue", "paused": true},
                   "depth": {"running": 2, "stopping": 1, "queued": 4, "held": 0},
                   "use": {"running": {"limits": [{"limit": 4}]}}}),
        ]);
        assert_eq!(read.rows.len(), 1);
        assert_eq!(
            Value::Object(read.rows[0].1.clone()),
            json!({"name": "builds", "kind": "queue", "running": 3, "queued": 4, "held": 0, "max-running": 4, "state": "suspended"})
        );
    }

    #[test]
    fn cpu_is_the_share_of_time_spent_between_two_samples() {
        assert_eq!(cpu_percent(None, 500, 1000), None);
        assert_eq!(cpu_percent(Some((0, 0)), 500, 1000), Some(50.0));
        assert_eq!(cpu_percent(Some((0, 0)), 2000, 1000), Some(200.0));
        assert_eq!(cpu_percent(Some((900, 0)), 500, 1000), None);
    }

    #[test]
    fn a_watch_answers_its_snapshot_then_pushes_changes_and_gone_rows_in_sequence() {
        let mut fake = Fake {
            reads: vec![
                Read {
                    rows: vec![row(41, "held"), row(42, "running")],
                    total: 2,
                },
                Read {
                    rows: vec![row(42, "stopping")],
                    total: 1,
                },
            ],
            samples: HashMap::from([(
                42,
                json!({"cpu_at_ms": 1000, "cpu_ms": 100, "memory": 4096}),
            )]),
        };
        let mut watches = Watches::new();
        let args = json!({"words": ["job", "view"], "rows": {"offset": 0, "limit": 1000}, "interest": ["42"]});
        let answer: Value =
            serde_json::from_str(&watches.watch(&mut fake, None, 21, args.as_object().unwrap()))
                .unwrap();
        assert_eq!(answer["re"], 21);
        assert_eq!(
            answer["ok"]["snapshot"]["rows"].as_array().unwrap().len(),
            2
        );
        watches.own[0].read -= EVERY;
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        watches.tick(&mut fake, None, &mut ours).unwrap();
        let pushed = lines(&mut theirs);
        assert_eq!(
            pushed[0],
            json!({"watch": 21, "push": "gone", "seq": 1, "key": "41"})
        );
        assert_eq!(pushed[1]["push"], "row");
        assert_eq!(pushed[1]["seq"], 2);
        assert_eq!(pushed[1]["row"]["cells"], json!({"state": "stopping"}));
        assert_eq!(pushed[2]["push"], "sampled");
        assert_eq!(pushed[2]["rows"][0]["cells"]["memory"], 4096);
        assert!(pushed.iter().all(|line| line.get("re").is_none()));
        assert!(watches.end(21, None));
        assert!(!watches.end(21, None));
    }

    #[test]
    fn plain_answers_keep_their_order_between_the_pushes_of_a_watch() {
        let mut fake = Fake {
            reads: vec![Read {
                rows: vec![row(42, "running")],
                total: 1,
            }],
            samples: HashMap::new(),
        };
        let mut watches = Watches::new();
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        let args = json!({"words": ["job", "view"]});
        send(
            &mut ours,
            &watches.watch(&mut fake, None, 1, args.as_object().unwrap()),
        )
        .unwrap();
        for id in 2..6 {
            watches.own[0].told -= EVERY;
            watches.tick(&mut fake, None, &mut ours).unwrap();
            send(&mut ours, &json!({"re": id, "ok": {}}).to_string()).unwrap();
        }
        let got = lines(&mut theirs);
        let answers: Vec<u64> = got.iter().filter_map(|line| line["re"].as_u64()).collect();
        assert_eq!(answers, vec![1, 2, 3, 4, 5]);
        assert_eq!(
            got.iter()
                .filter(|line| line["push"] == "heartbeat")
                .count(),
            4
        );
        assert!(
            got.iter()
                .all(|line| line.get("re").is_some() != line.get("watch").is_some())
        );
    }

    #[test]
    fn the_ninth_watch_is_refused_and_an_unknown_interest_too() {
        let mut fake = Fake {
            reads: vec![Read {
                rows: Vec::new(),
                total: 0,
            }],
            samples: HashMap::new(),
        };
        let mut watches = Watches::new();
        let args = json!({"words": ["queue", "view"]});
        for id in 1..=8 {
            let answer = watches.watch(&mut fake, None, id, args.as_object().unwrap());
            assert!(answer.contains("snapshot"), "{answer}");
        }
        assert!(
            watches
                .watch(&mut fake, None, 9, args.as_object().unwrap())
                .contains("at most 8")
        );
        let interest = json!({"of": 99, "keys": []});
        assert!(
            watches
                .interest(None, 10, interest.as_object().unwrap())
                .contains("error")
        );
        let domain_pushes = Arc::clone(&watches.pushes);
        domain_pushes.lock().unwrap().push_back(
            json!({"watch": 50, "push": "ended", "reason": "the domain stopped"}).to_string(),
        );
        watches.domain.insert(
            50,
            forwarded_at(std::path::Path::new("/nonexistent/domain.sock"), "w50"),
        );
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        watches.tick(&mut fake, None, &mut ours).unwrap();
        assert!(!watches.domain.contains_key(&50));
        assert!(lines(&mut theirs).iter().any(|line| line["watch"] == 50));
    }

    fn mandate(scope: &[&str], actions: &[&str]) -> crate::management::mandate::Mandate {
        let owned = |list: &[&str]| list.iter().map(|word| (*word).to_owned()).collect();
        crate::management::mandate::Mandate {
            id: 3,
            session: 9,
            person: "ada".to_owned(),
            person_uid: 1000,
            scope: owned(scope),
            actions: owned(actions),
            confirm: Vec::new(),
            until_ms: None,
            created_ms: 0,
            revoked_ms: None,
        }
    }

    #[test]
    fn each_view_is_checked_as_the_line_it_reads() {
        for (table, area, action) in [
            (Table::Jobs(Map::new()), "job", "list"),
            (Table::Queues, "queue", "list"),
            (
                Table::Output(Output {
                    id: 5,
                    attempt: None,
                    streams: None,
                }),
                "job",
                "output",
            ),
        ] {
            let carried = super::super::route::checked(&line_of(&table), true).unwrap();
            assert_eq!(
                (carried.area.as_str(), carried.action.as_str()),
                (area, action),
                "{table:?}"
            );
        }
    }

    #[test]
    fn a_mandate_that_does_not_cover_the_area_refuses_the_view() {
        let mut watches = Watches::new();
        let mut bound = Bound(mandate(&["queue"], &["all"]));
        let args = json!({"words": words("job state running view")});
        let answer: Value =
            serde_json::from_str(&watches.watch(&mut bound, None, 4, args.as_object().unwrap()))
                .unwrap();
        assert!(
            answer["error"]["message"]
                .as_str()
                .is_some_and(|text| text.contains("mandate 3 does not cover job list")),
            "{answer}"
        );
        assert!(!watches.holds(4));
        let args = json!({"words": words("job 5 output view")});
        let answer: Value =
            serde_json::from_str(&watches.watch(&mut bound, None, 5, args.as_object().unwrap()))
                .unwrap();
        assert!(answer["error"].is_object(), "{answer}");
        let args = json!({"words": words("queue view")});
        let answer: Value =
            serde_json::from_str(&watches.watch(&mut bound, None, 6, args.as_object().unwrap()))
                .unwrap();
        assert!(answer["ok"]["snapshot"].is_object(), "{answer}");
        assert!(watches.holds(6));
    }

    #[test]
    fn a_mandate_that_ends_ends_its_views() {
        for ends in [
            |mandate: &mut crate::management::mandate::Mandate| mandate.revoked_ms = Some(1),
            |mandate: &mut crate::management::mandate::Mandate| mandate.until_ms = Some(1),
        ] {
            let mut watches = Watches::new();
            let mut bound = Bound(mandate(&["queue"], &["all"]));
            let args = json!({"words": words("queue view")});
            watches.watch(&mut bound, None, 6, args.as_object().unwrap());
            assert!(watches.holds(6));
            ends(&mut bound.0);
            let (mut ours, mut theirs) = UnixStream::pair().unwrap();
            watches.tick(&mut bound, None, &mut ours).unwrap();
            let pushed = lines(&mut theirs);
            assert_eq!(pushed[0]["watch"], 6);
            assert_eq!(pushed[0]["push"], "ended");
            assert!(
                pushed[0]["reason"]
                    .as_str()
                    .is_some_and(|text| text.contains("mandate 3 is revoked or has ended")),
                "{}",
                pushed[0]
            );
            assert!(!watches.holds(6));
        }
    }
}
