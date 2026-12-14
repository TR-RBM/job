use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static SERVICE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
    Error,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warning => "warning",
            Level::Error => "error",
        }
    }
}

pub fn begin() {
    SERVICE.store(true, Ordering::Relaxed);
}

pub fn active() -> bool {
    SERVICE.load(Ordering::Relaxed)
}

fn stamped(level: Level, text: &str, at: std::time::SystemTime) -> String {
    let since = at.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    format!(
        "{}.{:03}Z {} {text}",
        utc(since.as_secs()),
        since.subsec_millis(),
        level.name()
    )
}

pub fn now() -> String {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}Z", utc(since.as_secs()), since.subsec_millis())
}

pub fn line(level: Level, text: &str) {
    let rendered = if active() {
        stamped(level, text, std::time::SystemTime::now())
    } else {
        text.to_owned()
    };
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{rendered}");
}

pub fn info(text: &str) {
    line(Level::Info, text);
}

pub fn warning(text: &str) {
    line(Level::Warning, text);
}

pub fn error(text: &str) {
    line(Level::Error, text);
}

fn utc(seconds: u64) -> String {
    let days = seconds / 86_400;
    let rest = seconds % 86_400;
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}
