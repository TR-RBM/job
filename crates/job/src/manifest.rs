use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use p256::ecdsa::signature::hazmat::{PrehashSigner, PrehashVerifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePrivateKey, DecodePublicKey};
use sha2::{Digest, Sha256};

pub const PUBLIC_KEY: &str = "usr/share/job/manifest.pub";
pub const MANIFEST: &str = "etc/job/manifest";
pub const SIGNATURE: &str = "etc/job/manifest.sig";
const SERVICES: &str = "etc/job/services";
const RULES: &str = "etc/job/rules.toml";
const CONTEXT: &[u8] = b"job configuration manifest v1\0";
const HEADER: &str = "job-manifest 1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub sequence: u64,
    pub files: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Integrity {
    Unsigned,
    Signed(Manifest),
    Broken(String),
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    text.len()
        .is_multiple_of(2)
        .then(|| {
            (0..text.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
                .collect()
        })
        .flatten()
}

fn prehash(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(CONTEXT);
    hasher.update(bytes);
    hasher.finalize().into()
}

pub fn render(manifest: &Manifest) -> String {
    let mut text = format!("{HEADER}\nsequence {}\n", manifest.sequence);
    for (path, digest) in &manifest.files {
        text.push_str(&format!("sha256 {digest} {path}\n"));
    }
    text
}

pub fn parse(text: &str) -> Result<Manifest, String> {
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) {
        return Err(format!("the manifest does not begin with `{HEADER}`"));
    }
    let sequence = lines
        .next()
        .and_then(|line| line.strip_prefix("sequence "))
        .and_then(|number| number.parse().ok())
        .ok_or("the manifest's second line is not `sequence N`")?;
    let mut files = BTreeMap::new();
    for line in lines {
        let mut words = line.splitn(3, ' ');
        match (words.next(), words.next(), words.next()) {
            (Some("sha256"), Some(digest), Some(path))
                if digest.len() == 64 && unhex(digest).is_some() && path.starts_with('/') =>
            {
                files.insert(path.to_owned(), digest.to_owned());
            }
            _ => {
                return Err(format!(
                    "the manifest line `{line}` is not `sha256 HEX /PATH`"
                ));
            }
        }
    }
    Ok(Manifest { sequence, files })
}

pub fn covered(root: &Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(root.join(SERVICES))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .filter_map(|path| {
            path.strip_prefix(root)
                .ok()
                .map(|inside| format!("/{}", inside.display()))
        })
        .collect();
    if root.join(RULES).is_file() {
        found.push(format!("/{RULES}"));
    }
    found.sort();
    found
}

fn file_digest(root: &Path, path: &str) -> Result<String, String> {
    let place = root.join(path.trim_start_matches('/'));
    std::fs::read(&place)
        .map(|bytes| hex(&Sha256::digest(bytes)))
        .map_err(|error| format!("{path}: {error}"))
}

pub fn sign(root: &Path, key_pem: &str, sequence: u64) -> Result<(String, Vec<u8>), String> {
    let key = SigningKey::from_pkcs8_pem(key_pem)
        .map_err(|error| format!("the signing key is not a PKCS#8 P-256 key: {error}"))?;
    let mut files = BTreeMap::new();
    for path in covered(root) {
        files.insert(path.clone(), file_digest(root, &path)?);
    }
    let text = render(&Manifest { sequence, files });
    let signature: Signature = key
        .sign_prehash(&prehash(text.as_bytes()))
        .map_err(|error| error.to_string())?;
    Ok((text, signature.to_der().as_bytes().to_vec()))
}

pub fn verified(text: &[u8], signature: &[u8], key_pem: &str) -> Result<Manifest, String> {
    let key = VerifyingKey::from_public_key_pem(key_pem)
        .map_err(|error| format!("the manifest key is not a P-256 public key: {error}"))?;
    let signature = Signature::from_der(signature)
        .map_err(|_| "the manifest's signature is not a DER ECDSA signature".to_owned())?;
    key.verify_prehash(&prehash(text), &signature)
        .map_err(|_| "the manifest's signature does not match the manifest key".to_owned())?;
    parse(std::str::from_utf8(text).map_err(|_| "the manifest is not UTF-8".to_owned())?)
}

