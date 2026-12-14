use serde_json::{Value, json};

use super::args::{self, Args};
use super::message;

const OP: &str = "recall";
const LIMIT: u64 = 200;
const DEFAULT: u64 = 50;

pub fn answer(args: &Args, person: &str) -> Result<Value, String> {
    let before = match args.get("before") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) => Some(cursor.parse::<u64>().map_err(|_| {
            message("`before` in the arguments of recall is a cursor of an earlier answer, or null")
        })?),
        Some(_) => {
            return Err(message(
                "`before` in the arguments of recall is a cursor of an earlier answer, or null",
            ));
        }
    };
    let contains = args::text(args, OP, "contains")?.filter(|text| !text.is_empty());
    let limit = match args::number(args, OP, "limit")? {
        None => DEFAULT,
        Some(limit) if (1..=LIMIT).contains(&limit) => limit,
        Some(_) => {
            return Err(
                message("`limit` in the arguments of recall is from 1 to {limit}")
                    .replace("{limit}", &LIMIT.to_string()),
            );
        }
    };
    let recall = crate::durability::audit::recall(person, contains, before, limit as usize)
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "lines": recall
            .lines
            .into_iter()
            .map(|line| json!({
                "at_ms": line.at_ms,
                "words": line.words,
                "result": line.result,
                "exit_status": line.exit_status,
                "refused": line.result == "refused",
                "cursor": line.seq.to_string(),
            }))
            .collect::<Vec<_>>(),
        "more": recall.more,
        "cursor": recall.cursor.map(|seq| seq.to_string()),
    }))
}
