use std::fmt;
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const FIRST: RawFd = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Udp,
    Tcp,
    Unix,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Address {
    Ip(SocketAddr),
    Path(PathBuf),
}

impl fmt::Display for Address {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Address::Ip(address) => write!(formatter, "{address}"),
            Address::Path(path) => write!(formatter, "{}", path.display()),
        }
    }
}

pub const UNIX_MODE: u32 = 0o600;

const SOCKET_DIRECTORY_MODE: u32 = 0o755;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SocketOption {
    Broadcast,
    IpPktinfo,
    Ipv6Recvpktinfo,
    Reuseaddr,
    Freebind,
    Reuseport,
    PmtudiscOmit,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub name: String,
    pub kind: Transport,
    pub address: String,
    #[serde(default)]
    pub options: Vec<SocketOption>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Socket {
    pub name: String,
    pub kind: Transport,
    pub address: Address,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<SocketOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

impl SocketOption {
    fn word(self) -> &'static str {
        match self {
            SocketOption::Broadcast => "broadcast",
            SocketOption::IpPktinfo => "ip_pktinfo",
            SocketOption::Ipv6Recvpktinfo => "ipv6_recvpktinfo",
            SocketOption::Reuseaddr => "reuseaddr",
            SocketOption::Freebind => "freebind",
            SocketOption::Reuseport => "reuseport",
            SocketOption::PmtudiscOmit => "pmtudisc_omit",
        }
    }

    fn fits(self, kind: Transport, address: &Address) -> bool {
        let Address::Ip(address) = address else {
            return false;
        };
        match self {
            SocketOption::Broadcast | SocketOption::IpPktinfo => {
                kind == Transport::Udp && address.is_ipv4()
            }
            SocketOption::Ipv6Recvpktinfo => kind == Transport::Udp && address.is_ipv6(),
            SocketOption::Reuseaddr => kind == Transport::Udp,
            SocketOption::Freebind | SocketOption::Reuseport => {
                matches!(kind, Transport::Udp | Transport::Tcp)
            }
            SocketOption::PmtudiscOmit => kind == Transport::Udp,
        }
    }

    fn level_name_value(self, ipv6: bool) -> (libc::c_int, libc::c_int, libc::c_int) {
        match self {
            SocketOption::Broadcast => (libc::SOL_SOCKET, libc::SO_BROADCAST, 1),
            SocketOption::IpPktinfo => (libc::IPPROTO_IP, libc::IP_PKTINFO, 1),
            SocketOption::Ipv6Recvpktinfo => (libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO, 1),
            SocketOption::Reuseaddr => (libc::SOL_SOCKET, libc::SO_REUSEADDR, 1),
            SocketOption::Reuseport => (libc::SOL_SOCKET, libc::SO_REUSEPORT, 1),
            SocketOption::Freebind if ipv6 => (libc::IPPROTO_IPV6, libc::IPV6_FREEBIND, 1),
            SocketOption::Freebind => (libc::IPPROTO_IP, libc::IP_FREEBIND, 1),
            SocketOption::PmtudiscOmit if ipv6 => (
                libc::IPPROTO_IPV6,
                libc::IPV6_MTU_DISCOVER,
                libc::IPV6_PMTUDISC_OMIT,
            ),
            SocketOption::PmtudiscOmit => (
                libc::IPPROTO_IP,
                libc::IP_MTU_DISCOVER,
                libc::IP_PMTUDISC_OMIT,
            ),
        }
    }
}

pub fn declare(entries: &[Entry]) -> Result<Vec<Socket>, String> {
    let mut sockets: Vec<Socket> = Vec::new();
    for entry in entries {
        super::check_name(&entry.name).map_err(|message| format!("listen: {message}"))?;
        if sockets.iter().any(|socket| socket.name == entry.name) {
            return Err(format!("listen: the name {} is given twice", entry.name));
        }
        let address = if entry.kind == Transport::Unix {
            Address::Path(socket_path(&entry.address)?)
        } else {
            if entry.mode.is_some() || entry.group.is_some() {
                return Err(format!(
                    "listen: {} is an IP socket; mode and group belong to unix sockets",
                    entry.name
                ));
            }
            Address::Ip(entry.address.parse().map_err(|_| {
                format!(
                    "listen: {} is not an IP address with a port, such as 0.0.0.0:68 or [::]:547",
                    entry.address
                )
            })?)
        };
        let mode = match (entry.kind, &entry.mode) {
            (Transport::Unix, Some(text)) => Some(
                u32::from_str_radix(text.trim_start_matches("0o"), 8)
                    .ok()
                    .filter(|mode| *mode <= 0o777)
                    .ok_or_else(|| {
                        format!(
                            "listen: mode {text} of {} is not a permission in octal, such as 0660",
                            entry.name
                        )
                    })?,
            ),
            (Transport::Unix, None) => Some(UNIX_MODE),
            _ => None,
        };
        if let Some(group) = &entry.group {
            super::check_name(group).map_err(|message| format!("listen: group: {message}"))?;
        }
        for option in &entry.options {
            if !option.fits(entry.kind, &address) {
                return Err(format!(
                    "listen: {} does not apply to {} {}",
                    option.word(),
                    match entry.kind {
                        Transport::Udp => "udp",
                        Transport::Tcp => "tcp",
                        Transport::Unix => "unix",
                    },
                    entry.address
                ));
            }
        }
        let mut options = entry.options.clone();
        options.dedup();
        sockets.push(Socket {
            name: entry.name.clone(),
            kind: entry.kind,
            address,
            options,
            mode,
            group: entry.group.clone(),
        });
    }
    Ok(sockets)
}

pub fn clashes(declared: &[(String, Vec<Socket>)]) -> Vec<(String, String)> {
    let mut seen: Vec<(Transport, &Address, &str)> = Vec::new();
    let mut found = Vec::new();
    for (service, sockets) in declared {
        for socket in sockets {
            if let Some((_, _, other)) = seen
                .iter()
                .find(|(kind, address, _)| *kind == socket.kind && **address == socket.address)
            {
                let kind = match socket.kind {
                    Transport::Udp => "udp",
                    Transport::Tcp => "tcp",
                    Transport::Unix => "unix",
                };
                let reason = format!(
                    "it listens on {kind} {}, which the service {other} declares too; one address and port belongs to one declaration",
                    socket.address
                );
                found.push((service.clone(), reason.clone()));
                if *other != service.as_str() {
                    found.push(((*other).to_owned(), reason.replace(other, service)));
                }
            } else {
                seen.push((socket.kind, &socket.address, service));
            }
        }
    }
    found
}

pub fn names(sockets: &[Socket]) -> String {
    sockets
        .iter()
        .map(|socket| socket.name.as_str())
        .collect::<Vec<_>>()
        .join(":")
}

fn last_error(socket: &Socket, step: &str) -> String {
    let error = std::io::Error::last_os_error();
    let reason = match error.raw_os_error() {
        Some(libc::EADDRINUSE) => "another program listens there".to_owned(),
        Some(libc::EACCES) => "a port below 1024 is bound only by the system service".to_owned(),
        _ => error.to_string(),
    };
    format!(
        "listen {} ({}): {step}: {reason}",
        socket.name, socket.address
    )
}

fn socket_path(text: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(text);
    let plain = path
        .components()
        .skip(1)
        .all(|component| matches!(component, Component::Normal(_)));
    if !plain
        || !path.starts_with("/run")
        || path.parent() == Some(Path::new("/run"))
        || path == Path::new("/run")
    {
        return Err(format!(
            "listen: {text} is not a socket path in a directory under /run, such as /run/cups/cups.sock"
        ));
    }
    if text.len() >= 108 {
        return Err(format!(
            "listen: {text} is longer than a unix socket address holds"
        ));
    }
    Ok(path)
}

fn set(fd: RawFd, level: libc::c_int, name: libc::c_int) -> bool {
    set_to(fd, level, name, 1)
}

fn set_to(fd: RawFd, level: libc::c_int, name: libc::c_int, on: libc::c_int) -> bool {
    // SAFETY: on is a c_int that lives until the call returns, and its size is passed.
    unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            (&on as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        ) == 0
    }
}

