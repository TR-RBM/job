use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};

use serde::{Deserialize, Serialize};

pub type Range = (u32, u32);

pub const SYSTEM_POOL: (u32, u32) = (0x7000_0000, 0x7000_FFFF);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunAs {
    Dynamic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicId {
    pub uid: u32,
    pub gid: u32,
}

pub fn parse(word: &str) -> Result<RunAs, String> {
    match word {
        "dynamic" => Ok(RunAs::Dynamic),
        other => Err(format!("--as dynamic was meant, not {other}")),
    }
}

pub fn refusal(declared: &crate::model::Declared) -> Option<&'static str> {
    if declared.console.is_some() {
        return Some("--as dynamic is not offered for a Job on a terminal device");
    }
    if declared.on.is_some() {
        return Some("--as dynamic is not offered yet for a Job on another host");
    }
    if declared
        .net
        .as_ref()
        .is_some_and(|net| *net != crate::model::Net::Host)
        || declared.bandwidth.is_some()
    {
        return Some(
            "--as dynamic is not offered yet together with a network of the Job's own or a bandwidth limit",
        );
    }
    let isolation = &declared.isolation;
    if isolation.kinds().next().is_some()
        || isolation.read_only()
        || isolation.paths().next().is_some()
    {
        return Some(
            "--as dynamic is not offered yet together with namespaces, a read-only root or writable paths; it has a private /tmp, a read-only root and namespaces of its own",
        );
    }
    None
}

fn listed(text: Option<String>) -> Vec<String> {
    text.filter(|text| text != "inherit" && !text.is_empty())
        .map(|text| text.split(',').map(str::to_owned).collect())
        .unwrap_or_default()
}

pub fn contained_isolation() -> Result<crate::isolation::Controls, String> {
    Ok(crate::isolation::Controls {
        namespaces: Some(crate::isolation::Namespaces::try_from(
            "mount,ipc".to_owned(),
        )?),
        root: Some(crate::isolation::Root::ReadOnly),
        private_tmp: None,
        writable: None,
    })
}

const CONTAINED_DENY: &[&str] = &["suid_sgid", "keyctl", "add_key", "request_key"];

pub fn contained_security(
    mut security: crate::security::Controls,
    in_own_user_namespace: bool,
) -> Result<crate::security::Controls, String> {
    let mut denied = listed(security.seccomp_deny.take().map(String::from));
    for name in CONTAINED_DENY {
        if !denied.iter().any(|given| given == name) {
            denied.push((*name).to_owned());
        }
    }
    security.seccomp_deny = Some(crate::security::Deny::try_from(denied.join(","))?);
    security.no_new_privs = Some(true);
    if !in_own_user_namespace {
        return Ok(security);
    }
    let dropped = security.cap_drop.take().map(String::from);
    let dropped = if dropped.as_deref() == Some("all") {
        "all".to_owned()
    } else {
        let mut names = listed(dropped);
        if !names.iter().any(|name| name == "sys_admin") {
            names.push("sys_admin".to_owned());
        }
        names.join(",")
    };
    security.cap_drop = Some(crate::security::CapDrop::try_from(dropped)?);
    Ok(security)
}

pub fn range_of(text: &str, name: &str, uid: u32) -> Option<(u32, u32)> {
    let id = uid.to_string();
    text.lines().find_map(|line| {
        let mut fields = line.trim().split(':');
        let owner = fields.next()?;
        if owner != name && owner != id {
            return None;
        }
        let start = fields.next()?.parse().ok()?;
        let count: u32 = fields.next()?.parse().ok()?;
        (count > 0).then_some((start, count))
    })
}

pub type Released = BTreeMap<u32, u64>;

fn in_turn(
    candidates: impl Iterator<Item = DynamicId> + Clone,
    used: &BTreeSet<u32>,
    released: &Released,
    known: impl Fn(u32) -> bool,
) -> Option<DynamicId> {
    let mut skipped = BTreeSet::new();
    loop {
        let best = candidates
            .clone()
            .filter(|id| !used.contains(&id.uid) && !skipped.contains(&id.uid))
            .min_by_key(|id| (released.get(&id.uid).copied().unwrap_or(0), id.uid))?;
        if !known(best.uid) {
            return Some(best);
        }
        skipped.insert(best.uid);
    }
}

