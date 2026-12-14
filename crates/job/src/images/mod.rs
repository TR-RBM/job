use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

pub mod build;
pub mod run;
pub mod trust;
pub mod verity;

const PREFIX: &str = "sha256:";
const SHORTEST_PREFIX: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub digest: String,
    pub class: String,
    pub source: String,
    pub size: u64,
    pub created_ms: u64,
    pub kernel_verity: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<String>,
}

pub struct Images {
    pub(crate) root: PathBuf,
}

pub fn mkfs_usable() -> Result<(), String> {
    let output = std::process::Command::new("mkfs.erofs")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("mkfs.erofs: {error}; erofs-utils must be installed"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text.split_whitespace().last().unwrap_or_default();
    let mut numbers = version
        .split(|c: char| !c.is_ascii_digit())
        .map(|part| part.parse::<u32>().ok());
    match (numbers.next().flatten(), numbers.next().flatten()) {
        (Some(major), Some(minor)) if (major, minor) < (1, 8) => Err(format!(
            "mkfs.erofs {version} is too old; job needs erofs-utils 1.8 or later"
        )),
        _ => Ok(()),
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn bare(digest: &str) -> &str {
    digest.strip_prefix(PREFIX).unwrap_or(digest)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

impl Images {
    pub fn open(state: &Path) -> std::io::Result<Images> {
        let root = state.join("images");
        for place in [root.clone(), root.join("names"), root.join("staging")] {
            std::fs::create_dir_all(&place)?;
        }
        Ok(Images { root })
    }

    pub(crate) fn locked(&self) -> std::io::Result<std::fs::File> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("lock"))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(file)
    }

    pub(crate) fn file(&self, hex: &str) -> PathBuf {
        self.root.join(format!("{hex}.erofs"))
    }

    fn record(&self, hex: &str) -> PathBuf {
        self.root.join(format!("{hex}.json"))
    }

    pub fn all(&self) -> Vec<Image> {
        let mut found: Vec<Image> = std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .filter_map(|entry| std::fs::read(entry.path()).ok())
            .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
            .collect();
        found.sort_by_key(|image: &Image| image.created_ms);
        found
    }

    pub fn names(&self) -> Vec<(String, String)> {
        listed(&self.root)
    }

    pub fn resolve(&self, reference: &str) -> Result<Image, String> {
        let hex = if valid_name(reference)
            && let Some((_, hex)) = self.names().into_iter().find(|(name, _)| name == reference)
        {
            hex
        } else {
            let wanted = bare(reference);
            if wanted.len() < SHORTEST_PREFIX || !wanted.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!(
                    "there is no image named {reference}; name one or give at least {SHORTEST_PREFIX} hex digits of its digest"
                ));
            }
            let matching: Vec<Image> = self
                .all()
                .into_iter()
                .filter(|image| bare(&image.digest).starts_with(wanted))
                .collect();
            match matching.as_slice() {
                [one] => bare(&one.digest).to_owned(),
                [] => return Err(format!("there is no image {reference}")),
                _ => {
                    return Err(format!(
                        "{reference} names more than one image; give more digits"
                    ));
                }
            }
        };
        let bytes =
            std::fs::read(self.record(&hex)).map_err(|error| format!("image {hex}: {error}"))?;
        serde_json::from_slice(&bytes).map_err(|error| format!("image {hex}: {error}"))
    }

    pub fn import_erofs(
        &self,
        file: &Path,
        name: Option<&str>,
        kernel: bool,
    ) -> Result<Image, String> {
        if name.is_some_and(|name| !valid_name(name)) {
            return Err("an image name is 1 to 64 letters, digits, dots, dashes or underscores, not starting with a dot".to_owned());
        }
        let _lock = self.locked().map_err(|error| error.to_string())?;
        let staging = self.staging();
        let copied = std::fs::copy(file, &staging)
            .map(|_| ())
            .map_err(|error| format!("{}: {error}", file.display()));
        self.keep(
            copied,
            &staging,
            Origin {
                class: "imported",
                source: file.display().to_string(),
                parent: None,
            },
            name,
            kernel,
        )
    }

    fn build(source: &Path, into: &Path) -> Result<(), String> {
        mkfs_usable()?;
        let mut command = std::process::Command::new("mkfs.erofs");
        command.args(["--quiet", "-T0", "--mkfs-time", "-Uclear"]);
        let text = source.to_string_lossy();
        if source.is_dir() {
            command.arg("--all-root");
        } else {
            command.arg("--tar=f");
            if text.ends_with(".gz") || text.ends_with(".tgz") {
                command.arg("--ungzip");
            } else if text.ends_with(".xz") || text.ends_with(".txz") {
                command.arg("--unxz");
            }
        }
        command.arg(into).arg(source);
        let output = command
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| format!("mkfs.erofs: {error}; erofs-utils must be installed"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "mkfs.erofs failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }

    pub fn import(&self, source: &Path, name: Option<&str>, kernel: bool) -> Result<Image, String> {
        if name.is_some_and(|name| !valid_name(name)) {
            return Err("an image name is 1 to 64 letters, digits, dots, dashes or underscores, not starting with a dot".to_owned());
        }
        let source = std::fs::canonicalize(source)
            .map_err(|error| format!("{}: {error}", source.display()))?;
        let _lock = self.locked().map_err(|error| error.to_string())?;
        let staging = self.staging();
        let built = Images::build(&source, &staging);
        self.keep(
            built,
            &staging,
            Origin {
                class: "imported",
                source: source.display().to_string(),
                parent: None,
            },
            name,
            kernel,
        )
    }

    fn staging(&self) -> PathBuf {
        let staging = self
            .root
            .join("staging")
            .join(format!("{}.erofs", std::process::id()));
        let _ = std::fs::remove_file(&staging);
        staging
    }

    pub fn packaged(&self, packages: &[String]) -> Result<Image, String> {
        let _lock = self.locked().map_err(|error| error.to_string())?;
        let staging = self.staging();
        let work = self
            .root
            .join("staging")
            .join(format!("packages-{}", std::process::id()));
        let built = build::packages(&work, packages, &staging);
        let image = self.keep(
            built,
            &staging,
            Origin {
                class: "built",
                source: format!("packages {}", packages.join(" ")),
                parent: None,
            },
            None,
            false,
        );
        build::removed(&work);
        image
    }

    fn keep(
        &self,
        built: Result<(), String>,
        staging: &Path,
        origin: Origin,
        name: Option<&str>,
        kernel: bool,
    ) -> Result<Image, String> {
        let built = built.and_then(|()| {
            verity::digest_of(staging).map_err(|error| format!("{}: {error}", staging.display()))
        });
        let hex = match built {
            Ok(hex) => hex,
            Err(message) => {
                let _ = std::fs::remove_file(staging);
                return Err(message);
            }
        };
        let target = self.file(&hex);
        if target.exists() {
            let _ = std::fs::remove_file(staging);
        } else {
            std::fs::rename(staging, &target).map_err(|error| error.to_string())?;
        }
        let kernel_verity = match verity::measure(&target) {
            Ok(Some(measured)) => Some(measured),
            Ok(None) if kernel => {
                verity::enable(&target).map_err(|error| {
                    format!(
                        "fs-verity could not be enabled on {}: {error}; import without --kernel-verity, or keep the state on a file system with fs-verity",
                        target.display()
                    )
                })?;
                verity::measure(&target).map_err(|error| error.to_string())?
            }
            Ok(None) => None,
            Err(error) => return Err(format!("{}: {error}", target.display())),
        };
        if let Some(measured) = &kernel_verity
            && *measured != hex
        {
            return Err(format!(
                "the kernel measured {PREFIX}{measured} for {}, computed was {PREFIX}{hex}",
                target.display()
            ));
        }
        let image = match self.resolve(&hex) {
            Ok(known) => known,
            Err(_) => {
                let size = std::fs::metadata(&target).map_or(0, |found| found.len());
                let image = Image {
                    digest: format!("{PREFIX}{hex}"),
                    class: origin.class.to_owned(),
                    source: origin.source,
                    size,
                    created_ms: now_ms(),
                    kernel_verity: kernel_verity.is_some(),
                    parent: origin.parent,
                    signatures: Vec::new(),
                };
                self.write_atomically(
                    &self.record(&hex),
                    &serde_json::to_vec_pretty(&image).map_err(|error| error.to_string())?,
                )?;
                image
            }
        };
        if let Some(name) = name {
            self.write_atomically(&self.root.join("names").join(name), hex.as_bytes())?;
        }
        Ok(image)
    }

    pub fn commit(
        &self,
        job: &crate::model::Job,
        job_dir: &Path,
        name: Option<&str>,
        kernel: bool,
    ) -> Result<Image, String> {
        if name.is_some_and(|name| !valid_name(name)) {
            return Err("an image name is 1 to 64 letters, digits, dots, dashes or underscores, not starting with a dot".to_owned());
        }
        let Some(parent) = job.spec.declared.image.as_deref() else {
            return Err(format!("Job {} did not run in an image", job.id));
        };
        if !job.state.terminal() {
            return Err(format!(
                "Job {} has not ended; an image is made from the layer of an ended Job",
                job.id
            ));
        }
        let layer = job_dir.join("image");
        if !layer.join("upper").is_dir() {
            return Err(format!("Job {} left no layer of its own", job.id));
        }
        let lower = if unsafe { libc::geteuid() } == 0 {
            let image = self.resolve(parent)?;
            self.verify(&image)?;
            self.file(bare(parent))
        } else {
            run::tree(self, bare(parent))?
        };
        let _lock = self.locked().map_err(|error| error.to_string())?;
        let staging = self.staging();
        let built = run::merged(&lower, &layer, &staging);
        self.keep(
            built,
            &staging,
            Origin {
                class: "derived",
                source: format!("Job {}", job.id),
                parent: Some(parent.to_owned()),
            },
            name,
            kernel,
        )
    }

    fn write_atomically(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
        let staging = self
            .root
            .join("staging")
            .join(format!("{}.part", std::process::id()));
        let mut file = std::fs::File::create(&staging).map_err(|error| error.to_string())?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| error.to_string())?;
        std::fs::rename(&staging, path).map_err(|error| error.to_string())
    }

    pub fn name(&self, name: &str, digest: &str) -> Result<(), String> {
        if !valid_name(name) {
            return Err("an image name is 1 to 64 letters, digits, dots, dashes or underscores, not starting with a dot".to_owned());
        }
        let image = self.resolve(digest)?;
        self.write_atomically(
            &self.root.join("names").join(name),
            bare(&image.digest).as_bytes(),
        )
    }

    pub fn signed(&self, reference: &str, signature: &str) -> Result<Image, String> {
        if signature.is_empty()
            || signature.len() > 256
            || !signature.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("a signature is the hex of a DER ECDSA signature".to_owned());
        }
        let _lock = self.locked().map_err(|error| error.to_string())?;
        let mut image = self.resolve(reference)?;
        if !image.signatures.iter().any(|known| known == signature) {
            image.signatures.push(signature.to_owned());
        }
        self.write_atomically(
            &self.record(bare(&image.digest)),
            &serde_json::to_vec_pretty(&image).map_err(|error| error.to_string())?,
        )?;
        Ok(image)
    }

    pub fn remove(&self, reference: &str) -> Result<Image, String> {
        let _lock = self.locked().map_err(|error| error.to_string())?;
        let image = self.resolve(reference)?;
        let hex = bare(&image.digest).to_owned();
        for (name, named) in self.names() {
            if named == hex {
                let _ = std::fs::remove_file(self.root.join("names").join(name));
            }
        }
        std::fs::remove_file(self.record(&hex)).map_err(|error| error.to_string())?;
        let _ = std::fs::remove_file(self.file(&hex));
        Ok(image)
    }

    pub fn verify(&self, image: &Image) -> Result<(), String> {
        let hex = bare(&image.digest);
        let path = self.file(hex);
        let found = match verity::measure(&path).map_err(|error| error.to_string())? {
            Some(measured) => measured,
            None => verity::digest_of(&path).map_err(|error| error.to_string())?,
        };
        if found == hex {
            Ok(())
        } else {
            Err(format!(
                "image {PREFIX}{hex} was changed: its file now has {PREFIX}{found}"
            ))
        }
    }
}

