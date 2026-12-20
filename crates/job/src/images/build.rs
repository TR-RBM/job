use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub from: String,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub fetch: Vec<Fetch>,
    #[serde(default)]
    pub run: Vec<String>,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fetch {
    pub url: String,
    pub sha256: String,
    pub to: String,
}

pub fn parse(text: &str) -> Result<Recipe, String> {
    let recipe: Recipe = toml::from_str(text).map_err(|error| error.message().to_owned())?;
    for fetch in &recipe.fetch {
        if fetch.sha256.len() != 64 || !fetch.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!(
                "fetch {}: sha256 is the 64 hex digits of the file; a fetch without it is refused",
                fetch.url
            ));
        }
        if !fetch.to.starts_with('/') || fetch.to.contains("..") {
            return Err(format!(
                "fetch {}: to is an absolute path in the image",
                fetch.url
            ));
        }
    }
    if (recipe.from == PACKAGES) != !recipe.packages.is_empty() {
        return Err(format!(
            "packages are given exactly when from = \"{PACKAGES}\": the first image of a recipe is made from them"
        ));
    }
    if recipe.packages.iter().any(|name| {
        name.is_empty()
            || name.starts_with('-')
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"@._+-".contains(&byte))
    }) {
        return Err("a package is a name of the package database".to_owned());
    }
    if recipe.run.is_empty() && recipe.fetch.is_empty() && recipe.packages.is_empty() {
        return Err("the recipe has no step: give packages, fetch or run".to_owned());
    }
    Ok(recipe)
}

pub const PACKAGES: &str = "packages";

fn in_namespace(
    namespace: std::os::fd::RawFd,
    program: &str,
    arguments: &[String],
) -> Result<(), String> {
    let mut command = std::process::Command::new(program);
    command
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    // SAFETY: enter makes system calls only, which allocate nothing and take no lock.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, move || {
            crate::isolation::subordinate::enter(namespace)
        });
    }
    let output = command
        .output()
        .map_err(|error| format!("{program}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .filter(|line| line.contains("error"))
            .collect::<Vec<_>>()
            .join("; ")
    ))
}

pub fn packages(work: &Path, packages: &[String], into: &Path) -> Result<(), String> {
    let root = work.join("root");
    let cache = work.join("cache");
    for place in [root.join("var/lib/pacman"), cache.clone()] {
        std::fs::create_dir_all(&place).map_err(|error| format!("{}: {error}", place.display()))?;
    }
    let configuration = std::fs::read_to_string("/etc/pacman.conf")
        .map_err(|error| format!("/etc/pacman.conf: {error}"))?
        .lines()
        .filter(|line| !line.trim_start().starts_with("DownloadUser"))
        .collect::<Vec<_>>()
        .join("\n");
    let conf = work.join("pacman.conf");
    std::fs::write(&conf, configuration + "\n").map_err(|error| error.to_string())?;
    let holder = crate::isolation::subordinate::image_holder()?;
    let namespace = holder.namespace();
    let text = |path: &Path| path.display().to_string();
    let mut arguments = vec![
        "--config".to_owned(),
        text(&conf),
        "--disable-sandbox".to_owned(),
        "--root".to_owned(),
        text(&root),
        "--dbpath".to_owned(),
        text(&root.join("var/lib/pacman")),
        "--cachedir".to_owned(),
        text(&cache),
        "--noconfirm".to_owned(),
        "--noprogressbar".to_owned(),
        "-Sy".to_owned(),
    ];
    arguments.extend(packages.iter().cloned());
    in_namespace(namespace, "pacman", &arguments)?;
    super::mkfs_usable()?;
    in_namespace(
        namespace,
        "mkfs.erofs",
        &[
            "--quiet".to_owned(),
            "-T0".to_owned(),
            "--mkfs-time".to_owned(),
            "-Uclear".to_owned(),
            text(into),
            text(&root),
        ],
    )
}

pub fn removed(work: &Path) {
    let Ok(holder) = crate::isolation::subordinate::image_holder() else {
        return;
    };
    let namespace = holder.namespace();
    // SAFETY: glibc keeps its allocator usable in a forked child, and remove_dir_all takes no lock of its own that another thread could hold at the fork.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        let gone = crate::isolation::subordinate::enter(namespace).is_ok()
            && std::fs::remove_dir_all(work).is_ok();
        job_sys::process::exit_now(i32::from(!gone));
    }
    if pid > 0 {
        let _ = job_sys::process::wait(pid, 0);
    }
}

