pub mod channels;
pub mod history;
pub mod mandate;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

pub const PEER_LABEL: &str = "peer";

pub const SESSION_LABEL: &str = "session";

pub const MANAGEMENT_LABEL: &str = "management";

pub const LOCAL_LABEL: &str = "local";

fn address_of(hex: &str) -> Option<std::net::IpAddr> {
    match hex.len() {
        8 => {
            let word = u32::from_str_radix(hex, 16).ok()?;
            Some(std::net::IpAddr::V4(std::net::Ipv4Addr::from(
                word.swap_bytes(),
            )))
        }
        32 => {
            let mut bytes = [0u8; 16];
            for (index, chunk) in bytes.chunks_mut(4).enumerate() {
                let word = u32::from_str_radix(hex.get(index * 8..index * 8 + 8)?, 16).ok()?;
                chunk.copy_from_slice(&word.to_le_bytes());
            }
            let address = std::net::Ipv6Addr::from(bytes);
            Some(match address.to_ipv4_mapped() {
                Some(v4) => std::net::IpAddr::V4(v4),
                None => std::net::IpAddr::V6(address),
            })
        }
        _ => None,
    }
}

pub fn local_in(table: &str, inodes: &[u64]) -> Option<std::net::IpAddr> {
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let inode: u64 = fields.get(9)?.parse().ok()?;
        if !inodes.contains(&inode) || fields.get(3) != Some(&"01") {
            return None;
        }
        let (address, _) = fields.get(1)?.split_once(':')?;
        address_of(address)
    })
}

pub fn local_of(pid: i32) -> Option<String> {
    let inodes: Vec<u64> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()?
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .filter_map(|link| {
            link.to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse()
                .ok()
        })
        .collect();
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .find_map(|table| {
            local_in(&std::fs::read_to_string(table).ok()?, &inodes)
                .map(|address| address.to_string())
        })
}

pub const CARRIED_LABEL: &str = "carried";

pub fn carried(job: &crate::model::Job) -> bool {
    job.spec.declared.labels.contains_key(CARRIED_LABEL)
}

pub const CARRIED_ENVIRONMENT: [&str; 7] = [
    "JOB_SYSTEM",
    "JOB_STATE_DIR",
    "JOB_RUNTIME_DIR",
    "JOB_CONFIG",
    "JOB_CACHE_DIR",
    "JOB_CGROUP_ROOT",
    "XDG_RUNTIME_DIR",
];

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portal: Option<PathBuf>,
}

impl Settings {
    pub fn unset(&self) -> bool {
        !self.required && self.idle_minutes.is_none() && self.portal.is_none()
    }
}

pub const IDLE_MINUTES: u32 = 20;

static REQUIRED: AtomicBool = AtomicBool::new(false);
static PORTAL: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);
static IDLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(IDLE_MINUTES);

thread_local! {
    static MANAGED: Cell<bool> = const { Cell::new(false) };
}

pub fn require(settings: &Settings) {
    REQUIRED.store(settings.required, Ordering::Relaxed);
    *PORTAL
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = settings.portal.clone();
    IDLE.store(
        settings.idle_minutes.unwrap_or(IDLE_MINUTES),
        Ordering::Relaxed,
    );
}

pub fn portal() -> Option<PathBuf> {
    PORTAL
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

pub fn idle() -> Option<std::time::Duration> {
    match IDLE.load(Ordering::Relaxed) {
        0 => None,
        minutes => Some(std::time::Duration::from_secs(u64::from(minutes) * 60)),
    }
}

pub fn required() -> bool {
    REQUIRED.load(Ordering::Relaxed)
}

pub fn enter(managed: bool) {
    MANAGED.with(|current| current.set(managed));
}

pub fn administers(uid: u32) -> bool {
    granted(
        required(),
        crate::durability::peer::current().map(|peer| peer.uid),
        MANAGED.with(Cell::get),
        uid,
    )
}

fn granted(required: bool, peer: Option<u32>, managed: bool, uid: u32) -> bool {
    !required || peer != Some(uid) || managed
}

pub fn job_of(cgroup: &str) -> Option<u64> {
    cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .and_then(|path| {
            path.split('/')
                .skip_while(|part| *part != "jobs")
                .nth(1)
                .and_then(|word| word.parse().ok())
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    NotPortal,
    NotAdmin,
    NotLoginShell,
    NoTerminal,
    LocalPeer,
    Claimed,
    NoGuard,
    Gone,
    Unreadable,
    NotServer,
    NoMandate,
}

impl Condition {
    pub fn word(self) -> &'static str {
        match self {
            Condition::NotPortal => "not_portal",
            Condition::NotAdmin => "not_admin",
            Condition::NotLoginShell => "not_login_shell",
            Condition::NoTerminal => "no_terminal",
            Condition::LocalPeer => "local_peer",
            Condition::Claimed => "claimed",
            Condition::NoGuard => "no_guard",
            Condition::Gone => "gone",
            Condition::Unreadable => "unreadable",
            Condition::NotServer => "not_server",
            Condition::NoMandate => "no_mandate",
        }
    }
}

fn own_addresses() -> Vec<std::net::IpAddr> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: list is a pointer that lives until the call returns, which the call sets to its own list.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return found;
    }
    let mut entry = list;
    while !entry.is_null() {
        // SAFETY: entry is a non-null node of the list getifaddrs made, which stays valid until freeifaddrs.
        let address = unsafe { (*entry).ifa_addr };
        if !address.is_null() {
            // SAFETY: address is a non-null sockaddr of the list, valid until freeifaddrs.
            match i32::from(unsafe { (*address).sa_family }) {
                libc::AF_INET => {
                    // SAFETY: an AF_INET entry's address is a sockaddr_in, valid until freeifaddrs.
                    let v4 = unsafe { &*address.cast::<libc::sockaddr_in>() };
                    found.push(std::net::IpAddr::from(
                        u32::from_be(v4.sin_addr.s_addr).to_be_bytes(),
                    ));
                }
                libc::AF_INET6 => {
                    // SAFETY: an AF_INET6 entry's address is a sockaddr_in6, valid until freeifaddrs.
                    let v6 = unsafe { &*address.cast::<libc::sockaddr_in6>() };
                    found.push(std::net::IpAddr::from(v6.sin6_addr.s6_addr));
                }
                _ => {}
            }
        }
        // SAFETY: entry is a non-null node of the list, valid until freeifaddrs.
        entry = unsafe { (*entry).ifa_next };
    }
    // SAFETY: list came from getifaddrs, is freed once, and no pointer into it is used after this.
    unsafe { libc::freeifaddrs(list) };
    found
}