pub fn integrity(root: &Path, state: Option<&Path>) -> Integrity {
    let Ok(key) = std::fs::read_to_string(root.join(PUBLIC_KEY)) else {
        return Integrity::Unsigned;
    };
    let read = |relative: &str| {
        std::fs::read(root.join(relative)).map_err(|error| format!("/{relative}: {error}"))
    };
    let manifest = match read(MANIFEST)
        .and_then(|text| read(SIGNATURE).map(|signature| (text, signature)))
        .and_then(|(text, signature)| verified(&text, &signature, &key))
    {
        Ok(manifest) => manifest,
        Err(message) => return Integrity::Broken(message),
    };
    if let Some(state) = state {
        let mark = state.join("manifest-sequence");
        let seen: u64 = std::fs::read_to_string(&mark)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0);
        if manifest.sequence < seen {
            return Integrity::Broken(format!(
                "the manifest has sequence {}, older than {seen}, which this service has seen",
                manifest.sequence
            ));
        }
        if manifest.sequence > seen {
            let _ = std::fs::write(&mark, format!("{}\n", manifest.sequence));
        }
        if crate::broker::active() {
            match crate::auth::tpm_high_water(0) {
                Ok(high) if manifest.sequence < high => {
                    return Integrity::Broken(format!(
                        "the manifest has sequence {}, older than {high}, which the TPM has kept",
                        manifest.sequence
                    ));
                }
                Ok(_) => {}
                Err(message) => {
                    crate::service::log::warning(&format!(
                        "the TPM keeps no high-water mark of the manifest: {message}"
                    ));
                }
            }
        }
    }
    Integrity::Signed(manifest)
}

pub fn check(integrity: &Integrity, root: &Path, path: &str) -> Result<(), String> {
    match integrity {
        Integrity::Unsigned => Ok(()),
        Integrity::Broken(message) => Err(format!(
            "{path} is not used: the signed configuration manifest cannot be trusted: {message}"
        )),
        Integrity::Signed(manifest) => match manifest.files.get(path) {
            None => Err(format!(
                "{path} is not used: it is not in the signed configuration manifest"
            )),
            Some(expected) if *expected == file_digest(root, path)? => Ok(()),
            Some(_) => Err(format!(
                "{path} is not used: it changed after the configuration manifest was signed"
            )),
        },
    }
}