pub fn pick(
    uids: (u32, u32),
    gids: (u32, u32),
    used: &BTreeSet<u32>,
    released: &Released,
) -> Option<DynamicId> {
    let candidates = (0..uids.1.min(gids.1)).filter_map(move |offset| {
        Some(DynamicId {
            uid: uids.0.checked_add(offset)?,
            gid: gids.0.checked_add(offset)?,
        })
    });
    in_turn(candidates, used, released, |_| false)
}

pub fn pick_from_pool(
    used: &BTreeSet<u32>,
    released: &Released,
    known: impl Fn(u32) -> bool,
) -> Option<DynamicId> {
    let candidates = (SYSTEM_POOL.0..=SYSTEM_POOL.1).map(|uid| DynamicId { uid, gid: uid });
    in_turn(candidates, used, released, known)
}

fn own_name() -> String {
    crate::users::by_uid(job_sys::ids::euid())
        .map(|entry| entry.name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn own_ranges() -> Result<(Range, Range), String> {
    let uid = job_sys::ids::euid();
    let name = own_name();
    let read = |path: &str| {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        range_of(&text, &name, uid)
            .ok_or_else(|| format!("{path} names no subordinate range for {name}"))
    };
    Ok((read("/etc/subuid")?, read("/etc/subgid")?))
}

pub fn image_holder() -> Result<Holder, String> {
    let ((uid_start, uid_count), (gid_start, gid_count)) = own_ranges()?;
    let uid = job_sys::ids::euid();
    let gid = job_sys::ids::egid();
    Holder::mapping(
        &[(0, uid, 1), (1, uid_start, uid_count)],
        &[(0, gid, 1), (1, gid_start, gid_count)],
    )
    .map_err(|error| format!("a user namespace for the image: {error}"))
}

pub fn pick_subordinate(used: &BTreeSet<u32>, released: &Released) -> Result<DynamicId, String> {
    let uid = job_sys::ids::euid();
    let name = own_name();
    let read = |path: &str| {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        range_of(&text, &name, uid).ok_or_else(|| {
            format!("{path} names no subordinate range for {name}; --as dynamic needs one")
        })
    };
    let uids = read("/etc/subuid")?;
    let gids = read("/etc/subgid")?;
    pick(uids, gids, used, released).ok_or_else(|| {
        format!(
            "every one of the {} subordinate ids of {name} is in use by a running Job",
            uids.1.min(gids.1)
        )
    })
}

pub struct Holder {
    pid: libc::pid_t,
    release: Option<OwnedFd>,
    namespace: Option<OwnedFd>,
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (reading, writing) = io::pipe()?;
    Ok((reading.into(), writing.into()))
}

fn mapped(tool: &str, pid: libc::pid_t, map: &[(u32, u32, u32)]) -> io::Result<()> {
    let mut arguments = vec![pid.to_string()];
    for (inside, outside, count) in map {
        arguments.extend([inside.to_string(), outside.to_string(), count.to_string()]);
    }
    let status = std::process::Command::new(tool)
        .args(&arguments)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()?;
    if status.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "{tool} {}: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&status.stderr).trim()
    )))
}

impl Holder {
    pub fn new(id: DynamicId) -> io::Result<Holder> {
        Holder::mapping(&[(0, id.uid, 1)], &[(0, id.gid, 1)])
    }

