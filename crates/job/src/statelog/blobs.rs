use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::io;

use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::disk::{self, Disk};

pub const SECRET: &str = "store.secret";

const UNFINISHED_SECRET: &str = "new-store.secret.tmp";
const OWNER: usize = 4;
const ASIDE: &str = "damaged-";

pub type Key = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub entry: usize,
    pub owner: u64,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            entry: 1 << 20,
            owner: 64 << 20,
        }
    }
}

#[derive(Debug)]
pub enum Refusal {
    Disk(io::Error),
    Secret {
        length: usize,
    },
    Large {
        length: usize,
        limit: usize,
    },
    Full {
        owner: u32,
        used: u64,
        length: usize,
        limit: u64,
    },
    Damaged {
        name: String,
    },
    Unknown,
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Refusal {
        Refusal::Disk(error)
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Disk(error) => write!(out, "the environment store cannot be used: {error}"),
            Refusal::Secret { length } => write!(
                out,
                "{SECRET} holds {length} bytes, not the 32 of a store secret"
            ),
            Refusal::Large { length, limit } => write!(
                out,
                "an environment of {length} bytes is over the limit of {limit} bytes for one environment"
            ),
            Refusal::Full {
                owner,
                used,
                length,
                limit,
            } => write!(
                out,
                "user {owner} keeps {used} bytes of environments; {length} more would pass the limit of {limit} bytes for one user"
            ),
            Refusal::Damaged { name } => {
                write!(
                    out,
                    "the environment {name} is damaged: its content is not the one its name stands for"
                )
            }
            Refusal::Unknown => write!(out, "no environment is kept under this key"),
        }
    }
}