struct Origin {
    class: &'static str,
    source: String,
    parent: Option<String>,
}

fn names_of(images: &Images, digest: &str) -> Vec<String> {
    images
        .names()
        .into_iter()
        .filter(|(_, hex)| hex == bare(digest))
        .map(|(name, _)| name)
        .collect()
}

fn described(images: &Images, image: &Image) -> String {
    let names = names_of(images, &image.digest);
    format!(
        "{}  {}  {} bytes  {}  kernel verity {}",
        image.digest,
        if names.is_empty() {
            "-".to_owned()
        } else {
            names.join(",")
        },
        image.size,
        image.class,
        if image.kernel_verity { "yes" } else { "no" }
    )
}

pub fn digest_for(reference: &str) -> Result<String, String> {
    if crate::paths::mode(&crate::paths::process) == crate::paths::Mode::System {
        return system(vec!["resolve".to_owned(), reference.to_owned()]);
    }
    let images =
        Images::open(&crate::store::Store::default_root()).map_err(|error| error.to_string())?;
    images.resolve(reference).map(|image| image.digest)
}

pub fn refusal(declared: &crate::model::Declared) -> Option<&'static str> {
    if declared.run_as.is_some() {
        return Some("--image is not offered yet together with --as");
    }
    if declared.isolation.active() {
        return Some(
            "--image is not offered yet together with --namespaces, --root or --private-tmp",
        );
    }
    if declared.console.is_some() || declared.identity.is_some() {
        return Some("--image is not offered yet for services and sessions");
    }
    if declared.on.is_some() {
        return Some("--image is not offered yet for a Job on another host");
    }
    if declared
        .net
        .as_ref()
        .is_some_and(|net| *net != crate::model::Net::Host)
        || declared.bandwidth.is_some()
    {
        return Some(
            "--image is not offered yet together with a network of the Job's own or a bandwidth limit",
        );
    }
    if declared.confine {
        return Some("--image is not offered yet together with --confine or --allow-write");
    }
    None
}

