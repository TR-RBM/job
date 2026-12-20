use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub fn hash_text(text: &str) -> bool {
    text.starts_with("$y$")
        && text.len() <= 256
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"$./".contains(&byte))
}

pub fn replaced(shadow: &str, user: &str, hash: &str, day: u64) -> Result<String, String> {
    let mut found = false;
    let mut lines = Vec::new();
    for line in shadow.lines() {
        let mut fields: Vec<&str> = line.split(':').collect();
        if fields.first() == Some(&user) && fields.len() >= 3 {
            if found {
                return Err(format!("{user} is in the shadow file twice"));
            }
            found = true;
            let day = day.to_string();
            fields[1] = hash;
            fields[2] = &day;
            lines.push(fields.join(":"));
        } else {
            lines.push(line.to_owned());
        }
    }
    if !found {
        return Err(format!("{user} is not in the shadow file"));
    }
    Ok(lines.join("\n") + "\n")
}

unsafe extern "C" {
    fn lckpwdf() -> libc::c_int;
    fn ulckpwdf() -> libc::c_int;
}

pub fn write(path: &Path, user: &str, hash: &str) -> Result<(), String> {
    // SAFETY: lckpwdf takes nothing and touches no memory of the caller.
    if unsafe { lckpwdf() } != 0 {
        return Err(format!(
            "the lock of the password files could not be taken: {}",
            std::io::Error::last_os_error()
        ));
    }
    let written = write_unlocked(path, user, hash);
    // SAFETY: ulckpwdf takes nothing, and the lock was taken above.
    unsafe { ulckpwdf() };
    written
}

fn write_unlocked(path: &Path, user: &str, hash: &str) -> Result<(), String> {
    if !crate::request::user_name(user) || !hash_text(hash) {
        return Err("not a user and a yescrypt hash".to_owned());
    }
    let fail = |error: std::io::Error| format!("{}: {error}", path.display());
    let before = std::fs::read_to_string(path).map_err(fail)?;
    let metadata = std::fs::metadata(path).map_err(fail)?;
    let day = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() / 86_400);
    let after = replaced(&before, user, hash, day)?;
    let directory = path.parent().unwrap_or(Path::new("/"));
    let staging = directory.join(".shadow.job-broker");
    match std::fs::remove_file(&staging) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(fail(error)),
        _ => {}
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(metadata.mode() & 0o7777)
        .open(&staging)
        .map_err(fail)?;
    let written = std::os::unix::fs::fchown(&file, Some(metadata.uid()), Some(metadata.gid()))
        .and_then(|()| file.write_all(after.as_bytes()))
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&staging, path))
        .and_then(|()| std::fs::File::open(directory)?.sync_all());
    if let Err(error) = written {
        let _ = std::fs::remove_file(&staging);
        return Err(fail(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHADOW: &str = "root:$y$j9T$a$b:20000:0:99999:7:::\nbob:$y$j9T$c$d:20000:0:99999:7:::\n";

    #[test]
    fn only_the_named_users_hash_and_day_change() {
        assert_eq!(
            replaced(SHADOW, "bob", "$y$j9T$new$hash", 20374),
            Ok(
                "root:$y$j9T$a$b:20000:0:99999:7:::\nbob:$y$j9T$new$hash:20374:0:99999:7:::\n"
                    .to_owned()
            )
        );
    }

    #[test]
    fn an_unknown_or_doubled_user_is_refused() {
        assert!(replaced(SHADOW, "carol", "$y$x", 1).is_err());
        assert!(replaced(&format!("{SHADOW}bob:x:1:::::\n"), "bob", "$y$x", 1).is_err());
    }

    #[test]
    fn only_a_yescrypt_hash_is_written() {
        assert!(hash_text("$y$j9T$abc$def/."));
        assert!(!hash_text("$6$abc$def"));
        assert!(!hash_text("$y$a:b"));
        assert!(!hash_text("$y$a\nroot::"));
    }

    #[test]
    fn the_file_is_replaced_with_its_mode() {
        let directory = std::env::temp_dir().join(format!("broker-shadow-{}", std::process::id()));
        let path = directory.join("shadow");
        assert!(std::fs::create_dir_all(&directory).is_ok());
        assert!(std::fs::write(&path, SHADOW).is_ok());
        assert!(
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o640))
                .is_ok()
        );
        assert_eq!(write_unlocked(&path, "bob", "$y$j9T$new$hash"), Ok(()));
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(text.contains("bob:$y$j9T$new$hash:"));
        assert_eq!(
            std::fs::metadata(&path)
                .map(|found| found.mode() & 0o777)
                .ok(),
            Some(0o640)
        );
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn a_staging_file_left_by_a_crash_does_not_refuse_the_next_change() {
        let directory = std::env::temp_dir().join(format!("broker-stale-{}", std::process::id()));
        let path = directory.join("shadow");
        assert!(std::fs::create_dir_all(&directory).is_ok());
        assert!(std::fs::write(&path, SHADOW).is_ok());
        assert!(std::fs::write(directory.join(".shadow.job-broker"), "left").is_ok());
        let written = write_unlocked(&path, "bob", "$y$j9T$new$hash");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(directory.join(".shadow.job-broker"));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&directory);
        assert_eq!(written, Ok(()));
        assert!(text.contains("bob:$y$j9T$new$hash:"));
    }
}
