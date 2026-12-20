use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::Path;

use sha2::{Digest, Sha256};

const BLOCK: usize = 4096;
const LOG_BLOCK: u8 = 12;
const SHA256: u8 = 1;
const HASH: usize = 32;
const ENABLE_VERITY: libc::c_ulong = 0x4080_6685;
const MEASURE_VERITY: libc::c_ulong = 0xC004_6686;

fn hashed(block: &[u8]) -> [u8; HASH] {
    let mut padded = [0u8; BLOCK];
    padded[..block.len()].copy_from_slice(block);
    Sha256::digest(padded).into()
}

pub fn root_hash(mut reader: impl Read) -> io::Result<([u8; HASH], u64)> {
    let mut level = Vec::new();
    let mut size = 0u64;
    let mut block = vec![0u8; BLOCK];
    loop {
        let mut filled = 0;
        while filled < BLOCK {
            let read = reader.read(&mut block[filled..])?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        if filled == 0 {
            break;
        }
        size += filled as u64;
        level.push(hashed(&block[..filled]));
        if filled < BLOCK {
            break;
        }
    }
    if level.is_empty() {
        return Ok(([0u8; HASH], 0));
    }
    while level.len() > 1 {
        level = level
            .chunks(BLOCK / HASH)
            .map(|hashes| hashed(&hashes.concat()))
            .collect();
    }
    Ok((level[0], size))
}

pub fn file_digest(root: &[u8; HASH], size: u64) -> [u8; HASH] {
    let mut descriptor = [0u8; 256];
    descriptor[0] = 1;
    descriptor[1] = SHA256;
    descriptor[2] = LOG_BLOCK;
    descriptor[8..16].copy_from_slice(&size.to_le_bytes());
    descriptor[16..16 + HASH].copy_from_slice(root);
    Sha256::digest(descriptor).into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn digest_of(path: &Path) -> io::Result<String> {
    let (root, size) = root_hash(io::BufReader::new(std::fs::File::open(path)?))?;
    Ok(hex(&file_digest(&root, size)))
}

pub fn enable(path: &Path) -> io::Result<()> {
    let file = std::fs::File::open(path)?;
    let mut argument = [0u8; 128];
    argument[0..4].copy_from_slice(&1u32.to_ne_bytes());
    argument[4..8].copy_from_slice(&u32::from(SHA256).to_ne_bytes());
    argument[8..12].copy_from_slice(&(BLOCK as u32).to_ne_bytes());
    // SAFETY: argument is a 128-byte fsverity_enable_arg with zero salt and signature sizes and null pointers, and lives until the call returns.
    if unsafe { libc::ioctl(file.as_raw_fd(), ENABLE_VERITY, argument.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn measure(path: &Path) -> io::Result<Option<String>> {
    let file = std::fs::File::open(path)?;
    let mut buffer = [0u8; 4 + 64];
    buffer[2..4].copy_from_slice(&64u16.to_ne_bytes());
    // SAFETY: buffer is a fsverity_digest header announcing 64 digest bytes followed by room for them, and lives until the call returns.
    if unsafe { libc::ioctl(file.as_raw_fd(), MEASURE_VERITY, buffer.as_mut_ptr()) } != 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENODATA) | Some(libc::ENOTTY) | Some(libc::EOPNOTSUPP) => Ok(None),
            _ => Err(error),
        };
    }
    let algorithm = u16::from_ne_bytes([buffer[0], buffer[1]]);
    let size = usize::from(u16::from_ne_bytes([buffer[2], buffer[3]]));
    if algorithm != u16::from(SHA256) || size != HASH {
        return Err(io::Error::other(format!(
            "the kernel measured algorithm {algorithm} with {size} bytes"
        )));
    }
    Ok(Some(hex(&buffer[4..4 + HASH])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_file_has_a_zero_root() {
        let (root, size) = root_hash(&b""[..]).unwrap();
        assert_eq!(root, [0u8; HASH]);
        assert_eq!(size, 0);
    }

    #[test]
    fn a_file_of_one_block_has_the_hash_of_that_block_as_root() {
        let (root, size) = root_hash(&b"abc"[..]).unwrap();
        assert_eq!(root, hashed(b"abc"));
        assert_eq!(size, 3);
    }

    #[test]
    fn two_blocks_are_rooted_in_the_block_of_their_hashes() {
        let data = vec![7u8; BLOCK + 1];
        let (root, size) = root_hash(&data[..]).unwrap();
        let level = [hashed(&data[..BLOCK]), hashed(&data[BLOCK..])].concat();
        assert_eq!(root, hashed(&level));
        assert_eq!(size, BLOCK as u64 + 1);
    }

    #[test]
    fn digests_match_what_the_kernel_measured() {
        let digest = |data: &[u8]| {
            let (root, size) = root_hash(data).unwrap();
            hex(&file_digest(&root, size))
        };
        assert_eq!(
            digest(b""),
            "3d248ca542a24fc62d1c43b916eae5016878e2533c88238480b26128a1f1af95"
        );
        assert_eq!(
            digest(b"hello\n"),
            "9c76eecc7b76fcb46199cb27b90cf59a660e10575bb0412128905129d5b1c2aa"
        );
        assert_eq!(
            digest(&vec![7u8; BLOCK + 1]),
            "d9506b21de2c8f9f6c53729c5f642eba79d11ec2d2f72767b3d315fe26038bfc"
        );
        let deep: Vec<u8> = (0..(BLOCK * 200 + 5)).map(|i| (i % 251) as u8).collect();
        assert_eq!(
            digest(&deep),
            "755210308722a3937a27622ecde9849ce9a464b29e887c800ed516190f6be865"
        );
    }

    #[test]
    #[ignore = "needs JOB_VERITY_DIR on a file system with fs-verity"]
    fn the_kernel_measures_the_digest_computed_here() {
        let directory = std::env::var_os("JOB_VERITY_DIR").expect("JOB_VERITY_DIR");
        for (name, data) in [
            ("empty", Vec::new()),
            ("small", b"hello\n".to_vec()),
            ("two", vec![7u8; BLOCK + 1]),
            (
                "deep",
                (0..(BLOCK * 200 + 5)).map(|i| (i % 251) as u8).collect(),
            ),
        ] {
            let path = Path::new(&directory).join(name);
            std::fs::write(&path, &data).unwrap();
            enable(&path).unwrap();
            assert_eq!(
                measure(&path).unwrap(),
                Some(digest_of(&path).unwrap()),
                "{name}"
            );
            println!("{name} {}", digest_of(&path).unwrap());
        }
    }
}