pub fn remote_of(peer: &str, own: &[std::net::IpAddr]) -> bool {
    let text = peer.split('%').next().unwrap_or(peer);
    let Ok(address) = text.parse::<std::net::IpAddr>() else {
        return false;
    };
    let address = match address {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
        v4 => v4,
    };
    !address.is_loopback() && !address.is_unspecified() && !own.contains(&address)
}

pub fn remote(peer: &str) -> bool {
    remote_of(peer, &own_addresses())
}

fn field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .map(str::trim)
}

pub fn guarded(status: &str) -> bool {
    field(status, "Seccomp:") == Some("2") && field(status, "NoNewPrivs:") == Some("1")
}

pub struct Stat {
    pub parent: i32,
    pub group: i32,
    pub terminal: i32,
    pub foreground: i32,
}

pub fn stat(text: &str) -> Option<Stat> {
    let after = &text[text.rfind(')')? + 1..];
    let fields: Vec<&str> = after.split_whitespace().collect();
    let number = |index: usize| fields.get(index)?.parse::<i32>().ok();
    Some(Stat {
        parent: number(1)?,
        group: number(2)?,
        terminal: number(4)?,
        foreground: number(5)?,
    })
}

fn is_terminal(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.starts_with("/dev/pts/") || text.starts_with("/dev/tty") || text == "/dev/console"
}

pub fn same_terminal(standard: &[Option<PathBuf>; 3]) -> Option<PathBuf> {
    let first = standard[0].as_ref()?;
    (is_terminal(first) && standard.iter().all(|path| path.as_ref() == Some(first)))
        .then(|| first.clone())
}

pub struct Process {
    pub executable: Option<PathBuf>,
    pub status: String,
    pub stat: Option<Stat>,
    pub standard: [Option<PathBuf>; 3],
}

pub fn read(pid: i32) -> Process {
    if crate::broker::active() {
        return brokered(pid);
    }
    let base = PathBuf::from(format!("/proc/{pid}"));
    let link = |name: &str| std::fs::read_link(base.join(name)).ok();
    Process {
        executable: link("exe"),
        status: std::fs::read_to_string(base.join("status")).unwrap_or_default(),
        stat: std::fs::read_to_string(base.join("stat"))
            .ok()
            .and_then(|text| stat(&text)),
        standard: [link("fd/0"), link("fd/1"), link("fd/2")],
    }
}

fn brokered(pid: i32) -> Process {
    use std::os::unix::ffi::OsStringExt;
    let facts = crate::procs::stat_of(pid)
        .and_then(|found| crate::broker::portal(pid, found.start_ticks).ok());
    let Some([exe, status, stat_text, zero, one, two]) = facts else {
        return Process {
            executable: None,
            status: String::new(),
            stat: None,
            standard: [None, None, None],
        };
    };
    let path = |bytes: Option<Vec<u8>>| {
        bytes.map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    };
    let text =
        |bytes: Option<Vec<u8>>| bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    Process {
        executable: path(exe),
        status: text(status).unwrap_or_default(),
        stat: text(stat_text).and_then(|text| stat(&text)),
        standard: [path(zero), path(one), path(two)],
    }
}

