use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::model::{Request, Response};
use crate::store::Store;

pub const SCHEMA: u32 = 1;
const PARAMS_LIMIT: usize = 4096;
const RESULT_LIMIT: usize = 512;
const CURRENT: &str = "current.jsonl";
const SESSION_LIMIT: usize = 128;
const TARGET_LIMIT: usize = 256;
const LINE_LIMIT: usize = 8192;
const SAMPLE_BYTES: usize = 64;
const EVENT_LIMIT: u32 = 30;
const EVENT_WINDOW_MS: u64 = 60_000;
const BEGIN: &str = "begin";
const END: &str = "end";
const UNKNOWN: &str = "outcome unknown";

fn unset(value: &bool) -> bool {
    !*value
}

fn default_keep() -> u32 {
    8
}

fn default_rotate() -> u64 {
    8 << 20
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default = "default_keep")]
    pub keep_files: u32,
    #[serde(default = "default_rotate")]
    pub rotate_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub heartbeat_s: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            keep_files: default_keep(),
            rotate_bytes: default_rotate(),
            heartbeat_s: 0,
        }
    }
}

impl Settings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.rotate_bytes == 0 {
            return Err(super::message(
                "audit rotate_bytes must be at least 1; keep_files 0 keeps every file",
            ));
        }
        if self.heartbeat_s > 0 && self.heartbeat_s < MIN_HEARTBEAT_S {
            return Err(super::message(
                "audit heartbeat_s must be 0, which writes no heartbeat, or at least 10",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub seq: u64,
    pub at_ms: u64,
    pub action: String,
    pub target: Option<String>,
    pub peer_uid: Option<u32>,
    pub peer_pid: Option<i32>,
    pub session: Option<String>,
    pub params: Value,
    pub result: String,
    pub operation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "unset")]
    pub truncated: bool,
}

pub struct Pending {
    action: &'static str,
    target: Option<String>,
    session: Option<String>,
    params: Value,
    truncated: bool,
    mutating: bool,
}

pub struct Begun {
    seq: Option<u64>,
    pending: Pending,
}

struct Journal {
    directory: PathBuf,
    file: File,
    size: u64,
    next_seq: u64,
    first_seq: Option<u64>,
    settings: Settings,
    torn: bool,
    rotation: Option<super::Rotation>,
    window_ms: u64,
    events: u32,
    suppressed: u64,
    lines: u64,
    deferred: bool,
    head: [u8; 32],
    since_checkpoint: u64,
    last_ms: u64,
    key: [u8; 32],
    fresh: bool,
}

const MAC_FIELD: &[u8] = b",\"mac\":\"";
const MAC_TAIL: usize = 8 + 64 + 2;

pub fn mac(key: &[u8; 32], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut inner_key = [0x36u8; 64];
    let mut outer_key = [0x5cu8; 64];
    for (at, byte) in key.iter().enumerate() {
        inner_key[at] ^= byte;
        outer_key[at] ^= byte;
    }
    let inner = Sha256::new()
        .chain_update(inner_key)
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(outer_key)
        .chain_update(inner)
        .finalize()
        .into()
}

pub fn ratchet(key: &[u8; 32]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::new()
        .chain_update(b"job audit key\0")
        .chain_update(key)
        .finalize()
        .into()
}

fn sealed(mut line: Vec<u8>, key: &[u8; 32], fresh: bool) -> Vec<u8> {
    if line.last() != Some(&b'}') {
        return line;
    }
    line.pop();
    if fresh {
        line.extend_from_slice(b",\"epoch\":true");
    }
    line.push(b'}');
    let tag = mac(key, &line);
    line.pop();
    line.extend_from_slice(MAC_FIELD);
    line.extend_from_slice(hex(&tag).as_bytes());
    line.extend_from_slice(b"\"}");
    line
}

fn unsealed(line: &[u8]) -> Option<(Vec<u8>, [u8; 32])> {
    if line.len() < MAC_TAIL + 1 || !line.ends_with(b"\"}") {
        return None;
    }
    let start = line.len() - MAC_TAIL;
    if &line[start..start + MAC_FIELD.len()] != MAC_FIELD {
        return None;
    }
    let tag = unhex(std::str::from_utf8(&line[start + MAC_FIELD.len()..line.len() - 2]).ok()?)?;
    let mut message = line[..start].to_vec();
    message.push(b'}');
    Some((message, tag))
}

fn fresh_key() -> [u8; 32] {
    use std::io::Read;
    let mut key = [0u8; 32];
    if fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut key))
        .is_err()
    {
        use sha2::{Digest, Sha256};
        key = Sha256::digest(format!(
            "{:?}{}",
            std::time::SystemTime::now(),
            std::process::id()
        ))
        .into();
    }
    key
}

const CHECKPOINT_EVERY: u64 = 256;

const MIN_HEARTBEAT_S: u64 = 10;

pub fn head_after(line: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let prev = serde_json::from_slice::<Value>(line)
        .ok()
        .and_then(|value| value.get("prev").and_then(Value::as_str).and_then(unhex))
        .unwrap_or([0u8; 32]);
    let mut hasher = Sha256::new();
    hasher.update(prev);
    hasher.update(line);
    hasher.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (at, slot) in bytes.iter_mut().enumerate() {
        *slot = u8::from_str_radix(text.get(at * 2..at * 2 + 2)?, 16).ok()?;
    }
    Some(bytes)
}

fn chained(mut line: Vec<u8>, head: &[u8; 32]) -> Vec<u8> {
    if line.last() == Some(&b'}') {
        line.pop();
        line.extend_from_slice(format!(",\"prev\":\"{}\"}}", hex(head)).as_bytes());
    }
    line
}

fn last_line(bytes: &[u8]) -> Option<&[u8]> {
    bytes
        .split(|byte| *byte == b'\n')
        .rfind(|line| serde_json::from_slice::<Entry>(line).is_ok())
}

static GROUP: crate::pacing::Group = crate::pacing::Group::new();
static JOURNAL: Mutex<Option<Journal>> = Mutex::new(None);
/// Requests that bring new work. They are refused on a full disk, so their lines take nothing from
/// the reserve.
const NEW_WORK: &[&str] = &["submit", "create", "edit", "retry"];

static WRITABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn writable() -> bool {
    JOURNAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_some()
        && WRITABLE.load(std::sync::atomic::Ordering::Relaxed)
}

fn directory(store: &Store) -> PathBuf {
    store.root.join("audit")
}

fn sync(path: &Path) -> io::Result<()> {
    crate::pacing::directory(path)
}

fn append_only(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

fn rotated(directory: &Path) -> io::Result<Vec<u64>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let name = entry?.file_name();
        if let Some(first) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".jsonl"))
            .and_then(|stem| stem.parse::<u64>().ok())
            .filter(|first| name.to_str() == Some(format!("{first}.jsonl").as_str()))
        {
            files.push(first);
        }
    }
    files.sort_unstable();
    Ok(files)
}

fn entries(bytes: &[u8]) -> (Vec<Entry>, usize) {
    let mut found = Vec::new();
    let mut unreadable = 0;
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Entry>(line) {
            Ok(entry) => found.push(entry),
            Err(_) => unreadable += 1,
        }
    }
    (found, unreadable)
}

