use std::collections::HashMap;
use std::fmt;
use std::io;

use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::disk::Disk;

pub const SECRET: &str = "store.secret";

const UNFINISHED_SECRET: &str = "new-store.secret.tmp";
const OWNER: usize = 4;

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
                write!(out, "{name} is not the environment its name stands for")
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

pub fn secret(disk: &impl Disk, random: impl FnOnce() -> [u8; 32]) -> Result<[u8; 32], Refusal> {
    match disk.read(SECRET) {
        Ok(bytes) => {
            return <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| Refusal::Secret {
                length: bytes.len(),
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(Refusal::Disk(error)),
    }
    let made = random();
    match disk.remove(UNFINISHED_SECRET) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(Refusal::Disk(error)),
    }
    disk.create(UNFINISHED_SECRET)?;
    disk.write(UNFINISHED_SECRET, 0, &made)?;
    disk.sync(UNFINISHED_SECRET)?;
    disk.rename(UNFINISHED_SECRET, SECRET)?;
    disk.sync_directory()?;
    Ok(made)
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

struct Held {
    owner: u32,
    length: usize,
    references: u64,
}

pub struct Blobs<D> {
    disk: D,
    secret: [u8; 32],
    settings: Settings,
    held: HashMap<Key, Held>,
    used: HashMap<u32, u64>,
}

impl<D: Disk> Blobs<D> {
    fn key(&self, owner: u32, content: &[u8]) -> Key {
        mac(&self.secret, &[&owner.to_le_bytes(), content])
    }

    fn checked(&self, key: &Key) -> Result<(u32, Vec<u8>), Refusal> {
        let name = name(key);
        let mut bytes = self.disk.read(&name)?;
        let owner = bytes
            .get(..OWNER)
            .and_then(|owner| owner.try_into().ok())
            .map(u32::from_le_bytes);
        match owner {
            Some(owner) if self.key(owner, &bytes[OWNER..]) == *key => {
                bytes.drain(..OWNER);
                Ok((owner, bytes))
            }
            _ => Err(Refusal::Damaged { name }),
        }
    }

    pub fn open(disk: D, secret: [u8; 32], settings: Settings) -> Result<Blobs<D>, Refusal> {
        let mut blobs = Blobs {
            disk,
            secret,
            settings,
            held: HashMap::new(),
            used: HashMap::new(),
        };
        let mut cleared = false;
        for name in blobs.disk.list()? {
            if name.starts_with("new-blob-") && name.ends_with(".tmp") {
                blobs.disk.remove(&name)?;
                cleared = true;
            } else if let Some(key) = named(&name) {
                let (owner, content) = blobs.checked(&key)?;
                *blobs.used.entry(owner).or_default() += content.len() as u64;
                blobs.held.insert(
                    key,
                    Held {
                        owner,
                        length: content.len(),
                        references: 0,
                    },
                );
            }
        }
        if cleared {
            blobs.disk.sync_directory()?;
        }
        Ok(blobs)
    }

    pub fn put(&mut self, owner: u32, content: &[u8]) -> Result<Key, Refusal> {
        if content.len() > self.settings.entry {
            return Err(Refusal::Large {
                length: content.len(),
                limit: self.settings.entry,
            });
        }
        let key = self.key(owner, content);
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
        let unfinished = format!("new-{name}.tmp");
        let mut bytes = owner.to_le_bytes().to_vec();
        bytes.extend(content);
        self.disk.create(&unfinished)?;
        self.disk.write(&unfinished, 0, &bytes)?;
        self.disk.sync(&unfinished)?;
        self.disk.rename(&unfinished, &name)?;
        self.disk.sync_directory()?;
        *self.used.entry(owner).or_default() += content.len() as u64;
        self.held.insert(
            key,
            Held {
                owner,
                length: content.len(),
                references: 1,
            },
        );
        Ok(key)
    }

    pub fn hold(&mut self, key: &Key) -> Result<(), Refusal> {
        self.held
            .get_mut(key)
            .map(|held| held.references += 1)
            .ok_or(Refusal::Unknown)
    }

    fn dropped(&mut self, key: &Key) -> Result<(), Refusal> {
        self.disk.remove(&name(key))?;
        if let Some(held) = self.held.remove(key)
            && let Some(used) = self.used.get_mut(&held.owner)
        {
            *used = used.saturating_sub(held.length as u64);
        }
        Ok(())
    }

    pub fn release(&mut self, key: &Key) -> Result<bool, Refusal> {
        let held = self.held.get_mut(key).ok_or(Refusal::Unknown)?;
        held.references = held.references.saturating_sub(1);
        if held.references > 0 {
            return Ok(false);
        }
        self.dropped(key)?;
        self.disk.sync_directory()?;
        Ok(true)
    }

    pub fn release_all(&mut self, keys: &[Key]) -> Result<usize, Refusal> {
        let mut dropped = 0;
        for key in keys {
            let Some(held) = self.held.get_mut(key) else {
                continue;
            };
            held.references = held.references.saturating_sub(1);
            if held.references == 0 {
                self.dropped(key)?;
                dropped += 1;
            }
        }
        if dropped > 0 {
            self.disk.sync_directory()?;
        }
        Ok(dropped)
    }

    pub fn sweep(&mut self) -> Result<usize, Refusal> {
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
        self.held.get(key).map_or(0, |held| held.references)
    }

    pub fn counts(&self) -> Vec<(Key, u64)> {
        self.held
            .iter()
            .map(|(key, held)| (*key, held.references))
            .collect()
    }

    pub fn count(&mut self, key: &Key, references: u64) -> bool {
        match self.held.get_mut(key) {
            Some(held) => {
                held.references = references;
                true
            }
            None => false,
        }
    }

    pub fn used(&self, owner: u32) -> u64 {
        self.used.get(&owner).copied().unwrap_or(0)
    }

    pub fn read(&self, key: &Key) -> Result<(u32, Vec<u8>), Refusal> {
        if !self.held.contains_key(key) {
            return Err(Refusal::Unknown);
        }
        self.checked(key)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::disk::{Crash, Simulated};
    use super::*;

    const KEPT: [u8; 32] = [7u8; 32];

    fn opened(disk: &Arc<Simulated>, settings: Settings) -> Blobs<Arc<Simulated>> {
        Blobs::open(Arc::clone(disk), KEPT, settings).unwrap()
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
    fn a_store_secret_of_another_length_is_refused_and_an_unfinished_one_replaced() {
        let disk = Simulated::default();
        disk.create(UNFINISHED_SECRET).unwrap();
        assert_eq!(secret(&disk, || [3u8; 32]).unwrap(), [3u8; 32]);
        let short = Simulated::default();
        short.create(SECRET).unwrap();
        short.write(SECRET, 0, &[1u8; 31]).unwrap();
        assert!(matches!(
            secret(&short, || [3u8; 32]),
            Err(Refusal::Secret { length: 31 })
        ));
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
    fn a_tampered_blob_is_refused_when_it_is_read() {
        let disk = Arc::new(Simulated::default());
        let mut blobs = opened(&disk, Settings::default());
        let key = blobs.put(1000, b"SECRET=one").unwrap();
        disk.write(&name(&key), 7, b"X").unwrap();
        assert!(matches!(blobs.read(&key), Err(Refusal::Damaged { .. })));
        let other = blobs.put(1000, b"SECRET=two").unwrap();
        disk.write(&name(&other), 0, &1001u32.to_le_bytes())
            .unwrap();
        assert!(matches!(blobs.read(&other), Err(Refusal::Damaged { .. })));
        assert!(Blobs::open(Arc::clone(&disk), KEPT, Settings::default()).is_err());
    }

    #[test]
    fn a_blob_read_under_another_secret_is_refused() {
        let disk = Arc::new(Simulated::default());
        opened(&disk, Settings::default())
            .put(1000, b"A=1")
            .unwrap();
        assert!(matches!(
            Blobs::open(Arc::clone(&disk), [8u8; 32], Settings::default()),
            Err(Refusal::Damaged { .. })
        ));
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
    fn a_crash_while_a_blob_is_stored_leaves_it_whole_or_absent() {
        use super::super::disk::testing::Limited;
        for allowed in 0..=5 {
            for mode in [
                Crash::Unsynced,
                Crash::Prefix,
                Crash::Subset,
                Crash::Entries,
            ] {
                let disk = Arc::new(Simulated::default());
                let limited = Limited::new(&disk, allowed, false);
                let mut blobs = Blobs::open(limited, KEPT, Settings::default()).unwrap();
                let stored = blobs.put(1000, b"PATH=/usr/bin").ok();
                assert_eq!(stored.is_some(), allowed == 5, "{allowed} steps");
                let after = Arc::new(disk.crash(mode, 3));
                let again = opened(&after, Settings::default());
                let said = format!("{allowed} steps, {mode:?}");
                assert!(after.list().unwrap().len() <= 1, "{said}");
                if let Some(key) = stored {
                    assert_eq!(again.read(&key).unwrap().1, b"PATH=/usr/bin", "{said}");
                }
            }
        }
    }
}
