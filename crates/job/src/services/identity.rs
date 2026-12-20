use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    #[serde(default)]
    pub groups: Vec<u32>,
    pub home: PathBuf,
    #[serde(default)]
    pub capabilities: Vec<u32>,
}

const CAPABILITIES: [(&str, u32); 41] = [
    ("CAP_CHOWN", 0),
    ("CAP_DAC_OVERRIDE", 1),
    ("CAP_DAC_READ_SEARCH", 2),
    ("CAP_FOWNER", 3),
    ("CAP_FSETID", 4),
    ("CAP_KILL", 5),
    ("CAP_SETGID", 6),
    ("CAP_SETUID", 7),
    ("CAP_SETPCAP", 8),
    ("CAP_LINUX_IMMUTABLE", 9),
    ("CAP_NET_BIND_SERVICE", 10),
    ("CAP_NET_BROADCAST", 11),
    ("CAP_NET_ADMIN", 12),
    ("CAP_NET_RAW", 13),
    ("CAP_IPC_LOCK", 14),
    ("CAP_IPC_OWNER", 15),
    ("CAP_SYS_MODULE", 16),
    ("CAP_SYS_RAWIO", 17),
    ("CAP_SYS_CHROOT", 18),
    ("CAP_SYS_PTRACE", 19),
    ("CAP_SYS_PACCT", 20),
    ("CAP_SYS_ADMIN", 21),
    ("CAP_SYS_BOOT", 22),
    ("CAP_SYS_NICE", 23),
    ("CAP_SYS_RESOURCE", 24),
    ("CAP_SYS_TIME", 25),
    ("CAP_SYS_TTY_CONFIG", 26),
    ("CAP_MKNOD", 27),
    ("CAP_LEASE", 28),
    ("CAP_AUDIT_WRITE", 29),
    ("CAP_AUDIT_CONTROL", 30),
    ("CAP_SETFCAP", 31),
    ("CAP_MAC_OVERRIDE", 32),
    ("CAP_MAC_ADMIN", 33),
    ("CAP_SYSLOG", 34),
    ("CAP_WAKE_ALARM", 35),
    ("CAP_BLOCK_SUSPEND", 36),
    ("CAP_AUDIT_READ", 37),
    ("CAP_PERFMON", 38),
    ("CAP_BPF", 39),
    ("CAP_CHECKPOINT_RESTORE", 40),
];

pub fn capability(name: &str) -> Result<u32, String> {
    let upper = name.trim().to_ascii_uppercase();
    let full = if upper.starts_with("CAP_") {
        upper
    } else {
        format!("CAP_{upper}")
    };
    CAPABILITIES
        .iter()
        .find(|(known, _)| *known == full)
        .map(|(_, number)| *number)
        .ok_or_else(|| format!("{name} is not a capability such as CAP_NET_ADMIN"))
}

pub fn capability_name(number: u32) -> String {
    CAPABILITIES
        .iter()
        .find(|(_, known)| *known == number)
        .map_or_else(|| number.to_string(), |(name, _)| (*name).to_owned())
}

fn fields(line: &str) -> Vec<&str> {
    line.split(':').collect()
}

pub fn resolve_in(
    passwd: &str,
    group: &str,
    user: &str,
    capabilities: &[String],
) -> Result<Identity, String> {
    let entry = passwd
        .lines()
        .map(fields)
        .find(|f| f.first() == Some(&user))
        .ok_or_else(|| format!("the user {user} does not exist in /etc/passwd"))?;
    let number = |index: usize, what: &str| -> Result<u32, String> {
        entry
            .get(index)
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| format!("the {what} of {user} in /etc/passwd is not a number"))
    };
    let uid = number(2, "uid")?;
    let gid = number(3, "gid")?;
    let home = PathBuf::from(entry.get(5).copied().unwrap_or("/"));
    let groups: Vec<u32> = group
        .lines()
        .map(fields)
        .filter(|f| {
            f.get(3)
                .is_some_and(|members| members.split(',').any(|member| member == user))
        })
        .filter_map(|f| f.get(2).and_then(|text| text.parse().ok()))
        .collect();
    Ok(Identity {
        name: user.to_owned(),
        uid,
        gid,
        groups: supplementary(groups, gid),
        home,
        capabilities: numbered(capabilities)?,
    })
}

fn supplementary(mut groups: Vec<u32>, gid: u32) -> Vec<u32> {
    groups.retain(|number| *number != gid);
    groups.sort_unstable();
    groups.dedup();
    groups
}

fn numbered(capabilities: &[String]) -> Result<Vec<u32>, String> {
    let mut numbers = capabilities
        .iter()
        .map(|name| capability(name))
        .collect::<Result<Vec<u32>, String>>()?;
    numbers.sort_unstable();
    numbers.dedup();
    Ok(numbers)
}

fn system() -> &'static Path {
    Path::new("/")
}

