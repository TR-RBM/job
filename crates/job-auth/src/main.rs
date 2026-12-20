use std::ffi::{CStr, CString};

mod confine;

const DATA_SIZE: usize = 32768;
const CRYPT_MAX_PASSPHRASE_SIZE: usize = 512;
const SECRET_LIMIT: usize = CRYPT_MAX_PASSPHRASE_SIZE - 1;
const CRYPT_SALT_OK: libc::c_int = 0;
const CRYPT_SALT_METHOD_LEGACY: libc::c_int = 3;
const UNKNOWN_SETTING: &str = "$y$j9T$jobunknownuserxx$";
const SECRET_SECONDS: u32 = 120;
const SHORTEST_PIN: usize = 4;
const TPM_TOOL: &str = "/usr/bin/tpm2";
const TPM_DEVICE: &str = "device:/dev/tpmrm0";
const KEY_ATTRIBUTES: &str = "sign|fixedtpm|fixedparent|sensitivedataorigin|userwithauth";

#[link(name = "crypt")]
unsafe extern "C" {
    fn crypt_r(
        phrase: *const libc::c_char,
        setting: *const libc::c_char,
        data: *mut libc::c_void,
    ) -> *mut libc::c_char;
    fn crypt_gensalt_rn(
        prefix: *const libc::c_char,
        count: libc::c_ulong,
        rbytes: *const libc::c_char,
        nrbytes: libc::c_int,
        output: *mut libc::c_char,
        size: libc::c_int,
    ) -> *mut libc::c_char;
    fn crypt_checksalt(setting: *const libc::c_char) -> libc::c_int;
}

const SHORTEST_PASSWORD: usize = 8;

pub fn new_hash(secret: &CStr) -> Option<String> {
    let mut setting = [0u8; 128];
    // SAFETY: setting is a buffer of the length passed, and a null rbytes with nrbytes 0 asks the library for its own random bytes.
    let made = unsafe {
        crypt_gensalt_rn(
            c"$y$".as_ptr(),
            0,
            std::ptr::null(),
            0,
            setting.as_mut_ptr().cast(),
            setting.len() as libc::c_int,
        )
    };
    if made.is_null() {
        return None;
    }
    // SAFETY: made is not null, so crypt_gensalt_rn wrote a NUL-terminated string into setting, which still lives.
    let setting = unsafe { CStr::from_ptr(made) }.to_owned();
    let hash = crypt(secret, &setting)?;
    String::from_utf8(hash).ok()
}

pub fn changed(user: &str, old: &[u8], new: &[u8]) -> Result<String, &'static str> {
    if new.len() < SHORTEST_PASSWORD {
        return Err("short");
    }
    if same(old, new) {
        return Err("unchanged");
    }
    match verified(user, old) {
        Verdict::Ok => {}
        Verdict::Denied(reason) => return Err(reason),
    }
    let phrase = CString::new(new.to_vec()).map_err(|_| "unreadable")?;
    let hash = new_hash(&phrase);
    let mut bytes = phrase.into_bytes();
    wipe(&mut bytes);
    hash.ok_or("hash")
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    Denied(&'static str),
}

pub fn hash_of(shadow: &str, user: &str) -> Option<String> {
    shadow.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next() == Some(user)).then(|| fields.next().unwrap_or_default().to_owned())
    })
}

fn locked(hash: &str) -> bool {
    hash.is_empty() || hash.starts_with('!') || hash.starts_with('*')
}

pub fn same(left: &[u8], right: &[u8]) -> bool {
    let mut difference = u8::from(left.len() != right.len());
    for (index, byte) in left.iter().enumerate() {
        difference |= byte ^ right.get(index).copied().unwrap_or(0);
    }
    std::hint::black_box(difference) == 0
}

