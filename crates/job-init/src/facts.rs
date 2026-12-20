use core::ffi::CStr;
use core::fmt::Write;

use crate::system::{each_entry, read_small};
use crate::text::{self, Text, number, trimmed};

const INTERFACES: usize = 6;
const LISTED: usize = 64;
const SCRATCH: usize = 16384;

#[derive(Clone, Copy)]
pub struct Interface {
    pub name: Text<16>,
    pub state: Text<12>,
    pub mac: Text<20>,
    pub speed: Text<12>,
    pub addresses: Text<160>,
    pub enabled: bool,
}

impl Interface {
    const fn new() -> Interface {
        Interface {
            name: Text::new(),
            state: Text::new(),
            mac: Text::new(),
            speed: Text::new(),
            addresses: Text::new(),
            enabled: false,
        }
    }
}

pub struct Facts {
    pub host: Text<65>,
    pub release: Text<65>,
    pub machine: Text<20>,
    pub product: Text<96>,
    pub clock: Text<32>,
    pub cmdline: Text<512>,
    pub root: Text<128>,
    pub root_free: u64,
    pub root_size: u64,
    pub memory_available: u64,
    pub memory_total: u64,
    pub swap_free: u64,
    pub swap_total: u64,
    pub cpu: Text<96>,
    cpu_model: Text<96>,
    pub load: Text<48>,
    pub tasks: Text<24>,
    pub pressure: Text<64>,
    pub crng: Text<16>,
    pub tainted: u64,
    pub interfaces: [Interface; INTERFACES],
    pub interface_count: usize,
    pub interfaces_not_shown: usize,
    pub waiting_for_address: bool,
    pub gateway: Text<64>,
    pub dns: Text<96>,
    pub root_missing: &'static str,
    pub gateway_missing: &'static str,
    pub dns_missing: &'static str,
    pub noted: Text<160>,
    pub noted_once: Text<160>,
    scratch: [u8; SCRATCH],
}

pub(crate) fn path_of<'a>(buffer: &'a mut [u8; 128], parts: &[&[u8]]) -> Option<&'a CStr> {
    let mut used = 0usize;
    for part in parts {
        let end = used.checked_add(part.len())?;
        buffer.get_mut(used..end)?.copy_from_slice(part);
        used = end;
    }
    *buffer.get_mut(used)? = 0;
    CStr::from_bytes_until_nul(buffer).ok()
}

fn field(line: &[u8], index: usize) -> &[u8] {
    line.split(|byte| *byte == b' ' || *byte == b'\t')
        .filter(|piece| !piece.is_empty())
        .nth(index)
        .unwrap_or(&[])
}

fn value_after<'a>(text: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    text.split(|byte| *byte == b'\n').find_map(|line| {
        line.strip_prefix(key).map(|rest| {
            let rest = trimmed(rest);
            let rest = rest.strip_prefix(b":").unwrap_or(rest);
            trimmed(rest)
        })
    })
}

