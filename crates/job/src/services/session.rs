use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::Deserialize;

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declared {
    pub run: Vec<String>,
    #[serde(default)]
    pub memory: Option<String>,
    #[serde(default)]
    pub cores: Option<String>,
    #[serde(default)]
    pub restart: Option<String>,
}

pub fn directory() -> Result<PathBuf, String> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        Some(path) if path.is_absolute() => path,
        _ => std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or("HOME is not set; the session services live in ~/.config/job/session")?
            .join(".config"),
    };
    Ok(base.join("job").join("session"))
}

pub fn declared(place: &Path) -> Result<BTreeMap<String, Declared>, String> {
    let mut found = BTreeMap::new();
    let entries = match std::fs::read_dir(place) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(error) => return Err(format!("{}: {error}", place.display())),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        super::check_name(name)?;
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let declared: Declared = toml::from_str(&text)
            .map_err(|error| format!("{}: {}", path.display(), error.message()))?;
        if declared.run.is_empty() {
            return Err(format!("{}: run names no program", path.display()));
        }
        if let Some(restart) = &declared.restart
            && crate::model::Again::named(restart).is_err()
        {
            return Err(format!(
                "{}: restart is always or on-failure, not {restart}",
                path.display()
            ));
        }
        found.insert(name.to_owned(), declared);
    }
    Ok(found)
}

pub fn arguments(name: &str, declared: &Declared, session: &str) -> Vec<String> {
    let mut words = vec![
        "submit".to_owned(),
        "--bound-to".to_owned(),
        session.to_owned(),
        "--label".to_owned(),
        format!("session-service={name}"),
    ];
    if let Some(memory) = &declared.memory {
        words.extend(["--mem".to_owned(), memory.clone()]);
    }
    if let Some(cores) = &declared.cores {
        words.extend(["--cores".to_owned(), cores.clone()]);
    }
    if let Some(restart) = &declared.restart {
        words.extend(["--restart".to_owned(), restart.clone()]);
    }
    words.push("--".to_owned());
    words.extend(declared.run.iter().cloned());
    words
}

pub fn command(rest: &[String]) -> Result<ExitCode, String> {
    let session = match rest {
        [start] if start == "start" => std::env::var("JOB_ID").map_err(|_| {
            "JOB_ID is not set: this runs inside a login session, or name it with --bound-to ID"
                .to_owned()
        })?,
        [start, flag, id] if start == "start" && flag == "--bound-to" => id.clone(),
        _ => return Err("usage: job session start [--bound-to ID]".to_owned()),
    };
    let place = directory()?;
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut failed = false;
    for (name, declared) in declared(&place)? {
        let output = std::process::Command::new(&program)
            .args(arguments(&name, &declared, &session))
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            println!(
                "{name}: Job {}",
                String::from_utf8_lossy(&output.stdout).trim()
            );
        } else {
            failed = true;
            eprintln!("{name}: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
    }
    Ok(if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declared_session_service_becomes_a_submission_bound_to_the_session() {
        let declared = Declared {
            run: vec!["/usr/bin/pipewire".to_owned()],
            memory: Some("256M".to_owned()),
            cores: None,
            restart: None,
        };
        assert_eq!(
            arguments("pipewire", &declared, "42"),
            [
                "submit",
                "--bound-to",
                "42",
                "--label",
                "session-service=pipewire",
                "--mem",
                "256M",
                "--",
                "/usr/bin/pipewire"
            ]
        );
    }

    #[test]
    fn a_session_service_that_restarts_is_submitted_with_its_rule() {
        let panel: Declared =
            toml::from_str("run = [\"/usr/bin/panel\"]\nrestart = \"always\"\n").unwrap();
        assert_eq!(
            arguments("panel", &panel, "42"),
            [
                "submit",
                "--bound-to",
                "42",
                "--label",
                "session-service=panel",
                "--restart",
                "always",
                "--",
                "/usr/bin/panel"
            ]
        );
        let place =
            std::env::temp_dir().join(format!("job-session-restart-{}", std::process::id()));
        std::fs::create_dir_all(&place).unwrap();
        std::fs::write(
            place.join("panel.toml"),
            "run = [\"/usr/bin/panel\"]\nrestart = \"sometimes\"\n",
        )
        .unwrap();
        assert!(declared(&place).is_err_and(|error| error.contains("sometimes")));
        std::fs::remove_file(place.join("panel.toml")).unwrap();
        std::fs::remove_dir(&place).unwrap();
    }

    #[test]
    fn declarations_are_read_by_name_and_unknown_keys_refused() {
        let place = std::env::temp_dir().join(format!("job-session-{}", std::process::id()));
        std::fs::create_dir_all(&place).unwrap();
        std::fs::write(
            place.join("pipewire.toml"),
            "run = [\"/usr/bin/pipewire\"]\n",
        )
        .unwrap();
        std::fs::write(place.join("notes.txt"), "ignored").unwrap();
        let found = declared(&place).unwrap();
        assert_eq!(found.keys().collect::<Vec<_>>(), ["pipewire"]);
        std::fs::write(place.join("bad.toml"), "run = [\"/x\"]\nuser = \"root\"\n").unwrap();
        assert!(declared(&place).is_err());
        for name in ["pipewire.toml", "notes.txt", "bad.toml"] {
            std::fs::remove_file(place.join(name)).unwrap();
        }
        std::fs::remove_dir(&place).unwrap();
        assert!(declared(&place).unwrap().is_empty());
    }
}