fn wipe(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: byte is a valid, aligned reference to one u8.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn crypt(secret: &CStr, setting: &CStr) -> Option<Vec<u8>> {
    let mut data = vec![0u8; DATA_SIZE];
    // SAFETY: secret and setting are NUL-terminated, and data is DATA_SIZE bytes, the size of struct crypt_data.
    let result = unsafe { crypt_r(secret.as_ptr(), setting.as_ptr(), data.as_mut_ptr().cast()) };
    let output = if result.is_null() {
        None
    } else {
        // SAFETY: result is not null, so it points at the NUL-terminated hash inside data, which still lives.
        let text = unsafe { CStr::from_ptr(result) }.to_bytes().to_vec();
        (!text.starts_with(b"*")).then_some(text)
    };
    wipe(&mut data);
    output
}

pub fn verify(hash: Option<&str>, secret: &CStr) -> Verdict {
    match hash {
        None => {
            if let Ok(setting) = CString::new(UNKNOWN_SETTING) {
                let _ = crypt(secret, &setting);
            }
            Verdict::Denied("unknown")
        }
        Some(hash) if locked(hash) => Verdict::Denied("locked"),
        Some(hash) => {
            let Ok(setting) = CString::new(hash) else {
                return Verdict::Denied("unreadable");
            };
            // SAFETY: setting is a NUL-terminated CString that lives until the call returns.
            match unsafe { crypt_checksalt(setting.as_ptr()) } {
                CRYPT_SALT_OK => {}
                CRYPT_SALT_METHOD_LEGACY => return Verdict::Denied("legacy"),
                _ => return Verdict::Denied("unreadable"),
            }
            match crypt(secret, &setting) {
                Some(computed) if same(&computed, hash.as_bytes()) => Verdict::Ok,
                Some(_) => Verdict::Denied("wrong"),
                None => Verdict::Denied("unreadable"),
            }
        }
    }
}

struct Secret {
    bytes: [u8; SECRET_LIMIT],
    used: usize,
}

impl Secret {
    fn as_slice(&self) -> &[u8] {
        self.bytes.get(..self.used).unwrap_or(&[])
    }

    fn wipe(&mut self) {
        wipe(&mut self.bytes);
        self.used = 0;
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.wipe();
    }
}

fn read_secret(fd: libc::c_int) -> Result<Secret, &'static str> {
    let mut secret = Secret {
        bytes: [0; SECRET_LIMIT],
        used: 0,
    };
    let mut byte = [0u8; 1];
    let outcome = loop {
        // SAFETY: byte is a writable buffer of one byte; a closed fd only makes the call fail.
        let got = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
        match got {
            0 => break Ok(()),
            1 if byte[0] == b'\n' => break Ok(()),
            1 => match secret.bytes.get_mut(secret.used) {
                Some(slot) => {
                    *slot = byte[0];
                    secret.used = secret.used.saturating_add(1);
                }
                None => break Err("long"),
            },
            _ if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) => {}
            _ => break Err("unreadable"),
        }
    };
    wipe(&mut byte);
    outcome?;
    if secret.as_slice().last() == Some(&b'\r') {
        secret.used = secret.used.saturating_sub(1);
    }
    Ok(secret)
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
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> Result<Scratch, String> {
        let mut template = *b"/tmp/job-auth-XXXXXX\0";
        // SAFETY: template is a writable NUL-terminated buffer that ends in XXXXXX.
        let made = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
        if made.is_null() {
            return Err(format!(
                "no scratch directory: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: made is not null, so it points at template, which mkdtemp filled and which still lives.
        let path = unsafe { CStr::from_ptr(made) }
            .to_string_lossy()
            .into_owned();
        Ok(Scratch(std::path::PathBuf::from(path)))
    }

    fn file(&self, name: &str) -> std::path::PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Ok(entries) = std::fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

const COUNTER_INDEX: &str = "0x01500100";

fn tpm_read(arguments: &[&str]) -> Option<Vec<u8>> {
    let output = std::process::Command::new(TPM_TOOL)
        .args(arguments)
        .env_clear()
        .env("TPM2TOOLS_TCTI", TPM_DEVICE)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

pub fn high_water(stored: Option<u64>, seen: u64) -> (u64, bool) {
    match stored {
        Some(stored) if stored >= seen => (stored, false),
        _ => (seen, true),
    }
}

fn counter(seen: u64) -> Result<String, &'static str> {
    let stored = tpm_read(&["nvread", COUNTER_INDEX, "-C", "o", "-s", "8"])
        .and_then(|bytes| <[u8; 8]>::try_from(bytes.as_slice()).ok())
        .map(u64::from_be_bytes);
    if seen == 0 {
        return Ok(format!("{:x}", stored.unwrap_or(0)));
    }
    if stored.is_none() {
        let _ = tpm(
            &[
                "nvdefine",
                COUNTER_INDEX,
                "-C",
                "o",
                "-s",
                "8",
                "-a",
                "ownerread|ownerwrite",
            ],
            None,
        );
    }
    let (high, raise) = high_water(stored, seen);
    if raise {
        tpm(
            &["nvwrite", COUNTER_INDEX, "-C", "o", "-i", "-"],
            Some(&high.to_be_bytes()),
        )?;
    }
    Ok(format!("{high:x}"))
}

fn tpm(arguments: &[&str], secret: Option<&[u8]>) -> Result<(), &'static str> {
    let mut command = std::process::Command::new(TPM_TOOL);
    command
        .args(arguments)
        .env_clear()
        .env("TPM2TOOLS_TCTI", TPM_DEVICE)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().map_err(|_| "tpm")?;
    if let (Some(mut input), Some(secret)) = (child.stdin.take(), secret) {
        let _ = std::io::Write::write_all(&mut input, secret);
    }
    let output = child.wait_with_output().map_err(|_| "tpm")?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr).to_lowercase();
    Err(if text.contains("lockout") {
        "locked"
    } else if text.contains("da counter incremented")
        || text.contains("authorization hmac check failed")
    {
        "wrong"
    } else {
        "tpm"
    })
}

fn primary(scratch: &Scratch) -> Result<String, &'static str> {
    let context = scratch.file("primary.ctx").display().to_string();
    tpm(
        &[
            "createprimary",
            "-Q",
            "-C",
            "o",
            "-g",
            "sha256",
            "-G",
            "ecc256",
            "-c",
            &context,
        ],
        None,
    )?;
    Ok(context)
}