pub fn step_key(base: &str, step: &str) -> String {
    let digest = Sha256::new()
        .chain_update(b"job image step v1\0")
        .chain_update(base.as_bytes())
        .chain_update(b"\0")
        .chain_update(step.as_bytes())
        .finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn cache_file(state: &Path) -> PathBuf {
    state.join("images").join("steps.json")
}

fn cache(state: &Path) -> BTreeMap<String, String> {
    std::fs::read(cache_file(state))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn remember(state: &Path, key: &str, digest: &str) {
    let mut known = cache(state);
    known.insert(key.to_owned(), digest.to_owned());
    if let Ok(bytes) = serde_json::to_vec_pretty(&known) {
        let staging = cache_file(state).with_extension("part");
        if std::fs::write(&staging, bytes).is_ok() {
            let _ = std::fs::rename(&staging, cache_file(state));
        }
    }
}

fn job(words: &[&str]) -> Result<String, String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let output = std::process::Command::new(program)
        .args(words)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(format!(
            "job {}: {}",
            words.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn sha256_of(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn stepped(base: &str, image_words: &[&str], fs: Option<&str>) -> Result<String, String> {
    let mut words = vec!["submit", "--image", base];
    if let Some(view) = fs {
        words.extend(["--fs", view]);
    }
    words.push("--");
    words.extend_from_slice(image_words);
    let id = job(&words)?;
    let waited = job(&["wait", &id]);
    if let Err(message) = waited {
        let log = job(&["log", &id, "tail", "20"]).unwrap_or_default();
        return Err(format!("{message}\n{log}"));
    }
    let committed = job(&["image", "commit", &id])?;
    committed
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or_else(|| "job image commit gave no digest".to_owned())
}

pub fn command(rest: &[String]) -> Result<ExitCode, String> {
    if crate::paths::mode(&crate::paths::process) == crate::paths::Mode::System {
        return Err("job image build is offered for your own service only".to_owned());
    }
    let (file, name) = match rest {
        [flag, file] if flag == "-f" => (file, None),
        [flag, file, named, name] if flag == "-f" && named == "--name" => (file, Some(name)),
        _ => return Err("usage: job image build -f RECIPE.toml [--name NAME]".to_owned()),
    };
    let text = std::fs::read_to_string(file).map_err(|error| format!("{file}: {error}"))?;
    let recipe = parse(&text).map_err(|message| format!("{file}: {message}"))?;
    let state = crate::store::Store::default_root();
    let mut current = if recipe.from == PACKAGES {
        let images = super::Images::open(&state).map_err(|error| error.to_string())?;
        let image = images.packaged(&recipe.packages)?;
        println!("packages {}: {}", recipe.packages.join(" "), image.digest);
        image.digest
    } else {
        super::digest_for(&recipe.from)?
    };
    let scratch = std::env::temp_dir().join(format!("job-image-build-{}", std::process::id()));
    for fetch in &recipe.fetch {
        let key = step_key(
            &current,
            &format!("fetch {} {} {}", fetch.url, fetch.sha256, fetch.to),
        );
        if let Some(known) = cache(&state).get(&key) {
            println!("fetch {}: cached, {known}", fetch.url);
            current = known.clone();
            continue;
        }
        std::fs::create_dir_all(&scratch).map_err(|error| error.to_string())?;
        let target = scratch.join("fetched");
        let id = job(&[
            "submit",
            "--",
            "curl",
            "-fsSL",
            "-o",
            target.to_str().unwrap_or_default(),
            &fetch.url,
        ])?;
        job(&["wait", &id])?;
        let found = sha256_of(&target)?;
        if !found.eq_ignore_ascii_case(&fetch.sha256) {
            let _ = std::fs::remove_file(&target);
            return Err(format!(
                "fetch {}: the file has sha256 {found}, the recipe says {}",
                fetch.url, fetch.sha256
            ));
        }
        let view = format!("{}:/job-fetch:ro", scratch.display());
        let copy = format!(
            "mkdir -p \"$(dirname '{0}')\" && cp /job-fetch/fetched '{0}'",
            fetch.to
        );
        current = stepped(&current, &["/bin/sh", "-c", &copy], Some(&view))?;
        let _ = std::fs::remove_file(&target);
        remember(&state, &key, &current);
        println!("fetch {}: {current}", fetch.url);
    }
    let _ = std::fs::remove_dir(&scratch);
    for line in &recipe.run {
        let key = step_key(&current, &format!("run {line}"));
        if let Some(known) = cache(&state).get(&key) {
            println!("run {line}: cached, {known}");
            current = known.clone();
            continue;
        }
        current = stepped(&current, &["/bin/sh", "-c", line], None)?;
        remember(&state, &key, &current);
        println!("run {line}: {current}");
    }
    if let Some(name) = name {
        let images = super::Images::open(&state).map_err(|error| error.to_string())?;
        images.name(name, &current)?;
    }
    println!("built {current}");
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fetch_needs_its_digest_and_a_place_in_the_image() {
        assert!(parse("from = \"base\"\nrun = [\"true\"]\n").is_ok());
        assert!(parse("from = \"base\"\n").is_err());
        assert!(
            parse(
                "from = \"base\"\n[[fetch]]\nurl = \"https://x/y\"\nsha256 = \"\"\nto = \"/y\"\n"
            )
            .is_err()
        );
        assert!(
            parse(&format!(
                "from = \"base\"\n[[fetch]]\nurl = \"https://x/y\"\nsha256 = \"{}\"\nto = \"y\"\n",
                "a".repeat(64)
            ))
            .is_err()
        );
        assert!(parse("from = \"base\"\nrun = [\"true\"]\npackages = [\"x\"]\n").is_err());
    }

    #[test]
    fn packages_come_exactly_with_from_packages() {
        assert!(parse("from = \"packages\"\npackages = [\"bash\"]\n").is_ok());
        assert!(parse("from = \"packages\"\nrun = [\"true\"]\n").is_err());
        assert!(parse("from = \"base\"\npackages = [\"bash\"]\n").is_err());
        assert!(parse("from = \"packages\"\npackages = [\"--root\"]\n").is_err());
    }

    #[test]
    fn a_step_is_cached_by_its_base_and_its_words() {
        assert_eq!(step_key("sha256:a", "run x"), step_key("sha256:a", "run x"));
        assert_ne!(step_key("sha256:a", "run x"), step_key("sha256:b", "run x"));
        assert_ne!(step_key("sha256:a", "run x"), step_key("sha256:a", "run y"));
    }
}
