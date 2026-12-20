use std::ffi::{CStr, CString};

use crate::model::Request;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    System,
    Admin,
    User(u32),
}

pub const ADMIN_GROUP: &str = "wheel";

pub(crate) struct Entry {
    pub(crate) name: CString,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) home: std::path::PathBuf,
    shell: String,
}

unsafe fn text_at<'a>(pointer: *const libc::c_char) -> &'a [u8] {
    if pointer.is_null() {
        return &[];
    }
    // SAFETY: the caller passes null or a NUL-terminated string that outlives 'a.
    unsafe { CStr::from_ptr(pointer) }.to_bytes()
}

fn looked_up(
    find: impl Fn(&mut libc::passwd, &mut [u8], &mut *mut libc::passwd) -> libc::c_int,
) -> Option<Entry> {
    use std::os::unix::ffi::OsStrExt;
    let mut buffer = vec![0u8; 1024];
    loop {
        // SAFETY: passwd holds numbers and pointers, for which all zero bytes are a valid value.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        let result = find(&mut entry, &mut buffer, &mut found);
        if result == libc::ERANGE && buffer.len() < (1 << 20) {
            buffer.resize(buffer.len() * 4, 0);
            continue;
        }
        if result != 0 || found.is_null() {
            return None;
        }
        // SAFETY: the entry was filled by the call above, and its strings point into buffer, which still lives.
        let name = unsafe { text_at(entry.pw_name) };
        // SAFETY: the entry was filled by the call above, and its strings point into buffer, which still lives.
        let home = unsafe { text_at(entry.pw_dir) };
        // SAFETY: the entry was filled by the call above, and its strings point into buffer, which still lives.
        let shell = unsafe { text_at(entry.pw_shell) };
        return Some(Entry {
            name: CString::new(name).ok()?,
            uid: entry.pw_uid,
            gid: entry.pw_gid,
            home: std::path::PathBuf::from(std::ffi::OsStr::from_bytes(home)),
            shell: String::from_utf8_lossy(shell).into_owned(),
        });
    }
}

fn group_looked_up(
    find: impl Fn(&mut libc::group, &mut [u8], &mut *mut libc::group) -> libc::c_int,
) -> std::io::Result<Option<(String, u32)>> {
    let mut buffer = vec![0u8; 4096];
    loop {
        // SAFETY: group holds numbers and pointers, for which all zero bytes are a valid value.
        let mut group: libc::group = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::group = std::ptr::null_mut();
        let result = find(&mut group, &mut buffer, &mut found);
        if result == libc::ERANGE && buffer.len() < (1 << 24) {
            buffer.resize(buffer.len() * 4, 0);
            continue;
        }
        if result != 0 {
            return Err(std::io::Error::from_raw_os_error(result));
        }
        if found.is_null() {
            return Ok(None);
        }
        // SAFETY: the group was filled by the call above, and its name points into buffer, which still lives.
        let name = String::from_utf8_lossy(unsafe { text_at(group.gr_name) }).into_owned();
        return Ok(Some((name, group.gr_gid)));
    }
}

pub(crate) fn group_named(name: &str) -> std::io::Result<Option<u32>> {
    let Ok(name) = CString::new(name) else {
        return Ok(None);
    };
    group_looked_up(|group, buffer, found| {
        // SAFETY: name is a NUL-terminated CString, group and found are valid for writing, and buffer is a writable buffer of buffer.len() bytes.
        unsafe {
            libc::getgrnam_r(
                name.as_ptr(),
                group,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                found,
            )
        }
    })
    .map(|group| group.map(|(_, gid)| gid))
}

pub(crate) fn group_name(gid: u32) -> Option<String> {
    group_looked_up(|group, buffer, found| {
        // SAFETY: group and found are valid for writing, and buffer is a writable buffer of buffer.len() bytes.
        unsafe { libc::getgrgid_r(gid, group, buffer.as_mut_ptr().cast(), buffer.len(), found) }
    })
    .ok()
    .flatten()
    .map(|(name, _)| name)
}

pub(crate) fn by_uid(uid: u32) -> Option<Entry> {
    looked_up(|entry, buffer, found| {
        // SAFETY: entry and found are valid for writing, and buffer is a writable buffer of buffer.len() bytes.
        unsafe { libc::getpwuid_r(uid, entry, buffer.as_mut_ptr().cast(), buffer.len(), found) }
    })
}

