//! What the service reads from the output of a Job that has ended: the error lines a later answer leaves
//! out, and whether a confined Job was refused a write. One thread reads it, outside the service's lock.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};

use crate::store::Store;

/// Each waiting output holds an open file.
const WAITING: usize = 64;
const REFUSED_LINES: usize = 5;

pub struct Ended {
    pub id: u64,
    pub key: String,
    pub log: Option<File>,
    pub terminal: bool,
    pub succeeded: bool,
    /// The exit status of a confined Job; none for a Job that was not confined.
    pub confined: Option<Option<i32>>,
}

static QUEUE: OnceLock<Option<SyncSender<(Store, Ended)>>> = OnceLock::new();

/// Hands the output of an ended Job to the reading thread and never waits for it. Beyond `WAITING` outputs
/// the error lines of the Job are not kept, and its confinement record says that the output was not read.
///
pub fn hand_over(store: &Store, ended: Ended) {
    let unread = match QUEUE.get_or_init(start) {
        Some(queue) => match queue.try_send((store.clone(), ended)) {
            Ok(()) => return,
            Err(TrySendError::Full(unread) | TrySendError::Disconnected(unread)) => unread,
        },
        None => (store.clone(), ended),
    };
    let (store, ended) = unread;
    record_confinement(&store, &ended, None);
}

fn start() -> Option<SyncSender<(Store, Ended)>> {
    let (queue, waiting) = sync_channel(WAITING);
    std::thread::Builder::new()
        .name("after-end".to_owned())
        .spawn(move || work(&waiting))
        .ok()
        .map(|_| queue)
}

fn work(waiting: &Receiver<(Store, Ended)>) {
    crate::service::access::enter_service();
    for (store, mut ended) in waiting {
        let (errors, refused) = read(&mut ended);
        if ended.succeeded {
            crate::templates::remember(&store, &ended.key, ended.id, errors);
        }
        record_confinement(&store, &ended, Some(&refused));
    }
}

/// The masked error lines, and the first lines that report a refused write.
fn read(ended: &mut Ended) -> (Vec<String>, Vec<String>) {
    let (mut errors, mut refused) = (Vec::new(), Vec::new());
    let Some(log) = ended.log.take() else {
        return (errors, refused);
    };
    for line in BufReader::new(log).split(b'\n').map_while(Result::ok) {
        let line = String::from_utf8_lossy(&line);
        let line = line.strip_suffix('\r').unwrap_or(&line);
        if ended.succeeded
            && let Some(error) = crate::templates::kept(line, ended.terminal)
        {
            errors.push(error);
        }
        if ended.confined.is_some()
            && refused.len() < REFUSED_LINES
            && crate::confine::REFUSAL_WORDS
                .iter()
                .any(|word| line.contains(word))
        {
            refused.push(line.to_owned());
        }
    }
    (errors, refused)
}

fn record_confinement(store: &Store, ended: &Ended, refused: Option<&[String]>) {
    let Some(exit) = ended.confined else {
        return;
    };
    let entry = serde_json::json!({
        "id": ended.id,
        "key": ended.key,
        "exit": exit,
        "refused": refused.map(|lines| !lines.is_empty()),
        "refusal_lines": refused.unwrap_or_default(),
    });
    let path = store.root.join("confine.jsonl");
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(format!("{entry}\n").as_bytes());
    }
}