impl Journal {
    fn open(store: &Store, settings: Settings) -> io::Result<Self> {
        let directory = directory(store);
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => sync(&store.root)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if !fs::symlink_metadata(&directory)?.is_dir() {
            return Err(io::Error::other(super::message("invalid audit journal")));
        }
        let path = directory.join(CURRENT);
        let existing = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let mut file = append_only(&path)?;
        let mut size = existing.len() as u64;
        if existing.last().is_some_and(|byte| *byte != b'\n') {
            file.write_all(b"\n")?;
            crate::pacing::data(&file)?;
            size += 1;
        }
        sync(&directory)?;
        let (found, _) = entries(&existing);
        let mut last = found.iter().map(|entry| entry.seq).max();
        let mut head = last_line(&existing).map(head_after);
        let mut last_seq_seen = found.last().map(|entry| entry.seq);
        if last.is_none()
            && let Some(first) = rotated(&directory)?.last().copied()
        {
            let older_bytes = fs::read(directory.join(format!("{first}.jsonl")))?;
            let (older, _) = entries(&older_bytes);
            last = Some(older.iter().map(|entry| entry.seq).max().unwrap_or(first));
            head = last_line(&older_bytes).map(head_after);
            last_seq_seen = older.last().map(|entry| entry.seq);
        }
        if let (Some(seq), Some(head)) = (last_seq_seen, head) {
            crate::service::log::info(&format!("job audit head seq {seq} head {}", hex(&head)));
        }
        let key = fresh_key();
        crate::service::log::info(&format!(
            "job audit key after head {} key {}",
            hex(&head.unwrap_or([0u8; 32])),
            hex(&key)
        ));
        Ok(Self {
            directory,
            file,
            size,
            next_seq: last.map_or(1, |seq| seq + 1),
            first_seq: found.first().map(|entry| entry.seq),
            settings,
            torn: false,
            rotation: None,
            window_ms: 0,
            events: 0,
            suppressed: 0,
            lines: 0,
            deferred: false,
            head: head.unwrap_or([0u8; 32]),
            since_checkpoint: 0,
            last_ms: crate::shim::now_ms(),
            key,
            fresh: true,
        })
    }

    fn put(&mut self, line: &[u8]) -> io::Result<()> {
        if self.torn {
            self.file.write_all(b"\n")?;
            self.size += 1;
            self.torn = false;
        }
        if super::failpoint::fails("audit-partial-write").is_err() {
            self.file.write_all(&line[..line.len() / 2])?;
            return Err(io::Error::other(super::message(
                "injected failure at failpoint",
            )));
        }
        self.file.write_all(line)?;
        self.lines += 1;
        if self.deferred {
            return Ok(());
        }
        crate::pacing::data(&self.file)?;
        GROUP.covered(self.lines);
        Ok(())
    }

    fn write(&mut self, entry: &Entry) -> io::Result<()> {
        let mut line = sealed(
            chained(serde_json::to_vec(entry)?, &self.head),
            &self.key,
            self.fresh,
        );
        if line.len() + 1 > LINE_LIMIT {
            let mut short = entry.clone();
            short.params = json!({"truncated": true, "bytes": line.len()});
            short.result = clip(&short.result, RESULT_LIMIT / 2).0;
            short.truncated = true;
            line = sealed(
                chained(serde_json::to_vec(&short)?, &self.head),
                &self.key,
                self.fresh,
            );
        }
        let head = head_after(&line);
        line.push(b'\n');
        let (length, torn) = (self.file.metadata()?.len(), self.torn);
        if let Err(error) = self.put(&line) {
            self.torn = !super::taken_back(&self.file, length, &error) || torn;
            return Err(error);
        }
        self.head = head;
        self.key = ratchet(&self.key);
        self.fresh = false;
        self.since_checkpoint += 1;
        self.last_ms = self.last_ms.max(entry.at_ms);
        self.size += line.len() as u64;
        self.first_seq.get_or_insert(entry.seq);
        self.next_seq = self.next_seq.max(entry.seq + 1);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        let mut rotation = match self.rotation.take() {
            Some(begun) => begun,
            None => {
                let first = self.first_seq.unwrap_or(self.next_seq);
                let closed = format!("{first}.jsonl");
                crate::pacing::data(&self.file)?;
                GROUP.covered(self.lines);
                fs::rename(self.directory.join(CURRENT), self.directory.join(&closed))?;
                super::Rotation::of(closed)
            }
        };
        let done = self.finish_rotation(&mut rotation);
        if done.is_err() {
            self.rotation = Some(rotation);
        }
        done
    }

    /// What follows the renaming. It can be done again after a failure.
    fn finish_rotation(&mut self, rotation: &mut super::Rotation) -> io::Result<()> {
        if !rotation.opened {
            self.file = append_only(&self.directory.join(CURRENT))?;
            self.size = 0;
            self.first_seq = None;
            self.torn = false;
            rotation.opened = true;
        }
        sync(&self.directory)?;
        let mut dropped = rotated(&self.directory)?;
        let kept = match self.settings.keep_files {
            0 => usize::MAX,
            most => most as usize - 1,
        };
        let remaining = dropped.split_off(dropped.len().saturating_sub(kept));
        let remaining = remaining.first().copied().unwrap_or(self.next_seq);
        let entry = Entry {
            seq: self.next_seq,
            at_ms: crate::shim::now_ms(),
            action: "audit-rotation".to_owned(),
            target: Some(rotation.closed.clone()),
            peer_uid: None,
            peer_pid: None,
            session: None,
            params: json!({
                "dropped_files": dropped.iter().map(|first| format!("{first}.jsonl")).collect::<Vec<_>>(),
                "dropped_first_seq": dropped.first(),
                "dropped_last_seq": dropped.first().map(|_| remaining.saturating_sub(1)),
                "keep_files": self.settings.keep_files,
                "rotate_bytes": self.settings.rotate_bytes,
            }),
            result: "ok".to_owned(),
            operation: None,
            phase: None,
            truncated: false,
        };
        self.write(&entry)?;
        super::removed(
            &self.directory,
            dropped.iter().map(|first| format!("{first}.jsonl")),
        );
        Ok(())
    }

    fn later(&mut self, entry: Entry, seq: Option<u64>) -> io::Result<u64> {
        self.deferred = true;
        let written = self.append(entry, seq);
        self.deferred = false;
        written
    }

    fn append(&mut self, mut entry: Entry, seq: Option<u64>) -> io::Result<u64> {
        entry.seq = seq.unwrap_or(self.next_seq);
        let length = serde_json::to_vec(&entry)?.len() as u64 + 1;
        let brings_work = NEW_WORK.contains(&entry.action.as_str());
        let kept = |write: &mut dyn FnMut() -> io::Result<()>| {
            if brings_work {
                write()
            } else {
                crate::statelog::reserve::used_for(write)
            }
        };
        if self.rotation.is_some()
            || self.size > 0 && self.size + length > self.settings.rotate_bytes
        {
            kept(&mut || self.rotate())?;
            entry.seq = seq.unwrap_or(self.next_seq);
        }
        let written = kept(&mut || self.write(&entry));
        WRITABLE.store(written.is_ok(), std::sync::atomic::Ordering::Relaxed);
        written?;
        if self.since_checkpoint >= CHECKPOINT_EVERY {
            let _ = kept(&mut || self.checkpoint()).inspect_err(complain);
        }
        Ok(entry.seq)
    }

    fn checkpoint(&mut self) -> io::Result<()> {
        let entry = Entry {
            seq: self.next_seq,
            at_ms: crate::shim::now_ms(),
            action: "audit-checkpoint".to_owned(),
            target: None,
            peer_uid: None,
            peer_pid: None,
            session: None,
            params: json!({"head_before": hex(&self.head)}),
            result: "ok".to_owned(),
            operation: None,
            phase: None,
            truncated: false,
        };
        self.write(&entry)?;
        self.since_checkpoint = 0;
        crate::service::log::info(&format!(
            "job audit checkpoint seq {} head {}",
            entry.seq,
            hex(&self.head)
        ));
        Ok(())
    }

