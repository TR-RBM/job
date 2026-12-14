use std::path::{Path, PathBuf};

use p256::ecdsa::signature::hazmat::{PrehashSigner, PrehashVerifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePrivateKey, DecodePublicKey};
use sha2::{Digest, Sha256};

const CONTEXT: &[u8] = b"job image v1\0";

fn prehash(digest: &str) -> [u8; 32] {
    Sha256::new()
        .chain_update(CONTEXT)
        .chain_update(digest.as_bytes())
        .finalize()
        .into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

pub fn sign(digest: &str, key_pem: &str) -> Result<String, String> {
    let key = SigningKey::from_pkcs8_pem(key_pem)
        .map_err(|error| format!("the signing key is not a PKCS#8 P-256 key: {error}"))?;
    let signature: Signature = key
        .sign_prehash(&prehash(digest))
        .map_err(|error| error.to_string())?;
    Ok(hex(signature.to_der().as_bytes()))
}

pub fn signed_by(digest: &str, signature: &str, key_pem: &str) -> bool {
    let (Ok(key), Some(bytes)) = (VerifyingKey::from_public_key_pem(key_pem), unhex(signature))
    else {
        return false;
    };
    Signature::from_der(&bytes)
        .is_ok_and(|signature| key.verify_prehash(&prehash(digest), &signature).is_ok())
}

pub fn key_places() -> Vec<PathBuf> {
    if unsafe { libc::geteuid() } == 0 || crate::broker::active() {
        return vec![
            PathBuf::from("/usr/share/job/image-keys"),
            PathBuf::from("/etc/job/image-keys"),
        ];
    }
    crate::paths::config_file(crate::paths::Mode::User, &crate::paths::process)
        .ok()
        .and_then(|file| {
            file.parent()
                .map(|directory| vec![directory.join("image-keys")])
        })
        .unwrap_or_default()
}

pub fn trusted(places: &[PathBuf]) -> Vec<(PathBuf, String)> {
    let mut keys = Vec::new();
    for place in places {
        for entry in std::fs::read_dir(place).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "pub")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                keys.push((path, text));
            }
        }
    }
    keys
}

pub fn check(image: &super::Image, keys: &[(PathBuf, String)]) -> Result<(), String> {
    if keys.is_empty() {
        return Ok(());
    }
    let signed = image.signatures.iter().any(|signature| {
        keys.iter()
            .any(|(_, key)| signed_by(&image.digest, signature, key))
    });
    if signed {
        return Ok(());
    }
    Err(format!(
        "image {} carries no signature of a trusted key ({}); a Job does not start in it",
        image.digest,
        keys.iter()
            .map(|(path, _)| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

pub fn key_file(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};

    fn image(signatures: Vec<String>) -> super::super::Image {
        super::super::Image {
            digest: "sha256:abc".to_owned(),
            class: "imported".to_owned(),
            source: String::new(),
            size: 0,
            created_ms: 0,
            kernel_verity: false,
            parent: None,
            signatures,
        }
    }

    #[test]
    fn only_a_signature_of_a_trusted_key_lets_an_image_be_used() {
        let trusted = SigningKey::from_slice(&[3u8; 32]).unwrap();
        let other = SigningKey::from_slice(&[4u8; 32]).unwrap();
        let pem = |key: &SigningKey| key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
        let public = trusted
            .verifying_key()
            .to_public_key_pem(LineEnding::LF)
            .unwrap();
        let keys = vec![(PathBuf::from("release.pub"), public)];
        let good = sign("sha256:abc", &pem(&trusted)).unwrap();
        let foreign = sign("sha256:abc", &pem(&other)).unwrap();
        let elsewhere = sign("sha256:abd", &pem(&trusted)).unwrap();
        assert!(check(&image(vec![good]), &keys).is_ok());
        assert!(check(&image(vec![foreign]), &keys).is_err());
        assert!(check(&image(vec![elsewhere]), &keys).is_err());
        assert!(check(&image(Vec::new()), &keys).is_err());
        assert!(check(&image(Vec::new()), &[]).is_ok());
    }
}