pub(crate) fn by_name(name: &str) -> Option<Entry> {
    let name = CString::new(name).ok()?;
    looked_up(|entry, buffer, found| {
        // SAFETY: name is a NUL-terminated CString, entry and found are valid for writing, and buffer is a writable buffer of buffer.len() bytes.
        unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                entry,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                found,
            )
        }
    })
}

pub(crate) fn groups_of(entry: &Entry) -> Vec<u32> {
    let mut groups = vec![0 as libc::gid_t; 64];
    loop {
        let mut count = libc::c_int::try_from(groups.len()).unwrap_or(libc::c_int::MAX);
        // SAFETY: the name is a NUL-terminated CString, and groups has room for count ids.
        let result = unsafe {
            libc::getgrouplist(
                entry.name.as_ptr(),
                entry.gid,
                groups.as_mut_ptr(),
                &mut count,
            )
        };
        let wanted = usize::try_from(count).unwrap_or(0);
        if result >= 0 {
            groups.truncate(wanted);
            return groups;
        }
        if wanted <= groups.len() || wanted > 1 << 16 {
            return vec![entry.gid];
        }
        groups.resize(wanted, 0);
    }
}

pub(crate) fn name_of(uid: u32) -> Option<String> {
    by_uid(uid).map(|entry| entry.name.to_string_lossy().into_owned())
}

pub fn in_group(uid: u32, group: &str) -> bool {
    let (Some(entry), Some(gid)) = (by_uid(uid), group_id(group)) else {
        return false;
    };
    groups_of(&entry).contains(&gid)
}

pub fn group_id(name: &str) -> Option<u32> {
    group_named(name).ok().flatten()
}

pub fn role(uid: u32) -> Role {
    let own = job_sys::ids::euid();
    if uid == 0 || uid == own || !crate::broker::active() {
        return Role::System;
    }
    if in_group(uid, ADMIN_GROUP) && crate::management::administers(uid) {
        Role::Admin
    } else {
        Role::User(uid)
    }
}

pub struct Account {
    pub uid: u32,
    pub home: std::path::PathBuf,
    pub shell: String,
}

fn shell_or_default(shell: String) -> String {
    if shell.is_empty() {
        "/bin/sh".to_owned()
    } else {
        shell
    }
}

pub fn account(name: &str) -> Option<Account> {
    by_name(name).map(|entry| Account {
        uid: entry.uid,
        home: entry.home,
        shell: shell_or_default(entry.shell),
    })
}

static ENUMERATION: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn may_be_named(shell: &str) -> bool {
    let program = shell.rsplit('/').next().unwrap_or(shell);
    !matches!(program, "nologin" | "false")
}

pub fn people() -> Vec<String> {
    let _held = ENUMERATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut found = Vec::new();
    // SAFETY: setpwent takes nothing; ENUMERATION keeps other threads of job out of the enumeration.
    unsafe { libc::setpwent() };
    loop {
        // SAFETY: setpwent ran above, and ENUMERATION is held.
        let entry = unsafe { libc::getpwent() };
        if entry.is_null() {
            break;
        }
        // SAFETY: getpwent returned a pointer to its own entry, not null, valid until the next call, which comes after it is read here.
        let entry = unsafe { &*entry };
        // SAFETY: the name is a NUL-terminated string inside the entry, copied before the next call.
        let name = String::from_utf8_lossy(unsafe { text_at(entry.pw_name) }).into_owned();
        // SAFETY: the shell is a NUL-terminated string inside the entry, copied before the next call.
        let shell = String::from_utf8_lossy(unsafe { text_at(entry.pw_shell) }).into_owned();
        if !name.is_empty() && may_be_named(&shell) && !found.contains(&name) {
            found.push(name);
        }
    }
    // SAFETY: endpwent takes nothing, and ENUMERATION is still held.
    unsafe { libc::endpwent() };
    found.sort();
    found
}

pub fn account_of(uid: u32) -> Option<Account> {
    by_uid(uid).map(|entry| Account {
        uid: entry.uid,
        home: entry.home,
        shell: shell_or_default(entry.shell),
    })
}

pub fn restricted(uid: u32) -> Option<u32> {
    match role(uid) {
        Role::User(uid) => Some(uid),
        Role::System | Role::Admin => None,
    }
}

