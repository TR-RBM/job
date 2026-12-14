use serde_json::{Map, Value, json};

use crate::commands;
use crate::grammar::data::{Described, described};
use crate::grammar::{Effect, program};

use super::message;
use super::table::kind;

fn precise(value: commands::Value) -> Value {
    match value {
        commands::Value::Profile => json!({"kind": "profile"}),
        commands::Value::Class => json!({"kind": "class"}),
        other => kind(other),
    }
}

fn view_of(area: &str, verbs: &[&str]) -> Option<Value> {
    let action =
        |key: &str, word: &str, line: &str| json!({"key": key, "word": word, "line": line});
    let column = |field: &str, heading: &str, kind: &str, priority: u8| json!({"field": field, "heading": heading, "type": kind, "priority": priority});
    match (area, verbs) {
        ("job", ["output"]) => Some(json!({
            "rows": {"key": "number"},
            "columns": [
                column("number", "line", "count", 2),
                column("stream", "stream", "words", 3),
                column("line", "output", "text", 1),
            ],
            "actions": [],
            "sections": [],
            "chart": null,
            "live": true,
            "grows": true,
        })),
        ("job", []) => Some(json!({
            "rows": {"key": "id"},
            "columns": [
                column("id", "job", "text", 1),
                column("state", "state", "words", 1),
                column("queue", "queue", "name", 2),
                column("command", "command", "text", 3),
                {"field": "cpu", "heading": "cpu", "type": "count", "unit": "%", "priority": 2, "sampled": true},
                {"field": "memory", "heading": "memory", "type": "bytes", "priority": 2, "sampled": true},
            ],
            "orders": {"keyword": "order", "words": ["activity", "id", "started", "ended", "memory", "cpu"]},
            "open": "job {id} show",
            "actions": [
                action("c", "cancel", "job {id} cancel"),
                action("r", "release", "job {id} release"),
                action("z", "suspend", "job {id} suspend"),
                action("u", "resume", "job {id} resume"),
                action("e", "explain", "job {id} explain"),
            ],
            "sections": [],
            "chart": null,
            "live": true,
        })),
        ("queue", []) => Some(json!({
            "rows": {"key": "name"},
            "columns": [
                column("name", "queue", "name", 1),
                column("kind", "kind", "words", 3),
                column("running", "running", "count", 1),
                column("queued", "queued", "count", 1),
                column("held", "held", "count", 2),
                column("max-running", "max-running", "count", 2),
                column("state", "state", "words", 2),
            ],
            "open": "job queue {name} view",
            "actions": [
                action("z", "suspend", "queue {name} suspend"),
                action("u", "resume", "queue {name} resume"),
                action("e", "explain", "queue {name} explain"),
            ],
            "sections": [],
            "chart": null,
            "live": true,
        })),
        _ => None,
    }
}

fn route(route: &Described, german: bool) -> Value {
    let text = |key: &str| {
        if key.is_empty() {
            String::new()
        } else {
            commands::message_in(german, key)
        }
    };
    let mut rendered = json!({
        "area": route.area.join(" "),
        "name": route.name,
        "name_kind": route.name_kind.map(|value| precise(value)["kind"].clone()),
        "action": route.action,
        "command": route.command,
        "keywords": route.keywords.iter().map(|keyword| json!({
            "word": keyword.word,
            "value": precise(keyword.value),
            "meta": keyword.meta,
            "repeat": keyword.repeat,
            "help": text(keyword.help),
        })).collect::<Vec<_>>(),
        "switches": route.switches.iter().map(|switch| json!({
            "word": switch.word,
            "help": text(switch.help),
        })).collect::<Vec<_>>(),
        "operands": route.operands.iter().map(|operand| json!({
            "name": operand.name,
            "value": precise(operand.value),
            "required": operand.required,
            "repeat": operand.repeat,
            "help": text(operand.help),
        })).collect::<Vec<_>>(),
        "trailing_command": route.trailing_command,
        "attach": route.attach,
        "administrative": route.administrative,
        "effect": match route.effect {
            Effect::Reads => "reads",
            Effect::Acts => "acts",
        },
        "asks": route.asks,
        "help": text(route.summary),
        "syntax": route.syntax,
    });
    if (route.name == "absent" || !route.action.is_empty())
        && let Some(view) = view_of(&route.area.join(" "), route.action)
    {
        if let Some(switches) = rendered["switches"].as_array_mut() {
            switches.push(json!({"word": "view", "help": text("open the view of this line")}));
        }
        rendered["syntax"] = Value::from(format!("{} {{view}}", route.syntax));
        rendered["view"] = view;
    }
    rendered
}

pub fn answer(shared: &crate::daemon::Shared, args: &Map<String, Value>) -> Result<Value, String> {
    let german = match args.get("language") {
        None => commands::german(),
        Some(Value::String(language)) if language == "en" => false,
        Some(Value::String(language)) if language == "de" => true,
        Some(_) => return Err(message("language is `en` or `de`")),
    };
    let language = if german { "de" } else { "en" };
    let (domain_routes, domains) =
        crate::daemon::management_domains::grammar_routes(shared, language);
    Ok(json!({
        "language": language,
        "program": program(),
        "routes": described()
            .iter()
            .map(|described| route(described, german))
            .chain(domain_routes)
            .collect::<Vec<_>>(),
        "domains": domains,
    }))
}
