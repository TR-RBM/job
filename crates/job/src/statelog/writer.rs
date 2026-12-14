use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use super::disk::Disk;
use super::frame::{self, BLOCK, MAX_ENTRY, Refused, Segment};
use super::segment::{self, Active, SEGMENT};

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub segment: u64,
    pub entries: usize,
    pub bytes: usize,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            segment: SEGMENT,
            entries: 1024,
            bytes: 8 << 20,
        }
    }
}

pub struct Hooks {
    pub abort: Arc<dyn Fn(&str) + Send + Sync>,
    pub salt: Box<dyn FnMut() -> u64 + Send>,
}

pub fn random() -> u64 {
    let mut bytes = [0u8; 8];
    let mut filled = 0;
    while filled < bytes.len() {
        let got = unsafe {
            libc::getrandom(bytes[filled..].as_mut_ptr().cast(), bytes.len() - filled, 0)
        };
        if got > 0 {
            filled += got as usize;
        } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            std::process::abort();
        }
    }
    u64::from_le_bytes(bytes)
}

impl Default for Hooks {
    fn default() -> Hooks {
        Hooks {
            abort: Arc::new(|reason| {
                crate::service::log::warning(&format!(
                    "the state log cannot be written, the service ends: {reason}"
                ));
                std::process::abort();
            }),
            salt: Box::new(random),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped;

type Batch = Vec<(u8, Vec<u8>)>;

struct Queue {
    entries: VecDeque<(u8, Vec<u8>)>,
    next_lsn: u64,
    stopping: bool,
    rolls: u64,
}

struct Shared {
    queue: Mutex<Queue>,
    more: Condvar,
    durable: AtomicU64,
    rolled: AtomicU64,
    failed: AtomicBool,
    waiting: Mutex<()>,
    flushed: Condvar,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    fn published(&self, change: impl FnOnce()) {
        let held = locked(&self.waiting);
        change();
        drop(held);
        self.flushed.notify_all();
    }
}

pub struct Writer {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Clone)]
pub struct Waiter(Arc<Shared>);

impl Waiter {
    pub fn wait(&self, ticket: u64) -> Result<(), Stopped> {
        waited(&self.0, ticket)
    }

    pub fn reached(&self, ticket: u64) -> bool {
        self.0.durable.load(Ordering::Acquire) >= ticket
    }
}

fn waited(shared: &Shared, ticket: u64) -> Result<(), Stopped> {
    if shared.durable.load(Ordering::Acquire) >= ticket {
        return Ok(());
    }
    let mut held = locked(&shared.waiting);
    loop {
        if shared.durable.load(Ordering::Acquire) >= ticket {
            return Ok(());
        }
        if shared.failed.load(Ordering::Acquire) {
            return Err(Stopped);
        }
        held = shared
            .flushed
            .wait(held)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

struct Flusher<D> {
    disk: D,
    shared: Arc<Shared>,
    active: Active,
    next_lsn: u64,
    settings: Settings,
    salt: Box<dyn FnMut() -> u64 + Send>,
    buffer: Vec<u8>,
}

impl<D: Disk> Flusher<D> {
    fn taken(&self) -> Result<Option<Batch>, String> {
        let room = usize::try_from(self.settings.segment)
            .unwrap_or(usize::MAX)
            .saturating_sub(BLOCK);
        let most = self.settings.bytes.max(BLOCK).min(room);
        let mut queue = locked(&self.shared.queue);
        let asked = |queue: &Queue| queue.rolls > self.shared.rolled.load(Ordering::Acquire);
        while queue.entries.is_empty() && !queue.stopping && !asked(&queue) {
            queue = self
                .shared
                .more
                .wait(queue)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if queue.entries.is_empty() && asked(&queue) {
            return Ok(Some(Vec::new()));
        }
        let mut count = 0;
        let mut lengths = Vec::new();
        for (_, body) in queue.entries.iter().take(self.settings.entries.max(1)) {
            lengths.push(body.len());
            match frame::group_size(lengths.iter().copied()) {
                Some(size) if size <= most => count += 1,
                _ => break,
            }
        }
        if count == 0 {
            return match queue.entries.front() {
                None => Ok(None),
                Some((_, body)) => Err(format!(
                    "an entry of {} bytes does not fit a segment of {} bytes",
                    body.len(),
                    self.settings.segment
                )),
            };
        }
        Ok(Some(queue.entries.drain(..count).collect()))
    }

    fn flushed(&mut self, entries: &[(u8, Vec<u8>)]) -> Result<(), String> {
        let size = frame::group_size(entries.iter().map(|(_, body)| body.len()))
            .ok_or("a group too large to measure")? as u64;
        if self.active.offset + size > self.active.size {
            let header = Segment {
                number: self.active.header.number + 1,
                salt: (self.salt)(),
                first_lsn: self.next_lsn,
            };
            segment::create(&self.disk, header, self.settings.segment)
                .map_err(|refusal| format!("cannot create the next segment: {refusal:?}"))?;
            self.active = Active {
                header,
                offset: BLOCK as u64,
                size: self.settings.segment,
            };
        }
        let borrowed: Vec<(u8, &[u8])> = entries
            .iter()
            .map(|(kind, body)| (*kind, body.as_slice()))
            .collect();
        self.buffer.clear();
        let next = frame::encode(
            self.active.header.salt,
            self.next_lsn,
            &borrowed,
            &mut self.buffer,
        )
        .map_err(|refused| format!("cannot encode a group: {refused:?}"))?;
        let name = segment::name(self.active.header.first_lsn);
        self.disk
            .write(&name, self.active.offset, &self.buffer)
            .map_err(|error| format!("cannot write {name}: {error}"))?;
        self.disk
            .sync(&name)
            .map_err(|error| format!("cannot sync {name}: {error}"))?;
        self.active.offset += self.buffer.len() as u64;
        self.next_lsn = next;
        Ok(())
    }

    fn rolled(&mut self) -> Result<(), String> {
        if self.active.offset > BLOCK as u64 {
            let header = Segment {
                number: self.active.header.number + 1,
                salt: (self.salt)(),
                first_lsn: self.next_lsn,
            };
            segment::create(&self.disk, header, self.settings.segment)
                .map_err(|refusal| format!("cannot create the next segment: {refusal:?}"))?;
            self.active = Active {
                header,
                offset: BLOCK as u64,
                size: self.settings.segment,
            };
        }
        let asked = locked(&self.shared.queue).rolls;
        self.shared
            .published(|| self.shared.rolled.store(asked, Ordering::Release));
        Ok(())
    }

    fn run(&mut self) -> Result<(), String> {
        while let Some(entries) = self.taken()? {
            if entries.is_empty() {
                self.rolled()?;
                continue;
            }
            self.flushed(&entries)?;
            let durable = self.next_lsn - 1;
            self.shared
                .published(|| self.shared.durable.store(durable, Ordering::Release));
        }
        Ok(())
    }
}

impl Writer {
    pub fn start<D: Disk + Send + 'static>(
        disk: D,
        active: Option<Active>,
        next_lsn: u64,
        settings: Settings,
        mut hooks: Hooks,
    ) -> Result<Writer, segment::Refusal> {
        let active = match active {
            Some(active) => active,
            None => {
                let header = Segment {
                    number: 0,
                    salt: (hooks.salt)(),
                    first_lsn: next_lsn,
                };
                segment::create(&disk, header, settings.segment)?;
                Active {
                    header,
                    offset: BLOCK as u64,
                    size: settings.segment,
                }
            }
        };
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                entries: VecDeque::new(),
                next_lsn,
                stopping: false,
                rolls: 0,
            }),
            more: Condvar::new(),
            durable: AtomicU64::new(next_lsn.saturating_sub(1)),
            rolled: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            waiting: Mutex::new(()),
            flushed: Condvar::new(),
        });
        let mut flusher = Flusher {
            disk,
            shared: Arc::clone(&shared),
            active,
            next_lsn,
            settings,
            salt: hooks.salt,
            buffer: Vec::new(),
        };
        let abort = hooks.abort;
        let thread = std::thread::Builder::new()
            .name("state-log".to_owned())
            .spawn(move || {
                let ended =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| flusher.run()));
                let reason = match ended {
                    Ok(Ok(())) => return,
                    Ok(Err(reason)) => reason,
                    Err(_) => "the writer of the state log panicked".to_owned(),
                };
                abort(&reason);
                flusher
                    .shared
                    .published(|| flusher.shared.failed.store(true, Ordering::Release));
            })
            .map_err(segment::Refusal::Disk)?;
        Ok(Writer {
            shared,
            thread: Some(thread),
        })
    }

    pub fn append(&self, kind: u8, body: Vec<u8>) -> Result<u64, Refused> {
        if body.len() > MAX_ENTRY {
            return Err(Refused::Entry {
                index: 0,
                length: body.len(),
            });
        }
        let mut queue = locked(&self.shared.queue);
        let ticket = queue.next_lsn;
        queue.next_lsn = ticket.checked_add(1).ok_or(Refused::Lsn)?;
        queue.entries.push_back((kind, body));
        drop(queue);
        self.shared.more.notify_one();
        Ok(ticket)
    }

    pub fn last(&self) -> u64 {
        locked(&self.shared.queue).next_lsn.saturating_sub(1)
    }

    pub fn durable(&self) -> u64 {
        self.shared.durable.load(Ordering::Acquire)
    }

    pub fn wait(&self, ticket: u64) -> Result<(), Stopped> {
        waited(&self.shared, ticket)
    }

    pub fn roll(&self) -> Result<(), Stopped> {
        let asked = {
            let mut queue = locked(&self.shared.queue);
            queue.rolls += 1;
            queue.rolls
        };
        self.shared.more.notify_one();
        let mut held = locked(&self.shared.waiting);
        loop {
            if self.shared.rolled.load(Ordering::Acquire) >= asked {
                return Ok(());
            }
            if self.shared.failed.load(Ordering::Acquire) {
                return Err(Stopped);
            }
            held = self
                .shared
                .flushed
                .wait(held)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub fn waiter(&self) -> Waiter {
        Waiter(Arc::clone(&self.shared))
    }

    pub fn stop(mut self) {
        self.ended();
    }

    fn ended(&mut self) {
        locked(&self.shared.queue).stopping = true;
        self.shared.more.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.ended();
    }
}