pub fn foreign(owner: Option<u32>, viewer: Option<u32>) -> bool {
    viewer.is_some_and(|viewer| owner != Some(viewer))
}

pub fn foreign_job(id: u64) -> String {
    format!("Job {id} belongs to another user; a user reads only their own Jobs")
}

pub const SESSION_DENY: &str = "bpf,delete_module,finit_module,init_module,kexec_file_load,kexec_load,user_namespaces,userfaultfd";

pub fn session_security() -> crate::security::Controls {
    crate::security::Controls {
        no_new_privs: Some(true),
        cap_drop: None,
        seccomp_deny: crate::security::Deny::try_from(SESSION_DENY.to_owned()).ok(),
    }
}

pub fn runtime_dir(uid: u32) -> std::path::PathBuf {
    std::path::Path::new("/run/user").join(uid.to_string())
}

pub fn make_runtime_dir(uid: u32, gid: u32) -> Result<std::path::PathBuf, String> {
    made_runtime_dir(std::path::Path::new("/run/user"), uid, gid)
}

fn made_runtime_dir(
    base: &std::path::Path,
    uid: u32,
    gid: u32,
) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let place = base.join(uid.to_string());
    let fail = |error: std::io::Error| format!("{}: {error}", place.display());
    let mut parent = std::fs::DirBuilder::new();
    parent.mode(0o755);
    match parent.create(base) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(fail(error)),
    }
    let mut own = std::fs::DirBuilder::new();
    own.mode(0o700);
    match own.create(&place) {
        Ok(()) => std::os::unix::fs::lchown(&place, Some(uid), Some(gid)).map_err(fail)?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(fail(error)),
    }
    let found = std::fs::symlink_metadata(&place).map_err(fail)?;
    if !found.is_dir() || found.uid() != uid || found.mode() & 0o077 != 0 {
        return Err(format!(
            "{} exists but is not a directory of uid {uid} that only it may enter",
            place.display()
        ));
    }
    Ok(place)
}