fn push_model(out: &mut Text<96>, model: &[u8]) {
    let mut first = true;
    for word in model
        .split(|byte| *byte == b' ')
        .filter(|word| !word.is_empty())
    {
        if word == b"Processor" || word == b"CPU" {
            continue;
        }
        if !first {
            out.push_bytes(b" ");
        }
        first = false;
        let mut rest = word;
        while !rest.is_empty() {
            let mark = rest
                .windows(3)
                .position(|window| window == b"(R)")
                .map(|at| (at, 3))
                .into_iter()
                .chain(
                    rest.windows(4)
                        .position(|window| window == b"(TM)")
                        .map(|at| (at, 4)),
                )
                .min();
            let (run, after) = match mark {
                Some((at, length)) => (
                    rest.get(..at).unwrap_or(&[]),
                    rest.get(at.saturating_add(length)..).unwrap_or(&[]),
                ),
                None => (rest, &[][..]),
            };
            out.push_bytes(run);
            rest = after;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reading {
    Whole,
    Cut,
    Unread(i32),
}

fn note(noted: &mut Text<160>, what: core::fmt::Arguments<'_>) {
    if !noted.is_empty() {
        noted.push_bytes(b"; ");
    }
    let _ = noted.write_fmt(what);
}

fn read_reading<'a>(scratch: &'a mut [u8; SCRATCH], path: &CStr) -> (Reading, &'a [u8]) {
    let (reading, used) = match read_small(path, scratch) {
        Ok(used) if used >= SCRATCH => (Reading::Cut, used),
        Ok(used) => (Reading::Whole, used),
        Err(error) => (Reading::Unread(error), 0),
    };
    (reading, scratch.get(..used).unwrap_or(&[]))
}

fn read_noted<'a>(
    scratch: &'a mut [u8; SCRATCH],
    noted: &mut Text<160>,
    path: &CStr,
) -> (Reading, &'a [u8]) {
    let (reading, bytes) = read_reading(scratch, path);
    match reading {
        Reading::Whole => {}
        Reading::Cut => note(
            noted,
            format_args!("{} cut at {SCRATCH} bytes", path.to_string_lossy()),
        ),
        Reading::Unread(error) => note(
            noted,
            format_args!("{} not read: errno {error}", path.to_string_lossy()),
        ),
    }
    (reading, bytes)
}

fn cpu_model(reading: Reading, info: &[u8], noted: &mut Text<160>) -> Text<96> {
    let mut model: Text<96> = Text::new();
    match (value_after(info, b"model name"), reading) {
        (Some(name), _) => push_model(&mut model, name),
        (None, Reading::Whole) => {}
        (None, Reading::Cut) => note(
            noted,
            format_args!("no model name in the part of /proc/cpuinfo read"),
        ),
        (None, Reading::Unread(error)) => {
            note(noted, format_args!("/proc/cpuinfo not read: errno {error}"))
        }
    }
    model
}

fn absence(
    reading: Reading,
    absent: &'static str,
    unread: &'static str,
    cut: &'static str,
) -> &'static str {
    match reading {
        Reading::Whole => absent,
        Reading::Cut => cut,
        Reading::Unread(_) => unread,
    }
}

fn c_chars(field: &[libc::c_char]) -> &[u8] {
    // SAFETY: c_char and u8 have the same size and alignment, and field is a valid slice of field.len() of them.
    let bytes: &[u8] = unsafe { core::slice::from_raw_parts(field.as_ptr().cast(), field.len()) };
    bytes.split(|byte| *byte == 0).next().unwrap_or(&[])
}

impl Facts {
    pub const fn new() -> Facts {
        Facts {
            host: Text::new(),
            release: Text::new(),
            machine: Text::new(),
            product: Text::new(),
            clock: Text::new(),
            cmdline: Text::new(),
            root: Text::new(),
            root_free: 0,
            root_size: 0,
            memory_available: 0,
            memory_total: 0,
            swap_free: 0,
            swap_total: 0,
            cpu: Text::new(),
            cpu_model: Text::new(),
            load: Text::new(),
            tasks: Text::new(),
            pressure: Text::new(),
            crng: Text::new(),
            tainted: 0,
            interfaces: [Interface::new(); INTERFACES],
            interface_count: 0,
            interfaces_not_shown: 0,
            waiting_for_address: false,
            gateway: Text::new(),
            dns: Text::new(),
            root_missing: "",
            gateway_missing: "no default route",
            dns_missing: "no name server",
            noted: Text::new(),
            noted_once: Text::new(),
            scratch: [0; SCRATCH],
        }
    }

    fn read(&mut self, path: &CStr) -> (Reading, &[u8]) {
        read_noted(&mut self.scratch, &mut self.noted, path)
    }

    fn read_once(&mut self, path: &CStr) -> &[u8] {
        read_noted(&mut self.scratch, &mut self.noted_once, path).1
    }

