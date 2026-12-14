use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value, json};

use super::Shared;
use crate::clientif::scoped::{self, Grant};
use crate::integrations::{Right, message, messages::with};

const MOST_LISTED: u64 = 10_000;
const LISTED_UNLESS_GIVEN: u64 = 1_000;
const MOST_DEPTH: u64 = 16;
const MOST_LISTING_BYTES: usize = 8 << 20;
const DEFAULT_SEARCH: &str = "/bin:/usr/bin";

struct Target {
    id: u64,
    owner: Option<u32>,
    cwd: PathBuf,
    argv: Vec<String>,
}

fn target(
    shared: &Shared,
    args: &Map<String, Value>,
    grants: &[Grant],
    op: &str,
) -> Result<Option<Target>, String> {
    let id = crate::clientif::args::needed(args, op, "job")?;
    let (queue, owner, cwd, argv, remote) = {
        let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let Some(job) = daemon.jobs.get(&id) else {
            return Ok(None);
        };
        (
            job.queue_id,
            job.owner,
            job.spec.cwd.clone(),
            job.spec.argv.clone(),
            job.spec.declared.on.is_some(),
        )
    };
    let rights = scoped::rights_for(shared, queue, grants);
    if !rights.contains(&Right::ReadLifecycle) {
        return Ok(None);
    }
    if !rights.contains(&Right::ReadFiles) {
        return Err(message(
            "reading the files of a Job needs the right read:files",
        ));
    }
    if remote {
        return Err(message(
            "the files of a Job that runs on another host are not read through this service",
        ));
    }
    Ok(Some(Target {
        id,
        owner,
        cwd,
        argv,
    }))
}

fn relative(text: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(text);
    let plain = !text.is_empty()
        && !text.contains('\0')
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
    if !plain {
        return Err(message(
            "a path is relative to the Job's working directory and names no parent, root or empty component",
        ));
    }
    Ok(path)
}

fn as_owner(owner: Option<u32>) -> Option<u32> {
    owner.filter(|_| crate::broker::active())
}

fn directory(owner: Option<u32>, cwd: &Path) -> std::io::Result<OwnedFd> {
    if let Some(uid) = as_owner(owner) {
        return crate::broker::open_as(uid, None, cwd, libc::O_PATH | libc::O_DIRECTORY);
    }
    let name = CString::new(cwd.as_os_str().as_bytes())?;
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn beneath_for(
    owner: Option<u32>,
    base: &OwnedFd,
    path: &Path,
    flags: i32,
) -> std::io::Result<OwnedFd> {
    if let Some(uid) = as_owner(owner) {
        return crate::broker::open_as(uid, Some(base), path, flags);
    }
    open_beneath(base, path, flags)
}

pub fn open_beneath(base: &OwnedFd, path: &Path, flags: i32) -> std::io::Result<OwnedFd> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC | libc::O_NOCTTY) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            base.as_raw_fd(),
            name.as_ptr(),
            &how as *const libc::open_how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

pub fn program_path(
    program: &str,
    cwd: &Path,
    env: Option<&[(String, String)]>,
) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    if program.contains('/') {
        let path = cwd.join(program);
        return executable(&path).then_some(path);
    }
    let search = match env {
        Some(vars) => vars
            .iter()
            .find(|(name, _)| name == "PATH")
            .map(|(_, value)| value.clone()),
        None => std::env::var("PATH").ok(),
    }
    .unwrap_or_else(|| DEFAULT_SEARCH.to_owned());
    search
        .split(':')
        .map(|entry| {
            if entry.is_empty() {
                cwd.to_path_buf()
            } else {
                cwd.join(entry)
            }
        })
        .map(|entry| entry.join(program))
        .find(|candidate| executable(candidate))
}

fn described(fd: &OwnedFd) -> Result<std::fs::Metadata, String> {
    let file = std::fs::File::from(fd.try_clone().map_err(|error| error.to_string())?);
    let meta = file.metadata().map_err(|error| error.to_string())?;
    if !meta.is_file() {
        return Err(message("only a regular file is opened"));
    }
    Ok(meta)
}