pub fn describe(uid: u32) -> String {
    name_of(uid).unwrap_or_else(|| format!("uid {uid}"))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Allowed {
    Always,
    Own(u64),
    Listing,
    Refused,
}

pub fn allowed(request: &Request) -> Allowed {
    match request {
        Request::Ping | Request::Host | Request::Submit { .. } | Request::Image { .. } => {
            Allowed::Always
        }
        Request::Services { verb, .. } if matches!(verb.as_str(), "list" | "status" | "job") => {
            Allowed::Always
        }
        Request::Object {
            operation: crate::objects::Operation::List | crate::objects::Operation::Show { .. },
            ..
        } => Allowed::Always,
        Request::Explain { id, .. }
        | Request::Attempts { id, .. }
        | Request::History { id, .. }
        | Request::Signal { id, .. }
        | Request::Attach { id, .. }
        | Request::Wait { id, .. }
        | Request::Status { id, .. }
        | Request::Cancel { id, .. }
        | Request::Output { id, .. }
        | Request::LogQuery { id, .. }
        | Request::Retry { id, .. } => Allowed::Own(*id),
        Request::Extended {
            call: crate::cli2::Call::List { .. } | crate::cli2::Call::Rows,
        } => Allowed::Listing,
        Request::Versioned { request, .. } => allowed(request),
        _ => Allowed::Refused,
    }
}

pub fn refusal(uid: u32) -> String {
    if crate::management::required() && in_group(uid, ADMIN_GROUP) {
        return format!(
            "{} administers only through the management channel of the management portal at an admin login; here they may submit Jobs and see and steer their own, listed by `job list`",
            describe(uid)
        );
    }
    format!(
        "{} may submit Jobs and see and steer their own, listed by `job list`; everything else is for root and the members of {ADMIN_GROUP}",
        describe(uid)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_without_a_login_shell_is_not_one_a_person_names() {
        assert!(may_be_named("/usr/bin/portal"));
        assert!(may_be_named("/bin/bash"));
        assert!(may_be_named(""));
        assert!(!may_be_named("/usr/bin/nologin"));
        assert!(!may_be_named("/sbin/nologin"));
        assert!(!may_be_named("/bin/false"));
    }

    fn own_primary_group() -> Option<String> {
        group_name(by_uid(job_sys::ids::euid())?.gid)
    }

    #[test]
    fn group_membership_comes_from_the_name_service() {
        let own = job_sys::ids::euid();
        let primary = own_primary_group().unwrap_or_default();
        assert!(in_group(own, &primary), "{primary}");
        assert!(!in_group(own, "no-such-group-of-job"));
        assert!(!in_group(4_000_000_000, &primary));
    }

    #[test]
    fn every_group_the_process_holds_counts_by_name() {
        let own = job_sys::ids::euid();
        let mut held = vec![0 as libc::gid_t; 256];
        // SAFETY: held has room for 256 ids.
        let count = unsafe { libc::getgroups(256, held.as_mut_ptr()) };
        held.truncate(usize::try_from(count).unwrap_or(0));
        for gid in held {
            let Some(name) = group_name(gid) else {
                continue;
            };
            assert!(in_group(own, &name), "{name} ({gid})");
        }
    }

    #[test]
    fn an_account_names_its_uid_home_and_shell() {
        let own = job_sys::ids::euid();
        let name = name_of(own).unwrap_or_default();
        assert!(account(&name).is_some_and(|found| found.uid == own));
        assert!(account("root").is_some_and(|found| found.uid == 0));
        assert!(account("no-such-user-of-job").is_none());
        assert_eq!(shell_or_default(String::new()), "/bin/sh");
        assert_eq!(shell_or_default("/bin/bash".to_owned()), "/bin/bash");
    }

    #[test]
    fn a_job_is_foreign_to_a_user_who_does_not_own_it() {
        assert!(!foreign(Some(1001), None));
        assert!(!foreign(Some(1001), Some(1001)));
        assert!(foreign(Some(1000), Some(1001)));
        assert!(foreign(None, Some(1001)));
    }

    #[test]
    fn a_session_denies_user_namespaces_and_kernel_loading() {
        let controls = session_security();
        assert_eq!(controls.no_new_privs, Some(true));
        let denied: Vec<String> = controls
            .seccomp_deny
            .map(String::from)
            .unwrap_or_default()
            .split(',')
            .map(str::to_owned)
            .collect();
        assert!(denied.iter().any(|name| name == "user_namespaces"));
        assert!(denied.iter().any(|name| name == "kexec_load"));
    }

    #[test]
    fn a_runtime_directory_is_made_private_and_a_foreign_one_is_refused() {
        let base = std::env::temp_dir().join(format!("job-runtime-{}", std::process::id()));
        let uid = job_sys::ids::euid();
        let gid = job_sys::ids::egid();
        let made = made_runtime_dir(&base, uid, gid).unwrap();
        assert!(made_runtime_dir(&base, uid, gid).is_ok());
        std::fs::set_permissions(&made, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        assert!(made_runtime_dir(&base, uid, gid).is_err());
        std::fs::remove_dir(&made).unwrap();
        std::os::unix::fs::symlink("/tmp", &made).unwrap();
        assert!(made_runtime_dir(&base, uid, gid).is_err());
        std::fs::remove_file(&made).unwrap();
        std::fs::remove_dir(&base).unwrap();
    }

    #[test]
    fn a_refused_user_is_told_to_see_their_own_jobs_with_job_list() {
        assert_eq!(
            allowed(&Request::Extended {
                call: crate::cli2::Call::List {
                    query: Default::default()
                }
            }),
            Allowed::Listing
        );
        assert!(refusal(u32::MAX - 1).contains("`job list`"));
    }

    #[test]
    fn users_may_submit_and_steer_only_by_id_or_listing() {
        assert_eq!(allowed(&Request::Ping), Allowed::Always);
        assert_eq!(allowed(&Request::Status { id: 7 }), Allowed::Own(7));
        assert_eq!(allowed(&Request::Queue), Allowed::Refused);
        assert_eq!(
            allowed(&Request::Services {
                verb: "restart".to_owned(),
                name: Some("sshd".to_owned())
            }),
            Allowed::Refused
        );
        let object = |operation| Request::Object {
            kind: crate::objects::Kind::Queue,
            operation,
        };
        assert_eq!(
            allowed(&object(crate::objects::Operation::Show {
                path: "builds".to_owned()
            })),
            Allowed::Always
        );
        assert_eq!(
            allowed(&object(crate::objects::Operation::Remove {
                path: "builds".to_owned()
            })),
            Allowed::Refused
        );
    }
}