    pub fn gather(&mut self) {
        self.noted.clear();
        self.gather_identity();
        self.gather_clock();
        self.gather_root();
        self.gather_cpu();
        self.gather_memory();
        self.gather_load();
        self.gather_pressure();
        self.gather_crng();
        self.gather_interfaces();
        self.gather_gateway();
        self.gather_dns();
    }

    pub fn gather_once(&mut self) {
        let cmdline = self.read_once(c"/proc/cmdline");
        let mut kept: Text<512> = Text::new();
        for word in cmdline
            .split(|byte| *byte == b' ' || *byte == b'\n' || *byte == 0)
            .filter(|word| !word.is_empty() && !word.starts_with(b"BOOT_IMAGE="))
        {
            if !kept.is_empty() {
                kept.push_bytes(b" ");
            }
            kept.push_bytes(word);
        }
        if kept.is_cut() {
            note(
                &mut self.noted_once,
                format_args!("the kernel command line is cut"),
            );
        }
        self.cmdline = kept;
        let vendor = self.read_once(c"/sys/class/dmi/id/sys_vendor");
        let mut product: Text<96> = Text::new();
        product.push_bytes(trimmed(vendor));
        let name = self.read_once(c"/sys/class/dmi/id/product_name");
        let name = trimmed(name);
        if !name.is_empty() {
            if !product.is_empty() {
                product.push_bytes(b" ");
            }
            product.push_bytes(name);
        }
        self.product = product;
        let (reading, info) = read_reading(&mut self.scratch, c"/proc/cpuinfo");
        self.cpu_model = cpu_model(reading, info, &mut self.noted_once);
    }

    fn gather_identity(&mut self) {
        // SAFETY: utsname holds only byte arrays, for which all zero bytes are a valid value.
        let mut names: libc::utsname = unsafe { core::mem::zeroed() };
        // SAFETY: names is a utsname the call fills.
        if unsafe { libc::uname(&mut names) } == 0 {
            self.host.set(c_chars(&names.nodename));
            self.release.set(c_chars(&names.release));
            self.machine.set(c_chars(&names.machine));
        }
        let tainted = self.read(c"/proc/sys/kernel/tainted").1;
        self.tainted = number(tainted).unwrap_or(0);
    }

    fn gather_clock(&mut self) {
        // SAFETY: timespec holds only numbers, for which all zero bytes are a valid value.
        let mut time: libc::timespec = unsafe { core::mem::zeroed() };
        // SAFETY: time is a timespec the call fills.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut time) };
        self.clock.clear();
        text::civil_date(&mut self.clock, time.tv_sec);
    }

    fn gather_root(&mut self) {
        let mut found: Text<128> = Text::new();
        let (reading, info) = self.read(c"/proc/self/mountinfo");
        for line in info.split(|byte| *byte == b'\n') {
            if field(line, 4) != b"/" {
                continue;
            }
            let options = field(line, 5);
            let Some(separator) = line.windows(3).position(|window| window == b" - ") else {
                continue;
            };
            let tail = line.get(separator.saturating_add(3)..).unwrap_or(&[]);
            found.clear();
            found.push_bytes(field(tail, 1));
            found.push_bytes(b" ");
            found.push_bytes(field(tail, 0));
            found.push_bytes(b" ");
            found.push_bytes(options);
        }
        // SAFETY: statfs holds only numbers, for which all zero bytes are a valid value.
        let mut sizes: libc::statfs = unsafe { core::mem::zeroed() };
        // SAFETY: the path is a static NUL-terminated string, and sizes is a statfs the call fills.
        if unsafe { libc::statfs(c"/".as_ptr(), &mut sizes) } == 0 {
            let fragment = u64::try_from(sizes.f_frsize).unwrap_or(0);
            let block = if fragment > 0 {
                fragment
            } else {
                u64::try_from(sizes.f_bsize).unwrap_or(0)
            };
            self.root_free = sizes.f_bavail.saturating_mul(block);
            self.root_size = sizes.f_blocks.saturating_mul(block);
        }
        self.root_missing = absence(
            reading,
            "no mount on / in the mount table",
            "mount table not read",
            "no mount on / in the part of the mount table read",
        );
        self.root = found;
    }