    fn limited(&mut self, entry: Entry) -> io::Result<()> {
        let now = entry.at_ms;
        if now.saturating_sub(self.window_ms) >= EVENT_WINDOW_MS {
            let dropped = std::mem::take(&mut self.suppressed);
            self.window_ms = now;
            self.events = 0;
            if dropped > 0 {
                self.append(suppression(now, Some(dropped)), None)?;
            }
        }
        if self.events < EVENT_LIMIT {
            self.events += 1;
            return self.append(entry, None).map(|_| ());
        }
        self.suppressed += 1;
        if self.suppressed == 1 {
            self.append(suppression(now, None), None)?;
        }
        Ok(())
    }
}

fn suppression(now: u64, dropped: Option<u64>) -> Entry {
    Entry {
        seq: 0,
        at_ms: now,
        action: "audit-suppressed".to_owned(),
        target: None,
        peer_uid: None,
        peer_pid: None,
        session: None,
        params: json!({
            "limit": EVENT_LIMIT,
            "window_ms": EVENT_WINDOW_MS,
            "state": if dropped.is_some() { "ended" } else { "started" },
            "suppressed": dropped,
        }),
        result: "ok".to_owned(),
        operation: None,
        phase: None,
        truncated: false,
    }
}

fn clip(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_owned(), false);
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

pub fn open(store: &Store, settings: &Settings) -> io::Result<()> {
    let journal = Journal::open(store, settings.clone())?;
    *JOURNAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(journal);
    Ok(())
}

pub fn heartbeat(now_ms: u64) {
    let mut guard = journal();
    let Some(journal) = guard.as_mut() else {
        return;
    };
    let every_ms = journal.settings.heartbeat_s.saturating_mul(1000);
    if every_ms == 0 || now_ms.saturating_sub(journal.last_ms) < every_ms {
        return;
    }
    let entry = Entry {
        seq: 0,
        at_ms: now_ms,
        action: "audit-heartbeat".to_owned(),
        target: None,
        peer_uid: None,
        peer_pid: None,
        session: None,
        params: json!({"every_s": journal.settings.heartbeat_s}),
        result: "ok".to_owned(),
        operation: None,
        phase: None,
        truncated: false,
    };
    if let Err(error) = journal.append(entry, None) {
        journal.last_ms = now_ms;
        complain(&error);
    }
}

pub fn configure(settings: &Settings) {
    if let Some(journal) = JOURNAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_mut()
    {
        journal.settings = settings.clone();
    }
}

fn command(argv: &[Value]) -> Value {
    json!({
        "program": argv.first().and_then(Value::as_str).map(|program| clip(program, TARGET_LIMIT).0),
        "count": argv.len(),
        "sha256": format!("{:x}", Sha256::digest(Value::Array(argv.to_vec()).to_string())),
    })
}

fn names(value: &Value) -> Value {
    let pairs = match value {
        Value::Null => return Value::Null,
        Value::Object(map) => map.get("vars").and_then(Value::as_array),
        Value::Array(items) => Some(items),
        _ => None,
    };
    match pairs {
        Some(pairs) => json!({
            "names": pairs
                .iter()
                .filter_map(|pair| pair.get(0).and_then(Value::as_str))
                .collect::<Vec<_>>()
        }),
        None => json!("redacted"),
    }
}