fn journal(
    peer: &super::integrations_connection::Peer,
    integration: u64,
    action: &str,
    job: u64,
    params: Value,
) -> Result<(), String> {
    let mut params = params;
    params["integration"] = json!(integration);
    params["pidfd_inode"] = json!(peer.inode);
    crate::durability::audit::integration_read(
        Some(crate::durability::peer::Peer {
            uid: peer.uid,
            pid: peer.pid,
        }),
        action,
        &format!("{job}"),
        params,
    )
    .map_err(|error| error.to_string())
}

pub fn open_answer(
    shared: &Shared,
    integration: u64,
    peer: &super::integrations_connection::Peer,
    args: &Map<String, Value>,
    grants: &[Grant],
) -> Result<(String, Option<OwnedFd>), String> {
    let Some(target) = target(shared, args, grants, "open")? else {
        return Ok((json!({"missing": "job"}).to_string(), None));
    };
    let program = crate::clientif::args::flag(args, "open", "program")?;
    let path_text = crate::clientif::args::text(args, "open", "path")?;
    let (fd, shown) = match (program, path_text) {
        (true, None) => {
            let env = {
                let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
                daemon.store.load_env(target.id)
            };
            let first = target.argv.first().cloned().unwrap_or_default();
            let found = program_path(
                &first,
                &target.cwd,
                env.as_ref().map(|env| env.vars.as_slice()),
            )
            .ok_or_else(|| {
                with(
                    "the program `{program}` is not found as the start would look for it",
                    &[("program", first.chars().take(256).collect())],
                )
            })?;
            let fd = if let Some(uid) = as_owner(target.owner) {
                crate::broker::open_as(uid, None, &found, libc::O_RDONLY | libc::O_NONBLOCK)
                    .map_err(|error| error.to_string())?
            } else {
                let name = CString::new(found.as_os_str().as_bytes())
                    .map_err(|error| error.to_string())?;
                let fd = unsafe {
                    libc::open(
                        name.as_ptr(),
                        libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NONBLOCK,
                    )
                };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                unsafe { OwnedFd::from_raw_fd(fd) }
            };
            let resolved =
                std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap_or(found);
            (fd, resolved)
        }
        (false, Some(text)) => {
            let path = relative(text)?;
            let base = directory(target.owner, &target.cwd).map_err(|error| {
                with(
                    "the working directory of Job {id} cannot be opened: {error}",
                    &[("id", target.id.to_string()), ("error", error.to_string())],
                )
            })?;
            let fd = beneath_for(
                target.owner,
                &base,
                &path,
                libc::O_RDONLY | libc::O_NONBLOCK,
            )
            .map_err(|error| {
                with(
                    "{path} is not opened beneath the working directory: {error}",
                    &[
                        ("path", text.chars().take(256).collect()),
                        ("error", error.to_string()),
                    ],
                )
            })?;
            (fd, target.cwd.join(path))
        }
        _ => {
            return Err(message(
                "open names either `path`, relative to the Job's working directory, or `program`: true",
            ));
        }
    };
    let meta = described(&fd)?;
    let answer = json!({
        "job": target.id,
        "path": shown.to_string_lossy(),
        "program": program,
        "size": meta.size(),
        "inode": meta.ino(),
        "device": meta.dev(),
        "changed_ms": meta.mtime().saturating_mul(1000) + meta.mtime_nsec() / 1_000_000,
    });
    journal(
        peer,
        integration,
        "integration-open",
        target.id,
        answer.clone(),
    )?;
    Ok((answer.to_string(), Some(fd)))
}

fn kind(meta: &std::fs::Metadata) -> &'static str {
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        "link"
    } else if file_type.is_dir() {
        "directory"
    } else if file_type.is_file() {
        "file"
    } else {
        "other"
    }
}