    fn gather_cpu(&mut self) {
        let online = self.read(c"/sys/devices/system/cpu/online").1;
        let mut count = 0u64;
        for range in trimmed(online).split(|byte| *byte == b',') {
            let mut ends = range.split(|byte| *byte == b'-');
            let first = ends.next().and_then(number);
            let last = ends.next().and_then(number).or(first);
            if let (Some(first), Some(last)) = (first, last) {
                count = count.saturating_add(last.saturating_sub(first).saturating_add(1));
            }
        }
        let mut cpu: Text<96> = Text::new();
        let _ = write!(cpu, "{count} \u{00d7} ");
        if self.cpu_model.is_empty() {
            cpu.push_bytes(b"?");
        } else {
            cpu.push_bytes(self.cpu_model.as_str().as_bytes());
        }
        self.cpu = cpu;
    }

    fn gather_memory(&mut self) {
        let info = self.read(c"/proc/meminfo").1;
        let kib = |key: &[u8]| {
            value_after(info, key)
                .map(|value| field(value, 0))
                .and_then(number)
                .unwrap_or(0)
        };
        let total = kib(b"MemTotal").saturating_mul(1024);
        let available = kib(b"MemAvailable").saturating_mul(1024);
        let swap_total = kib(b"SwapTotal").saturating_mul(1024);
        let swap_free = kib(b"SwapFree").saturating_mul(1024);
        self.memory_total = total;
        self.memory_available = available;
        self.swap_total = swap_total;
        self.swap_free = swap_free;
    }

    fn gather_load(&mut self) {
        let average = self.read(c"/proc/loadavg").1;
        let mut load: Text<48> = Text::new();
        for index in 0..3 {
            let value = core::str::from_utf8(field(average, index)).unwrap_or("?");
            let gap = if index > 0 { " " } else { "" };
            let _ = write!(load, "{gap}{value:>8}");
        }
        let mut tasks: Text<24> = Text::new();
        tasks.push_bytes(field(average, 3));
        self.load = load;
        self.tasks = tasks;
    }

    fn gather_pressure(&mut self) {
        let mut pressure: Text<64> = Text::new();
        for (name, path) in [
            (&b"cpu "[..], c"/proc/pressure/cpu"),
            (b" mem ", c"/proc/pressure/memory"),
            (b" io ", c"/proc/pressure/io"),
        ] {
            pressure.push_bytes(name);
            let line = self.read(path).1;
            let value = line
                .split(|byte| *byte == b' ' || *byte == b'\n')
                .find_map(|piece| piece.strip_prefix(b"avg10="));
            pressure.push_bytes(value.unwrap_or(b"-"));
        }
        self.pressure = pressure;
    }

    fn gather_crng(&mut self) {
        if self.crng.as_str() == "ready" {
            return;
        }
        let mut byte = [0u8; 1];
        // SAFETY: byte is a writable buffer of one byte that lives until the call returns.
        let got = unsafe { libc::getrandom(byte.as_mut_ptr().cast(), 1, libc::GRND_NONBLOCK) };
        self.crng
            .set(if got == 1 { b"ready" } else { b"not ready" });
    }

