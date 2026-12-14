use std::cell::Cell;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;

use super::message;

thread_local! {
    static ACTOR: Cell<Option<u32>> = const { Cell::new(None) };
}

static SERVICE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub const NOBODY: u32 = u32::MAX;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub uid: u32,
    pub group: Option<(String, u32)>,
}

pub fn group_id(name: &str) -> io::Result<Option<u32>> {
    match name.parse::<u32>() {
        Ok(number) => numbered(name, number, named_group(name)?).map(Some),
        Err(_) => named_group(name),
    }
}

fn numbered(text: &str, number: u32, named: Option<u32>) -> io::Result<u32> {
    match named {
        Some(gid) if gid != number => Err(io::Error::other(message(
            "the socket group {group} is both gid {group} and the name of the group with gid {gid}; write the name of the group you mean, or a gid that no group has as its name",
            &[("group", text.to_owned()), ("gid", gid.to_string())],
        ))),
        _ => Ok(number),
    }
}

pub(crate) fn named_group(name: &str) -> io::Result<Option<u32>> {
    let Ok(name) = std::ffi::CString::new(name) else {
        return Ok(None);
    };
    let mut buffer = vec![0u8; 4096];
    loop {
        let mut group: libc::group = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::group = std::ptr::null_mut();
        let result = unsafe {
            libc::getgrnam_r(
                name.as_ptr(),
                &mut group,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            )
        };
        if result == libc::ERANGE && buffer.len() < (1 << 24) {
            buffer.resize(buffer.len() * 4, 0);
            continue;
        }
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        return Ok((!found.is_null()).then_some(group.gr_gid));
    }
}

fn credentials(stream: &UnixStream) -> Option<libc::ucred> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    (result == 0).then_some(credentials)
}

fn supplementary(stream: &UnixStream) -> Option<Vec<u32>> {
    let mut groups = vec![0 as libc::gid_t; 64];
    loop {
        let mut length = std::mem::size_of_val(groups.as_slice()) as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERGROUPS,
                groups.as_mut_ptr().cast(),
                &mut length,
            )
        };
        let count = length as usize / std::mem::size_of::<libc::gid_t>();
        if result == 0 {
            groups.truncate(count);
            return Some(groups);
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::ERANGE) || count <= groups.len()
        {
            return None;
        }
        groups.resize(count, 0);
    }
}

impl Policy {
    pub fn private() -> Self {
        Self {
            uid: unsafe { libc::getuid() },
            group: None,
        }
    }

    pub fn resolve(settings: &super::Socket) -> io::Result<Self> {
        let mut policy = Self::private();
        if let Some(name) = &settings.group {
            let id = group_id(name)?.ok_or_else(|| {
                io::Error::other(message(
                    "the socket group {group} does not exist; create it or correct [socket] group in the configuration",
                    &[("group", name.clone())],
                ))
            })?;
            policy.group = Some((name.clone(), id));
        }
        Ok(policy)
    }

    pub fn current() -> Self {
        crate::config::Config::load()
            .ok()
            .and_then(|(config, _)| Self::resolve(&config.socket).ok())
            .unwrap_or_else(Self::private)
    }

    pub fn admits(&self, stream: &UnixStream) -> Option<u32> {
        let peer = credentials(stream)?;
        if peer.uid == self.uid || peer.uid == 0 || crate::broker::active() {
            return Some(peer.uid);
        }
        let (_, group) = self.group.as_ref()?;
        (peer.gid == *group || supplementary(stream).is_some_and(|all| all.contains(group)))
            .then_some(peer.uid)
    }

    pub fn share_socket(&self, path: &Path) -> io::Result<()> {
        let mode = if crate::broker::active() {
            0o666
        } else if self.group.is_some() {
            0o660
        } else {
            0o600
        };
        self.share(path, mode)
    }

    pub fn refusal(&self) -> String {
        match &self.group {
            None => message("refused: the caller runs as a different user", &[]),
            Some((group, _)) => message(
                "refused: the caller is neither the service user nor a member of group {group}",
                &[("group", group.clone())],
            ),
        }
    }

    pub fn share(&self, path: &Path, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let held = not_followed(path)?;
        if let Some((name, group)) = &self.group {
            let changed = unsafe {
                libc::fchownat(
                    held.as_raw_fd(),
                    c"".as_ptr(),
                    libc::uid_t::MAX,
                    *group,
                    libc::AT_EMPTY_PATH,
                )
            };
            if changed != 0 {
                let error = io::Error::last_os_error();
                return Err(io::Error::other(message(
                    "cannot give {path} to the socket group {group}: {error}; the service user must be a member of that group",
                    &[
                        ("path", path.display().to_string()),
                        ("group", name.clone()),
                        ("error", error.to_string()),
                    ],
                )));
            }
        }
        std::fs::set_permissions(
            format!("/proc/self/fd/{}", held.as_raw_fd()),
            std::fs::Permissions::from_mode(mode),
        )
    }
}

