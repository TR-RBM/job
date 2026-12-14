use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::call::{Call, Report, View};
use super::messages::with;
use super::{accounts, digest, fresh_credential, message};
use crate::cli2::Answer;

struct Words {
    operands: Vec<String>,
    options: Vec<(String, Option<String>)>,
}

const FLAGS: &[&str] = &["--json", "--external", "--rotate"];

fn split(rest: &[String]) -> Result<Words, String> {
    let mut operands = Vec::new();
    let mut options = Vec::new();
    let mut index = 0;
    while index < rest.len() {
        let word = &rest[index];
        if FLAGS.contains(&word.as_str()) {
            options.push((word.clone(), None));
        } else if let Some((name, value)) = word.split_once('=').filter(|_| word.starts_with("--"))
        {
            options.push((name.to_owned(), Some(value.to_owned())));
        } else if word.starts_with("--") {
            let value = rest
                .get(index + 1)
                .ok_or_else(|| with("{option} needs a value", &[("option", word.clone())]))?;
            options.push((word.clone(), Some(value.clone())));
            index += 1;
        } else {
            operands.push(word.clone());
        }
        index += 1;
    }
    Ok(Words { operands, options })
}

impl Words {
    fn flag(&self, name: &str) -> bool {
        self.options.iter().any(|(option, _)| option == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.options
            .iter()
            .rev()
            .find(|(option, _)| option == name)
            .and_then(|(_, value)| value.as_deref())
    }

    fn list(&self, name: &str) -> Vec<String> {
        self.options
            .iter()
            .filter(|(option, _)| option == name)
            .filter_map(|(_, value)| value.as_deref())
            .flat_map(|value| value.split(','))
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn refuse_unknown(&self, known: &[&str]) -> Result<(), String> {
        match self
            .options
            .iter()
            .find(|(option, _)| option != "--json" && !known.contains(&option.as_str()))
        {
            Some((option, _)) => Err(with(
                "unknown option {option}",
                &[("option", option.clone())],
            )),
            None => Ok(()),
        }
    }

    fn name(&self) -> Result<String, String> {
        self.operands
            .first()
            .cloned()
            .ok_or_else(|| message("name the integration"))
    }
}

pub fn command(rest: &[String]) -> Result<ExitCode, String> {
    crate::commands::check(&["integration"], rest)?;
    let verb = rest.first().map(String::as_str).unwrap_or("list");
    let words = split(rest.get(1..).unwrap_or_default())?;
    let json = words.flag("--json");
    let call = match verb {
        "list" | "ls" => {
            words.refuse_unknown(&[])?;
            Call::List
        }
        "show" => {
            words.refuse_unknown(&[])?;
            Call::Show {
                name: words.name()?,
            }
        }
        "enable" | "disable" | "remove" => {
            words.refuse_unknown(&[])?;
            let name = words.name()?;
            match verb {
                "enable" => Call::Enable { name },
                "disable" => Call::Disable { name },
                _ => Call::Remove { name },
            }
        }
        "create" => return create(&words, json),
        "credential" => return rotate(&words, json),
        "bind" => {
            words.refuse_unknown(&[
                "--scope",
                "--read",
                "--act",
                "--preset",
                "--guard",
                "--timeout",
                "--on-failure",
                "--outstanding",
            ])?;
            let act = words.list("--act");
            let read = words.list("--read");
            let guard = match words.value("--guard") {
                None => false,
                Some("pre-start") => true,
                Some(other) => {
                    return Err(with(
                        "the only guard point is pre-start, not `{point}`",
                        &[("point", other.to_owned())],
                    ));
                }
            };

            Call::Bind {
                name: words.name()?,
                scope: words
                    .value("--scope")
                    .ok_or_else(|| message("bind needs --scope group:PATH, queue:PATH or root"))?
                    .to_owned(),
                read,
                act,
                preset: words.value("--preset").map(str::to_owned),
                guard,
                timeout_ms: words
                    .value("--timeout")
                    .map(crate::units::parse_duration_ms)
                    .transpose()?,
                on_failure: words.value("--on-failure").map(str::to_owned),
                outstanding: words
                    .value("--outstanding")
                    .map(|text| {
                        text.parse::<u32>()
                            .map_err(|_| message("--outstanding lies between 1 and 256"))
                    })
                    .transpose()?,
            }
        }
        "unbind" => {
            words.refuse_unknown(&[])?;
            Call::Unbind {
                name: words.name()?,
                binding: words
                    .operands
                    .get(1)
                    .cloned()
                    .ok_or_else(|| message("name the binding, such as scan/1"))?,
            }
        }
        other => {
            return Err(with(
                "job integration has no command `{verb}`; see job integration --help",
                &[("verb", other.to_owned())],
            ));
        }
    };
    let report = ask(call)?;
    print(&report, json)
}

pub fn override_hold(guard: &str, job: u64, json: bool) -> Result<ExitCode, String> {
    let report = ask(Call::Override {
        guard: guard.to_owned(),
        job,
    })?;
    print(&report, json)
}

fn ask(call: Call) -> Result<Report, String> {
    match crate::cli2::ask(crate::cli2::Call::Integration { call })? {
        Answer::Integration { report } => Ok(report),
        other => Err(format!("unexpected answer {other:?}")),
    }
}

struct Target {
    path: PathBuf,
    owner: Option<(u32, u32)>,
    mode: u32,
}

fn target(words: &Words) -> Result<Target, String> {
    let path =
        PathBuf::from(words.value("--credential-file").ok_or_else(|| {
            message("name the file for the credential with --credential-file PATH")
        })?);
    if !path.is_absolute() {
        return Err(message("--credential-file needs an absolute path"));
    }
    let owner = match words.value("--owner") {
        None => None,
        Some(user) => Some(
            accounts::user_id(user)
                .ok_or_else(|| with("there is no user `{user}`", &[("user", user.to_owned())]))?,
        ),
    };
    let mode = match words.value("--mode") {
        None => 0o400,
        Some(text) => u32::from_str_radix(text, 8)
            .ok()
            .filter(|mode| matches!(*mode, 0o400 | 0o600))
            .ok_or_else(|| {
                message("--mode is 400 or 600: readable by the owner and by nobody else")
            })?,
    };
    Ok(Target { path, owner, mode })
}

fn create(words: &Words, json: bool) -> Result<ExitCode, String> {
    words.refuse_unknown(&[
        "--external",
        "--user",
        "--credential-file",
        "--owner",
        "--mode",
    ])?;
    if !words.flag("--external") {
        return Err(message(
            "this version of job creates external integrations only; give --external",
        ));
    }
    let name = words.name()?;
    super::check_name(&name)?;
    let user = words
        .value("--user")
        .ok_or_else(|| message("name the Unix user the integration runs as with --user USER"))?;
    let (uid, _) = accounts::user_id(user)
        .ok_or_else(|| with("there is no user `{user}`", &[("user", user.to_owned())]))?;
    let target = target(words)?;
    let credential = fresh_credential().map_err(|error| error.to_string())?;
    write_new(&target, &credential)?;
    let call = Call::Create {
        name,
        uid,
        credential_sha256: digest(&credential),
    };
    match ask(call) {
        Ok(report) => print(&report, json),
        Err(error) => {
            let _ = std::fs::remove_file(&target.path);
            Err(error)
        }
    }
}

fn rotate(words: &Words, json: bool) -> Result<ExitCode, String> {
    words.refuse_unknown(&["--rotate", "--credential-file", "--owner", "--mode"])?;
    if !words.flag("--rotate") {
        return Err(message(
            "job integration credential NAME --rotate --credential-file PATH",
        ));
    }
    let name = words.name()?;
    let mut target = target(words)?;
    if target.owner.is_none() {
        use std::os::unix::fs::MetadataExt;
        target.owner = std::fs::symlink_metadata(&target.path)
            .ok()
            .filter(|metadata| metadata.file_type().is_file())
            .map(|metadata| (metadata.uid(), metadata.gid()));
    }
    let credential = fresh_credential().map_err(|error| error.to_string())?;
    let staged = stage(&target, &credential)?;
    match ask(Call::Rotate {
        name,
        credential_sha256: digest(&credential),
    }) {
        Ok(report) => {
            std::fs::rename(&staged, &target.path).map_err(|error| {
                with(
                    "the service holds the new credential, but it could not be put into {path}: {error}; it is in {staged}, move it there",
                    &[
                        ("path", target.path.display().to_string()),
                        ("error", error.to_string()),
                        ("staged", staged.display().to_string()),
                    ],
                )
            })?;
            sync_parent(&target.path);
            print(&report, json)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&staged);
            Err(error)
        }
    }
}

fn write_new(target: &Target, credential: &str) -> Result<(), String> {
    write_file(&target.path, target, credential, true)?;
    sync_parent(&target.path);
    Ok(())
}

fn stage(target: &Target, credential: &str) -> Result<PathBuf, String> {
    let mut staged = target.path.clone().into_os_string();
    staged.push(format!(".new{}", std::process::id()));
    let staged = PathBuf::from(staged);
    write_file(&staged, target, credential, true)?;
    Ok(staged)
}

fn write_file(path: &Path, target: &Target, credential: &str, new: bool) -> Result<(), String> {
    let failed = |error: std::io::Error| {
        with(
            "cannot write the credential file {path}: {error}",
            &[
                ("path", path.display().to_string()),
                ("error", error.to_string()),
            ],
        )
    };
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(new)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(failed)?;
    let mut finish = || -> std::io::Result<()> {
        if let Some((uid, gid)) = target.owner {
            std::os::unix::fs::fchown(&file, Some(uid), Some(gid))?;
        }
        file.set_permissions(std::fs::Permissions::from_mode(target.mode))?;
        file.write_all(credential.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()
    };
    finish().map_err(|error| {
        let _ = std::fs::remove_file(path);
        failed(error)
    })
}

fn sync_parent(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(directory) = std::fs::File::open(parent)
    {
        let _ = directory.sync_all();
    }
}

fn print(report: &Report, json: bool) -> Result<ExitCode, String> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(report).map_err(|error| error.to_string())?
        );
        return Ok(ExitCode::SUCCESS);
    }
    match report {
        Report::Listed { integrations } => {
            if integrations.is_empty() {
                println!("{}", message("no integration is registered"));
            }
            for integration in integrations {
                println!("{}", summary(integration));
            }
        }
        Report::Shown { integration } => show(integration),
        Report::Created { integration } => {
            println!(
                "{}",
                with(
                    "created integration {name}",
                    &[("name", integration.name.clone())]
                )
            );
            show(integration);
        }
        Report::Rotated { integration } => println!(
            "{}",
            with(
                "the credential of {name} was replaced; the old one no longer admits it (digest {digest}…)",
                &[
                    ("name", integration.name.clone()),
                    ("digest", integration.credential_sha256_prefix.clone()),
                ],
            )
        ),
        Report::Changed {
            integration,
            changed,
        } => println!(
            "{}",
            with(
                match (integration.enabled, changed) {
                    (true, true) => "integration {name} enabled",
                    (false, true) => "integration {name} disabled",
                    (true, false) => "integration {name} was enabled already",
                    (false, false) => "integration {name} was disabled already",
                },
                &[("name", integration.name.clone())],
            )
        ),
        Report::Removed { name } => {
            println!(
                "{}",
                with("integration {name} removed", &[("name", name.clone())])
            )
        }
        Report::Bound {
            binding,
            integration,
        } => {
            println!(
                "{}",
                with("bound {binding}", &[("binding", binding.clone())])
            );
            show(integration);
        }
        Report::Overridden { job, binding } => println!(
            "{}",
            with(
                "the hold of guard {binding} on Job {job} is overridden; the guard's later answers to it are stale",
                &[("binding", binding.clone()), ("job", job.to_string())],
            )
        ),
        Report::Unbound { binding, .. } => {
            println!(
                "{}",
                with("unbound {binding}", &[("binding", binding.clone())])
            )
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn host_lines(integrations: &[View]) -> Vec<String> {
    if integrations.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![with(
        "integrations: {registered} registered, {connected} connected",
        &[
            ("registered", integrations.len().to_string()),
            (
                "connected",
                integrations
                    .iter()
                    .filter(|integration| integration.connected)
                    .count()
                    .to_string(),
            ),
        ],
    )];
    for integration in integrations {
        lines.push(format!(
            "  {}",
            with(
                "{name}  {kind}  user {user}  {state}  {bindings} bindings",
                &[
                    ("name", integration.name.clone()),
                    ("kind", integration.kind.clone()),
                    ("user", user(integration)),
                    (
                        "state",
                        message(if !integration.enabled {
                            "disabled"
                        } else if integration.connected {
                            "connected"
                        } else {
                            "not connected"
                        }),
                    ),
                    ("bindings", integration.bindings.len().to_string()),
                ],
            )
        ));
    }
    lines
}

fn user(integration: &View) -> String {
    integration
        .user
        .clone()
        .unwrap_or_else(|| integration.uid.to_string())
}

fn summary(integration: &View) -> String {
    with(
        "{name}  {kind}  user {user}  {state}  {bindings} bindings",
        &[
            ("name", integration.name.clone()),
            ("kind", integration.kind.clone()),
            ("user", user(integration)),
            (
                "state",
                message(if integration.enabled {
                    "enabled"
                } else {
                    "disabled"
                }),
            ),
            ("bindings", integration.bindings.len().to_string()),
        ],
    )
}

fn show(integration: &View) {
    println!("{}", summary(integration));
    println!(
        "  {}",
        with(
            "credential digest {digest}…, set {age} ago",
            &[
                ("digest", integration.credential_sha256_prefix.clone()),
                (
                    "age",
                    crate::units::format_duration_ms(
                        crate::shim::now_ms().saturating_sub(integration.credential_set_ms),
                    ),
                ),
            ],
        )
    );
    if !integration.bounded_by_identity {
        println!(
            "  {}",
            message(
                "not bounded by identity: it runs as the service's user or may use the main socket, so its bindings guard against mistakes and restrict nothing"
            )
        );
    }
    for binding in &integration.bindings {
        println!(
            "  {}  {} {}  {}",
            binding.id,
            binding.scope_kind,
            if binding.scope_path.is_empty() {
                "/"
            } else {
                &binding.scope_path
            },
            binding.rights.join(",")
        );
        if let Some(guard) = &binding.guard {
            println!(
                "    {}",
                with(
                    "guard before start: timeout {timeout}, on failure {rule}, at most {outstanding} unanswered",
                    &[
                        (
                            "timeout",
                            crate::units::format_duration_ms(guard.timeout_ms)
                        ),
                        ("rule", guard.on_failure.name().to_owned()),
                        ("outstanding", guard.outstanding.to_string()),
                    ],
                )
            );
        }
    }
}