pub fn missing(integrity: &Integrity, root: &Path) -> Vec<String> {
    match integrity {
        Integrity::Signed(manifest) => manifest
            .files
            .keys()
            .filter(|path| !root.join(path.trim_start_matches('/')).exists())
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

pub fn command(words: &[&str]) -> Result<(), String> {
    if words.first() == Some(&"confirm") {
        return match crate::call(crate::model::Request::ConfigConfirm)? {
            crate::model::Response::Done { line } => {
                println!("{line}");
                Ok(())
            }
            crate::model::Response::Error { message } => Err(message),
            other => Err(format!("unexpected answer {other:?}")),
        };
    }
    let mut root = PathBuf::from("/");
    let mut key = None;
    let mut sequence = None;
    let mut verify = false;
    let mut at = 0;
    while at < words.len() {
        match (words[at], words.get(at + 1)) {
            ("sign", _) => {}
            ("verify", _) => verify = true,
            ("--root", Some(value)) => {
                root = PathBuf::from(value);
                at += 1;
            }
            ("--key", Some(value)) => {
                key = Some(*value);
                at += 1;
            }
            ("--sequence", Some(value)) => {
                sequence = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| format!("--sequence takes a number, not {value}"))?,
                );
                at += 1;
            }
            (other, _) => return Err(format!("unknown word {other}; see job config sign --help")),
        }
        at += 1;
    }
    if verify {
        return match integrity(&root, None) {
            Integrity::Unsigned => {
                println!(
                    "unsigned: /{PUBLIC_KEY} does not exist, so the configuration is not checked"
                );
                Ok(())
            }
            Integrity::Broken(message) => Err(message),
            Integrity::Signed(manifest) => {
                let mut faults = Vec::new();
                for path in covered(&root) {
                    if let Err(message) = check(&Integrity::Signed(manifest.clone()), &root, &path)
                    {
                        faults.push(message);
                    }
                }
                faults.extend(
                    missing(&Integrity::Signed(manifest.clone()), &root)
                        .into_iter()
                        .map(|path| format!("{path} is in the signed manifest but missing")),
                );
                if faults.is_empty() {
                    println!(
                        "signed: sequence {}, {} files, all as signed",
                        manifest.sequence,
                        manifest.files.len()
                    );
                    Ok(())
                } else {
                    Err(faults.join("\n"))
                }
            }
        };
    }
    let key = key.ok_or("job config sign needs --key FILE, a PKCS#8 P-256 private key in PEM")?;
    let sequence =
        sequence.ok_or("job config sign needs --sequence N, higher than the last one")?;
    let pem = std::fs::read_to_string(key).map_err(|error| format!("{key}: {error}"))?;
    let (text, signature) = sign(&root, &pem, sequence)?;
    std::fs::write(root.join(MANIFEST), &text).map_err(|error| format!("/{MANIFEST}: {error}"))?;
    std::fs::write(root.join(SIGNATURE), &signature)
        .map_err(|error| format!("/{SIGNATURE}: {error}"))?;
    println!(
        "signed sequence {sequence}: {} files",
        text.lines().count().saturating_sub(2)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};

    fn tree(name: &str) -> (PathBuf, String) {
        let root = std::env::temp_dir().join(format!("job-manifest-{}-{name}", std::process::id()));
        std::fs::create_dir_all(root.join(SERVICES)).unwrap();
        std::fs::create_dir_all(root.join("usr/share/job")).unwrap();
        std::fs::write(
            root.join(SERVICES).join("sshd.toml"),
            "run = [\"/usr/bin/sshd\"]\n",
        )
        .unwrap();
        std::fs::write(root.join(RULES), "[[rule]]\n").unwrap();
        let key = SigningKey::from_slice(&[9u8; 32]).unwrap();
        std::fs::write(
            root.join(PUBLIC_KEY),
            key.verifying_key()
                .to_public_key_pem(LineEnding::LF)
                .unwrap(),
        )
        .unwrap();
        (root, key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string())
    }

    fn signed(root: &Path, pem: &str, sequence: u64) {
        let (text, signature) = sign(root, pem, sequence).unwrap();
        std::fs::write(root.join(MANIFEST), text).unwrap();
        std::fs::write(root.join(SIGNATURE), signature).unwrap();
    }

    #[test]
    fn signed_files_are_used_and_a_changed_or_new_one_is_not() {
        let (root, pem) = tree("changed");
        signed(&root, &pem, 1);
        let integrity = integrity(&root, None);
        assert!(check(&integrity, &root, "/etc/job/services/sshd.toml").is_ok());
        assert!(check(&integrity, &root, "/etc/job/rules.toml").is_ok());
        std::fs::write(root.join(RULES), "[[rule]]\nanyone = true\n").unwrap();
        assert!(
            check(&integrity, &root, "/etc/job/rules.toml")
                .unwrap_err()
                .contains("changed")
        );
        std::fs::write(root.join(SERVICES).join("evil.toml"), "run = [\"/x\"]\n").unwrap();
        assert!(
            check(&integrity, &root, "/etc/job/services/evil.toml")
                .unwrap_err()
                .contains("not in")
        );
    }

    #[test]
    fn a_manifest_changed_after_signing_is_not_trusted() {
        let (root, pem) = tree("forged");
        signed(&root, &pem, 1);
        let text = std::fs::read_to_string(root.join(MANIFEST)).unwrap();
        std::fs::write(
            root.join(MANIFEST),
            text.replace("sequence 1", "sequence 2"),
        )
        .unwrap();
        assert!(matches!(integrity(&root, None), Integrity::Broken(_)));
    }

    #[test]
    fn without_a_key_nothing_is_checked() {
        let (root, _) = tree("unsigned");
        std::fs::remove_file(root.join(PUBLIC_KEY)).unwrap();
        assert_eq!(integrity(&root, None), Integrity::Unsigned);
    }

    #[test]
    fn a_key_without_a_manifest_refuses_everything() {
        let (root, _) = tree("absent");
        let integrity = integrity(&root, None);
        assert!(matches!(integrity, Integrity::Broken(_)));
        assert!(check(&integrity, &root, "/etc/job/rules.toml").is_err());
    }

    #[test]
    fn an_older_manifest_is_refused_once_a_newer_was_seen() {
        let (root, pem) = tree("rollback");
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();
        signed(&root, &pem, 5);
        assert!(matches!(
            integrity(&root, Some(&state)),
            Integrity::Signed(_)
        ));
        signed(&root, &pem, 4);
        assert!(matches!(
            integrity(&root, Some(&state)),
            Integrity::Broken(_)
        ));
    }

    #[test]
    fn a_deleted_signed_file_is_named() {
        let (root, pem) = tree("deleted");
        signed(&root, &pem, 1);
        std::fs::remove_file(root.join(SERVICES).join("sshd.toml")).unwrap();
        assert_eq!(
            missing(&integrity(&root, None), &root),
            vec!["/etc/job/services/sshd.toml".to_owned()]
        );
    }

    #[test]
    fn the_manifest_text_round_trips() {
        let manifest = Manifest {
            sequence: 3,
            files: BTreeMap::from([("/etc/job/rules.toml".to_owned(), "a".repeat(64))]),
        };
        assert_eq!(parse(&render(&manifest)), Ok(manifest));
        assert!(parse("job-manifest 1\nsequence 1\nsha256 zz /x\n").is_err());
    }
}