fn of_entry(entry: &crate::users::Entry, capabilities: &[String]) -> Result<Identity, String> {
    Ok(Identity {
        name: entry.name.to_string_lossy().into_owned(),
        uid: entry.uid,
        gid: entry.gid,
        groups: supplementary(crate::users::groups_of(entry), entry.gid),
        home: entry.home.clone(),
        capabilities: numbered(capabilities)?,
    })
}

pub fn resolve_uid(root: &Path, uid: u32) -> Result<Identity, String> {
    if root == system() {
        let entry = crate::users::by_uid(uid)
            .ok_or_else(|| format!("uid {uid} has no account, so no Job can run as it"))?;
        return of_entry(&entry, &[]);
    }
    let passwd = std::fs::read_to_string(root.join("etc/passwd"))
        .map_err(|error| format!("/etc/passwd: {error}"))?;
    let name = passwd
        .lines()
        .find_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            (fields.get(2)?.parse::<u32>().ok()? == uid)
                .then(|| fields.first().map(|n| (*n).to_owned()))?
        })
        .ok_or_else(|| format!("uid {uid} has no entry in /etc/passwd, so no Job can run as it"))?;
    resolve(root, &name, &[])
}

pub fn resolve(root: &Path, user: &str, capabilities: &[String]) -> Result<Identity, String> {
    if root == system() {
        let entry =
            crate::users::by_name(user).ok_or_else(|| format!("the user {user} has no account"))?;
        return of_entry(&entry, capabilities);
    }
    let read = |name: &str| {
        std::fs::read_to_string(root.join(name))
            .map_err(|error| format!("{}: {error}", root.join(name).display()))
    };
    resolve_in(
        &read("etc/passwd")?,
        &read("etc/group")?,
        user,
        capabilities,
    )
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const CAPABILITY_VERSION_3: u32 = 0x2008_0522;
const HIGHEST_CAPABILITY: u32 = 63;
const CAP_SETPCAP: u32 = 8;

fn bounding_order() -> impl Iterator<Item = u32> {
    (0..=HIGHEST_CAPABILITY)
        .filter(|number| *number != CAP_SETPCAP)
        .chain([CAP_SETPCAP])
}

pub struct Prepared {
    uid: u32,
    gid: u32,
    groups: Vec<libc::gid_t>,
    capabilities: Vec<u32>,
}

impl Prepared {
    pub fn new(identity: &Identity) -> Prepared {
        Prepared {
            uid: identity.uid,
            gid: identity.gid,
            groups: identity.groups.clone(),
            capabilities: identity.capabilities.clone(),
        }
    }

    fn kept(&self, number: u32) -> bool {
        self.capabilities.contains(&number)
    }

    fn reduces_bounding(&self) -> bool {
        self.uid == 0
    }

    pub fn apply(&self) -> std::io::Result<()> {
        let fail = || Err(std::io::Error::last_os_error());
        let control = |option: libc::c_int, second: libc::c_ulong, third: libc::c_ulong| {
            // SAFETY: every option passed here takes numbers only and touches no memory.
            if unsafe {
                libc::prctl(
                    option,
                    second,
                    third,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                )
            } != 0
            {
                return fail();
            }
            Ok(())
        };
        for number in bounding_order().filter(|_| self.reduces_bounding()) {
            if !self.kept(number)
                && let Err(error) = control(libc::PR_CAPBSET_DROP, number as libc::c_ulong, 0)
                && error.raw_os_error() != Some(libc::EINVAL)
            {
                return Err(error);
            }
        }
        // SAFETY: self.groups is a slice of self.groups.len() ids that lives until the call returns.
        if unsafe { libc::setgroups(self.groups.len(), self.groups.as_ptr()) } != 0 {
            return fail();
        }
        // SAFETY: setresgid takes numbers only.
        if unsafe { libc::setresgid(self.gid, self.gid, self.gid) } != 0 {
            return fail();
        }
        control(libc::PR_SET_KEEPCAPS, 1, 0)?;
        // SAFETY: setresuid takes numbers only.
        if unsafe { libc::setresuid(self.uid, self.uid, self.uid) } != 0 {
            return fail();
        }
        let mut data = [CapData::default(); 2];
        for number in &self.capabilities {
            let slot = (*number / 32) as usize;
            let bit = 1u32 << (*number % 32);
            if let Some(entry) = data.get_mut(slot) {
                entry.effective |= bit;
                entry.permitted |= bit;
                entry.inheritable |= bit;
            }
        }
        let header = CapHeader {
            version: CAPABILITY_VERSION_3,
            pid: 0,
        };
        // SAFETY: header is a version 3 header and data holds the two entries that version reads; both live until the call returns.
        if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } != 0 {
            return fail();
        }
        control(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong,
            0,
        )?;
        for number in &self.capabilities {
            control(
                libc::PR_CAP_AMBIENT,
                libc::PR_CAP_AMBIENT_RAISE as libc::c_ulong,
                *number as libc::c_ulong,
            )?;
        }
        control(libc::PR_SET_KEEPCAPS, 0, 0)?;
        if self.uid != 0 {
            control(libc::PR_SET_NO_NEW_PRIVS, 1, 0)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str =
        "root:x:0:0::/root:/bin/bash\njobscan:x:961:961::/var/lib/job-scan:/usr/bin/nologin\n";
    const GROUP: &str =
        "root:x:0:root\nwheel:x:998:jobscan,alice\njobscan:x:961:\nlog:x:19:jobscan\n";

    #[test]
    fn a_user_resolves_to_its_numbers_home_and_supplementary_groups() {
        let found = resolve_in(PASSWD, GROUP, "jobscan", &[]);
        assert_eq!(
            found,
            Ok(Identity {
                name: "jobscan".to_owned(),
                uid: 961,
                gid: 961,
                groups: vec![19, 998],
                home: PathBuf::from("/var/lib/job-scan"),
                capabilities: Vec::new(),
            })
        );
    }

    #[test]
    fn capabilities_are_named_with_or_without_the_prefix() {
        let found = resolve_in(
            PASSWD,
            GROUP,
            "root",
            &[
                "net_admin".to_owned(),
                "CAP_NET_RAW".to_owned(),
                "CAP_NET_ADMIN".to_owned(),
            ],
        );
        assert_eq!(
            found.map(|identity| identity.capabilities),
            Ok(vec![12, 13])
        );
        assert!(capability("CAP_NOT_ONE").is_err());
        assert_eq!(capability_name(10), "CAP_NET_BIND_SERVICE");
    }

    #[test]
    fn at_the_system_root_an_unknown_user_is_asked_of_the_name_service() {
        let refused = resolve(Path::new("/"), "no-such-user-of-job", &[]);
        assert_eq!(
            refused,
            Err("the user no-such-user-of-job has no account".to_owned())
        );
    }

    #[test]
    fn at_the_system_root_a_user_has_every_group_the_process_holds() {
        let own = job_sys::ids::euid();
        let found = resolve_uid(Path::new("/"), own);
        let mut held = vec![0 as libc::gid_t; 256];
        // SAFETY: held has room for 256 ids.
        let count = unsafe { libc::getgroups(256, held.as_mut_ptr()) };
        held.truncate(usize::try_from(count).unwrap_or(0));
        let primary = found
            .as_ref()
            .map(|identity| identity.gid)
            .unwrap_or_default();
        let groups = found
            .as_ref()
            .map(|identity| identity.groups.clone())
            .unwrap_or_default();
        assert_eq!(found.map(|identity| identity.uid), Ok(own));
        for gid in supplementary(held, primary) {
            assert!(groups.contains(&gid), "{gid} not in {groups:?}");
        }
    }

    #[test]
    fn another_root_is_resolved_from_its_own_files() {
        let tree = std::env::temp_dir().join(format!("job-identity-{}", std::process::id()));
        let _ = std::fs::create_dir_all(tree.join("etc"));
        assert!(std::fs::write(tree.join("etc/passwd"), PASSWD).is_ok());
        assert!(std::fs::write(tree.join("etc/group"), GROUP).is_ok());
        let found = resolve(&tree, "jobscan", &[]).map(|identity| (identity.uid, identity.groups));
        let missing = resolve(&tree, "nobody", &[]);
        let _ = std::fs::remove_file(tree.join("etc/passwd"));
        let _ = std::fs::remove_file(tree.join("etc/group"));
        let _ = std::fs::remove_dir(tree.join("etc"));
        let _ = std::fs::remove_dir(&tree);
        assert_eq!(found, Ok((961, vec![19, 998])));
        assert!(missing.is_err_and(|text| text.ends_with("in /etc/passwd")));
    }

    #[test]
    fn the_bounding_set_is_dropped_up_to_63_with_setpcap_last() {
        let order: Vec<u32> = bounding_order().collect();
        assert_eq!(order.len(), 64);
        assert_eq!(order.last(), Some(&CAP_SETPCAP));
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..=63).collect::<Vec<u32>>());
    }

    #[test]
    fn only_an_identity_without_no_new_privs_has_its_bounding_set_reduced() {
        let identity = |uid| Prepared {
            uid,
            gid: uid,
            groups: Vec::new(),
            capabilities: Vec::new(),
        };
        assert!(identity(0).reduces_bounding());
        assert!(!identity(1000).reduces_bounding());
    }

    #[test]
    fn an_unknown_user_is_refused_with_its_name() {
        assert_eq!(
            resolve_in(PASSWD, GROUP, "nobody", &[]),
            Err("the user nobody does not exist in /etc/passwd".to_owned())
        );
    }
}
