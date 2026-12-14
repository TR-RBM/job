use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::Store;

pub const RULES: &str = "/etc/job/rules.toml";
const CHALLENGE_CONTEXT: &[u8] = b"job elevate v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub public: String,
    pub private: String,
    pub pem: String,
    pub enrolled_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Proof {
    Key,
    Password,
    KeyOrPassword,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default, rename = "as")]
    pub target: Option<String>,
    pub proof: Proof,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    #[serde(default)]
    allow: Vec<Rule>,
}

fn default_rules() -> Vec<Rule> {
    vec![Rule {
        user: None,
        group: Some(crate::users::ADMIN_GROUP.to_owned()),
        command: None,
        target: None,
        proof: Proof::KeyOrPassword,
    }]
}

pub fn parse_rules(text: &str) -> Result<Vec<Rule>, String> {
    let rules: Rules = toml::from_str(text).map_err(|error| error.message().to_owned())?;
    for rule in &rules.allow {
        if rule.user.is_none() && rule.group.is_none() {
            return Err("every rule names a user or a group".to_owned());
        }
    }
    Ok(rules.allow)
}

pub fn rules() -> Result<Vec<Rule>, String> {
    let integrity = crate::manifest::integrity(Path::new("/"), None);
    if Path::new(RULES).exists() {
        crate::manifest::check(&integrity, Path::new("/"), RULES)?;
    } else if crate::manifest::missing(&integrity, Path::new("/"))
        .iter()
        .any(|path| path == RULES)
    {
        return Err(format!(
            "{RULES} is in the signed configuration manifest but missing"
        ));
    }
    match std::fs::read_to_string(RULES) {
        Ok(text) => parse_rules(&text).map_err(|error| format!("{RULES}: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(default_rules()),
        Err(error) => Err(format!("{RULES}: {error}")),
    }
}

pub fn proof_for(
    rules: &[Rule],
    uid: u32,
    name: &str,
    program: &str,
    target: Option<&str>,
) -> Option<Proof> {
    rules
        .iter()
        .find(|rule| {
            let person = rule.user.as_deref().is_none_or(|user| user == name);
            let member = rule
                .group
                .as_deref()
                .is_none_or(|group| crate::users::in_group(uid, group));
            let command = rule
                .command
                .as_deref()
                .is_none_or(|command| command == program);
            person && member && command && rule.target.as_deref() == target
        })
        .map(|rule| rule.proof)
}

fn keys(store: &Store) -> PathBuf {
    store.root.join("keys")
}

fn key_path(store: &Store, user: &str) -> PathBuf {
    keys(store).join(format!("{user}.json"))
}

pub fn load(store: &Store, user: &str) -> Option<Key> {
    let bytes = std::fs::read(key_path(store, user)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn save(store: &Store, user: &str, key: &Key) -> Result<(), String> {
    let directory = keys(store);
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let _ = std::fs::set_permissions(
        &directory,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    );
    let path = key_path(store, user);
    let next = path.with_extension("json.next");
    let bytes = serde_json::to_vec_pretty(key).map_err(|error| error.to_string())?;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&next)
        .and_then(|mut file| file.write_all(&bytes))
        .and_then(|()| std::fs::rename(&next, &path))
        .map_err(|error| format!("{}: {error}", path.display()))
}

pub fn remove(store: &Store, user: &str) -> Result<bool, String> {
    match std::fs::remove_file(key_path(store, user)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

pub fn list(store: &Store) -> Vec<(String, Key)> {
    let mut found: Vec<(String, Key)> = std::fs::read_dir(keys(store))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let user = name.strip_suffix(".json")?.to_owned();
            load(store, &user).map(|key| (user, key))
        })
        .collect();
    found.sort_by(|left, right| left.0.cmp(&right.0));
    found
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

pub fn enrolled(line: &str, now_ms: u64) -> Result<Key, String> {
    let [public, private, pem] = line.split(' ').collect::<Vec<_>>()[..] else {
        return Err("the verifier answered no key".to_owned());
    };
    let pem = unhex(pem)
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| "the verifier answered an unreadable key".to_owned())?;
    VerifyingKey::from_public_key_pem(&pem)
        .map_err(|_| "the TPM key is not a P-256 public key".to_owned())?;
    Ok(Key {
        public: public.to_owned(),
        private: private.to_owned(),
        pem,
        enrolled_ms: now_ms,
    })
}

pub fn nonce() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    let read = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    if read != bytes.len() as isize {
        let mut hasher = Sha256::new();
        hasher.update(std::process::id().to_le_bytes());
        hasher.update(crate::shim::now_ms().to_le_bytes());
        bytes.copy_from_slice(&hasher.finalize());
    }
    bytes
}

pub fn challenge(request: &[u8], nonce: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in [CHALLENGE_CONTEXT, request, nonce] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    hasher.finalize().into()
}

pub fn signed(key: &Key, digest: &[u8; 32], signature: &str) -> bool {
    let Ok(verifying) = VerifyingKey::from_public_key_pem(&key.pem) else {
        return false;
    };
    let Some(bytes) = unhex(signature) else {
        return false;
    };
    let parsed = Signature::from_der(&bytes).or_else(|_| Signature::from_slice(&bytes));
    parsed.is_ok_and(|signature| verifying.verify_prehash(digest, &signature).is_ok())
}

pub fn program(argv: &[String]) -> String {
    argv.first()
        .map(|word| {
            let path = Path::new(word);
            if path.is_absolute() {
                return word.clone();
            }
            ["/usr/local/bin", "/usr/bin"]
                .iter()
                .map(|directory| Path::new(directory).join(word))
                .find(|candidate| candidate.is_file())
                .map_or_else(|| word.clone(), |found| found.display().to_string())
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::SigningKey;
    use p256::ecdsa::signature::hazmat::PrehashSigner;
    use p256::pkcs8::EncodePublicKey;

    fn pair() -> (SigningKey, Key) {
        let signing = SigningKey::from_slice(&[7u8; 32]).unwrap();
        let pem = signing
            .verifying_key()
            .to_public_key_pem(p256::pkcs8::LineEnding::LF)
            .unwrap();
        (
            signing,
            Key {
                public: String::new(),
                private: String::new(),
                pem,
                enrolled_ms: 0,
            },
        )
    }

    #[test]
    fn a_signature_over_the_challenge_verifies_and_one_over_another_does_not() {
        let (signing, key) = pair();
        let digest = challenge(b"request", b"nonce");
        let signature: Signature = signing.sign_prehash(&digest).unwrap();
        assert!(signed(&key, &digest, &hex(signature.to_der().as_bytes())));
        assert!(signed(&key, &digest, &hex(&signature.to_bytes())));
        let other = challenge(b"request", b"other nonce");
        assert!(!signed(&key, &other, &hex(signature.to_der().as_bytes())));
        assert!(!signed(&key, &digest, "zz"));
    }

    #[test]
    fn the_challenge_separates_its_parts_by_length() {
        assert_ne!(challenge(b"ab", b"c"), challenge(b"a", b"bc"));
    }

    #[test]
    fn rules_need_a_user_or_a_group_and_a_known_proof() {
        assert!(parse_rules("[[allow]]\ngroup = \"wheel\"\nproof = \"key\"\n").is_ok());
        assert!(parse_rules("[[allow]]\nproof = \"key\"\n").is_err());
        assert!(parse_rules("[[allow]]\nuser = \"a\"\nproof = \"touch\"\n").is_err());
        assert!(parse_rules("[[allow]]\nuser = \"a\"\nproof = \"key\"\nwindow = 5\n").is_err());
    }

    #[test]
    fn the_first_rule_that_matches_decides_the_proof() {
        let rules = parse_rules(
            "[[allow]]\nuser = \"alice\"\ncommand = \"/usr/bin/id\"\nproof = \"password\"\n[[allow]]\nuser = \"alice\"\nproof = \"key\"\n",
        )
        .unwrap();
        assert_eq!(
            proof_for(&rules, 4242, "alice", "/usr/bin/id", None),
            Some(Proof::Password)
        );
        assert_eq!(
            proof_for(&rules, 4242, "alice", "/usr/bin/sh", None),
            Some(Proof::Key)
        );
        assert_eq!(proof_for(&rules, 4243, "bob", "/usr/bin/id", None), None);
    }

    #[test]
    fn a_rule_for_an_account_grants_that_account_and_not_root() {
        let rules =
            parse_rules("[[allow]]\nuser = \"alice\"\nas = \"web\"\nproof = \"password\"\n")
                .unwrap();
        assert_eq!(
            proof_for(&rules, 4242, "alice", "/usr/bin/id", Some("web")),
            Some(Proof::Password)
        );
        assert_eq!(proof_for(&rules, 4242, "alice", "/usr/bin/id", None), None);
        assert_eq!(
            proof_for(&rules, 4242, "alice", "/usr/bin/id", Some("db")),
            None
        );
    }
}
