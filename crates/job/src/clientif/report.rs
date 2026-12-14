use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::daemon::Shared;
use crate::daemon::client_service::{self, Found};

use super::message;

const UNIT: usize = 16;
const TEXT: usize = 200;
const QUESTION: usize = 500;
const CHOICE: usize = 64;
const CHOICES: usize = 8;
const PUBLISH_EVERY: Duration = Duration::from_secs(1);

struct Kept {
    report: Map<String, Value>,
    published: Option<Instant>,
}

static REPORTS: Mutex<BTreeMap<u64, Kept>> = Mutex::new(BTreeMap::new());

fn locked() -> std::sync::MutexGuard<'static, BTreeMap<u64, Kept>> {
    REPORTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn of(id: u64) -> Value {
    locked()
        .get(&id)
        .filter(|kept| !kept.report.is_empty())
        .map_or(Value::Null, |kept| Value::Object(kept.report.clone()))
}

pub fn forget(id: u64) {
    locked().remove(&id);
}

fn wrong(member: &str, wanted: &str) -> String {
    message("`{member}` in the arguments of report must be {wanted}")
        .replace("{member}", member)
        .replace("{wanted}", &message(wanted))
}

fn text(value: &Value, member: &str, most: usize) -> Result<String, String> {
    match value.as_str() {
        Some(text) if text.len() <= most && !text.chars().any(char::is_control) => {
            Ok(text.to_owned())
        }
        _ => Err(wrong(member, "a line of text without control characters")
            + &message(", at most {most} bytes").replace("{most}", &most.to_string())),
    }
}

fn progress(value: &Value) -> Result<Value, String> {
    let Some(given) = value.as_object() else {
        return Err(wrong("progress", "an object or null"));
    };
    let done = given
        .get("done")
        .and_then(Value::as_u64)
        .ok_or_else(|| wrong("progress.done", "a whole number that is not negative"))?;
    let total = match given.get("total") {
        None | Some(Value::Null) => None,
        Some(total) => Some(
            total
                .as_u64()
                .ok_or_else(|| wrong("progress.total", "a whole number that is not negative"))?,
        ),
    };
    let unit = match given.get("unit") {
        None => String::new(),
        Some(unit) => text(unit, "progress.unit", UNIT)?,
    };
    let line = match given.get("text") {
        None => String::new(),
        Some(line) => text(line, "progress.text", TEXT)?,
    };
    Ok(json!({"done": done, "total": total, "unit": unit, "text": line}))
}

fn waiting(value: &Value) -> Result<Value, String> {
    let Some(given) = value.as_object() else {
        return Err(wrong("waiting", "an object or null"));
    };
    let question = text(
        given.get("question").unwrap_or(&Value::Null),
        "waiting.question",
        QUESTION,
    )?;
    let choices = match given.get("choices") {
        None => Vec::new(),
        Some(Value::Array(choices)) if choices.len() <= CHOICES => choices
            .iter()
            .map(|choice| text(choice, "waiting.choices", CHOICE))
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => {
            return Err(wrong("waiting.choices", "a list of lines")
                + &message(", at most {most} of them").replace("{most}", &CHOICES.to_string()));
        }
    };
    Ok(json!({"question": question, "choices": choices}))
}

fn caller(shared: &Shared) -> Result<u64, String> {
    let peer = crate::durability::peer::current()
        .ok_or_else(|| message("report is answered only to a process the service can identify"))?;
    std::fs::read_to_string(format!("/proc/{}/cgroup", peer.pid))
        .ok()
        .and_then(|cgroup| shared.job_of_cgroup(&cgroup))
        .ok_or_else(|| message("report is answered only to a process inside a running Job; it reports for its own Job"))
}

pub fn answer(shared: &Shared, args: &Map<String, Value>) -> Result<String, String> {
    if let Some(unknown) = args
        .keys()
        .find(|key| !matches!(key.as_str(), "progress" | "waiting" | "paused"))
    {
        return Err(
            message("report takes `progress`, `waiting` and `paused`, not `{member}`")
                .replace("{member}", &unknown.chars().take(64).collect::<String>()),
        );
    }
    let id = caller(shared)?;
    let Found::Job(loaded) = client_service::found(shared, id) else {
        return Err(message(
            "report is answered only to a process inside a running Job; it reports for its own Job",
        ));
    };
    if !loaded.job.state.active() {
        return Err(message(
            "report is answered only to a process inside a running Job; it reports for its own Job",
        ));
    }
    let given_progress = match args.get("progress") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(value) => Some(Some(progress(value)?)),
    };
    let given_waiting = match args.get("waiting") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(value) => Some(Some(waiting(value)?)),
    };
    let given_paused = match args.get("paused") {
        None => None,
        Some(Value::Bool(paused)) => Some(*paused),
        Some(_) => return Err(wrong("paused", "true or false")),
    };
    let (current, publish) = {
        let mut reports = locked();
        let kept = reports.entry(id).or_insert_with(|| Kept {
            report: Map::new(),
            published: None,
        });
        let before = (
            kept.report.get("waiting").cloned(),
            kept.report.contains_key("paused"),
        );
        for (member, given) in [("progress", given_progress), ("waiting", given_waiting)] {
            match given {
                None => {}
                Some(None) => {
                    kept.report.remove(member);
                }
                Some(Some(value)) => {
                    kept.report.insert(member.to_owned(), value);
                }
            }
        }
        match given_paused {
            None => {}
            Some(true) => {
                kept.report.insert("paused".to_owned(), Value::Bool(true));
            }
            Some(false) => {
                kept.report.remove("paused");
            }
        }
        if ["progress", "waiting", "paused"]
            .iter()
            .any(|member| kept.report.contains_key(*member))
        {
            kept.report
                .insert("at_ms".to_owned(), Value::from(crate::shim::now_ms()));
        } else {
            kept.report.clear();
        }
        let now = Instant::now();
        let publish = before
            != (
                kept.report.get("waiting").cloned(),
                kept.report.contains_key("paused"),
            )
            || kept
                .published
                .is_none_or(|last| now.duration_since(last) >= PUBLISH_EVERY);
        if publish {
            kept.published = Some(now);
        }
        (Value::Object(kept.report.clone()), publish)
    };
    if publish {
        super::index::observe(&loaded.store, &loaded.job);
    }
    Ok(json!({"job": id, "report": current}).to_string())
}