pub fn portal_conditions(process: &Process, portal: &Path) -> Result<PathBuf, Condition> {
    if process.executable.is_none() && process.stat.is_none() {
        return Err(Condition::Unreadable);
    }
    if process.executable.as_deref() != Some(portal) {
        return Err(Condition::NotPortal);
    }
    if !guarded(&process.status) {
        return Err(Condition::NoGuard);
    }
    let terminal = same_terminal(&process.standard).ok_or(Condition::NoTerminal)?;
    let stat = process.stat.as_ref().ok_or(Condition::Gone)?;
    if stat.terminal == 0 || stat.foreground != stat.group {
        return Err(Condition::NoTerminal);
    }
    Ok(terminal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(executable: &str, status: &str, stat_line: &str, fds: [&str; 3]) -> Process {
        Process {
            executable: Some(PathBuf::from(executable)),
            status: status.to_owned(),
            stat: stat(stat_line),
            standard: fds.map(|path| Some(PathBuf::from(path))),
        }
    }

    const PORTAL: &str = "/usr/bin/portal";
    const GUARDED: &str = "Name:\tportal\nNoNewPrivs:\t1\nSeccomp:\t2\n";
    const FOREGROUND: &str = "812 (portal) S 811 812 812 34816 812 4194560 0 0";

    #[test]
    fn a_guarded_portal_in_the_foreground_of_its_terminal_passes() {
        let shell = process(PORTAL, GUARDED, FOREGROUND, ["/dev/pts/3"; 3]);
        assert_eq!(
            portal_conditions(&shell, Path::new(PORTAL)),
            Ok(PathBuf::from("/dev/pts/3"))
        );
    }

    #[test]
    fn each_condition_of_the_process_refuses_with_its_name() {
        let named = |shell: Process| portal_conditions(&shell, Path::new(PORTAL)).err();
        assert_eq!(
            named(Process {
                executable: None,
                status: String::new(),
                stat: None,
                standard: [None, None, None],
            }),
            Some(Condition::Unreadable)
        );
        assert_eq!(
            named(process(
                "/usr/bin/bash",
                GUARDED,
                FOREGROUND,
                ["/dev/pts/3"; 3]
            )),
            Some(Condition::NotPortal)
        );
        assert_eq!(
            named(process(
                PORTAL,
                "NoNewPrivs:\t1\nSeccomp:\t0\n",
                FOREGROUND,
                ["/dev/pts/3"; 3]
            )),
            Some(Condition::NoGuard)
        );
        assert_eq!(
            named(process(
                PORTAL,
                GUARDED,
                FOREGROUND,
                ["pipe:[123]", "/dev/pts/3", "/dev/pts/3"]
            )),
            Some(Condition::NoTerminal)
        );
        assert_eq!(
            named(process(
                PORTAL,
                GUARDED,
                "812 (x s h) S 811 812 812 34816 900 0",
                ["/dev/pts/3"; 3]
            )),
            Some(Condition::NoTerminal)
        );
    }

    #[test]
    fn a_login_from_the_machine_itself_or_from_a_name_is_not_remote() {
        let own = ["203.0.113.39".parse().unwrap()];
        assert!(remote_of("198.51.100.42", &own));
        assert!(!remote_of("203.0.113.39", &own));
        assert!(!remote_of("127.0.0.1", &own));
        assert!(!remote_of("::1", &own));
        assert!(!remote_of("::ffff:127.0.0.1", &own));
        assert!(!remote_of("::ffff:203.0.113.39", &own));
        assert!(!remote_of("host.example", &own));
        assert!(remote_of("fe80::1%eth0", &own));
    }

    #[test]
    fn a_command_name_with_parentheses_does_not_shift_the_fields() {
        let read = stat("77 (a) b) c) S 1 77 70 0 -1 0").unwrap();
        assert_eq!((read.parent, read.group, read.terminal), (1, 77, 0));
    }

    #[test]
    fn an_admin_outside_the_channel_administers_only_when_it_is_not_required() {
        assert!(granted(false, Some(1000), false, 1000));
        assert!(!granted(true, Some(1000), false, 1000));
        assert!(granted(true, Some(1000), true, 1000));
        assert!(granted(true, Some(1000), false, 1001));
        assert!(granted(true, None, false, 1000));
        assert_eq!(job_of("0::/job/jobs/812/workload\n"), Some(812));
        assert_eq!(job_of("0::/user.slice\n"), None);
        let config =
            crate::config::Config::parse("schema_version = 1\n[management]\nrequired = true\n")
                .unwrap();
        assert!(config.management.required);
    }

    #[test]
    fn the_local_address_of_an_established_socket_is_read_from_the_tables() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 270200C0:0016 440200C0:C3A2 01 00000000:00000000 02:00095E6C 00000000     0        0 4711 2 0\n   1: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 99 1 0\n";
        assert_eq!(local_in(tcp, &[4711]), Some("192.0.2.39".parse().unwrap()));
        assert_eq!(local_in(tcp, &[99]), None);
        let tcp6 = "  sl  local_address remote_address st\n   0: 0000000000000000FFFF0000270200C0:0016 0000000000000000FFFF0000440200C0:C3A2 01 00000000:00000000 02:00095E6C 00000000     0        0 812 2 0\n";
        assert_eq!(local_in(tcp6, &[812]), Some("192.0.2.39".parse().unwrap()));
    }
}