pub fn files_answer(
    shared: &Shared,
    integration: u64,
    peer: &super::integrations_connection::Peer,
    args: &Map<String, Value>,
    grants: &[Grant],
) -> Result<String, String> {
    let Some(target) = target(shared, args, grants, "files")? else {
        return Ok(json!({"missing": "job"}).to_string());
    };
    let start = match crate::clientif::args::text(args, "files", "path")? {
        Some(text) => relative(text)?,
        None => PathBuf::from("."),
    };
    let most = crate::clientif::args::number(args, "files", "limit")?
        .unwrap_or(LISTED_UNLESS_GIVEN)
        .clamp(1, MOST_LISTED);
    let depth = crate::clientif::args::number(args, "files", "depth")?
        .unwrap_or(MOST_DEPTH)
        .clamp(1, MOST_DEPTH);
    let base = directory(target.owner, &target.cwd).map_err(|error| error.to_string())?;
    let mut entries = Vec::new();
    let mut bytes = 0usize;
    let mut truncated = false;
    let mut unread = 0u64;
    let mut beyond_depth = 0u64;
    let mut waiting = vec![(start.clone(), 1u64)];
    while let Some((path, level)) = waiting.pop() {
        let opened = beneath_for(
            target.owner,
            &base,
            &path,
            libc::O_RDONLY | libc::O_DIRECTORY,
        );
        let Ok(fd) = opened else {
            unread += 1;
            continue;
        };
        let Ok(listing) = std::fs::read_dir(format!("/proc/self/fd/{}", fd.as_raw_fd())) else {
            unread += 1;
            continue;
        };
        let mut names: Vec<_> = listing.filter_map(Result::ok).collect();
        names.sort_by_key(std::fs::DirEntry::file_name);
        for entry in names {
            if entries.len() as u64 >= most || bytes > MOST_LISTING_BYTES {
                truncated = true;
                break;
            }
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                unread += 1;
                continue;
            };
            let named = path.join(entry.file_name());
            let shown = named
                .strip_prefix(".")
                .unwrap_or(&named)
                .to_string_lossy()
                .into_owned();
            bytes += shown.len() + 96;
            if meta.is_dir() && level < depth {
                waiting.push((named.clone(), level + 1));
            } else if meta.is_dir() {
                beyond_depth += 1;
            }
            entries.push(json!({
                "path": shown,
                "type": kind(&meta),
                "size": meta.size(),
                "changed_ms": meta.mtime().saturating_mul(1000) + meta.mtime_nsec() / 1_000_000,
            }));
        }
        if truncated {
            break;
        }
    }
    let answer = json!({
        "job": target.id,
        "cwd": target.cwd.to_string_lossy(),
        "entries": entries,
        "truncated": truncated,
        "unread": unread,
        "beyond_depth": beyond_depth,
    });
    journal(
        peer,
        integration,
        "integration-list",
        target.id,
        json!({"path": start.to_string_lossy(), "entries": answer["entries"].as_array().map_or(0, Vec::len), "truncated": answer["truncated"]}),
    )?;
    Ok(answer.to_string())
}

pub fn environment_answer(
    shared: &Shared,
    args: &Map<String, Value>,
    grants: &[Grant],
) -> Result<String, String> {
    let id = crate::clientif::args::needed(args, "environment", "job")?;
    let (queue, env) = {
        let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let Some(job) = daemon.jobs.get(&id) else {
            return Ok(json!({"missing": "job"}).to_string());
        };
        (job.queue_id, daemon.store.load_env(id))
    };
    let rights = scoped::rights_for(shared, queue, grants);
    if !rights.contains(&Right::ReadLifecycle) {
        return Ok(json!({"missing": "job"}).to_string());
    }
    if !rights.contains(&Right::ReadEnvironment) {
        return Err(message(
            "reading the environment of a Job needs the right read:environment",
        ));
    }
    let saved = env.map(|env| {
        env.vars
            .into_iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect::<Vec<_>>()
    });
    Ok(
        json!({"job": id, "saved": saved.is_some(), "variables": saved.unwrap_or_default()})
            .to_string(),
    )
}
