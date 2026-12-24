use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::model::{Job, Net, Spec};
use crate::store::{Recorded, Store, write_json};

const KEY_LIMIT: usize = 128;
const ENVIRONMENT_POLICY: &str = "captured-at-first-submission";

pub const DIGEST_VERSION: u32 = 2;

pub const AUTOMATIC_KEPT: Duration = Duration::from_secs(600);

pub const AUTOMATIC_ASKED: Duration = Duration::from_secs(300);

const _: () = assert!(
    AUTOMATIC_KEPT.as_secs() >= 2 * AUTOMATIC_ASKED.as_secs()
        && AUTOMATIC_ASKED.as_secs() >= 10 * crate::service::level::IN_JOB_WAIT.as_secs()
);

pub fn automatic(key: &str) -> bool {
    key.starts_with(crate::client::AUTOMATIC_KEY)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    pub owner: u32,
    pub key: String,
    pub digest: String,
    pub legacy: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<u32>,
    key: String,
    id: u64,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    digest_version: Option<u32>,
}

pub enum Lookup {
    Fresh,
    Existing(u64),
}

fn error(text: &str) -> io::Error {
    io::Error::other(super::message(text))
}

pub fn check(key: &str) -> Result<(), String> {
    if key.is_empty()
        || key.len() > KEY_LIMIT
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
    {
        return Err(super::message(
            "--idempotency-key needs 1 to 128 characters of A-Z a-z 0-9 . _ : -",
        ));
    }
    Ok(())
}

fn hash(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

fn directory(store: &Store) -> PathBuf {
    store.root.join("idempotency")
}

pub fn scoped(owner: u32, key: &str) -> String {
    hash(&format!("{owner}\0{key}"))
}

fn file(store: &Store, key: &Key) -> PathBuf {
    directory(store).join(format!("{}.json", scoped(key.owner, &key.key)))
}

fn legacy_file(store: &Store, key: &Key) -> PathBuf {
    directory(store).join(format!("{}.json", hash(&key.key)))
}

fn given(value: Value) -> Option<Value> {
    match value {
        Value::Null | Value::Bool(false) => None,
        Value::Array(items) if items.is_empty() => None,
        Value::Object(map) => {
            let kept: serde_json::Map<String, Value> = map
                .into_iter()
                .filter_map(|(name, inner)| given(inner).map(|inner| (name, inner)))
                .collect();
            (!kept.is_empty()).then_some(Value::Object(kept))
        }
        other => Some(other),
    }
}

fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut names: Vec<&String> = map.keys().collect();
            names.sort();
            out.push('{');
            for (index, name) in names.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(name.clone()).to_string());
                out.push(':');
                canonical(&map[name], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn requested(spec: &Spec, held: bool) -> Result<String, String> {
    let mut declared = spec.declared.clone();
    let pty = declared.terminal.take().is_some();
    if let Some(Net::Proxy(url)) = &mut declared.net {
        *url = crate::netsecret::split(url).0;
    }
    let options = serde_json::to_value(&declared).map_err(|error| error.to_string())?;
    let value = serde_json::json!({
        "digest_version": DIGEST_VERSION,
        "argv": spec.argv,
        "cwd": spec.cwd,
        "queue": spec.queue,
        "held": held,
        "pty": pty,
        "environment": ENVIRONMENT_POLICY,
        "options": given(options).unwrap_or_else(|| serde_json::json!({})),
    });
    let mut text = String::new();
    canonical(&value, &mut text);
    Ok(text)
}

fn legacy(spec: &Spec, held: bool) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&(
        &spec.argv,
        &spec.cwd,
        &spec.queue,
        &spec.declared,
        held,
        ENVIRONMENT_POLICY,
    ))
    .map_err(|error| error.to_string())
}

pub fn guard_digest(spec: &Spec) -> Result<String, String> {
    Ok(format!("{:x}", Sha256::digest(requested(spec, false)?)))
}

pub fn key(key: Option<String>, spec: &Spec, held: bool) -> Result<Option<Key>, String> {
    owned(crate::service::access::actor_uid(), key, spec, held)
}

fn owned(owner: u32, key: Option<String>, spec: &Spec, held: bool) -> Result<Option<Key>, String> {
    let Some(key) = key else {
        return Ok(None);
    };
    check(&key)?;
    Ok(Some(Key {
        owner,
        key,
        digest: format!("{:x}", Sha256::digest(requested(spec, held)?)),
        legacy: format!("{:x}", Sha256::digest(legacy(spec, held)?)),
    }))
}

pub fn edited(previous: Option<&Job>, spec: &Spec, held: bool) -> Result<Option<Key>, String> {
    owned(
        previous
            .and_then(|job| job.owner)
            .unwrap_or_else(crate::service::access::actor_uid),
        previous.and_then(|job| job.durability.idempotency_key.clone()),
        spec,
        held,
    )
}

