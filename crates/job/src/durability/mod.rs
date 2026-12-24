use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{Request, Response};
use crate::store::Store;

pub mod audit;
pub mod boot;
pub mod cli;
pub mod exit;
pub mod failpoint;
pub mod idempotency;
pub mod launch;
mod messages;
pub mod negotiation;
pub mod peer;
pub use failpoint::failpoint;
pub use messages::message;

pub fn sweep_transactions(store: &Store) -> io::Result<usize> {
    let directory = store.root.join(".transactions");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
        removed += 1;
    }
    if removed > 0 {
        fs::File::open(&directory)?.sync_all()?;
    }
    Ok(removed)
}

pub fn swept(result: io::Result<usize>) {
    match result {
        Ok(0) => {}
        Ok(count) => crate::service::log::info(&format!(
            "job daemon: {}: {count}",
            message("removed leftover temporary files of the idempotency index")
        )),
        Err(error) => crate::service::log::warning(&format!(
            "job daemon: {}: {error}",
            message("cannot remove leftover temporary files of the idempotency index")
        )),
    }
}

/// Cuts what a write left in a journal of this size when the disk was full, so that the line can be
/// written again. False when it is still there.
///
pub fn taken_back(journal: &fs::File, size: u64, error: &io::Error) -> bool {
    crate::statelog::disk::full(error) && journal.set_len(size).is_ok()
}

/// A rotation of a journal whose current file has its final name already.
///
pub struct Rotation {
    pub closed: String,
    /// The new current file is there.
    pub opened: bool,
}

impl Rotation {
    pub fn of(closed: String) -> Rotation {
        Rotation {
            closed,
            opened: false,
        }
    }
}

/// Removes the oldest files of a journal, the oldest first, once their going is on record. It stops at
/// one that stays, so that no file is missing in the middle; the rest goes with the next rotation.
///
pub fn removed(directory: &Path, names: impl Iterator<Item = String>) {
    for name in names {
        let path = directory.join(name);
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            crate::service::log::warning(&format!("cannot remove {}: {error}", path.display()));
            return;
        }
    }
}

pub fn exchange(line: &[u8], handler: impl FnOnce(Request) -> Response) -> Response {
    answered(line, negotiation::receive(line), handler)
}

pub fn answered(
    line: &[u8],
    received: Result<Request, negotiation::Refusal>,
    handler: impl FnOnce(Request) -> Response,
) -> Response {
    let request = match received {
        Ok(request) => request,
        Err(negotiation::Refusal::Unreadable(response)) => {
            if !line.iter().all(u8::is_ascii_whitespace) {
                audit::unreadable(line);
            }
            return *response;
        }
        Err(negotiation::Refusal::Unknown(name, response)) => {
            audit::unknown(&name);
            return *response;
        }
        Err(negotiation::Refusal::Unsupported(request, response)) => {
            audit::record(request.as_deref().and_then(audit::describe), &response);
            return *response;
        }
    };
    crate::pacing::request_begins();
    let begun = match audit::begin(audit::describe(&request)) {
        Ok(begun) => begun,
        Err(error) => {
            if crate::statelog::disk::full(&error)
                && matches!(request, Request::Submit { .. } | Request::Create { .. })
                && let Some(message) = crate::statelog::reserve::refusal()
            {
                return Response::Error { message };
            }
            return Response::Error {
                message: format!(
                    "{}: {error}",
                    message(
                        "the service cannot write its audit journal, so it changes nothing; free space or repair the audit directory in the state directory and try again"
                    )
                ),
            };
        }
    };
    let response = handler(request);
    if let Some(action) = audit::action(&begun) {
        crate::pacing::request_spent(action);
    }
    if begun.is_some() {
        failpoint("audit-before-end");
    }
    audit::end(begun, &response);
    response
}

fn unset(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_digest_version: Option<u32>,
    #[serde(default, skip_serializing_if = "unset")]
    pub replayed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_pid: Option<i32>,
    #[serde(default, skip_serializing_if = "unset")]
    pub launch_gated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_ended: Option<exit::Exit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_ordered_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "unset")]
    pub stop_bound: bool,
    #[serde(default, skip_serializing_if = "unset")]
    pub stop_asked: bool,
}

fn unfinished(path: &Path) -> PathBuf {
    path.with_extension(format!("tmp{}", std::process::id()))
}

pub fn write_in_boot<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let temporary = unfinished(path);
    let write = || {
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o660)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)?
            .write_all(&bytes)?;
        fs::rename(&temporary, path)
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}
