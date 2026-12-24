use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::level::Level;

pub const FILE: &str = "service.json";

const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub version: u32,
    pub pid: i32,
    pub start_ticks: u64,
    pub started_ms: u64,
    pub socket: PathBuf,
    pub socket_source: String,
    pub binary: PathBuf,
    pub level: Level,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ms: Option<u64>,
}

pub fn path(state: &Path) -> PathBuf {
    state.join(FILE)
}

pub fn binary() -> PathBuf {
    let path = std::fs::read_link("/proc/self/exe").unwrap_or_else(|_| PathBuf::from("jobd"));
    let text = path.to_string_lossy();
    match text.strip_suffix(" (deleted)") {
        Some(kept) => PathBuf::from(kept),
        None => path,
    }
}

impl Record {
    pub fn own(socket: PathBuf, socket_source: &str, level: Level, idle_ms: Option<u64>) -> Self {
        let pid = std::process::id() as i32;
        Self {
            version: VERSION,
            pid,
            start_ticks: crate::procs::stat_of(pid).map_or(0, |stat| stat.start_ticks),
            started_ms: crate::shim::now_ms(),
            socket,
            socket_source: socket_source.to_owned(),
            binary: binary(),
            level,
            idle_ms,
        }
    }

    pub fn alive(&self) -> bool {
        crate::process::Handle::open(self.pid, Some(self.start_ticks))
            .is_ok_and(|handle| handle.alive().unwrap_or(false))
    }

    pub fn restarted_by_supervisors(&self) -> bool {
        self.level == Level::OnDemand && self.socket_source != "LISTEN_FDS"
    }
}

pub fn read(state: &Path) -> Option<Record> {
    serde_json::from_slice(&fs::read(path(state)).ok()?).ok()
}

pub fn write(state: &Path, record: &Record) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(record).map_err(io::Error::other)?;
    crate::store::write_unsynced(&path(state), &bytes)
}

pub fn remove_own(state: &Path) {
    if read(state).is_some_and(|record| record.pid == std::process::id() as i32) {
        let _ = fs::remove_file(path(state));
    }
}