pub fn lookup(store: &Store, key: &Key) -> io::Result<Lookup> {
    if let Some(found) = crate::statelog::service::reservation(key.owner, &key.key) {
        let Some(reserved) = found else {
            return Ok(Lookup::Fresh);
        };
        let entry = Entry {
            owner: Some(key.owner),
            key: key.key.clone(),
            id: reserved.id,
            digest: reserved.digest,
            digest_version: reserved.version,
        };
        return looked_up(store, key, entry, false);
    }
    let (bytes, inherited) = match fs::read(file(store, key)) {
        Ok(bytes) => (bytes, false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::read(legacy_file(store, key)) {
                Ok(bytes) => (bytes, true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Lookup::Fresh);
                }
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    let entry: Entry =
        serde_json::from_slice(&bytes).map_err(|_| error("invalid idempotency index"))?;
    looked_up(store, key, entry, inherited)
}

fn looked_up(store: &Store, key: &Key, entry: Entry, inherited: bool) -> io::Result<Lookup> {
    if entry.key != key.key || entry.id == 0 || entry.owner.is_some() == inherited {
        return Err(error("invalid idempotency index"));
    }
    let job = match recorded(store, entry.id) {
        Some(Recorded::Absent) => return Ok(Lookup::Fresh),
        Some(_) => store.load_job(entry.id),
        None => None,
    };
    let Some(job) = job else {
        return Err(io::Error::other(crate::ondemand::message(
            "Job {id} belongs to this idempotency key and its record cannot be read; nothing was added",
            &[("id", entry.id.to_string())],
        )));
    };
    let Some(job) = Some(job)
        .filter(|job| job.durability.idempotency_key.as_deref() == Some(key.key.as_str()))
        .filter(|job| !inherited || job.owner == Some(key.owner))
    else {
        return Ok(Lookup::Fresh);
    };
    let (recorded, version) = match &job.durability.spec_digest {
        Some(digest) => (digest, job.durability.spec_digest_version),
        None => (&entry.digest, entry.digest_version),
    };
    let wanted = if version == Some(DIGEST_VERSION) {
        &key.digest
    } else {
        &key.legacy
    };
    if recorded == wanted {
        Ok(Lookup::Existing(entry.id))
    } else {
        Err(io::Error::other(format!(
            "{}: {}",
            super::message(
                "this idempotency key already belongs to a Job with a different specification"
            ),
            job.id
        )))
    }
}

fn recorded(store: &Store, id: u64) -> Option<Recorded> {
    if crate::statelog::service::attached() {
        crate::statelog::service::recorded(id)
    } else {
        Some(store.recorded(id))
    }
}

pub fn reserve(store: &Store, key: &Key, id: u64) -> io::Result<()> {
    if crate::statelog::service::attached() {
        return crate::statelog::service::idempotency(
            key.owner,
            &key.key,
            &key.digest,
            Some(DIGEST_VERSION),
            Some(id),
        );
    }
    let directory = directory(store);
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => fs::File::open(&store.root)?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    write_json(
        &file(store, key),
        &Entry {
            owner: Some(key.owner),
            key: key.key.clone(),
            id,
            digest: key.digest.clone(),
            digest_version: Some(DIGEST_VERSION),
        },
    )
    .inspect_err(|_| {
        let _ = sweep(store);
    })?;
    Ok(())
}

pub fn release(store: &Store, key: &Key) {
    if crate::statelog::service::attached() {
        crate::store::shadowed(crate::statelog::service::idempotency(
            key.owner,
            &key.key,
            &key.digest,
            None,
            None,
        ));
        return;
    }
    let _ = fs::remove_file(file(store, key));
}

pub fn record(key: Option<&Key>, previous: Option<&Job>) -> super::Record {
    let peer = super::peer::current();
    super::Record {
        idempotency_key: key
            .map(|key| key.key.clone())
            .or_else(|| previous.and_then(|job| job.durability.idempotency_key.clone())),
        spec_digest: key
            .map(|key| key.digest.clone())
            .or_else(|| previous.and_then(|job| job.durability.spec_digest.clone())),
        spec_digest_version: match key {
            Some(_) => Some(DIGEST_VERSION),
            None => previous.and_then(|job| job.durability.spec_digest_version),
        },
        actor_uid: peer.map(|peer| peer.uid),
        actor_pid: peer.map(|peer| peer.pid),
        revision: previous.and_then(|job| job.durability.revision),
        ..Default::default()
    }
}

fn leftover(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.rsplit_once(".tmp"))
        .is_some_and(|(stem, pid)| {
            !stem.is_empty() && !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn listing(store: &Store) -> io::Result<Vec<fs::DirEntry>> {
    let directory = directory(store);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(error("invalid idempotency index")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    fs::read_dir(&directory)?.collect()
}

pub fn leftovers(store: &Store) -> io::Result<Vec<String>> {
    let mut names: Vec<String> = listing(store)?
        .into_iter()
        .filter(|entry| {
            leftover(&entry.file_name()) && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        .map(|entry| format!("idempotency/{}", entry.file_name().to_string_lossy()))
        .collect();
    names.sort();
    Ok(names)
}

pub fn sweep(store: &Store) -> io::Result<usize> {
    let names = leftovers(store)?;
    for name in &names {
        match fs::remove_file(store.root.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if !names.is_empty() {
        fs::File::open(directory(store))?.sync_all()?;
    }
    Ok(names.len())
}

fn entries(store: &Store) -> io::Result<Vec<(PathBuf, Entry)>> {
    let mut found = Vec::new();
    for entry in listing(store)? {
        if !entry.file_type()?.is_file() {
            return Err(error("invalid idempotency index"));
        }
        if leftover(&entry.file_name()) {
            continue;
        }
        let parsed: Entry = serde_json::from_slice(&fs::read(entry.path())?)
            .map_err(|_| error("invalid idempotency index"))?;
        if check(&parsed.key).is_err()
            || parsed.id == 0
            || entry.file_name()
                != format!(
                    "{}.json",
                    match parsed.owner {
                        Some(owner) => scoped(owner, &parsed.key),
                        None => hash(&parsed.key),
                    }
                )
                .as_str()
        {
            return Err(error("invalid idempotency index"));
        }
        found.push((entry.path(), parsed));
    }
    Ok(found)
}

pub fn validate(store: &Store) -> io::Result<()> {
    entries(store).map(|_| ())
}

pub fn forget(store: &Store, ids: &BTreeSet<u64>) -> io::Result<()> {
    let Ok(listed) = listing(store) else {
        return Ok(());
    };
    let mut removed = false;
    for entry in listed {
        let recorded = fs::read(entry.path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Entry>(&bytes).ok());
        if recorded.is_some_and(|recorded| ids.contains(&recorded.id)) {
            match fs::remove_file(entry.path()) {
                Ok(()) => removed = true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    if removed {
        fs::File::open(directory(store))?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> Store {
        let root = std::env::temp_dir().join(format!(
            "job-idempotency-test-{}-{name}",
            std::process::id()
        ));
        Store::open(root).unwrap()
    }

    fn key(owner: u32) -> Key {
        Key {
            owner,
            key: "nightly".to_owned(),
            digest: "new".to_owned(),
            legacy: "old".to_owned(),
        }
    }

    fn legacy_entry(store: &Store, id: u64, owner: u32) {
        let job: Job = serde_json::from_value(serde_json::json!({
            "id": id, "attempt": 1, "queue_id": crate::objects::DEFAULT_QUEUE, "policy": "ordinary",
            "state": "Queued", "submitted_ms": id, "released_ms": id, "owner": owner,
            "spec": {"argv": ["true"], "cwd": "/", "session": "test", "declared": {"priority": null, "devices": []}},
            "key": "test", "backend": "Watch", "log": "/unused", "usage": crate::model::Usage::default(),
            "idempotency_key": "nightly", "spec_digest": "old",
            "reservation": {"vector": {"cores_milli": 0, "memory": 0, "pids": 0}, "disk": 0, "devices": [],
                "cores_source": "Declared", "memory_source": "Unset", "disk_source": "Unset"}
        }))
        .unwrap();
        fs::create_dir_all(store.job_dir(id)).unwrap();
        write_json(&store.job_dir(id).join("job.json"), &job).unwrap();
        fs::create_dir_all(directory(store)).unwrap();
        write_json(
            &legacy_file(store, &key(owner)),
            &Entry {
                owner: None,
                key: "nightly".to_owned(),
                id,
                digest: "old".to_owned(),
                digest_version: None,
            },
        )
        .unwrap();
    }

    #[test]
    fn one_key_of_two_owners_names_two_index_files() {
        let store = store("names");
        assert_ne!(file(&store, &key(1000)), file(&store, &key(1001)));
    }

    #[test]
    fn a_legacy_entry_of_another_owner_is_fresh() {
        let store = store("foreign");
        legacy_entry(&store, 7, 1000);
        assert!(matches!(lookup(&store, &key(1001)), Ok(Lookup::Fresh)));
    }

    #[test]
    fn a_legacy_entry_of_the_same_owner_is_found() {
        let store = store("own");
        legacy_entry(&store, 7, 1000);
        assert!(matches!(
            lookup(&store, &key(1000)),
            Ok(Lookup::Existing(7))
        ));
    }
}