    fn gather_interfaces(&mut self) {
        let mut listed = Listed::new();
        each_entry(c"/sys/class/net", &mut self.scratch, &mut |name| {
            if name != b"." && name != b".." {
                listed.take(name);
            }
        });
        // SAFETY: socket takes numbers only.
        let socket =
            unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        let mut filled = 0usize;
        let mut without_ipv4 = [false; LISTED];
        for (index, name) in listed.names().enumerate() {
            let interface = self.describe_interface(name, socket, filled < INTERFACES);
            if let Some(slot) = without_ipv4.get_mut(index) {
                *slot = name != b"lo" && interface.enabled && interface.addresses.is_empty();
            }
            if let Some(slot) = self.interfaces.get_mut(filled) {
                *slot = interface;
                filled = filled.saturating_add(1);
            }
        }
        if socket >= 0 {
            // SAFETY: socket was opened above, is owned here, and is not used after this.
            unsafe { libc::close(socket) };
        }
        self.interface_count = filled;
        self.interfaces_not_shown = listed.total.saturating_sub(filled);
        let with_ipv6 = self.add_ipv6(&listed);
        self.waiting_for_address = without_ipv4
            .iter()
            .zip(with_ipv6.iter())
            .take(listed.count)
            .any(|(without, with)| *without && !*with);
        if listed.total > LISTED {
            note(
                &mut self.noted,
                format_args!(
                    "the wait for an address looks at the first {LISTED} interfaces by name"
                ),
            );
        }
    }

    fn describe_interface(&mut self, name: &[u8], socket: libc::c_int, shown: bool) -> Interface {
        let mut interface = Interface::new();
        interface.name.set(name);
        let mut path = [0u8; 128];
        let mut read_attribute = |attribute: &[u8], into: &mut dyn FnMut(&[u8])| {
            if let Some(path) = path_of(&mut path, &[b"/sys/class/net/", name, b"/", attribute]) {
                let used = read_small(path, &mut self.scratch).unwrap_or(0);
                into(trimmed(self.scratch.get(..used).unwrap_or(&[])));
            }
        };
        read_attribute(b"flags", &mut |value| {
            let digits = value.strip_prefix(b"0x").unwrap_or(value);
            interface.enabled = text::hex(digits).is_some_and(|flags| flags & 1 == 1);
        });
        if shown {
            read_attribute(b"operstate", &mut |value| interface.state.set(value));
            read_attribute(b"address", &mut |value| interface.mac.set(value));
            read_attribute(b"speed", &mut |value| {
                if let Some(speed) = number(value).filter(|speed| *speed > 0 && *speed < 1_000_000)
                {
                    let _ = write!(interface.speed, "{speed}Mb/s");
                }
            });
        }
        if socket >= 0
            && let Some((address, prefix)) = ipv4_of(socket, name)
        {
            text::ipv4(&mut interface.addresses, address);
            let _ = write!(interface.addresses, "/{prefix}");
        }
        interface
    }

    fn add_ipv6(&mut self, listed: &Listed) -> [bool; LISTED] {
        let mut with_ipv6 = [false; LISTED];
        let table = read_noted(&mut self.scratch, &mut self.noted, c"/proc/net/if_inet6").1;
        let mut found = [(0usize, [0u16; 8], 0u32); 8];
        let mut count = 0usize;
        let mut left_out = 0usize;
        for line in table.split(|byte| *byte == b'\n') {
            let address = field(line, 0);
            let prefix = text::hex(field(line, 2)).unwrap_or(0);
            let scope = text::hex(field(line, 3)).unwrap_or(0);
            let name = field(line, 5);
            if address.len() != 32 || scope == 0x20 {
                continue;
            }
            if let Some(slot) = listed
                .names()
                .position(|known| known == name)
                .and_then(|index| with_ipv6.get_mut(index))
            {
                *slot = true;
            }
            let mut groups = [0u16; 8];
            for (group, chunk) in groups.iter_mut().zip(address.chunks(4)) {
                *group = text::hex(chunk)
                    .and_then(|value| u16::try_from(value).ok())
                    .unwrap_or(0);
            }
            let owner = self
                .interfaces
                .iter()
                .take(self.interface_count)
                .position(|interface| interface.name.as_str().as_bytes() == name);
            match (owner, found.get_mut(count)) {
                (Some(owner), Some(slot)) => {
                    *slot = (owner, groups, prefix);
                    count = count.saturating_add(1);
                }
                (Some(_), None) => left_out = left_out.saturating_add(1),
                _ => {}
            }
        }
        if left_out > 0 {
            note(
                &mut self.noted,
                format_args!("{left_out} IPv6 address(es) not shown"),
            );
        }
        for (owner, groups, prefix) in found.iter().take(count) {
            if let Some(interface) = self.interfaces.get_mut(*owner) {
                if !interface.addresses.is_empty() {
                    interface.addresses.push_bytes(b" ");
                }
                text::ipv6(&mut interface.addresses, *groups);
                let _ = write!(interface.addresses, "/{prefix}");
            }
        }
        for interface in self.interfaces.iter().take(self.interface_count) {
            if interface.addresses.is_cut() {
                note(
                    &mut self.noted,
                    format_args!("the addresses of {} are cut", interface.name.as_str()),
                );
            }
        }
        with_ipv6
    }

