use super::text::{Exposition, Kind};

struct Stat {
    cpu_ticks: u64,
    threads: u64,
    start_ticks: u64,
    virtual_bytes: u64,
    resident_pages: u64,
}

fn stat(text: &str) -> Option<Stat> {
    let (_, after_name) = text.rsplit_once(')')?;
    let fields: Vec<&str> = after_name.split_whitespace().collect();
    let number = |at: usize| fields.get(at)?.parse::<u64>().ok();
    Some(Stat {
        cpu_ticks: number(11)?.checked_add(number(12)?)?,
        threads: number(17)?,
        start_ticks: number(19)?,
        virtual_bytes: number(20)?,
        resident_pages: number(21)?,
    })
}

fn boot_seconds() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|value| value.trim().parse().ok())
}

fn open_files() -> Option<u64> {
    let listed = std::fs::read_dir("/proc/self/fd").ok()?.count() as u64;
    Some(listed.saturating_sub(1))
}

fn single(
    text: &mut Exposition,
    name: &str,
    kind: Kind,
    help: &str,
    value: impl std::fmt::Display,
) {
    text.family(name, kind, help);
    text.sample(name, &[], value);
}

pub fn written(text: &mut Exposition) {
    if let Some(open) = open_files() {
        single(
            text,
            "process_open_fds",
            Kind::Gauge,
            "File descriptors the service process holds open.",
            open,
        );
    }
    if let Ok(limit) = job_sys::process::limit(libc::RLIMIT_NOFILE)
        && limit.rlim_cur != libc::RLIM_INFINITY
    {
        single(
            text,
            "process_max_fds",
            Kind::Gauge,
            "The soft limit of open file descriptors of the service process; a descriptor past it fails with EMFILE.",
            limit.rlim_cur,
        );
    }
    let Some(found) = std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|text| stat(&text))
    else {
        return;
    };
    let ticks = job_sys::process::clock_ticks();
    if let Some(ticks) = ticks {
        single(
            text,
            "process_cpu_seconds_total",
            Kind::Counter,
            "CPU time the service process spent in user and system mode since it started.",
            found.cpu_ticks as f64 / ticks as f64,
        );
        if let Some(boot) = boot_seconds() {
            single(
                text,
                "process_start_time_seconds",
                Kind::Gauge,
                "Unix time at which the service process started, as the kernel counts it.",
                boot as f64 + found.start_ticks as f64 / ticks as f64,
            );
        }
    }
    if let Some(page) = job_sys::process::page_size() {
        single(
            text,
            "process_resident_memory_bytes",
            Kind::Gauge,
            "Memory of the service process that is in RAM.",
            found.resident_pages.saturating_mul(page),
        );
    }
    single(
        text,
        "process_virtual_memory_bytes",
        Kind::Gauge,
        "Virtual memory of the service process.",
        found.virtual_bytes,
    );
    single(
        text,
        "process_threads",
        Kind::Gauge,
        "Threads of the service process.",
        found.threads,
    );
}