pub fn views_refusal(declared: &crate::model::Declared) -> Option<&'static str> {
    (!declared.views.is_empty() && declared.image.is_none())
        .then_some("--fs shows a host path inside an image and needs --image")
}

pub fn answer(images: &Images, words: &[&str], admin: bool) -> Result<String, String> {
    let mut words: Vec<&str> = words.to_vec();
    let kernel = matches!(words.first(), Some(&"import" | &"import-file" | &"commit"))
        && words.contains(&"--kernel-verity");
    words.retain(|word| *word != "--kernel-verity" || !kernel);
    let changing = matches!(
        words.first(),
        Some(
            &"import" | &"import-file" | &"commit" | &"commit-in" | &"remove" | &"attach-signature"
        )
    );
    if changing && !admin {
        return Err(
            "only root and the members of wheel import, commit or remove images of the system service"
                .to_owned(),
        );
    }
    let named = words
        .iter()
        .position(|word| *word == "--name")
        .and_then(|at| words.get(at + 1))
        .copied();
    Ok(match words.as_slice() {
        ["import", source] => described(images, &images.import(Path::new(source), None, kernel)?),
        ["import", source, "--name", name] | ["import", "--name", name, source] => described(
            images,
            &images.import(Path::new(source), Some(name), kernel)?,
        ),
        ["import-file", file] | ["import-file", file, "--name", _] => described(
            images,
            &images.import_erofs(Path::new(file), named, kernel)?,
        ),
        ["list"] => images
            .all()
            .iter()
            .map(|image| described(images, image))
            .collect::<Vec<_>>()
            .join("\n"),
        ["resolve", reference] => images.resolve(reference)?.digest,
        ["attach-signature", reference, signature] => {
            let image = images.signed(reference, signature)?;
            format!(
                "{} now carries {} signatures",
                image.digest,
                image.signatures.len()
            )
        }
        ["show", reference] => {
            let image = images.resolve(reference)?;
            images.verify(&image)?;
            format!(
                "{}\nsource {}\ncontents match the digest",
                described(images, &image),
                image.source
            )
        }
        ["commit-in", state, id] | ["commit-in", state, id, _] => {
            let id: u64 = id
                .parse()
                .map_err(|_| format!("{id} is not the number of a Job"))?;
            let store = crate::store::Store {
                root: PathBuf::from(state),
            };
            let job = store
                .load_job(id)
                .ok_or_else(|| format!("there is no Job {id}"))?;
            described(
                images,
                &images.commit(&job, &store.supervised(id), words.get(3).copied(), false)?,
            )
        }
        ["commit", id] | ["commit", id, "--name", _] | ["commit", "--name", _, id] => {
            let id: u64 = id
                .parse()
                .map_err(|_| format!("{id} is not the number of a Job"))?;
            let store = crate::store::Store::open(crate::store::Store::default_root())
                .map_err(|error| error.to_string())?;
            let job = store
                .load_job(id)
                .ok_or_else(|| format!("there is no Job {id}"))?;
            described(
                images,
                &images.commit(&job, &store.supervised(id), named, kernel)?,
            )
        }
        ["remove", reference] => format!("removed {}", images.remove(reference)?.digest),
        _ => {
            return Err(
                "usage: job image import SOURCE [--name NAME] [--kernel-verity] | commit JOB [--name NAME] [--kernel-verity] | list | show IMAGE | remove IMAGE"
                    .to_owned(),
            );
        }
    })
}