fn enroll(scratch: &Scratch, pin: &[u8]) -> Result<String, &'static str> {
    let parent = primary(scratch)?;
    let public = scratch.file("key.pub").display().to_string();
    let private = scratch.file("key.priv").display().to_string();
    let context = scratch.file("key.ctx").display().to_string();
    let pem = scratch.file("key.pem").display().to_string();
    tpm(
        &[
            "create",
            "-Q",
            "-C",
            &parent,
            "-G",
            "ecc256:ecdsa-sha256",
            "-a",
            KEY_ATTRIBUTES,
            "-u",
            &public,
            "-r",
            &private,
            "-p",
            "file:-",
        ],
        Some(pin),
    )?;
    tpm(
        &[
            "load", "-Q", "-C", &parent, "-u", &public, "-r", &private, "-c", &context,
        ],
        None,
    )?;
    tpm(
        &["readpublic", "-Q", "-c", &context, "-f", "pem", "-o", &pem],
        None,
    )?;
    let read = |path: &str| std::fs::read(path).map_err(|_| "scratch");
    Ok(format!(
        "{} {} {}",
        hex(&read(&public)?),
        hex(&read(&private)?),
        hex(&read(&pem)?)
    ))
}

fn sign(
    scratch: &Scratch,
    pin: &[u8],
    public: &[u8],
    private: &[u8],
    digest: &[u8],
) -> Result<String, &'static str> {
    let parent = primary(scratch)?;
    let write = |name: &str, bytes: &[u8]| {
        let path = scratch.file(name);
        std::fs::write(&path, bytes)
            .map(|()| path.display().to_string())
            .map_err(|_| "scratch")
    };
    let public = write("key.pub", public)?;
    let private = write("key.priv", private)?;
    let digest = write("digest", digest)?;
    let context = scratch.file("key.ctx").display().to_string();
    let signature = scratch.file("signature").display().to_string();
    tpm(
        &[
            "load", "-Q", "-C", &parent, "-u", &public, "-r", &private, "-c", &context,
        ],
        None,
    )?;
    tpm(
        &[
            "sign", "-Q", "-c", &context, "-g", "sha256", "-d", "-f", "plain", "-o", &signature,
            "-p", "file:-", &digest,
        ],
        Some(pin),
    )?;
    std::fs::read(&signature)
        .map(|bytes| hex(&bytes))
        .map_err(|_| "scratch")
}

fn usage() -> ! {
    println!(
        "denied - usage: job-auth --user NAME | --passwd NAME | --enroll NAME | --sign NAME PUBLIC PRIVATE DIGEST"
    );
    std::process::exit(2);
}