    pub fn mapping(uids: &[(u32, u32, u32)], gids: &[(u32, u32, u32)]) -> io::Result<Holder> {
        let (ready_read, ready_write) = pipe()?;
        let (release_read, release_write) = pipe()?;
        // SAFETY: the child makes only system calls and takes no lock until it exits, so a lock another thread held at the fork does not matter.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            drop(release_write);
            drop(ready_read);
            // SAFETY: unshare takes flags only and touches no memory.
            let made = unsafe { libc::unshare(libc::CLONE_NEWUSER) } == 0;
            let byte = [u8::from(made)];
            // SAFETY: byte is a readable buffer of one byte that lives until the call returns.
            unsafe { libc::write(ready_write.as_raw_fd(), byte.as_ptr().cast(), 1) };
            let mut wait = [0u8; 1];
            // SAFETY: wait is a writable buffer of one byte that lives until the call returns.
            unsafe { libc::read(release_read.as_raw_fd(), wait.as_mut_ptr().cast(), 1) };
            job_sys::process::exit_now(0);
        }
        drop(ready_write);
        drop(release_read);
        let mut holder = Holder {
            pid,
            release: Some(release_write),
            namespace: None,
        };
        let mut byte = [0u8; 1];
        // SAFETY: byte is a writable buffer of one byte that lives until the call returns.
        let read = unsafe { libc::read(ready_read.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
        if read != 1 || byte[0] != 1 {
            return Err(io::Error::other(
                "a user namespace for --as dynamic could not be made",
            ));
        }
        mapped("/usr/bin/newuidmap", pid, uids)?;
        mapped("/usr/bin/newgidmap", pid, gids)?;
        holder.namespace = Some(std::fs::File::open(format!("/proc/{pid}/ns/user"))?.into());
        Ok(holder)
    }

    pub fn namespace(&self) -> RawFd {
        self.namespace.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        self.release.take();
        let _ = job_sys::process::wait(self.pid, 0);
    }
}

pub fn enter(namespace: RawFd) -> io::Result<()> {
    // SAFETY: setns takes numbers only; a namespace that is not open only makes the call fail.
    if unsafe { libc::setns(namespace, libc::CLONE_NEWUSER) } != 0 {
        return Err(io::Error::last_os_error());
    }
    job_sys::process::become_user(0, 0, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_is_found_by_name_or_number() {
        let text = "other:200000:10\nalice:100000:65536\n";
        assert_eq!(range_of(text, "alice", 1000), Some((100000, 65536)));
        assert_eq!(
            range_of("1000:300000:5\n", "alice", 1000),
            Some((300000, 5))
        );
        assert_eq!(range_of(text, "nobody", 1), None);
        assert_eq!(range_of("alice:100000:0\n", "alice", 1000), None);
    }

    #[test]
    fn a_used_id_is_skipped_and_a_full_range_gives_none() {
        let used = BTreeSet::from([100000, 100001]);
        assert_eq!(
            pick((100000, 3), (200000, 3), &used, &Released::new()),
            Some(DynamicId {
                uid: 100002,
                gid: 200002
            })
        );
        assert_eq!(
            pick((100000, 2), (200000, 2), &used, &Released::new()),
            None
        );
    }

    #[test]
    fn the_least_recently_released_id_comes_back_last() {
        let released = Released::from([(100000, 50), (100001, 10), (100002, 30)]);
        assert_eq!(
            pick((100000, 4), (200000, 4), &BTreeSet::new(), &released).map(|id| id.uid),
            Some(100003)
        );
        assert_eq!(
            pick((100000, 3), (200000, 3), &BTreeSet::new(), &released).map(|id| id.uid),
            Some(100001)
        );
        assert_eq!(
            pick(
                (100000, 3),
                (200000, 3),
                &BTreeSet::from([100001]),
                &released
            )
            .map(|id| id.uid),
            Some(100002)
        );
    }

    #[test]
    fn the_system_pool_skips_used_ids_and_ids_the_name_service_knows() {
        let used = BTreeSet::from([SYSTEM_POOL.0]);
        let known = |uid: u32| uid == SYSTEM_POOL.0 + 1;
        assert_eq!(
            pick_from_pool(&used, &Released::new(), known).map(|id| id.uid),
            Some(SYSTEM_POOL.0 + 2)
        );
    }

    #[test]
    fn the_system_pool_lies_where_no_other_allocator_gives_ids() {
        let (first, last) = SYSTEM_POOL;
        assert_eq!(last - first + 1, 65536);
        assert!(first > 1_879_048_191 && last < 2_147_352_576);
        let supervisor_base = 3_000_000_000u32;
        assert!(last < supervisor_base);
    }

    fn contained_in_child(
        probe: &str,
        cwd: &std::path::Path,
        state: (&std::path::Path, &std::path::Path),
    ) -> i32 {
        let own = (job_sys::ids::uid(), job_sys::ids::gid());
        let ipc_before = std::fs::metadata("/proc/self/ns/ipc")
            .map(|found| std::os::unix::fs::MetadataExt::ino(&found));
        // SAFETY: the test child may take a lock another test thread held at the fork; it then hangs and the test fails, without touching the parent's memory.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let write = |path: &str, text: String| std::fs::write(path, text).is_ok();
            // SAFETY: unshare takes flags only and touches no memory.
            let entered = unsafe { libc::unshare(libc::CLONE_NEWUSER) } == 0
                && write("/proc/self/setgroups", "deny".to_owned())
                && write("/proc/self/uid_map", format!("0 {} 1", own.0))
                && write("/proc/self/gid_map", format!("0 {} 1", own.1));
            let isolation = contained_isolation().ok();
            let containment = crate::isolation::kernel::Containment {
                state: std::fs::metadata(state.0).ok().map(|found| {
                    crate::isolation::kernel::StateBind {
                        source: state.0.to_path_buf(),
                        target: state.1.to_path_buf(),
                        identity: (
                            std::os::unix::fs::MetadataExt::dev(&found),
                            std::os::unix::fs::MetadataExt::ino(&found),
                        ),
                    }
                }),
            };
            let security = contained_security(crate::security::Controls::default(), true).ok();
            let prepared =
                isolation
                    .as_ref()
                    .zip(security.as_ref())
                    .and_then(|(isolation, security)| {
                        let place = std::env::temp_dir();
                        crate::isolation::kernel::Prepared::new(
                            isolation,
                            security,
                            true,
                            &place,
                            1,
                            cwd,
                            Some(&containment),
                        )
                        .ok()
                        .zip(crate::security::kernel::Prepared::new(security, true).ok())
                    });
            let tmp = std::path::Path::new("/tmp").join(probe);
            let refused = |result: libc::c_int, errno: libc::c_int| {
                result < 0 && std::io::Error::last_os_error().raw_os_error() == Some(errno)
            };
            let tmp_path =
                std::ffi::CString::new(tmp.as_os_str().as_encoded_bytes()).unwrap_or_default();
            let steps: [&dyn Fn() -> bool; 10] = [
                &|| entered,
                &|| prepared.is_some(),
                &|| {
                    prepared
                        .as_ref()
                        .is_some_and(|(isolation, _)| isolation.apply().is_ok())
                },
                &|| {
                    prepared
                        .as_ref()
                        .is_some_and(|(_, security)| security.apply().is_ok())
                },
                &|| std::fs::write(&tmp, b"x").is_ok(),
                &|| std::fs::write("/dev/shm/contained-probe", b"x").is_ok(),
                &|| {
                    std::fs::write(cwd.join(probe), b"x")
                        .is_err_and(|error| error.raw_os_error() == Some(libc::EROFS))
                },
                &|| {
                    std::fs::metadata("/proc/self/ns/ipc")
                        .map(|found| std::os::unix::fs::MetadataExt::ino(&found))
                        .ok()
                        != ipc_before.as_ref().ok().copied()
                        && refused(
                            // SAFETY: the path is a static NUL-terminated string.
                            unsafe { libc::umount2(c"/tmp".as_ptr(), 0) },
                            libc::EPERM,
                        )
                },
                &|| {
                    refused(
                        // SAFETY: tmp_path is a NUL-terminated CString that lives until the call returns.
                        unsafe { libc::chmod(tmp_path.as_ptr(), 0o4755) },
                        libc::EPERM,
                    )
                },
                &|| std::fs::write(state.1.join("kept"), b"state").is_ok(),
            ];
            let failed = steps.iter().position(|step| !step()).map_or(0, |at| at + 1);
            job_sys::process::exit_now(failed as i32);
        }
        let status = job_sys::process::wait(pid, 0).map_or(-1, |(_, status)| status);
        if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else {
            -1
        }
    }

    #[test]
    fn a_contained_job_writes_only_into_its_own_tmpfs() {
        let probe = format!("job-contained-{}", std::process::id());
        let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let source = std::env::temp_dir().join(format!("{probe}-state"));
        let target = cwd.join("../../target").join(format!("{probe}-point"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let passed = contained_in_child(&probe, cwd, (&source, &target));
        let kept = std::fs::read_to_string(source.join("kept")).ok();
        let point_empty =
            std::fs::read_dir(&target).is_ok_and(|mut entries| entries.next().is_none());
        let _ = std::fs::remove_file(source.join("kept"));
        let _ = std::fs::remove_dir(&source);
        let _ = std::fs::remove_dir(&target);
        let left_in_tmp = std::path::Path::new("/tmp").join(&probe).exists();
        let left_in_cwd = cwd.join(&probe).exists();
        let _ = std::fs::remove_file(std::path::Path::new("/tmp").join(&probe));
        let _ = std::fs::remove_file(cwd.join(&probe));
        assert_eq!(passed, 0, "the first check that failed, counted from 1");
        assert_eq!(kept.as_deref(), Some("state"));
        assert!(point_empty);
        assert!(!left_in_tmp);
        assert!(!left_in_cwd);
    }

    #[test]
    fn a_state_source_behind_a_closed_parent_is_not_read_while_preparing() {
        let isolation = contained_isolation().unwrap();
        let security = contained_security(crate::security::Controls::default(), false).unwrap();
        let containment = crate::isolation::kernel::Containment {
            state: Some(crate::isolation::kernel::StateBind {
                source: std::path::PathBuf::from("/root/job-state-probe"),
                target: std::path::PathBuf::from("/var/lib/job-state-probe"),
                identity: (1, 1),
            }),
        };
        let place = std::env::temp_dir();
        let cwd = std::path::Path::new("/");
        let prepared = crate::isolation::kernel::Prepared::new(
            &isolation,
            &security,
            false,
            &place,
            1,
            cwd,
            Some(&containment),
        );
        assert!(prepared.is_ok(), "{:?}", prepared.err());
    }

    #[test]
    fn a_working_directory_under_a_contained_tmp_is_refused() {
        assert!(crate::isolation::kernel::hidden_by_containment(
            std::path::Path::new("/tmp/work")
        ));
        assert!(crate::isolation::kernel::hidden_by_containment(
            std::path::Path::new("/dev/shm")
        ));
        assert!(!crate::isolation::kernel::hidden_by_containment(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        ));
    }

    #[test]
    fn containment_adds_its_own_controls_to_the_jobs() {
        let given = crate::security::Controls {
            no_new_privs: None,
            cap_drop: crate::security::CapDrop::try_from("net_raw".to_owned()).ok(),
            seccomp_deny: crate::security::Deny::try_from("bpf".to_owned()).ok(),
        };
        let inside = contained_security(given.clone(), true).unwrap();
        assert_eq!(
            inside.cap_drop.map(String::from).as_deref(),
            Some("net_raw,sys_admin")
        );
        assert_eq!(
            inside.seccomp_deny.map(String::from).as_deref(),
            Some("add_key,bpf,keyctl,request_key,suid_sgid")
        );
        assert_eq!(inside.no_new_privs, Some(true));
        let privileged = contained_security(given, false).unwrap();
        assert_eq!(
            privileged.cap_drop.map(String::from).as_deref(),
            Some("net_raw")
        );
        let isolation = contained_isolation().unwrap();
        assert!(isolation.has("mount") && isolation.has("ipc") && isolation.read_only());
        assert_eq!(isolation.paths().count(), 0);
    }

    #[test]
    fn only_dynamic_is_accepted() {
        assert_eq!(parse("dynamic"), Ok(RunAs::Dynamic));
        assert!(parse("alice").is_err());
    }
}