fn system(words: Vec<String>) -> Result<String, String> {
    match crate::call(crate::model::Request::Image { words })? {
        crate::model::Response::Done { line } => Ok(line),
        crate::model::Response::Error { message } => Err(message),
        other => Err(format!("unexpected answer {other:?}")),
    }
}

fn signature_words(
    rest: &[String],
    resolve: impl Fn(&str) -> Result<String, String>,
) -> Result<Option<Vec<String>>, String> {
    let [verb, reference, flag, key] = rest else {
        return Ok(None);
    };
    if verb != "sign" {
        return Ok(None);
    }
    if flag != "--key" {
        return Err("usage: job image sign IMAGE --key FILE".to_owned());
    }
    let digest = resolve(reference)?;
    let signature = trust::sign(&digest, &trust::key_file(Path::new(key))?)?;
    Ok(Some(vec!["attach-signature".to_owned(), digest, signature]))
}

pub fn command(rest: &[String]) -> Result<ExitCode, String> {
    if rest.first().is_some_and(|word| word == "build") {
        return build::command(&rest[1..]);
    }
    if let [verb, state, ..] = rest
        && verb == "commit-in"
    {
        if unsafe { libc::geteuid() } != 0 {
            return Err("commit-in is run by the system service as root".to_owned());
        }
        let images = Images::open(Path::new(state)).map_err(|error| error.to_string())?;
        let words: Vec<&str> = rest.iter().map(String::as_str).collect();
        println!("{}", answer(&images, &words, true)?);
        return Ok(ExitCode::SUCCESS);
    }
    let text = if crate::paths::mode(&crate::paths::process) == crate::paths::Mode::System {
        if let Some(words) = signature_words(rest, |reference| {
            system(vec!["resolve".to_owned(), reference.to_owned()])
        })? {
            return system(words).map(|text| {
                println!("{text}");
                ExitCode::SUCCESS
            });
        }
        match rest {
            [verb, source, tail @ ..]
                if verb == "import" && Path::new(source).is_dir()
                    || verb == "import"
                        && !source.ends_with(".erofs")
                        && !source.starts_with("--") =>
            {
                let built =
                    std::env::temp_dir().join(format!("job-image-{}.erofs", std::process::id()));
                Images::build(Path::new(source), &built)?;
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&built, std::fs::Permissions::from_mode(0o644));
                let mut words = vec!["import-file".to_owned(), built.display().to_string()];
                words.extend(tail.iter().cloned());
                let answered = system(words);
                let _ = std::fs::remove_file(&built);
                answered?
            }
            [verb, file, tail @ ..] if verb == "import" => {
                let mut words = vec![
                    "import-file".to_owned(),
                    crate::absolute(file)?.display().to_string(),
                ];
                words.extend(tail.iter().cloned());
                system(words)?
            }
            _ => system(rest.to_vec())?,
        }
    } else {
        let images = Images::open(&crate::store::Store::default_root())
            .map_err(|error| error.to_string())?;
        let signing = signature_words(rest, |reference| {
            images.resolve(reference).map(|image| image.digest)
        })?;
        let words: Vec<String> = signing.unwrap_or_else(|| rest.to_vec());
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        answer(&images, &words, true)?
    };
    if !text.is_empty() {
        println!("{text}");
    }
    Ok(ExitCode::SUCCESS)
}

fn listed(root: &Path) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = std::fs::read_dir(root.join("names"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let hex = std::fs::read_to_string(entry.path()).ok()?;
            Some((name, hex.trim().to_owned()))
        })
        .collect();
    found.sort();
    found
}

pub fn named(state: &Path) -> Vec<(String, String)> {
    listed(&state.join("images"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_short_plain_words() {
        assert!(valid_name("artix-base"));
        assert!(valid_name("node_22.1"));
        assert!(!valid_name(".hidden"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name(""));
        assert!(!valid_name(&"x".repeat(65)));
    }

    #[test]
    fn a_digest_is_written_with_its_algorithm_and_found_without_it() {
        assert_eq!(bare("sha256:abc"), "abc");
        assert_eq!(bare("abc"), "abc");
    }
}