fn named(user: &str) -> bool {
    !user.is_empty() && !user.contains(':') && !user.contains(char::is_whitespace)
}

fn verified(user: &str, secret: &[u8]) -> Verdict {
    let shadow = match std::fs::read_to_string("/etc/shadow") {
        Ok(text) => text,
        Err(_) => return Verdict::Denied("unreadable"),
    };
    let hash = hash_of(&shadow, user);
    match CString::new(secret.to_vec()) {
        Ok(phrase) => {
            let verdict = verify(hash.as_deref(), &phrase);
            let mut bytes = phrase.into_bytes();
            wipe(&mut bytes);
            verdict
        }
        Err(_) => Verdict::Denied("unreadable"),
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let user = match words.as_slice() {
        [_, user, ..] if named(user) => (*user).to_owned(),
        _ => usage(),
    };
    let scratch = match words.first() {
        Some(&"--enroll" | &"--sign") => match Scratch::new() {
            Ok(scratch) => Some(scratch),
            Err(_) => {
                println!("denied {user} scratch");
                std::process::exit(1);
            }
        },
        _ => None,
    };
    if let Err(message) = confine::confine(scratch.as_ref().map(|scratch| scratch.0.as_path())) {
        eprintln!("job-auth: {message}");
        println!("denied {user} confinement");
        std::process::exit(1);
    }
    // SAFETY: alarm takes a number only.
    unsafe { libc::alarm(SECRET_SECONDS) };
    let mut secret = match read_secret(libc::STDIN_FILENO) {
        Ok(secret) => secret,
        Err(reason) => {
            println!("denied {user} {reason}");
            std::process::exit(1);
        }
    };
    let outcome = match words.as_slice() {
        ["--user", _] => match verified(&user, secret.as_slice()) {
            Verdict::Ok => Ok(format!("ok {user}")),
            Verdict::Denied(reason) => Err(reason),
        },
        ["--passwd", _] => match read_secret(libc::STDIN_FILENO) {
            Ok(new) => changed(&user, secret.as_slice(), new.as_slice())
                .map(|hash| format!("hash {user} {hash}")),
            Err(reason) => Err(reason),
        },
        ["--enroll", _] if secret.as_slice().len() < SHORTEST_PIN => Err("short"),
        ["--enroll", _] => match &scratch {
            Some(scratch) => {
                enroll(scratch, secret.as_slice()).map(|key| format!("key {user} {key}"))
            }
            None => Err("scratch"),
        },
        ["--counter", _, seen] => match u64::from_str_radix(seen, 16) {
            Ok(seen) => counter(seen).map(|high| format!("counter {user} {high}")),
            Err(_) => Err("unreadable"),
        },
        ["--sign", _, public, private, digest] => {
            match (unhex(public), unhex(private), unhex(digest)) {
                (Some(public), Some(private), Some(digest)) if digest.len() == 32 => match &scratch
                {
                    Some(scratch) => sign(scratch, secret.as_slice(), &public, &private, &digest)
                        .map(|signature| format!("signature {user} {signature}")),
                    None => Err("scratch"),
                },
                _ => Err("unreadable"),
            }
        }
        _ => {
            secret.wipe();
            usage()
        }
    };
    secret.wipe();
    match outcome {
        Ok(line) => {
            println!("{line}");
            std::process::exit(0);
        }
        Err(reason) => {
            println!("denied {user} {reason}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;

    fn piped(bytes: &[u8]) -> std::io::PipeReader {
        let (reading, mut writing) = std::io::pipe().unwrap();
        writing.write_all(bytes).unwrap();
        reading
    }

    fn rest(mut reading: std::io::PipeReader) -> Vec<u8> {
        let mut left = Vec::new();
        reading.read_to_end(&mut left).unwrap();
        left
    }

    #[test]
    fn a_secret_is_read_up_to_its_line_and_no_further() {
        let reading = piped(b"old secret\r\nnew secret\n");
        let first = read_secret(reading.as_raw_fd()).map(|secret| secret.as_slice().to_vec());
        let left = rest(reading);
        assert_eq!(first, Ok(b"old secret".to_vec()));
        assert_eq!(left, b"new secret\n");
    }

    #[test]
    fn a_secret_longer_than_the_library_takes_is_refused_as_long() {
        let mut line = vec![b'a'; SECRET_LIMIT];
        line.push(b'\n');
        let reading = piped(&line);
        let fits = read_secret(reading.as_raw_fd()).map(|secret| secret.as_slice().len());
        assert_eq!(fits, Ok(511));
        let mut line = vec![b'a'; SECRET_LIMIT + 1];
        line.push(b'\n');
        let reading = piped(&line);
        let refused = read_secret(reading.as_raw_fd()).map(|secret| secret.as_slice().len());
        assert_eq!(refused, Err("long"));
    }

    #[test]
    fn a_secret_of_the_limit_can_be_hashed() {
        let longest = CString::new(vec![b'a'; SECRET_LIMIT]).unwrap_or_default();
        assert!(new_hash(&longest).is_some());
    }

    #[test]
    fn a_hash_is_found_by_its_user() {
        let shadow = "root:$y$j9T$a$b:20000::::::\nbob:!:20000::::::\n";
        assert_eq!(hash_of(shadow, "root").as_deref(), Some("$y$j9T$a$b"));
        assert_eq!(hash_of(shadow, "carol"), None);
    }

    #[test]
    fn locked_and_empty_hashes_are_refused_before_hashing() {
        assert_eq!(verify(Some("!"), c"x"), Verdict::Denied("locked"));
        assert_eq!(verify(Some(""), c""), Verdict::Denied("locked"));
        assert_eq!(verify(Some("*"), c"x"), Verdict::Denied("locked"));
    }

    #[test]
    fn a_yescrypt_hash_verifies_its_own_secret_only() {
        let hash = crypt(c"correct horse", c"$y$j9T$abcdefghijklmnop$");
        assert!(hash.is_some(), "crypt_r refused the yescrypt setting");
        let hash = String::from_utf8(hash.unwrap_or_default()).unwrap_or_default();
        assert!(hash.starts_with("$y$j9T$abcdefghijklmnop$"));
        assert_eq!(verify(Some(&hash), c"correct horse"), Verdict::Ok);
        assert_eq!(
            verify(Some(&hash), c"correct horsf"),
            Verdict::Denied("wrong")
        );
        assert_eq!(verify(None, c"anything"), Verdict::Denied("unknown"));
    }

    #[test]
    fn a_hash_of_a_legacy_method_is_refused_before_hashing() {
        let md5 = crypt(c"secret", c"$1$abcdefgh$").map(String::from_utf8);
        let md5 = md5.and_then(Result::ok).unwrap_or_default();
        assert!(md5.starts_with("$1$"), "{md5}");
        assert_eq!(verify(Some(&md5), c"secret"), Verdict::Denied("legacy"));
        assert_eq!(
            verify(Some("abJnggxhB/yWI"), c"x"),
            Verdict::Denied("legacy")
        );
        assert_eq!(verify(Some("x"), c"x"), Verdict::Denied("unreadable"));
    }

    #[test]
    fn a_new_hash_is_yescrypt_and_verifies_only_its_own_password() {
        let hash = new_hash(c"correct horse").unwrap_or_default();
        assert!(hash.starts_with("$y$"), "{hash}");
        assert_eq!(verify(Some(&hash), c"correct horse"), Verdict::Ok);
        assert_ne!(verify(Some(&hash), c"correct horsf"), Verdict::Ok);
        assert_ne!(new_hash(c"correct horse"), Some(hash));
    }

    #[test]
    fn a_new_password_is_long_enough_and_not_the_old_one() {
        assert_eq!(changed("nobody", b"old", b"short"), Err("short"));
        assert_eq!(
            changed("nobody", b"same password", b"same password"),
            Err("unchanged")
        );
    }

    #[test]
    fn the_high_water_mark_only_rises() {
        assert_eq!(high_water(None, 5), (5, true));
        assert_eq!(high_water(Some(3), 5), (5, true));
        assert_eq!(high_water(Some(7), 5), (7, false));
        assert_eq!(high_water(Some(5), 5), (5, false));
    }

    #[test]
    fn hex_round_trips_and_refuses_odd_or_foreign_text() {
        assert_eq!(unhex(&hex(&[0, 15, 255])), Some(vec![0, 15, 255]));
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn comparison_covers_length_and_every_byte() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"abcd"));
    }
}