    fn gather_gateway(&mut self) {
        let (reading, routes) = self.read(c"/proc/net/route");
        let mut gateway: Text<64> = Text::new();
        for line in routes.split(|byte| *byte == b'\n').skip(1) {
            if field(line, 1) != b"00000000" || field(line, 7) != b"00000000" {
                continue;
            }
            if let Some(address) = text::hex(field(line, 2)) {
                text::ipv4(&mut gateway, address.to_ne_bytes());
                gateway.push_bytes(b" via ");
                gateway.push_bytes(field(line, 0));
                break;
            }
        }
        self.gateway_missing = absence(
            reading,
            "no default route",
            "route table not read",
            "no default route in the part of the route table read",
        );
        self.gateway = gateway;
    }

    fn gather_dns(&mut self) {
        let (reading, resolver) = self.read(c"/etc/resolv.conf");
        let mut dns: Text<96> = Text::new();
        for line in resolver.split(|byte| *byte == b'\n') {
            if field(line, 0) == b"nameserver" {
                if !dns.is_empty() {
                    dns.push_bytes(b" ");
                }
                dns.push_bytes(field(line, 1));
            }
        }
        self.dns_missing = absence(
            reading,
            "no name server",
            "resolv.conf not read",
            "no name server in the part of resolv.conf read",
        );
        if dns.is_cut() {
            note(&mut self.noted, format_args!("the name servers are cut"));
        }
        self.dns = dns;
    }
}

struct Listed {
    names: [[u8; 16]; LISTED],
    lengths: [usize; LISTED],
    count: usize,
    total: usize,
}

fn listing_key(name: &[u8]) -> (bool, &[u8]) {
    (name == b"lo", name)
}

impl Listed {
    const fn new() -> Listed {
        Listed {
            names: [[0; 16]; LISTED],
            lengths: [0; LISTED],
            count: 0,
            total: 0,
        }
    }

    fn name(&self, index: usize) -> &[u8] {
        let length = self.lengths.get(index).copied().unwrap_or(0);
        self.names
            .get(index)
            .and_then(|name| name.get(..length))
            .unwrap_or(&[])
    }

    fn names(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.count).map(|index| self.name(index))
    }

    fn take(&mut self, name: &[u8]) {
        self.total = self.total.saturating_add(1);
        if name.is_empty() || name.len() >= 16 {
            return;
        }
        let at = self
            .names()
            .position(|known| listing_key(name) < listing_key(known))
            .unwrap_or(self.count);
        if at >= LISTED {
            return;
        }
        let last = self.count.min(LISTED.saturating_sub(1));
        for index in (at..last).rev() {
            let next = index.saturating_add(1);
            if let (Some(&moved), Some(&length)) = (self.names.get(index), self.lengths.get(index))
            {
                if let Some(slot) = self.names.get_mut(next) {
                    *slot = moved;
                }
                if let Some(slot) = self.lengths.get_mut(next) {
                    *slot = length;
                }
            }
        }
        if let (Some(slot), Some(length)) = (self.names.get_mut(at), self.lengths.get_mut(at)) {
            *slot = [0; 16];
            if let Some(target) = slot.get_mut(..name.len()) {
                target.copy_from_slice(name);
            }
            *length = name.len();
        }
        self.count = self.count.saturating_add(1).min(LISTED);
    }
}