fn open(socket: &Socket) -> Result<OwnedFd, String> {
    match &socket.address {
        Address::Ip(address) => open_ip(socket, *address),
        Address::Path(path) => open_unix(socket, path),
    }
}

fn open_unix(socket: &Socket, path: &Path) -> Result<OwnedFd, String> {
    let failed = |step: &str, error: std::io::Error| {
        format!(
            "listen {} ({}): {step}: {error}",
            socket.name,
            path.display()
        )
    };
    let gid = match &socket.group {
        Some(group) => Some(
            crate::service::access::named_group(group)
                .map_err(|error| failed("group", error))?
                .ok_or_else(|| {
                    format!(
                        "listen {} ({}): the group {group} does not exist",
                        socket.name,
                        path.display()
                    )
                })?,
        ),
        None => None,
    };
    if let Some(parent) = path.parent() {
        let made = !parent.exists();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(SOCKET_DIRECTORY_MODE)
            .create(parent)
            .map_err(|error| failed("directory", error))?;
        if made {
            std::fs::set_permissions(
                parent,
                std::fs::Permissions::from_mode(SOCKET_DIRECTORY_MODE),
            )
            .map_err(|error| failed("directory mode", error))?;
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_socket() => std::fs::remove_file(path)
            .map_err(|error| failed("remove the earlier socket", error))?,
        Ok(_) => {
            return Err(format!(
                "listen {} ({}): something other than a socket is there, and the service removes only sockets",
                socket.name,
                path.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed("look", error)),
    }
    let listener =
        std::os::unix::net::UnixListener::bind(path).map_err(|error| failed("bind", error))?;
    if let Some(gid) = gid {
        std::os::unix::fs::lchown(path, Some(0), Some(gid))
            .map_err(|error| failed("group", error))?;
    }
    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(socket.mode.unwrap_or(UNIX_MODE)),
    )
    .map_err(|error| failed("mode", error))?;
    Ok(OwnedFd::from(listener))
}

fn open_ip(socket: &Socket, address: SocketAddr) -> Result<OwnedFd, String> {
    let family = if address.is_ipv4() {
        libc::AF_INET
    } else {
        libc::AF_INET6
    };
    let kind = match socket.kind {
        Transport::Udp => libc::SOCK_DGRAM,
        Transport::Tcp | Transport::Unix => libc::SOCK_STREAM,
    };
    // SAFETY: socket takes numbers only.
    let raw = unsafe { libc::socket(family, kind | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(last_error(socket, "socket"));
    }
    // SAFETY: socket returned raw as a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    if address.is_ipv6() && !set(raw, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY) {
        return Err(last_error(socket, "IPV6_V6ONLY"));
    }
    if socket.kind == Transport::Tcp && !set(raw, libc::SOL_SOCKET, libc::SO_REUSEADDR) {
        return Err(last_error(socket, "SO_REUSEADDR"));
    }
    for option in &socket.options {
        let (level, name, value) = option.level_name_value(address.is_ipv6());
        if !set_to(raw, level, name, value) {
            return Err(last_error(socket, option.word()));
        }
    }
    let bound = match address {
        SocketAddr::V4(address) => {
            let raw_address = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: address.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from(*address.ip()).to_be(),
                },
                sin_zero: [0; 8],
            };
            // SAFETY: raw_address is a sockaddr_in that lives until the call returns, and its size is passed.
            unsafe {
                libc::bind(
                    raw,
                    (&raw_address as *const libc::sockaddr_in).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(address) => {
            let raw_address = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: address.port().to_be(),
                sin6_flowinfo: address.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: address.ip().octets(),
                },
                sin6_scope_id: address.scope_id(),
            };
            // SAFETY: raw_address is a sockaddr_in6 that lives until the call returns, and its size is passed.
            unsafe {
                libc::bind(
                    raw,
                    (&raw_address as *const libc::sockaddr_in6).cast(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if bound != 0 {
        return Err(last_error(socket, "bind"));
    }
    // SAFETY: listen takes numbers only.
    if socket.kind == Transport::Tcp && unsafe { libc::listen(raw, libc::SOMAXCONN) } != 0 {
        return Err(last_error(socket, "listen"));
    }
    Ok(fd)
}

fn moved_above(fd: OwnedFd, floor: RawFd) -> Result<OwnedFd, String> {
    // SAFETY: F_DUPFD_CLOEXEC takes numbers only and leaves fd as it is.
    let raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, floor) };
    if raw < 0 {
        return Err(format!(
            "listen: a descriptor could not be moved: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: fcntl returned raw as a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

pub struct Bound {
    sources: Vec<OwnedFd>,
    placeholders: Vec<OwnedFd>,
}

pub fn bind(sockets: &[Socket]) -> Result<Bound, String> {
    let count = sockets.len() as RawFd;
    let ceiling = FIRST + count;
    let mut sources = Vec::with_capacity(sockets.len());
    for socket in sockets {
        sources.push(moved_above(open(socket)?, ceiling)?);
    }
    let mut placeholders = Vec::new();
    if let Some(first) = sources.first() {
        for target in FIRST..ceiling {
            // SAFETY: F_GETFD takes numbers only.
            if unsafe { libc::fcntl(target, libc::F_GETFD) } < 0 {
                // SAFETY: F_DUPFD_CLOEXEC takes numbers only and leaves first as it is.
                let raw = unsafe { libc::fcntl(first.as_raw_fd(), libc::F_DUPFD_CLOEXEC, target) };
                if raw != target {
                    if raw >= 0 {
                        // SAFETY: fcntl returned raw as a new descriptor that nothing else owns.
                        drop(unsafe { OwnedFd::from_raw_fd(raw) });
                    }
                    return Err(format!(
                        "listen: descriptor {target} could not be held for the service"
                    ));
                }
                // SAFETY: fcntl returned raw as a new descriptor that nothing else owns.
                placeholders.push(unsafe { OwnedFd::from_raw_fd(raw) });
            }
        }
    }
    Ok(Bound {
        sources,
        placeholders,
    })
}

impl Bound {
    pub fn raw(&self) -> Vec<RawFd> {
        self.sources.iter().map(AsRawFd::as_raw_fd).collect()
    }

    pub fn release(self) {
        drop(self.placeholders);
        drop(self.sources);
    }
}

pub fn place(sources: &[RawFd]) -> std::io::Result<()> {
    for (index, source) in sources.iter().enumerate() {
        // SAFETY: place runs in the child before exec, which hands the descriptors from FIRST on over to the service.
        if unsafe { libc::dup2(*source, FIRST + index as RawFd) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, kind: Transport, address: &str, options: &[SocketOption]) -> Entry {
        Entry {
            name: name.to_owned(),
            kind,
            address: address.to_owned(),
            options: options.to_vec(),
            mode: None,
            group: None,
        }
    }

    #[test]
    fn a_unix_socket_lies_in_a_directory_under_run_with_its_own_mode() {
        let mut cups = entry("cups", Transport::Unix, "/run/cups/cups.sock", &[]);
        cups.mode = Some("0666".to_owned());
        let declared = declare(&[cups.clone()]).unwrap();
        assert_eq!(declared[0].mode, Some(0o666));
        assert_eq!(
            declared[0].address,
            Address::Path(PathBuf::from("/run/cups/cups.sock"))
        );
        assert_eq!(
            declare(&[entry("a", Transport::Unix, "/run/a/a.sock", &[])]).unwrap()[0].mode,
            Some(UNIX_MODE)
        );
        for refused in [
            "/run/a.sock",
            "/tmp/a/a.sock",
            "/run/a/../b.sock",
            "run/a/a.sock",
        ] {
            assert!(
                declare(&[entry("a", Transport::Unix, refused, &[])]).is_err(),
                "{refused}"
            );
        }
        cups.mode = Some("1777".to_owned());
        assert!(declare(&[cups]).is_err());
        let mut tcp = entry("ipp", Transport::Tcp, "127.0.0.1:631", &[]);
        tcp.mode = Some("0666".to_owned());
        assert!(declare(&[tcp]).is_err());
        assert!(
            declare(&[entry(
                "a",
                Transport::Unix,
                "/run/a/a.sock",
                &[SocketOption::Broadcast]
            )])
            .is_err()
        );
    }

    #[test]
    fn one_address_and_port_belongs_to_one_declaration() {
        let stub = declare(&[entry(
            "dns",
            Transport::Tcp,
            "127.0.0.53:53",
            &[SocketOption::Reuseport],
        )])
        .unwrap();
        let server = declare(&[
            entry(
                "dns",
                Transport::Tcp,
                "0.0.0.0:53",
                &[SocketOption::Reuseport],
            ),
            entry(
                "dns-udp",
                Transport::Udp,
                "127.0.0.53:53",
                &[SocketOption::Reuseaddr],
            ),
        ])
        .unwrap();
        assert!(
            clashes(&[
                ("stub".to_owned(), stub.clone()),
                ("server".to_owned(), server)
            ])
            .is_empty()
        );
        let copy = clashes(&[
            ("stub".to_owned(), stub.clone()),
            ("other".to_owned(), stub),
        ]);
        assert_eq!(copy.len(), 2);
        assert!(copy[0].1.contains("stub") && copy[1].1.contains("other"));
        assert!(
            declare(&[entry(
                "a",
                Transport::Tcp,
                "[::]:53",
                &[SocketOption::PmtudiscOmit]
            )])
            .is_err()
        );
    }

    #[test]
    fn a_new_socket_directory_is_open_to_all_whatever_the_umask() {
        let base = std::env::temp_dir().join(format!("job-listen-mode-{}", std::process::id()));
        let path = base.join("cups").join("cups.sock");
        let socket: Socket = serde_json::from_str(
            r#"{"name":"cups","kind":"unix","address":"/run/cups/cups.sock","mode":438}"#,
        )
        .unwrap();
        // SAFETY: umask takes a number only.
        let before = unsafe { libc::umask(0o027) };
        let opened = open_unix(&socket, &path);
        // SAFETY: umask takes a number only.
        unsafe { libc::umask(before) };
        assert!(opened.is_ok(), "{opened:?}");
        let mode = std::fs::metadata(base.join("cups"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(base.join("cups"));
        let _ = std::fs::remove_dir(&base);
    }

    #[test]
    fn an_ip_socket_reads_back_from_an_earlier_record() {
        let socket: Socket =
            serde_json::from_str(r#"{"name":"smtp","kind":"tcp","address":"[::]:25"}"#).unwrap();
        assert_eq!(socket.address, Address::Ip("[::]:25".parse().unwrap()));
        assert_eq!(socket.mode, None);
    }

    #[test]
    fn options_fit_their_kind_and_family_and_names_are_single() {
        let declared = declare(&[
            entry(
                "dhcpv4",
                Transport::Udp,
                "0.0.0.0:68",
                &[SocketOption::IpPktinfo, SocketOption::Broadcast],
            ),
            entry(
                "dhcpv6",
                Transport::Udp,
                "[::]:546",
                &[SocketOption::Ipv6Recvpktinfo],
            ),
            entry("smtp", Transport::Tcp, "[::]:25", &[]),
        ])
        .unwrap();
        assert_eq!(names(&declared), "dhcpv4:dhcpv6:smtp");
        assert!(
            declare(&[entry(
                "v6",
                Transport::Udp,
                "[::]:546",
                &[SocketOption::IpPktinfo]
            )])
            .is_err()
        );
        assert!(
            declare(&[entry(
                "smtp",
                Transport::Tcp,
                "0.0.0.0:25",
                &[SocketOption::Broadcast]
            )])
            .is_err()
        );
        assert!(declare(&[entry("a", Transport::Udp, "localhost:68", &[])]).is_err());
        assert!(
            declare(&[
                entry(
                    "dns",
                    Transport::Udp,
                    "[::]:53",
                    &[SocketOption::Reuseaddr, SocketOption::Ipv6Recvpktinfo]
                ),
                entry(
                    "dot",
                    Transport::Tcp,
                    "192.0.2.53:853",
                    &[SocketOption::Freebind]
                ),
            ])
            .is_ok()
        );
        assert!(
            declare(&[entry(
                "dns",
                Transport::Tcp,
                "[::]:53",
                &[SocketOption::Reuseaddr]
            )])
            .is_err()
        );
        assert!(declare(&[entry("Bad", Transport::Udp, "0.0.0.0:68", &[])]).is_err());
        assert!(
            declare(&[
                entry("a", Transport::Udp, "0.0.0.0:68", &[]),
                entry("a", Transport::Udp, "[::]:546", &[]),
            ])
            .is_err()
        );
    }
}