fn scrub(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map.iter_mut() {
                if key == "env" {
                    *inner = names(inner);
                } else if let ("credential_sha256", Value::String(digest)) = (key.as_str(), &*inner)
                {
                    *inner = Value::String(format!("{}…", digest.get(..8).unwrap_or("")));
                } else if let ("argv", Value::Array(argv)) = (key.as_str(), &*inner) {
                    *inner = command(argv);
                } else {
                    scrub(inner);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(scrub),
        Value::String(text) if text.contains("://") => {
            *text = crate::netsecret::redact(text);
        }
        _ => {}
    }
}

/// The scrubbed parameters within the limit, and whether anything was left out.
fn bounded(mut params: Value) -> (Value, bool) {
    scrub(&mut params);
    let text = params.to_string();
    if text.len() <= PARAMS_LIMIT {
        return (params, false);
    }
    if let Some(fitted) = fewer_names(&params) {
        return (fitted, true);
    }
    let mut end = PARAMS_LIMIT - 256;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (
        json!({"truncated": true, "bytes": text.len(), "prefix": &text[..end]}),
        true,
    )
}

/// Keeps the parameters whole when the names of a large environment alone pass the limit:
/// names are kept in their order while they fit, and `more` counts the rest.
fn fewer_names(params: &Value) -> Option<Value> {
    let names = params.get("env")?.get("names")?.as_array()?;
    let mut fitted = params.clone();
    let env = fitted.as_object_mut()?.get_mut("env")?;
    *env = json!({"names": [], "more": names.len()});
    let mut room = PARAMS_LIMIT.checked_sub(fitted.to_string().len())?;
    let mut kept = Vec::new();
    for name in names {
        let cost = name.to_string().len() + 1;
        if cost > room {
            break;
        }
        room -= cost;
        kept.push(name.clone());
    }
    let more = names.len() - kept.len();
    *fitted.as_object_mut()?.get_mut("env")? = json!({"names": kept, "more": more});
    (fitted.to_string().len() <= PARAMS_LIMIT).then_some(fitted)
}

fn inner(request: &Request) -> Value {
    match serde_json::to_value(request) {
        Ok(Value::Object(map)) => map
            .into_iter()
            .next()
            .map_or(Value::Null, |(_, value)| value),
        _ => Value::Null,
    }
}

fn object_action(operation: &crate::objects::Operation) -> Option<(&'static str, &str)> {
    use crate::objects::Operation;
    Some(match operation {
        Operation::List | Operation::Show { .. } => return None,
        Operation::Create { path, .. } => ("object-create", path),
        Operation::Set { path, .. } => ("object-set", path),
        Operation::Unset { path, .. } => ("object-unset", path),
        Operation::Rename { path, .. } => ("object-rename", path),
        Operation::Move { path, .. } => ("object-move", path),
        Operation::Pause { path, paused: true } => ("object-pause", path),
        Operation::Pause { path, .. } => ("object-resume", path),
        Operation::Close { path, closed: true } => ("object-close", path),
        Operation::Close { path, .. } => ("object-open", path),
        Operation::Remove { path } => ("object-remove", path),
    })
}

pub fn describe(request: &Request) -> Option<Pending> {
    let job = |id: &u64| Some(id.to_string());
    let (action, target, session) = match request {
        Request::Versioned { request, .. } => return describe(request),
        Request::Attach { id } => ("attach", job(id), None),
        Request::Submit { spec, .. } => ("submit", None, Some(spec.session.clone())),
        Request::Create { spec, .. } => ("create", None, Some(spec.session.clone())),
        Request::Edit { id, spec, .. } => ("edit", job(id), Some(spec.session.clone())),
        Request::Release { id } => ("release", job(id), None),
        Request::Retry { id, .. } => ("retry", job(id), None),
        Request::Cancel { id, session } => ("cancel", job(id), Some(session.clone())),
        Request::CancelSelection {
            target,
            expected: Some(_),
            ..
        } => (
            "cancel",
            Some(match target {
                crate::cancellation::Target::Job { id } => id.to_string(),
                crate::cancellation::Target::Object { path, .. } => path.clone(),
            }),
            None,
        ),
        Request::Remove {
            target,
            expected: Some(_),
            ..
        } => (
            "remove",
            Some(match target {
                crate::removal::Target::Job { id } => id.to_string(),
                crate::removal::Target::Object { path, .. } => path.clone(),
            }),
            None,
        ),
        Request::Freeze { target, frozen, .. } => (
            if *frozen { "suspend" } else { "continue" },
            Some(match target {
                crate::freezer::Target::Job { id } => id.to_string(),
                crate::freezer::Target::Object { path, .. } => path.clone(),
            }),
            None,
        ),
        Request::Signal { id, .. } => ("signal", job(id), None),
        Request::Reprioritize { id, .. } => ("reprioritize", job(id), None),
        Request::ResourceUpdate {
            target,
            expected: Some(_),
            ..
        } => (
            "update",
            Some(match target {
                crate::resource_update::Target::Job { id } => id.to_string(),
                crate::resource_update::Target::Object { path, .. } => path.clone(),
            }),
            None,
        ),
        Request::ResourceUpdateStatus {
            operation,
            abandon: true,
        } => ("update-abandon", Some(operation.clone()), None),
        Request::Config { reload: true } => ("config-reload", None, None),
        Request::Object { operation, .. } => {
            let (action, path) = object_action(operation)?;
            (action, Some(path.to_owned()), None)
        }
        Request::QueueAdd { name, .. } => ("queue-add", Some(name.clone()), None),
        Request::QueueSet { name, .. } => ("queue-set", Some(name.clone()), None),
        Request::QueueRemove { name, .. } => ("queue-remove", Some(name.clone()), None),
        Request::QueueClear { name } => ("queue-clear", Some(name.clone()), None),
        Request::Extended { call } => {
            let (action, target) = call.audited()?;
            (action, Some(target), None)
        }
        _ => return None,
    };
    let target = target.map(|target| clip(&crate::netsecret::redact(&target), TARGET_LIMIT));
    let session = session.map(|session| clip(&crate::netsecret::redact(&session), SESSION_LIMIT));
    let (params, cut) = bounded(inner(request));
    Some(Pending {
        action,
        truncated: cut
            || target.as_ref().is_some_and(|(_, cut)| *cut)
            || session.as_ref().is_some_and(|(_, cut)| *cut),
        target: target.map(|(target, _)| target),
        session: session.map(|(session, _)| session),
        params,
        mutating: !matches!(request, Request::Attach { .. }),
    })
}

pub fn mutating(request: &Request) -> bool {
    describe(request).is_some_and(|pending| pending.mutating)
}

fn outcome(response: &Response) -> (String, Option<String>, Option<String>) {
    let ok = || "ok".to_owned();
    match response {
        Response::Error { message } => {
            let mut text = format!("error: {}", crate::netsecret::redact(message));
            if text.len() > RESULT_LIMIT {
                let mut end = RESULT_LIMIT;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
            (text, None, None)
        }
        Response::Submitted { job } => (
            if job.durability.replayed {
                "replayed".to_owned()
            } else {
                ok()
            },
            None,
            Some(job.id.to_string()),
        ),
        Response::RetryPending => ("pending".to_owned(), None, None),
        Response::Cancellation { operation } => (
            if operation.complete {
                ok()
            } else {
                "pending".to_owned()
            },
            Some(operation.operation.clone()),
            None,
        ),
        Response::Removed { receipt } => (ok(), Some(receipt.operation.clone()), None),
        Response::RemovalInProgress { receipt, .. } => {
            ("pending".to_owned(), Some(receipt.operation.clone()), None)
        }
        Response::RemovalPreview { .. } => ("refused: not ready".to_owned(), None, None),
        Response::ResourceUpdate { operation } => {
            (ok(), Some(operation.plan.operation.clone()), None)
        }
        Response::Controlled { results, .. } => (
            if results
                .iter()
                .all(|result| result.accepted && result.error.is_none())
            {
                ok()
            } else {
                "error: not every member was controlled".to_owned()
            },
            None,
            None,
        ),
        Response::Signalled { delivered } => (format!("ok: delivered {delivered}"), None, None),
        Response::Unsupported { .. } => ("error: unsupported protocol".to_owned(), None, None),
        Response::Extended { answer } => match &**answer {
            crate::cli2::Answer::Set { report } => {
                let (result, operation) = report.audited();
                (result, operation, None)
            }
            _ => (ok(), None, None),
        },
        _ => (ok(), None, None),
    }
}

fn journal() -> std::sync::MutexGuard<'static, Option<Journal>> {
    JOURNAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn complain(error: &io::Error) {
    crate::service::log::warning(&format!(
        "{}: {error}",
        super::message("cannot write the audit record")
    ));
}

fn entry(pending: &Pending) -> Entry {
    let peer = super::peer::current();
    Entry {
        seq: 0,
        at_ms: crate::shim::now_ms(),
        action: pending.action.to_owned(),
        target: pending.target.clone(),
        peer_uid: peer.map(|peer| peer.uid),
        peer_pid: peer.map(|peer| peer.pid),
        session: pending.session.clone(),
        params: pending.params.clone(),
        result: BEGIN.to_owned(),
        operation: None,
        phase: None,
        truncated: pending.truncated,
    }
}

fn finished(pending: &Pending, response: &Response) -> Entry {
    let (result, operation, target) = outcome(response);
    let mut entry = entry(pending);
    if let Some(target) = target {
        entry.target = Some(target);
    }
    entry.result = result;
    entry.operation = operation;
    entry
}

pub fn begin(pending: Option<Pending>) -> io::Result<Option<Begun>> {
    let Some(pending) = pending else {
        return Ok(None);
    };
    if !pending.mutating {
        return Ok(Some(Begun { seq: None, pending }));
    }
    let (seq, position) = {
        let mut journal = journal();
        let Some(journal) = journal.as_mut() else {
            return Ok(Some(Begun { seq: None, pending }));
        };
        let mut intent = entry(&pending);
        intent.phase = Some(BEGIN.to_owned());
        let seq = journal.later(intent, None).inspect_err(complain)?;
        (seq, journal.lines)
    };
    settle(position).inspect_err(complain)?;
    crate::pacing::charge(1);
    Ok(Some(Begun {
        seq: Some(seq),
        pending,
    }))
}

pub fn action(begun: &Option<Begun>) -> Option<&'static str> {
    begun
        .as_ref()
        .filter(|begun| begun.seq.is_some())
        .map(|begun| begun.pending.action)
}

pub fn end(begun: Option<Begun>, response: &Response) {
    let Some(begun) = begun else {
        return;
    };
    let mut entry = finished(&begun.pending, response);
    entry.phase = begun.seq.map(|_| END.to_owned());
    if let Some(journal) = journal().as_mut()
        && let Err(error) = journal.later(entry, begun.seq)
    {
        complain(&error);
    }
}

fn settle(position: u64) -> io::Result<()> {
    let result = GROUP.commit(
        position,
        || journal().as_ref().map_or(0, |journal| journal.lines),
        || {
            let file = match journal().as_ref() {
                Some(journal) => journal.file.try_clone()?,
                None => return Ok(()),
            };
            crate::pacing::data_shared(&file)
        },
    );
    if result.is_err() {
        WRITABLE.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    result
}

pub fn flush() {
    let position = journal().as_ref().map_or(0, |journal| journal.lines);
    if let Err(error) = settle(position) {
        complain(&error);
    }
}

pub fn record(pending: Option<Pending>, response: &Response) {
    let Some(pending) = pending else {
        return;
    };
    let entry = finished(&pending, response);
    if let Some(journal) = journal().as_mut()
        && let Err(error) = journal.append(entry, None)
    {
        complain(&error);
    }
}

fn event(action: &str, peer: Option<super::peer::Peer>, target: Option<&str>, params: Value) {
    let target = target.map(|target| clip(target, TARGET_LIMIT));
    let entry = Entry {
        seq: 0,
        at_ms: crate::shim::now_ms(),
        action: action.to_owned(),
        truncated: target.as_ref().is_some_and(|(_, cut)| *cut),
        target: target.map(|(target, _)| target),
        peer_uid: peer.map(|peer| peer.uid),
        peer_pid: peer.map(|peer| peer.pid),
        session: None,
        params,
        result: "refused".to_owned(),
        operation: None,
        phase: None,
    };
    if let Some(journal) = journal().as_mut()
        && let Err(error) = journal.limited(entry)
    {
        complain(&error);
    }
}

pub fn guard_decision(
    peer: Option<super::peer::Peer>,
    target: &str,
    params: Value,
) -> io::Result<()> {
    let target = clip(target, TARGET_LIMIT);
    let entry = Entry {
        seq: 0,
        at_ms: crate::shim::now_ms(),
        action: "guard-decision".to_owned(),
        truncated: target.1,
        target: Some(target.0),
        peer_uid: peer.map(|peer| peer.uid),
        peer_pid: peer.map(|peer| peer.pid),
        session: None,
        params,
        result: "ok".to_owned(),
        operation: None,
        phase: None,
    };
    let position = {
        let mut journal = journal();
        let Some(journal) = journal.as_mut() else {
            return Ok(());
        };
        journal.append(entry, None)?;
        journal.lines
    };
    settle(position)
}

pub fn integration_read(
    peer: Option<super::peer::Peer>,
    action: &str,
    target: &str,
    params: Value,
) -> io::Result<()> {
    let target = clip(target, TARGET_LIMIT);
    let entry = Entry {
        seq: 0,
        at_ms: crate::shim::now_ms(),
        action: action.to_owned(),
        truncated: target.1,
        target: Some(target.0),
        peer_uid: peer.map(|peer| peer.uid),
        peer_pid: peer.map(|peer| peer.pid),
        session: None,
        params,
        result: "ok".to_owned(),
        operation: None,
        phase: None,
    };
    let position = {
        let mut journal = journal();
        let Some(journal) = journal.as_mut() else {
            return Ok(());
        };
        journal.append(entry, None)?;
        journal.lines
    };
    settle(position)
}

pub fn refused(peer: Option<super::peer::Peer>, reason: &str) {
    event(
        "connection-refused",
        peer,
        None,
        json!({"reason": clip(reason, RESULT_LIMIT).0}),
    );
}

pub fn preempted(victim: u64, attempt: u64, waiter: u64, priorities: (i32, i32)) {
    let entry = Entry {
        seq: 0,
        at_ms: crate::shim::now_ms(),
        action: "preempt".to_owned(),
        target: Some(victim.to_string()),
        peer_uid: None,
        peer_pid: None,
        session: None,
        params: json!({
            "attempt": attempt,
            "for": waiter,
            "priority": priorities.0,
            "for_priority": priorities.1,
        }),
        result: "ok".to_owned(),
        operation: None,
        phase: None,
        truncated: false,
    };
    if let Some(journal) = journal().as_mut()
        && let Err(error) = journal.append(entry, None)
    {
        complain(&error);
    }
}

pub fn authentication(peer: Option<super::peer::Peer>, user: &str, result: &str, reason: &str) {
    let target = clip(user, TARGET_LIMIT);
    let entry = Entry {
        seq: 0,
        at_ms: crate::shim::now_ms(),
        action: "authenticate".to_owned(),
        truncated: target.1,
        target: Some(target.0),
        peer_uid: peer.map(|peer| peer.uid),
        peer_pid: peer.map(|peer| peer.pid),
        session: None,
        params: json!({"reason": clip(reason, RESULT_LIMIT).0}),
        result: result.to_owned(),
        operation: None,
        phase: None,
    };
    if let Some(journal) = journal().as_mut()
        && let Err(error) = journal.limited(entry)
    {
        complain(&error);
    }
}

pub fn management(
    peer: Option<super::peer::Peer>,
    person: &str,
    session: &str,
    words: &[String],
    result: &str,
) {
    let target = clip(person, TARGET_LIMIT);
    let line = clip(&words.join(" "), RESULT_LIMIT);
    let params = if line.1 {
        json!({"words": line.0})
    } else {
        json!({"words": line.0, "argv": words})
    };
    let entry = Entry {
        seq: 0,
        at_ms: crate::shim::now_ms(),
        action: "management".to_owned(),
        truncated: target.1 || line.1,
        target: Some(target.0),
        peer_uid: peer.map(|peer| peer.uid),
        peer_pid: peer.map(|peer| peer.pid),
        session: Some(session.to_owned()),
        params,
        result: result.to_owned(),
        operation: None,
        phase: None,
    };
    if let Some(journal) = journal().as_mut()
        && let Err(error) = journal.limited(entry)
    {
        complain(&error);
    }
}

pub fn domain_read(
    uid: u32,
    person: Option<&str>,
    session: Option<&str>,
    words: &[String],
    named: &[String],
) {
    let target = clip(person.unwrap_or(""), TARGET_LIMIT);
    let line = clip(&words.join(" "), RESULT_LIMIT);
    let entry = Entry {
        seq: 0,
        at_ms: crate::shim::now_ms(),
        action: "domain-read".to_owned(),
        truncated: target.1 || line.1,
        target: Some(target.0),
        peer_uid: Some(uid),
        peer_pid: None,
        session: session.map(str::to_owned),
        params: json!({"words": line.0, "persons": named}),
        result: "ok".to_owned(),
        operation: None,
        phase: None,
    };
    if let Some(journal) = journal().as_mut()
        && let Err(error) = journal.limited(entry)
    {
        complain(&error);
    }
}

pub fn domain_write(
    uid: u32,
    person: Option<&str>,
    session: Option<&str>,
    route: &str,
    result: &str,
) {
    let target = clip(person.unwrap_or(""), TARGET_LIMIT);
    let route = clip(route, RESULT_LIMIT);
    let entry = Entry {
        seq: 0,
        at_ms: crate::shim::now_ms(),
        action: "domain-write".to_owned(),
        truncated: target.1 || route.1,
        target: Some(target.0),
        peer_uid: Some(uid),
        peer_pid: None,
        session: session.map(str::to_owned),
        params: json!({"route": route.0}),
        result: result.to_owned(),
        operation: None,
        phase: None,
    };
    if let Some(journal) = journal().as_mut()
        && let Err(error) = journal.limited(entry)
    {
        complain(&error);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recalled {
    pub seq: u64,
    pub at_ms: u64,
    pub words: Vec<String>,
    pub result: String,
    pub exit_status: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recall {
    pub lines: Vec<Recalled>,
    pub more: bool,
    pub cursor: Option<u64>,
}

pub const RECALL_FILES: usize = 8;
pub const RECALL_BYTES: u64 = 64 << 20;

const CHANNEL_RECORDS: [&str; 3] = ["claim", "end", "lock"];

fn recalled(entry: Entry, person: &str) -> Option<Recalled> {
    if entry.action != "management"
        || entry.truncated
        || entry.target.as_deref() != Some(person)
        || entry.result == "asked"
        || entry.result == "view"
    {
        return None;
    }
    let words: Vec<String> = match entry.params.get("argv").and_then(Value::as_array) {
        Some(argv) => argv
            .iter()
            .map(|word| word.as_str().map(str::to_owned))
            .collect::<Option<_>>()?,
        None => entry
            .params
            .get("words")?
            .as_str()?
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
    };
    if words.is_empty() || CHANNEL_RECORDS.iter().any(|record| words == [*record]) {
        return None;
    }
    let exit_status = entry
        .result
        .strip_prefix("exit ")
        .and_then(|status| status.parse::<i64>().ok());
    Some(Recalled {
        seq: entry.seq,
        at_ms: entry.at_ms,
        words,
        result: entry.result,
        exit_status,
    })
}

fn tail(path: &Path, room: u64) -> io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if size <= room {
        let mut bytes = Vec::with_capacity(size as usize);
        file.read_to_end(&mut bytes)?;
        return Ok(bytes);
    }
    file.seek(SeekFrom::Start(size - room))?;
    let mut bytes = Vec::with_capacity(room as usize);
    file.take(room).read_to_end(&mut bytes)?;
    let start = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |at| at + 1);
    Ok(bytes.split_off(start))
}

pub fn recall_in(
    directory: &Path,
    person: &str,
    contains: Option<&str>,
    before: Option<u64>,
    limit: usize,
) -> io::Result<Recall> {
    let mut files = vec![(None, directory.join(CURRENT))];
    files.extend(
        rotated(directory)?
            .into_iter()
            .rev()
            .filter(|first| before.is_none_or(|before| *first < before))
            .map(|first| (Some(first), directory.join(format!("{first}.jsonl")))),
    );
    let mut found: Vec<Recalled> = Vec::new();
    let mut read = 0u64;
    let mut scanned = 0usize;
    let mut lowest: Option<u64> = None;
    for (first, path) in files {
        let size = match fs::metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if scanned > 0 && (scanned == RECALL_FILES || read + size > RECALL_BYTES) {
            let cursor = lowest.filter(|lowest| before.is_none_or(|before| *lowest < before));
            return Ok(Recall {
                lines: found,
                more: cursor.is_some(),
                cursor,
            });
        }
        let bytes = match tail(&path, RECALL_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let whole = bytes.len() as u64 >= size;
        read += size.min(RECALL_BYTES);
        scanned += 1;
        let entries = entries(&bytes).0;
        let oldest = match first {
            Some(first) if whole => Some(first),
            _ => entries.first().map(|entry| entry.seq),
        };
        if let Some(oldest) = oldest {
            lowest = Some(lowest.map_or(oldest, |lowest: u64| lowest.min(oldest)));
        }
        for entry in entries.into_iter().rev() {
            if before.is_some_and(|before| entry.seq >= before) {
                continue;
            }
            let Some(line) = recalled(entry, person) else {
                continue;
            };
            if contains.is_some_and(|text| !line.words.join(" ").contains(text)) {
                continue;
            }
            if found.last().is_some_and(|newer| newer.words == line.words) {
                continue;
            }
            if found.len() == limit {
                let cursor = found.last().map(|last| last.seq);
                return Ok(Recall {
                    lines: found,
                    more: true,
                    cursor,
                });
            }
            found.push(line);
        }
    }
    Ok(Recall {
        lines: found,
        more: false,
        cursor: None,
    })
}

pub fn recall(
    person: &str,
    contains: Option<&str>,
    before: Option<u64>,
    limit: usize,
) -> io::Result<Recall> {
    let directory = journal()
        .as_ref()
        .map(|journal| journal.directory.clone())
        .ok_or_else(|| io::Error::other(super::message("the audit journal is not open")))?;
    recall_in(&directory, person, contains, before, limit)
}

pub fn unreadable(line: &[u8]) {
    let sample: String = line
        .iter()
        .take(SAMPLE_BYTES)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    event(
        "unreadable-request",
        super::peer::current(),
        None,
        json!({"bytes": line.len(), "first_bytes_hex": sample}),
    );
}

pub fn unknown(name: &str) {
    event(
        "unknown-request",
        super::peer::current(),
        Some(name),
        Value::Null,
    );
}

pub fn validate(store: &Store) -> io::Result<()> {
    if foreign(store)?.is_empty() {
        return Ok(());
    }
    Err(io::Error::other(super::message("invalid audit journal")))
}

/// The entries of the journal's directory that are not its own.
///
pub fn foreign(store: &Store) -> io::Result<Vec<PathBuf>> {
    let directory = directory(store);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(io::Error::other(super::message("invalid audit journal"))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    let known = rotated(&directory)?;
    let mut found = Vec::new();
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let listed = name == CURRENT
            || known
                .iter()
                .any(|first| name.to_str() == Some(format!("{first}.jsonl").as_str()));
        if !listed || !entry.file_type()?.is_file() {
            found.push(entry.path());
        }
    }
    Ok(found)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Verified {
    pub chained: u64,
    pub before_chain: u64,
    pub unreadable: u64,
    pub first_seq: Option<u64>,
    pub last_seq: Option<u64>,
    pub head: String,
    pub heads: std::collections::BTreeMap<u64, Vec<String>>,
    pub authenticated: u64,
    pub unauthenticated: u64,
}

pub type Key = ([u8; 32], [u8; 32]);

pub fn key_text(text: &str) -> Option<Key> {
    let (head, key) = text.split_once(':')?;
    Some((unhex(head)?, unhex(key)?))
}

pub fn verify_lines(files: &[(String, Vec<u8>)], keys: &[Key]) -> Result<Verified, String> {
    let mut verified = Verified {
        chained: 0,
        before_chain: 0,
        unreadable: 0,
        first_seq: None,
        last_seq: None,
        head: hex(&[0u8; 32]),
        heads: std::collections::BTreeMap::new(),
        authenticated: 0,
        unauthenticated: 0,
    };
    let mut previous: Option<[u8; 32]> = None;
    let mut current: Option<[u8; 32]> = None;
    for (name, bytes) in files {
        for (number, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(line) else {
                verified.unreadable += 1;
                continue;
            };
            let Ok(entry) = serde_json::from_value::<Entry>(value.clone()) else {
                verified.unreadable += 1;
                continue;
            };
            match value.get("prev").and_then(Value::as_str) {
                Some(prev) => {
                    if let Some(expected) = previous
                        && unhex(prev) != Some(expected)
                    {
                        return Err(format!(
                            "the journal was changed at seq {} ({name}, line {}): it does not continue the line before it",
                            entry.seq,
                            number + 1
                        ));
                    }
                    verified.chained += 1;
                }
                None if verified.chained > 0 => {
                    return Err(format!(
                        "the journal was changed at seq {} ({name}, line {}): a line without its link follows linked lines",
                        entry.seq,
                        number + 1
                    ));
                }
                None => verified.before_chain += 1,
            }
            if value.get("epoch") == Some(&Value::Bool(true)) {
                let prev = value.get("prev").and_then(Value::as_str).and_then(unhex);
                current = keys
                    .iter()
                    .find(|(head, _)| Some(*head) == prev)
                    .map(|(_, key)| *key);
            }
            if let Some((message, tag)) = unsealed(line) {
                match current {
                    Some(key) if mac(&key, &message) == tag => {
                        verified.authenticated += 1;
                        current = Some(ratchet(&key));
                    }
                    Some(_) => {
                        return Err(format!(
                            "the journal was changed at seq {} ({name}, line {}): it does not carry the tag of its key",
                            entry.seq,
                            number + 1
                        ));
                    }
                    None => verified.unauthenticated += 1,
                }
            }
            let head = head_after(line);
            previous = Some(head);
            verified.first_seq.get_or_insert(entry.seq);
            verified.last_seq = Some(entry.seq);
            verified.head = hex(&head);
            verified
                .heads
                .entry(entry.seq)
                .or_default()
                .push(hex(&head));
        }
    }
    Ok(verified)
}

pub fn verify(store: &Store, keys: &[Key]) -> Result<Verified, String> {
    verify_directory(&directory(store), keys)
}

pub fn verify_directory(directory: &Path, keys: &[Key]) -> Result<Verified, String> {
    let mut paths: Vec<PathBuf> = rotated(directory)
        .map_err(|error| format!("{}: {error}", directory.display()))?
        .into_iter()
        .map(|first| directory.join(format!("{first}.jsonl")))
        .collect();
    paths.push(directory.join(CURRENT));
    let mut files = Vec::new();
    for path in paths {
        match fs::read(&path) {
            Ok(bytes) => files.push((
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                bytes,
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    verify_lines(&files, keys)
}

pub struct Filter {
    pub target: Option<String>,
    pub action: Option<String>,
    pub since_ms: Option<u64>,
}

pub fn read(store: &Store, filter: &Filter) -> io::Result<(Vec<Entry>, usize)> {
    let directory = directory(store);
    let mut files: Vec<PathBuf> = match rotated(&directory) {
        Ok(files) => files
            .into_iter()
            .map(|first| directory.join(format!("{first}.jsonl")))
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(error) => return Err(error),
    };
    files.push(directory.join(CURRENT));
    let mut found = Vec::new();
    let mut unreadable = 0;
    for path in files {
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let (entries, skipped) = entries(&bytes);
        unreadable += skipped;
        found.extend(entries);
    }
    Ok((paired(found, filter), unreadable))
}

fn paired(found: Vec<Entry>, filter: &Filter) -> Vec<Entry> {
    let ended: std::collections::BTreeSet<u64> = found
        .iter()
        .filter(|entry| entry.phase.as_deref() == Some(END))
        .map(|entry| entry.seq)
        .collect();
    let mut shown: Vec<Entry> = found
        .into_iter()
        .filter_map(|mut entry| match entry.phase.as_deref() {
            Some(BEGIN) if ended.contains(&entry.seq) => None,
            Some(BEGIN) => {
                entry.result = UNKNOWN.to_owned();
                Some(entry)
            }
            _ => {
                entry.phase = None;
                Some(entry)
            }
        })
        .filter(|entry| {
            filter
                .target
                .as_ref()
                .is_none_or(|target| entry.target.as_ref() == Some(target))
                && filter
                    .action
                    .as_ref()
                    .is_none_or(|action| &entry.action == action)
                && filter.since_ms.is_none_or(|since| entry.at_ms >= since)
        })
        .collect();
    shown.sort_by_key(|entry| entry.seq);
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(seq: u64) -> Entry {
        Entry {
            seq,
            at_ms: seq,
            action: "cancel".to_owned(),
            target: Some(seq.to_string()),
            peer_uid: Some(1000),
            peer_pid: None,
            session: None,
            params: json!({}),
            result: "ok".to_owned(),
            operation: None,
            phase: None,
            truncated: false,
        }
    }

    fn journal(count: u64) -> Vec<Vec<u8>> {
        let mut head = [0u8; 32];
        (1..=count)
            .map(|seq| {
                let line = chained(crate::json::bytes(&entry(seq)), &head);
                head = head_after(&line);
                line
            })
            .collect()
    }

    fn file(lines: &[Vec<u8>]) -> Vec<(String, Vec<u8>)> {
        vec![("current.jsonl".to_owned(), lines.join(&b'\n'))]
    }

    fn sealed_journal(count: u64, key: [u8; 32], change: Option<u64>) -> Vec<Vec<u8>> {
        let mut head = [0u8; 32];
        let mut key = key;
        (1..=count)
            .map(|seq| {
                let mut written = entry(seq);
                if change == Some(seq) {
                    written.result = "refused".to_owned();
                }
                let line = sealed(chained(crate::json::bytes(&written), &head), &key, seq == 1);
                head = head_after(&line);
                key = ratchet(&key);
                line
            })
            .collect()
    }

    #[test]
    fn the_tag_and_the_ratchet_match_python_hmac() {
        let key: [u8; 32] = std::array::from_fn(|at| at as u8);
        assert_eq!(
            hex(&mac(&key, b"job audit")),
            "5371d86c526225e7981a6451fb4d2d4a7abb2778a40a67fad624670869c718fb"
        );
        assert_eq!(
            hex(&ratchet(&key)),
            "8d12caf3a181bd6afcabd9572b535c3d122026e09b627cbc00eff88f58482ca5"
        );
    }

    #[test]
    fn records_carry_the_tags_of_the_given_key() {
        let key = [7u8; 32];
        let verified =
            verify_lines(&file(&sealed_journal(5, key, None)), &[([0u8; 32], key)]).unwrap();
        assert_eq!(verified.authenticated, 5);
        let unknown = verify_lines(&file(&sealed_journal(5, key, None)), &[]).unwrap();
        assert_eq!((unknown.authenticated, unknown.unauthenticated), (0, 5));
    }

    #[test]
    fn a_journal_rewritten_without_the_key_fails_its_tags() {
        let key = [7u8; 32];
        let forged = sealed_journal(5, [9u8; 32], Some(3));
        let broken = verify_lines(&file(&forged), &[([0u8; 32], key)]).unwrap_err();
        assert!(
            broken.contains("seq 1") && broken.contains("tag"),
            "{broken}"
        );
    }

    #[test]
    fn an_untouched_journal_is_linked_from_end_to_end() {
        let verified = verify_lines(&file(&journal(5)), &[]).unwrap();
        assert_eq!(verified.chained, 5);
        assert_eq!((verified.first_seq, verified.last_seq), (Some(1), Some(5)));
    }

    #[test]
    fn a_changed_line_breaks_the_link_to_the_next() {
        let mut lines = journal(5);
        lines[2] = String::from_utf8(lines[2].clone())
            .unwrap()
            .replace("\"ok\"", "\"refused\"")
            .into_bytes();
        let broken = verify_lines(&file(&lines), &[]).unwrap_err();
        assert!(broken.contains("seq 4"), "{broken}");
    }

    #[test]
    fn a_removed_line_breaks_the_link() {
        let mut lines = journal(5);
        lines.remove(1);
        assert!(
            verify_lines(&file(&lines), &[])
                .unwrap_err()
                .contains("seq 3")
        );
    }

    #[test]
    fn rewriting_every_later_line_changes_the_head() {
        let original = verify_lines(&file(&journal(5)), &[]).unwrap();
        let mut head = [0u8; 32];
        let forged: Vec<Vec<u8>> = (1..=5)
            .map(|seq| {
                let mut changed = entry(seq);
                if seq == 2 {
                    changed.result = "refused".to_owned();
                }
                let line = chained(crate::json::bytes(&changed), &head);
                head = head_after(&line);
                line
            })
            .collect();
        let rewritten = verify_lines(&file(&forged), &[]).unwrap();
        assert_ne!(rewritten.head, original.head);
    }

    #[test]
    fn lines_from_before_the_chain_are_counted_apart() {
        let mut lines = vec![crate::json::bytes(&entry(1))];
        let mut head = head_after(&lines[0]);
        for seq in 2..=3 {
            let line = chained(crate::json::bytes(&entry(seq)), &head);
            head = head_after(&line);
            lines.push(line);
        }
        let verified = verify_lines(&file(&lines), &[]).unwrap();
        assert_eq!((verified.before_chain, verified.chained), (1, 2));
    }

    #[test]
    fn a_head_kept_before_the_end_of_a_request_still_matches_after_it() {
        let mut lines = journal(3);
        let kept = verify_lines(&file(&lines), &[]).unwrap();
        let mut end = entry(3);
        end.phase = Some(END.to_owned());
        let head = head_after(lines.last().unwrap());
        lines.push(chained(crate::json::bytes(&end), &head));
        let later = verify_lines(&file(&lines), &[]).unwrap();
        assert!(later.heads[&3].contains(&kept.head));
        assert_ne!(later.head, kept.head);
    }

    #[test]
    fn a_heartbeat_shorter_than_ten_seconds_is_refused() {
        let every = |heartbeat_s| Settings {
            heartbeat_s,
            ..Settings::default()
        };
        assert!(every(0).validate().is_ok());
        assert!(every(9).validate().is_err());
        assert!(every(10).validate().is_ok());
    }

    #[test]
    fn a_line_cut_short_is_skipped() {
        let mut lines = journal(3);
        lines.insert(2, b"{\"seq\":9,\"at_".to_vec());
        let verified = verify_lines(&file(&lines), &[]).unwrap();
        assert_eq!((verified.chained, verified.unreadable), (3, 1));
    }
}

#[cfg(test)]
mod keeping_tests {
    use super::*;

    #[test]
    fn keeping_every_file_is_a_valid_setting_and_no_rotation_size_is_not() {
        let all = Settings {
            keep_files: 0,
            rotate_bytes: 1024,
            heartbeat_s: 0,
        };
        assert!(all.validate().is_ok());
        let none = Settings {
            keep_files: 8,
            rotate_bytes: 0,
            heartbeat_s: 0,
        };
        assert!(none.validate().is_err());
    }
}

#[cfg(test)]
mod recall_tests {
    use super::*;

    fn line(seq: u64, person: &str, words: &[&str], result: &str) -> String {
        let words: Vec<String> = words.iter().map(|word| word.to_string()).collect();
        serde_json::to_string(&Entry {
            seq,
            at_ms: 1_000 + seq,
            action: "management".to_owned(),
            target: Some(person.to_owned()),
            peer_uid: Some(1001),
            peer_pid: Some(77),
            session: Some(format!("console:{person}:9")),
            params: json!({"words": words.join(" "), "argv": words}),
            result: result.to_owned(),
            operation: None,
            phase: None,
            truncated: false,
        })
        .unwrap()
    }

    fn written(name: &str, files: &[(&str, Vec<String>)]) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("job-recall-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        for (file, lines) in files {
            fs::write(directory.join(file), lines.join("\n") + "\n").unwrap();
        }
        directory
    }

    fn words(found: &[Recalled]) -> Vec<String> {
        found.iter().map(|line| line.words.join(" ")).collect()
    }

    #[test]
    fn the_persons_own_lines_come_back_newest_first_across_rotated_files() {
        let directory = written(
            "order",
            &[
                (
                    "1.jsonl",
                    vec![
                        line(1, "tim", &["queue", "builds", "show"], "asked"),
                        line(2, "tim", &["queue", "builds", "show"], "exit 0"),
                    ],
                ),
                (
                    "current.jsonl",
                    vec![
                        line(3, "ann", &["host", "show"], "exit 0"),
                        line(4, "tim", &["change", "7", "undo"], "exit 1"),
                        line(5, "tim", &["claim"], "granted"),
                    ],
                ),
            ],
        );
        let recall = recall_in(&directory, "tim", None, None, 50).unwrap();
        let found = recall.lines;
        assert_eq!(words(&found), ["change 7 undo", "queue builds show"]);
        assert_eq!(found[0].exit_status, Some(1));
        assert!(!recall.more);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_cursor_a_limit_and_a_text_page_through_the_lines() {
        let directory = written(
            "paging",
            &[(
                "current.jsonl",
                (1..=6)
                    .map(|seq| line(seq, "tim", &["queue", &format!("q{seq}"), "show"], "exit 0"))
                    .collect(),
            )],
        );
        let first = recall_in(&directory, "tim", None, None, 2).unwrap();
        assert_eq!(words(&first.lines), ["queue q6 show", "queue q5 show"]);
        assert!(first.more);
        assert_eq!(first.cursor, Some(first.lines[1].seq));
        let next = recall_in(&directory, "tim", None, first.cursor, 2).unwrap();
        assert_eq!(words(&next.lines), ["queue q4 show", "queue q3 show"]);
        let matching = recall_in(&directory, "tim", Some("q2"), None, 50).unwrap();
        assert_eq!(words(&matching.lines), ["queue q2 show"]);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_word_with_a_space_comes_back_as_one_word_and_a_repeat_once() {
        let directory = written(
            "words",
            &[(
                "current.jsonl",
                vec![
                    line(
                        1,
                        "tim",
                        &["configuration", "commit", "comment", "two words"],
                        "exit 0",
                    ),
                    line(2, "tim", &["job", "9", "output", "follow"], "gone"),
                    line(3, "tim", &["host", "show"], "refused"),
                    line(4, "tim", &["host", "show"], "refused"),
                ],
            )],
        );
        let found = recall_in(&directory, "tim", None, None, 50).unwrap().lines;
        assert_eq!(found.len(), 3);
        assert_eq!(
            (found[0].result.as_str(), found[0].exit_status),
            ("refused", None)
        );
        assert_eq!(
            (found[1].result.as_str(), found[1].exit_status),
            ("gone", None)
        );
        assert_eq!(found[2].words[3], "two words");
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_scan_stops_at_its_bound_of_files_and_says_where_to_go_on() {
        let mut files: Vec<(String, Vec<String>)> = (0..12u64)
            .map(|n| {
                let seq = 1 + n * 2;
                (
                    format!("{seq}.jsonl"),
                    vec![
                        line(seq, "ann", &["host", "show"], "exit 0"),
                        line(seq + 1, "ann", &["host", "show"], "exit 0"),
                    ],
                )
            })
            .collect();
        files.push((
            "current.jsonl".to_owned(),
            vec![line(30, "tim", &["queue", "q1", "show"], "exit 0")],
        ));
        let named: Vec<(&str, Vec<String>)> = files
            .iter()
            .map(|(name, lines)| (name.as_str(), lines.clone()))
            .collect();
        let directory = written("bound", &named);
        let first = recall_in(&directory, "tim", Some("nothing"), None, 50).unwrap();
        assert!(first.lines.is_empty());
        assert!(first.more);
        let cursor = first.cursor.unwrap();
        assert_eq!(cursor, 11);
        let next = recall_in(&directory, "tim", Some("nothing"), Some(cursor), 50).unwrap();
        assert!(!next.more, "{next:?}");
        assert!(next.cursor.is_none());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_channels_own_records_of_a_claim_a_lock_and_an_end_are_not_recalled() {
        let directory = written(
            "channel",
            &[(
                "current.jsonl",
                vec![
                    line(1, "tim", &["claim"], "granted"),
                    line(2, "tim", &["host", "show"], "exit 0"),
                    line(3, "tim", &["lock"], "locked"),
                    line(4, "tim", &["lock"], "not unlocked"),
                    line(5, "tim", &["lock"], "unlocked"),
                    line(6, "tim", &["end"], "closed"),
                ],
            )],
        );
        let recall = recall_in(&directory, "tim", None, None, 50).unwrap();
        assert_eq!(words(&recall.lines), ["host show"]);
        let _ = fs::remove_dir_all(&directory);
    }
}