fn ipv4_of(socket: libc::c_int, name: &[u8]) -> Option<([u8; 4], u32)> {
    // SAFETY: ifreq holds a name and a union of numbers, for which all zero bytes are a valid value.
    let mut request: libc::ifreq = unsafe { core::mem::zeroed() };
    if name.len() >= request.ifr_name.len() {
        return None;
    }
    for (slot, byte) in request.ifr_name.iter_mut().zip(name) {
        *slot = *byte as libc::c_char;
    }
    let mut mask = request;
    // SAFETY: request is an ifreq with a NUL-terminated name, which SIOCGIFADDR fills.
    if unsafe { libc::ioctl(socket, libc::SIOCGIFADDR, &mut request) } != 0 {
        return None;
    }
    // SAFETY: SIOCGIFADDR filled the address member with a sockaddr_in, which fits in it, read without alignment.
    let inet: libc::sockaddr_in = unsafe {
        core::ptr::read_unaligned(
            (&raw const request.ifr_ifru.ifru_addr).cast::<libc::sockaddr_in>(),
        )
    };
    let address = inet.sin_addr.s_addr.to_ne_bytes();
    // SAFETY: mask is an ifreq with a NUL-terminated name, which SIOCGIFNETMASK fills.
    let prefix = if unsafe { libc::ioctl(socket, libc::SIOCGIFNETMASK, &mut mask) } != 0 {
        0
    } else {
        // SAFETY: SIOCGIFNETMASK filled the netmask member with a sockaddr_in, which fits in it, read without alignment.
        let inet: libc::sockaddr_in = unsafe {
            core::ptr::read_unaligned(
                (&raw const mask.ifr_ifru.ifru_netmask).cast::<libc::sockaddr_in>(),
            )
        };
        inet.sin_addr.s_addr.count_ones()
    };
    Some((address, prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_after_its_key_is_found_in_proc_text() {
        let info = b"processor\t: 0\nmodel name\t: AMD EPYC 7B13\nflags\t: fpu\n";
        assert_eq!(
            value_after(info, b"model name"),
            Some(&b"AMD EPYC 7B13"[..])
        );
        assert_eq!(
            field(b"7 1 0:24 / / rw,relatime - ext4 /dev/vda1 rw", 5),
            b"rw,relatime"
        );
    }

    #[test]
    fn a_cpu_model_keeps_characters_of_more_than_one_byte() {
        let mut out: Text<96> = Text::new();
        push_model(&mut out, "Acme® Zen™(TM) 9 CPU".as_bytes());
        assert_eq!(out.as_str(), "Acme® Zen™ 9");
    }

    #[test]
    fn a_cpu_model_loses_its_marks_and_filler_words() {
        let mut text: Text<96> = Text::new();
        push_model(&mut text, b"Intel(R) Core(TM) i7-8700K CPU @ 3.70GHz");
        assert_eq!(text.as_str(), "Intel Core i7-8700K @ 3.70GHz");
        text.clear();
        push_model(&mut text, b"AMD Ryzen 9 5950X 16-Core Processor");
        assert_eq!(text.as_str(), "AMD Ryzen 9 5950X 16-Core");
    }

    #[test]
    fn interfaces_are_listed_by_name_with_the_loopback_last() {
        let mut listed = Listed::new();
        for name in [&b"lo"[..], b"veth9", b"eth0", b"br0", b"wlan0"] {
            listed.take(name);
        }
        let names: Vec<&[u8]> = listed.names().collect();
        assert_eq!(names, [&b"br0"[..], b"eth0", b"veth9", b"wlan0", b"lo"]);
        assert_eq!(listed.total, 5);
        let mut many = Listed::new();
        for number in (0..100).rev() {
            many.take(format!("veth{number:03}").as_bytes());
        }
        many.take(b"eth0");
        many.take(b"lo");
        assert_eq!(many.total, 102);
        assert_eq!(many.count, LISTED);
        assert_eq!(many.names().next(), Some(&b"eth0"[..]));
        assert_eq!(many.names().nth(1), Some(&b"veth000"[..]));
        assert_eq!(many.names().last(), Some(&b"veth062"[..]));
    }

    #[test]
    fn a_file_that_cannot_be_read_is_noted_as_unread() {
        let mut scratch = [0u8; SCRATCH];
        let mut noted: Text<160> = Text::new();
        let (reading, _) = read_noted(&mut scratch, &mut noted, c"/proc/ji-no-such-file");
        assert_eq!(reading, Reading::Unread(libc::ENOENT));
        assert_eq!(
            noted.as_str(),
            format!("/proc/ji-no-such-file not read: errno {}", libc::ENOENT)
        );
    }

    #[test]
    fn a_file_longer_than_the_scratch_is_noted_as_cut() {
        let path = std::env::temp_dir().join(format!("ji-{}-long", std::process::id()));
        assert!(std::fs::write(&path, vec![b'x'; SCRATCH.saturating_add(1)]).is_ok());
        let name = std::ffi::CString::new(path.to_string_lossy().into_owned()).unwrap_or_default();
        let mut scratch = [0u8; SCRATCH];
        let mut noted: Text<160> = Text::new();
        let (reading, bytes) = read_noted(&mut scratch, &mut noted, &name);
        let _ = std::fs::remove_file(&path);
        assert_eq!(reading, Reading::Cut);
        assert_eq!(bytes.len(), SCRATCH);
        assert!(noted.as_str().ends_with(&format!("cut at {SCRATCH} bytes")));
    }

    #[test]
    fn a_missing_fact_names_why_it_is_missing() {
        let said = |reading| absence(reading, "absent", "unread", "cut");
        assert_eq!(said(Reading::Whole), "absent");
        assert_eq!(said(Reading::Unread(libc::EACCES)), "unread");
        assert_eq!(said(Reading::Cut), "cut");
    }

    #[test]
    fn a_cpuinfo_cut_after_its_first_model_name_is_not_noted() {
        let mut long = b"processor\t: 0\nmodel name\t: AMD EPYC 7B13\n".to_vec();
        long.resize(SCRATCH, b'x');
        let mut noted: Text<160> = Text::new();
        let model = cpu_model(Reading::Cut, &long, &mut noted);
        assert_eq!(model.as_str(), "AMD EPYC 7B13");
        assert!(noted.is_empty());
    }

    #[test]
    fn a_cpu_model_missing_from_a_cut_or_unread_cpuinfo_is_noted() {
        let mut noted: Text<160> = Text::new();
        assert!(cpu_model(Reading::Whole, b"processor\t: 0\n", &mut noted).is_empty());
        assert!(noted.is_empty());
        assert!(cpu_model(Reading::Cut, &[b'x'; SCRATCH], &mut noted).is_empty());
        assert_eq!(
            noted.as_str(),
            "no model name in the part of /proc/cpuinfo read"
        );
        noted.clear();
        let _ = cpu_model(Reading::Unread(libc::EACCES), b"", &mut noted);
        assert_eq!(
            noted.as_str(),
            format!("/proc/cpuinfo not read: errno {}", libc::EACCES)
        );
    }

    #[test]
    fn notes_are_joined_by_a_semicolon() {
        let mut noted: Text<160> = Text::new();
        note(&mut noted, format_args!("one"));
        note(&mut noted, format_args!("two {}", 2));
        assert_eq!(noted.as_str(), "one; two 2");
    }

    #[test]
    fn facts_of_this_machine_are_gathered_without_failing() {
        let mut facts = Box::new(Facts::new());
        facts.gather_once();
        facts.gather();
        assert!(!facts.release.is_empty());
        assert!(facts.memory_total > 0);
        assert!(facts.interface_count >= 1);
        if !facts.cpu_model.is_empty() {
            assert!(
                !facts.noted_once.as_str().contains("cpuinfo"),
                "{}",
                facts.noted_once.as_str()
            );
        }
    }
}
