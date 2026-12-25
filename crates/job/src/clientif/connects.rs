use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::messages::message;

pub const WINDOW: Duration = Duration::from_secs(3600);
pub const NAMES: usize = 256;

struct Seen {
    since: Instant,
    more: u64,
}

static SEEN: Mutex<Option<HashMap<(String, u32), Seen>>> = Mutex::new(None);

pub fn connected(client: &str, uid: u32, pid: i32, version: u64) {
    let line = said(client, uid, Instant::now(), WINDOW).map(|more| {
        let template = if more == 0 {
            message("client interface: {client} connected as user {uid}, process {pid}, version {version}")
        } else {
            message(
                "client interface: {client} connected as user {uid}, process {pid}, version {version}; {more} connections of it since the last such line",
            )
        };
        template
            .replace("{client}", client)
            .replace("{uid}", &uid.to_string())
            .replace("{pid}", &pid.to_string())
            .replace("{version}", &version.to_string())
            .replace("{more}", &more.to_string())
    });
    if let Some(line) = line {
        crate::service::log::info(&format!("job daemon: {line}"));
    }
}

fn said(client: &str, uid: u32, now: Instant, window: Duration) -> Option<u64> {
    let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    let seen = seen.get_or_insert_with(HashMap::new);
    let key = (client.to_owned(), uid);
    if let Some(entry) = seen.get_mut(&key) {
        if now.saturating_duration_since(entry.since) < window {
            entry.more = entry.more.saturating_add(1);
            return None;
        }
        let more = entry.more;
        entry.since = now;
        entry.more = 0;
        return Some(more);
    }
    if seen.len() < NAMES {
        seen.insert(
            key,
            Seen {
                since: now,
                more: 0,
            },
        );
    }
    Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_said_again_after_the_window_with_the_connects_between() {
        let start = Instant::now();
        let window = Duration::from_secs(3600);
        assert_eq!(said("window-test", 7, start, window), Some(0));
        for second in 1..4 {
            assert_eq!(
                said(
                    "window-test",
                    7,
                    start + Duration::from_secs(second),
                    window
                ),
                None
            );
        }
        assert_eq!(said("window-test", 7, start + window, window), Some(3));
        assert_eq!(said("window-test", 7, start + window, window), None);
        assert_eq!(said("window-test", 8, start + window, window), Some(0));
    }
}