pub fn mac(secret: &[u8], parts: &[&[u8]]) -> Key {
    let mut mac = match Hmac::<Sha256>::new_from_slice(secret) {
        Ok(mac) => mac,
        Err(_) => unreachable!("HMAC takes a key of any length"),
    };
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// A damaged file and the name it was given, or why it could not be renamed.
///
#[derive(Debug)]
pub struct Aside {
    pub name: String,
    pub reason: String,
    pub to: io::Result<String>,
}

#[derive(Debug)]
pub enum Notice {
    Aside(Aside),
    Gone { name: String },
    Back { name: String, from: String },
}

thread_local! {
    static UNREAD: Cell<Option<io::Error>> = const { Cell::new(None) };
}

/// What kept the last `read` of this thread from a file that may be whole.
///
pub fn unread() -> Option<io::Error> {
    UNREAD.take()
}

fn again<T>(read: impl Fn() -> io::Result<T>) -> io::Result<T> {
    read().or_else(|error| {
        if error.kind() == io::ErrorKind::NotFound || disk::transient(&error) {
            Err(error)
        } else {
            read()
        }
    })
}

fn aside(disk: &impl Disk, name: &str) -> io::Result<String> {
    let plain = format!("{ASIDE}{name}");
    let mut to = plain.clone();
    for number in 1u64.. {
        match disk.rename(name, &to) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                to = format!("{plain}.{number}");
            }
            done => return done.map(|()| to),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

pub fn secret(disk: &impl Disk, random: impl FnOnce() -> [u8; 32]) -> Result<[u8; 32], Refusal> {
    settled_secret(disk, random, |_| {}).map(|(secret, _)| secret)
}

/// Gives the store secret and whether it is a new one. `replaces` hears of a new one, and of the
/// file it replaces, before the new one is there.
///
pub fn settled_secret(
    disk: &impl Disk,
    random: impl FnOnce() -> [u8; 32],
    replaces: impl FnOnce(Option<&Aside>),
) -> Result<([u8; 32], bool), Refusal> {
    let reason = match again(|| disk.read(SECRET)) {
        Ok(bytes) => match <[u8; 32]>::try_from(bytes.as_slice()) {
            Ok(secret) => return Ok((secret, false)),
            Err(_) => Some(
                Refusal::Secret {
                    length: bytes.len(),
                }
                .to_string(),
            ),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) if disk::transient(&error) => return Err(Refusal::Disk(error)),
        Err(error) => Some(error.to_string()),
    };
    let damaged = match reason {
        Some(reason) => Some(Aside {
            name: SECRET.to_owned(),
            reason,
            to: Ok(aside(disk, SECRET)?),
        }),
        None => None,
    };
    replaces(damaged.as_ref());
    let made = random();
    disk::finished(disk, UNFINISHED_SECRET, SECRET, || {
        disk.write(UNFINISHED_SECRET, 0, &made)
    })?;
    disk.sync_directory()?;
    Ok((made, true))
}

/// The store secrets that lie beside the one in force, by their names, and the usable ones.
///
#[derive(Debug, Default)]
pub struct Earlier {
    pub names: Vec<String>,
    pub secrets: Vec<[u8; 32]>,
}

pub fn earlier(disk: &impl Disk) -> Result<Earlier, Refusal> {
    let mut earlier = Earlier::default();
    for name in disk.list()? {
        let beside = name
            .strip_prefix(ASIDE)
            .and_then(|kept| kept.strip_prefix(SECRET))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
        if !beside {
            continue;
        }
        match again(|| disk.read(&name)) {
            Ok(bytes) => earlier
                .secrets
                .extend(<[u8; 32]>::try_from(bytes.as_slice()).ok()),
            Err(error) if disk::transient(&error) => return Err(Refusal::Disk(error)),
            Err(_) => {}
        }
        earlier.names.push(name);
    }
    Ok(earlier)
}

fn name(key: &Key) -> String {
    let mut name = String::with_capacity(74);
    name.push_str("blob-");
    for byte in key {
        name.push_str(&format!("{byte:02x}"));
    }
    name.push_str(".env");
    name
}

/// The key a name in the directory of the environments stands for, also one that was set aside.
///
pub fn stands_for(name: &str) -> Option<Key> {
    named(name).or_else(|| set_aside(name))
}

fn named(name: &str) -> Option<Key> {
    let digits = name.strip_prefix("blob-")?.strip_suffix(".env")?;
    if digits.len() != 64 || !digits.is_ascii() {
        return None;
    }
    let mut key = [0u8; 32];
    for (at, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(digits.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    (self::name(&key) == name).then_some(key)
}

fn set_aside(name: &str) -> Option<Key> {
    let kept = name.strip_prefix(ASIDE)?;
    let kept = match kept.rsplit_once('.') {
        Some((front, number))
            if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            front
        }
        _ => kept,
    };
    named(kept)
}

struct Held {
    owner: u32,
    length: usize,
    references: u64,
}

pub struct Blobs<D> {
    disk: D,
    secret: [u8; 32],
    earlier: Vec<[u8; 32]>,
    settings: Settings,
    held: HashMap<Key, Held>,
    used: HashMap<u32, u64>,
    lost: HashMap<Key, u64>,
    notices: Vec<Notice>,
    tell: Option<fn(&Notice)>,
}

impl<D: Disk> Blobs<D> {
    fn key(&self, owner: u32, content: &[u8]) -> Key {
        mac(&self.secret, &[&owner.to_le_bytes(), content])
    }

    fn checked(&self, key: &Key) -> Result<(u32, Vec<u8>), Refusal> {
        self.checked_at(name(key), key)
    }

    fn checked_at(&self, name: String, key: &Key) -> Result<(u32, Vec<u8>), Refusal> {
        let mut bytes = again(|| self.disk.read(&name))?;
        let fits = bytes
            .split_first_chunk::<OWNER>()
            .filter(|(owner, content)| {
                std::iter::once(&self.secret)
                    .chain(&self.earlier)
                    .any(|secret| mac(secret, &[*owner, *content]) == *key)
            });
        match fits.map(|(owner, _)| u32::from_le_bytes(*owner)) {
            Some(owner) => {
                bytes.drain(..OWNER);
                Ok((owner, bytes))
            }
            None => Err(Refusal::Damaged { name }),
        }
    }

    /// Finds the environments. One stored under a secret of `earlier` counts as whole too.
    ///
    pub fn open(
        disk: D,
        secret: [u8; 32],
        earlier: Vec<[u8; 32]>,
        settings: Settings,
    ) -> Result<Blobs<D>, Refusal> {
        let mut blobs = Blobs {
            disk,
            secret,
            earlier,
            settings,
            held: HashMap::new(),
            used: HashMap::new(),
            lost: HashMap::new(),
            notices: Vec::new(),
            tell: None,
        };
        let mut changed = false;
        let mut aside_before = Vec::new();
        for name in blobs.disk.list()? {
            if name.starts_with("new-blob-") && name.ends_with(".tmp") {
                blobs.disk.remove(&name)?;
                changed = true;
            } else if let Some(key) = named(&name) {
                match blobs.checked(&key) {
                    Ok((owner, content)) => blobs.keep(key, owner, content.len(), 0),
                    Err(Refusal::Disk(error)) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(Refusal::Disk(error)) if disk::transient(&error) => {
                        return Err(Refusal::Disk(error));
                    }
                    Err(refusal) => {
                        let to = aside(&blobs.disk, &name);
                        changed |= to.is_ok();
                        blobs.lost.insert(key, 0);
                        blobs.notices.push(Notice::Aside(Aside {
                            name,
                            reason: refusal.to_string(),
                            to,
                        }));
                    }
                }
            } else if let Some(key) = set_aside(&name) {
                aside_before.push((name, key));
            }
        }
        for (from, key) in aside_before {
            changed |= blobs.taken_back(from, key)?;
        }
        let held = &blobs.held;
        blobs.lost.retain(|key, _| !held.contains_key(key));
        if changed {
            blobs.disk.sync_directory()?;
        }
        Ok(blobs)
    }

    fn taken_back(&mut self, from: String, key: Key) -> Result<bool, Refusal> {
        if self.held.contains_key(&key) {
            return Ok(false);
        }
        let name = name(&key);
        match self.checked_at(from.clone(), &key) {
            Ok((owner, content)) if self.disk.rename(&from, &name).is_ok() => {
                self.keep(key, owner, content.len(), 0);
                self.notices.push(Notice::Back { name, from });
                Ok(true)
            }
            Err(Refusal::Disk(error)) if disk::transient(&error) => Err(Refusal::Disk(error)),
            _ => {
                self.lost.insert(key, 0);
                Ok(false)
            }
        }
    }

    /// What was set aside or taken back so far. Later notices go to `tell`.
    ///
    pub fn told(&mut self, tell: fn(&Notice)) -> Vec<Notice> {
        self.tell = Some(tell);
        std::mem::take(&mut self.notices)
    }

    /// Why the first environment that was found damaged is.
    ///
    pub fn damage(&self) -> Option<&str> {
        self.notices.iter().find_map(|notice| match notice {
            Notice::Aside(aside) => Some(aside.reason.as_str()),
            Notice::Gone { .. } | Notice::Back { .. } => None,
        })
    }

    /// How many environments are known and cannot be read.
    ///
    pub fn lost(&self) -> usize {
        self.lost.len()
    }

    fn lose(&mut self, key: &Key, refusal: &Refusal) {
        let Some(held) = self.held.remove(key) else {
            return;
        };
        if let Some(used) = self.used.get_mut(&held.owner) {
            *used = used.saturating_sub(held.length as u64);
        }
        self.lost.insert(*key, held.references);
        let name = name(key);
        let notice = match refusal {
            Refusal::Disk(error) if error.kind() == io::ErrorKind::NotFound => {
                Notice::Gone { name }
            }
            refusal => {
                let to = aside(&self.disk, &name);
                let _ = self.disk.sync_directory();
                Notice::Aside(Aside {
                    name,
                    reason: refusal.to_string(),
                    to,
                })
            }
        };
        self.notice(&notice);
    }

    fn notice(&self, notice: &Notice) {
        if let Some(tell) = self.tell {
            tell(notice);
        }
    }

    fn keep(&mut self, key: Key, owner: u32, length: usize, references: u64) {
        *self.used.entry(owner).or_default() += length as u64;
        self.held.insert(
            key,
            Held {
                owner,
                length,
                references,
            },
        );
    }

    pub fn put(&mut self, owner: u32, content: &[u8]) -> Result<Key, Refusal> {
        if content.len() > self.settings.entry {
            return Err(Refusal::Large {
                length: content.len(),
                limit: self.settings.entry,
            });
        }
        let key = self.key(owner, content);
        if self.held.contains_key(&key) {
            match self.checked(&key) {
                Err(Refusal::Disk(error)) if disk::transient(&error) => {}
                Err(refusal) => self.lose(&key, &refusal),
                Ok(_) => {}
            }
        }
        if let Some(held) = self.held.get_mut(&key) {
            held.references += 1;
            return Ok(key);
        }
        let used = self.used.get(&owner).copied().unwrap_or(0);
        if used + content.len() as u64 > self.settings.owner {
            return Err(Refusal::Full {
                owner,
                used,
                length: content.len(),
                limit: self.settings.owner,
            });
        }
        let name = name(&key);
        let there = match self.checked(&key) {
            Ok(_) => true,
            Err(Refusal::Disk(error)) if error.kind() == io::ErrorKind::NotFound => false,
            Err(Refusal::Disk(error)) if disk::transient(&error) => {
                return Err(Refusal::Disk(error));
            }
            Err(refusal) => {
                self.notice(&Notice::Aside(Aside {
                    name: name.clone(),
                    reason: refusal.to_string(),
                    to: Ok(aside(&self.disk, &name)?),
                }));
                false
            }
        };
        if there {
            self.disk.sync(&name)?;
        } else {
            let mut bytes = owner.to_le_bytes().to_vec();
            bytes.extend(content);
            let unfinished = format!("new-{name}.tmp");
            disk::finished(&self.disk, &unfinished, &name, || {
                self.disk.write(&unfinished, 0, &bytes)
            })?;
        }
        self.disk.sync_directory()?;
        let missed = self.lost.remove(&key).unwrap_or(0);
        self.keep(key, owner, content.len(), missed + 1);
        Ok(key)
    }

    fn counter(&mut self, key: &Key) -> Option<&mut u64> {
        match self.held.get_mut(key) {
            Some(held) => Some(&mut held.references),
            None => self.lost.get_mut(key),
        }
    }

    /// Counts one more record that names the environment, also one whose file is gone.
    ///
    pub fn hold(&mut self, key: &Key) -> Result<(), Refusal> {
        match self.counter(key) {
            Some(references) => *references += 1,
            None => {
                self.lost.insert(*key, 1);
            }
        }
        Ok(())
    }

    fn forgotten(&mut self, key: &Key) -> bool {
        let Some(references) = self.lost.get_mut(key) else {
            return false;
        };
        *references = references.saturating_sub(1);
        if *references == 0 {
            self.lost.remove(key);
        }
        true
    }

    fn dropped(&mut self, key: &Key) -> Result<(), Refusal> {
        match self.disk.remove(&name(key)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        if let Some(held) = self.held.remove(key)
            && let Some(used) = self.used.get_mut(&held.owner)
        {
            *used = used.saturating_sub(held.length as u64);
        }
        Ok(())
    }

    pub fn release(&mut self, key: &Key) -> Result<bool, Refusal> {
        if self.forgotten(key) {
            return Ok(false);
        }
        let held = self.held.get_mut(key).ok_or(Refusal::Unknown)?;
        held.references = held.references.saturating_sub(1);
        if held.references > 0 {
            return Ok(false);
        }
        self.dropped(key)?;
        self.disk.sync_directory()?;
        Ok(true)
    }

    /// Counts every key, also when a file cannot be deleted; the next start deletes what is left.
    ///
    pub fn release_all(&mut self, keys: &[Key]) -> Result<usize, Refusal> {
        let mut dropped = 0;
        let mut refused = None;
        for key in keys {
            self.forgotten(key);
            let Some(held) = self.held.get_mut(key) else {
                continue;
            };
            held.references = held.references.saturating_sub(1);
            if held.references == 0 {
                match self.dropped(key) {
                    Ok(()) => dropped += 1,
                    Err(refusal) => refused = refused.or(Some(refusal)),
                }
            }
        }
        if dropped > 0 {
            self.disk.sync_directory()?;
        }
        refused.map_or(Ok(dropped), Err)
    }

    pub fn sweep(&mut self) -> Result<usize, Refusal> {
        self.lost.retain(|_, references| *references > 0);
        let unused: Vec<Key> = self
            .held
            .iter()
            .filter(|(_, held)| held.references == 0)
            .map(|(key, _)| *key)
            .collect();
        for key in &unused {
            self.dropped(key)?;
        }
        if !unused.is_empty() {
            self.disk.sync_directory()?;
        }
        Ok(unused.len())
    }

    pub fn references(&self, key: &Key) -> u64 {
        match self.held.get(key) {
            Some(held) => held.references,
            None => self.lost.get(key).copied().unwrap_or(0),
        }
    }

    pub fn counts(&self) -> Vec<(Key, u64)> {
        self.held
            .iter()
            .map(|(key, held)| (*key, held.references))
            .chain(
                self.lost
                    .iter()
                    .map(|(key, references)| (*key, *references)),
            )
            .collect()
    }

    pub fn count(&mut self, key: &Key, references: u64) -> bool {
        self.counter(key)
            .map(|counted| *counted = references)
            .is_some()
    }

    pub fn used(&self, owner: u32) -> u64 {
        self.used.get(&owner).copied().unwrap_or(0)
    }

    /// Reads an environment. One that turns out to be damaged or gone is missing from then on.
    ///
    pub fn read(&mut self, key: &Key) -> Result<(u32, Vec<u8>), Refusal> {
        UNREAD.set(None);
        if self.lost.contains_key(key) {
            return Err(Refusal::Damaged { name: name(key) });
        }
        if !self.held.contains_key(key) {
            return Err(Refusal::Unknown);
        }
        let found = self.checked(key);
        match &found {
            Err(Refusal::Disk(error)) if error.kind() != io::ErrorKind::NotFound => {
                UNREAD.set(Some(io::Error::new(error.kind(), error.to_string())));
            }
            Err(refusal) => self.lose(key, refusal),
            Ok(_) => {}
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use super::super::disk::{Crash, Simulated};
    use super::*;

    const KEPT: [u8; 32] = [7u8; 32];

    fn opened(disk: &Arc<Simulated>, settings: Settings) -> Blobs<Arc<Simulated>> {
        Blobs::open(Arc::clone(disk), KEPT, Vec::new(), settings).unwrap()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn the_key_is_the_hmac_sha256_of_rfc_4231() {
        assert_eq!(
            hex(&mac(b"Jefe", &[b"what do ya want ", b"for nothing?"])),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex(&mac(&[0x0b; 20], &[b"Hi There"])),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn the_store_secret_is_made_once_and_read_back() {
        let disk = Simulated::default();
        let first = secret(&disk, || [9u8; 32]).unwrap();
        assert_eq!(first, [9u8; 32]);
        assert_eq!(secret(&disk, || [1u8; 32]).unwrap(), [9u8; 32]);
        let after = disk.crash(Crash::Unsynced, 1);
        assert_eq!(secret(&after, || [2u8; 32]).unwrap(), [9u8; 32]);
        assert_eq!(disk.list().unwrap(), [SECRET]);
    }

    #[test]
    fn a_store_secret_of_another_length_is_set_aside_and_an_unfinished_one_replaced() {
        let disk = Simulated::default();
        disk.create(UNFINISHED_SECRET).unwrap();
        assert_eq!(secret(&disk, || [3u8; 32]).unwrap(), [3u8; 32]);
        let short = Simulated::default();
        short.create(SECRET).unwrap();
        short.write(SECRET, 0, &[1u8; 31]).unwrap();
        assert_eq!(secret(&short, || [3u8; 32]).unwrap(), [3u8; 32]);
        assert_eq!(short.read(SECRET).unwrap(), [3u8; 32]);
        assert_eq!(short.read("damaged-store.secret").unwrap(), [1u8; 31]);
    }

    #[test]
    fn two_owners_with_the_same_content_get_two_blobs() {
        let disk = Arc::new(Simulated::default());
        let mut blobs = opened(&disk, Settings::default());
        let first = blobs.put(1000, b"PATH=/usr/bin").unwrap();
        let second = blobs.put(1001, b"PATH=/usr/bin").unwrap();
        assert_ne!(first, second);
        assert_eq!(disk.list().unwrap().len(), 2);
        assert_eq!(
            blobs.read(&first).unwrap(),
            (1000, b"PATH=/usr/bin".to_vec())
        );
        assert_eq!(blobs.read(&second).unwrap().0, 1001);
    }

    #[test]
    fn one_owner_keeps_the_same_content_once_and_it_goes_with_its_last_reference() {
        let disk = Arc::new(Simulated::default());
        let mut blobs = opened(&disk, Settings::default());
        let key = blobs.put(1000, b"A=1").unwrap();
        assert_eq!(blobs.put(1000, b"A=1").unwrap(), key);
        assert_eq!((blobs.references(&key), blobs.used(1000)), (2, 3));
        assert_eq!(disk.list().unwrap().len(), 1);
        assert!(!blobs.release(&key).unwrap());
        assert!(blobs.release(&key).unwrap());
        assert!(disk.list().unwrap().is_empty());
        assert_eq!(blobs.used(1000), 0);
        assert!(matches!(blobs.read(&key), Err(Refusal::Unknown)));
    }

    #[test]
    fn a_tampered_blob_is_set_aside_when_it_is_read_or_at_a_start() {
        let disk = Arc::new(Simulated::default());
        let mut blobs = opened(&disk, Settings::default());
        let key = blobs.put(1000, b"SECRET=one").unwrap();
        disk.write(&name(&key), 7, b"X").unwrap();
        assert!(matches!(blobs.read(&key), Err(Refusal::Damaged { .. })));
        let other = blobs.put(1000, b"SECRET=two").unwrap();
        disk.write(&name(&other), 0, &1001u32.to_le_bytes())
            .unwrap();
        let aside = |key: &Key| format!("damaged-{}", name(key));
        assert!(disk.read(&aside(&key)).is_ok());
        let mut again = opened(&disk, Settings::default());
        assert_eq!(
            disk.list().unwrap().into_iter().collect::<HashSet<_>>(),
            HashSet::from([aside(&key), aside(&other)])
        );
        assert_eq!(again.used(1000), 0);
        assert_eq!(again.counts().len(), 2);
        assert!(again.count(&key, 1) && again.count(&other, 0));
        again.hold(&key).unwrap();
        assert!(matches!(again.read(&key), Err(Refusal::Damaged { .. })));
        assert_eq!(again.put(1000, b"SECRET=one").unwrap(), key);
        assert_eq!((again.references(&key), again.used(1000)), (3, 10));
        assert_eq!(again.read(&key).unwrap().1, b"SECRET=one");
        again.sweep().unwrap();
        assert!(!again.count(&other, 1));
        assert!(!again.release(&key).unwrap());
        assert!(!again.release(&key).unwrap());
        assert!(again.release(&key).unwrap());
        assert_eq!(disk.list().unwrap().len(), 2);
        assert!(disk.read(&aside(&key)).is_ok() && disk.read(&aside(&other)).is_ok());
    }

    #[test]
    fn a_blob_of_another_secret_is_set_aside_unchanged_and_comes_back_with_that_secret() {
        let disk = Arc::new(Simulated::default());
        let key = opened(&disk, Settings::default())
            .put(1000, b"A=1")
            .unwrap();
        let bytes = disk.read(&name(&key)).unwrap();
        let other = |earlier| {
            Blobs::open(Arc::clone(&disk), [8u8; 32], earlier, Settings::default()).unwrap()
        };
        let mut without = other(Vec::new());
        assert!(matches!(without.read(&key), Err(Refusal::Damaged { .. })));
        let aside = format!("damaged-{}", name(&key));
        assert_eq!(disk.list().unwrap(), std::slice::from_ref(&aside));
        assert_eq!(disk.read(&aside).unwrap(), bytes);
        let mut with = other(vec![KEPT]);
        assert_eq!(with.read(&key).unwrap(), (1000, b"A=1".to_vec()));
        assert_eq!(disk.list().unwrap(), [name(&key)]);
    }

    #[test]
    fn the_caps_refuse_with_an_answer_that_names_them() {
        let disk = Arc::new(Simulated::default());
        let mut blobs = opened(
            &disk,
            Settings {
                entry: 8,
                owner: 12,
            },
        );
        let large = blobs.put(1000, b"123456789").unwrap_err();
        assert_eq!(
            large.to_string(),
            "an environment of 9 bytes is over the limit of 8 bytes for one environment"
        );
        blobs.put(1000, b"12345678").unwrap();
        let full = blobs.put(1000, b"abcde").unwrap_err();
        assert_eq!(
            full.to_string(),
            "user 1000 keeps 8 bytes of environments; 5 more would pass the limit of 12 bytes for one user"
        );
        blobs.put(1001, b"abcde").unwrap();
        blobs.put(1000, b"abcd").unwrap();
        assert_eq!(disk.list().unwrap().len(), 3);
    }

    #[test]
    fn blobs_are_found_again_at_a_start_and_unreferenced_ones_swept() {
        let disk = Arc::new(Simulated::default());
        let mut blobs = opened(&disk, Settings::default());
        let kept = blobs.put(1000, b"A=1").unwrap();
        let unused = blobs.put(1000, b"B=2").unwrap();
        let after = Arc::new(disk.crash(Crash::Unsynced, 1));
        let mut again = opened(&after, Settings::default());
        assert_eq!((again.references(&kept), again.used(1000)), (0, 6));
        again.hold(&kept).unwrap();
        assert_eq!(again.sweep().unwrap(), 1);
        assert_eq!(again.read(&kept).unwrap().1, b"A=1");
        assert!(matches!(again.read(&unused), Err(Refusal::Unknown)));
        assert_eq!(after.list().unwrap(), [name(&kept)]);
    }

    #[test]
    fn a_crash_while_a_blob_is_stored_leaves_it_whole_or_absent_and_the_next_try_succeeds() {
        use super::super::disk::testing::Limited;
        use std::sync::atomic::Ordering;
        const MANY: u32 = 1_000;
        let counting = Arc::new(Limited::new(&Arc::default(), MANY, false));
        Blobs::open(Arc::clone(&counting), KEPT, Vec::new(), Settings::default())
            .and_then(|mut blobs| blobs.put(1000, b"PATH=/usr/bin"))
            .unwrap();
        let steps = MANY - counting.left.load(Ordering::Relaxed);
        assert!(steps >= 5, "{steps}");
        for allowed in 0..=steps {
            for mode in [
                Crash::Unsynced,
                Crash::Prefix,
                Crash::Subset,
                Crash::Entries,
            ] {
                let disk = Arc::new(Simulated::default());
                let limited = Arc::new(Limited::new(&disk, allowed, false));
                let mut blobs =
                    Blobs::open(Arc::clone(&limited), KEPT, Vec::new(), Settings::default())
                        .unwrap();
                let stored = blobs.put(1000, b"PATH=/usr/bin").ok();
                assert_eq!(stored.is_some(), allowed == steps, "{allowed} steps");
                let after = Arc::new(disk.crash(mode, 3));
                let mut again = opened(&after, Settings::default());
                let said = format!("{allowed} steps, {mode:?}");
                assert!(after.list().unwrap().len() <= 1, "{said}");
                if let Some(key) = stored {
                    assert_eq!(again.read(&key).unwrap().1, b"PATH=/usr/bin", "{said}");
                }
                limited.left.store(MANY, Ordering::Relaxed);
                let key = blobs
                    .put(1000, b"PATH=/usr/bin")
                    .unwrap_or_else(|refusal| panic!("{said}: {refusal}"));
                assert_eq!(blobs.read(&key).unwrap().1, b"PATH=/usr/bin", "{said}");
                assert_eq!(disk.list().unwrap(), [name(&key)], "{said}");
            }
        }
    }
}