fn not_followed(path: &Path) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let text = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let raw = unsafe {
        libc::open(
            text.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let held = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
    let mut found: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(held.as_raw_fd(), &mut found) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if found.st_mode & libc::S_IFMT == libc::S_IFLNK {
        return Err(io::Error::other(message(
            "{path} is a link; a shared path is never a link",
            &[("path", path.display().to_string())],
        )));
    }
    Ok(held)
}

static SHARED: std::sync::OnceLock<Policy> = std::sync::OnceLock::new();

pub fn install(policy: Policy) {
    let _ = SHARED.set(policy);
}

const SUPERVISOR_OPTION: &str = "--socket-group";

pub fn supervisor_arguments() -> Vec<String> {
    match &shared().group {
        Some((name, id)) => vec![SUPERVISOR_OPTION.to_owned(), format!("{id}:{name}")],
        None => Vec::new(),
    }
}

pub fn adopt(arguments: &[String]) {
    let mut policy = Policy::private();
    policy.group = arguments
        .windows(2)
        .find(|pair| pair[0] == SUPERVISOR_OPTION)
        .and_then(|pair| pair[1].split_once(':'))
        .and_then(|(id, name)| Some((name.to_owned(), id.parse().ok()?)));
    install(policy);
}

pub fn shared() -> &'static Policy {
    SHARED.get_or_init(Policy::current)
}

pub fn enter(uid: u32) {
    ACTOR.with(|actor| actor.set(Some(uid)));
}

pub fn begin_service() {
    SERVICE.store(true, std::sync::atomic::Ordering::SeqCst);
    enter_service();
}

pub fn enter_service() {
    enter(unsafe { libc::geteuid() });
}

fn unrecorded(in_service: bool) -> u32 {
    debug_assert!(
        !in_service,
        "the actor was asked on thread {} of the service, where none was recorded",
        std::thread::current().name().unwrap_or("without a name")
    );
    if in_service {
        NOBODY
    } else {
        unsafe { libc::geteuid() }
    }
}

pub fn actor_uid() -> u32 {
    ACTOR
        .with(Cell::get)
        .unwrap_or_else(|| unrecorded(SERVICE.load(std::sync::atomic::Ordering::SeqCst)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_the_service_an_unrecorded_actor_is_the_running_user() {
        assert_eq!(unrecorded(false), unsafe { libc::geteuid() });
    }

    #[test]
    #[should_panic(expected = "the actor was asked on thread nameless-probe of the service")]
    fn in_the_service_an_unrecorded_actor_names_the_thread() {
        let asked = std::thread::Builder::new()
            .name("nameless-probe".to_owned())
            .spawn(|| unrecorded(true))
            .map(|thread| thread.join());
        if let Ok(Err(payload)) = asked {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn a_link_in_the_place_of_a_shared_path_is_refused_and_not_followed() {
        use std::os::unix::fs::PermissionsExt;
        let place = std::env::temp_dir().join(format!("job-share-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&place);
        let target = place.join("target");
        let link = place.join("link");
        assert!(std::fs::write(&target, b"x").is_ok());
        assert!(std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).is_ok());
        let _ = std::fs::remove_file(&link);
        assert!(std::os::unix::fs::symlink(&target, &link).is_ok());
        let shared = Policy::private().share(&link, 0o666);
        let mode = std::fs::metadata(&target).map(|found| found.permissions().mode() & 0o777);
        let plain = Policy::private().share(&target, 0o640);
        let after = std::fs::metadata(&target).map(|found| found.permissions().mode() & 0o777);
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_dir(&place);
        assert!(shared.is_err_and(|error| error.to_string().contains("is a link")));
        assert_eq!(mode.ok(), Some(0o600));
        assert!(plain.is_ok());
        assert_eq!(after.ok(), Some(0o640));
    }

    #[test]
    fn a_number_that_names_another_group_is_refused_with_both() {
        assert_eq!(numbered("961", 961, None).ok(), Some(961));
        assert_eq!(numbered("961", 961, Some(961)).ok(), Some(961));
        let refused = numbered("961", 961, Some(5)).map_err(|error| error.to_string());
        assert!(refused.is_err_and(|text| text.contains("gid 961") && text.contains("gid 5")));
    }

    #[test]
    fn a_recorded_actor_is_the_one_asked_for() {
        let seen = std::thread::spawn(|| {
            enter(4242);
            let entered = actor_uid();
            enter_service();
            (entered, actor_uid())
        })
        .join()
        .ok();
        assert_eq!(seen, Some((4242, unsafe { libc::geteuid() })));
    }
}
