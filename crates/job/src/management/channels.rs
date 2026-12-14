use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

const KEPT: usize = 64;

pub const ENDED: &str = r#"{"event":"ended""#;

#[derive(Default)]
struct Outbox {
    lines: VecDeque<String>,
    dropped: u64,
}

impl Outbox {
    fn put(&mut self, line: &Value) {
        if self.lines.len() == KEPT {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(line.to_string());
    }

    fn taken(&mut self) -> Vec<String> {
        let mut lines = Vec::with_capacity(self.lines.len() + 1);
        if self.dropped > 0 {
            let count = std::mem::take(&mut self.dropped);
            lines.push(
                serde_json::json!({
                    "event": "notice",
                    "text": format!(
                        "{count} earlier notice{} left out",
                        if count == 1 { " was" } else { "s were" }
                    ),
                })
                .to_string(),
            );
        }
        lines.extend(self.lines.drain(..));
        lines
    }
}

#[derive(Default)]
pub struct Outboxes {
    open: Mutex<BTreeMap<String, Outbox>>,
}

impl Outboxes {
    pub const fn new() -> Self {
        Self {
            open: Mutex::new(BTreeMap::new()),
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Outbox>> {
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn open(&self, label: &str) {
        self.held().insert(label.to_owned(), Outbox::default());
    }

    pub fn close(&self, label: &str) {
        self.held().remove(label);
    }

    pub fn push(&self, label: &str, line: &Value) {
        if let Some(outbox) = self.held().get_mut(label) {
            outbox.put(line);
        }
    }

    pub fn push_others(&self, label: &str, line: &Value) {
        for (_, outbox) in self.held().iter_mut().filter(|(open, _)| *open != label) {
            outbox.put(line);
        }
    }

    pub fn push_all(&self, line: &Value) {
        for outbox in self.held().values_mut() {
            outbox.put(line);
        }
    }

    pub fn take(&self, label: &str) -> Vec<String> {
        self.held()
            .get_mut(label)
            .map(Outbox::taken)
            .unwrap_or_default()
    }

    pub fn take_ended(&self, label: &str) -> Option<String> {
        let mut held = self.held();
        let outbox = held.get_mut(label)?;
        let at = outbox
            .lines
            .iter()
            .position(|line| line.starts_with(ENDED))?;
        outbox.lines.remove(at)
    }

    pub fn drained_within(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if self
                .held()
                .values()
                .all(|outbox| outbox.lines.is_empty() && outbox.dropped == 0)
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

static OUTBOXES: Outboxes = Outboxes::new();

pub fn open(label: &str) {
    OUTBOXES.open(label);
}

pub fn close(label: &str) {
    OUTBOXES.close(label);
}

pub fn push(label: &str, line: &Value) {
    OUTBOXES.push(label, line);
}

pub fn push_others(label: &str, line: &Value) {
    OUTBOXES.push_others(label, line);
}

pub fn push_all(line: &Value) {
    OUTBOXES.push_all(line);
}

pub fn take(label: &str) -> Vec<String> {
    OUTBOXES.take(label)
}

pub fn take_ended(label: &str) -> Option<String> {
    OUTBOXES.take_ended(label)
}

pub fn drained_within(limit: Duration) -> bool {
    OUTBOXES.drained_within(limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_line_reaches_the_open_channels_it_is_meant_for() {
        let outboxes = Outboxes::new();
        outboxes.open("a");
        outboxes.open("b");
        outboxes.push_others("a", &json!({"event": "notice", "text": "x"}));
        outboxes.push("a", &json!({"event": "state"}));
        assert_eq!(outboxes.take("a"), [r#"{"event":"state"}"#]);
        assert_eq!(outboxes.take("b"), [r#"{"event":"notice","text":"x"}"#]);
        outboxes.push("gone", &json!({"event": "state"}));
        assert!(outboxes.take("gone").is_empty());
    }

    #[test]
    fn a_full_outbox_keeps_its_newest_lines_and_says_how_many_it_left_out() {
        let outboxes = Outboxes::new();
        outboxes.open("full");
        for n in 0..(KEPT + 5) {
            outboxes.push("full", &json!({"n": n}));
        }
        let kept = outboxes.take("full");
        assert_eq!(kept.len(), KEPT + 1);
        assert_eq!(
            kept[0],
            r#"{"event":"notice","text":"5 earlier notices were left out"}"#
        );
        assert_eq!(kept[1], r#"{"n":5}"#);
        assert!(outboxes.take("full").is_empty());
    }

    #[test]
    fn the_end_is_taken_out_and_the_rest_waits() {
        let outboxes = Outboxes::new();
        outboxes.open("locked");
        outboxes.push("locked", &json!({"event": "notice", "text": "x"}));
        outboxes.push("locked", &json!({"event": "ended", "reason": "restart"}));
        assert_eq!(
            outboxes.take_ended("locked").as_deref(),
            Some(r#"{"event":"ended","reason":"restart"}"#)
        );
        assert_eq!(
            outboxes.take("locked"),
            [r#"{"event":"notice","text":"x"}"#]
        );
    }
}
