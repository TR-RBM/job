use serde_json::{Map, Value, json};

use crate::commands::{self, Arity, Command, Opt, Section};

use super::message;

fn job_id(jobs: commands::Jobs) -> &'static str {
    use commands::Jobs;
    match jobs {
        Jobs::Unended => "job_id",
        Jobs::Any => "any_job_id",
        Jobs::Ended => "ended_job_id",
        Jobs::Held => "held_job_id",
        Jobs::Waiting => "waiting_job_id",
        Jobs::Running => "running_job_id",
        Jobs::Suspended => "suspended_job_id",
        Jobs::Active => "active_job_id",
        Jobs::Updatable => "updatable_job_id",
        Jobs::Terminal => "terminal_job_id",
    }
}

fn job_id_set(jobs: commands::Jobs) -> &'static str {
    use commands::Jobs;
    match jobs {
        Jobs::Unended => "job_id_set",
        Jobs::Any => "any_job_id_set",
        Jobs::Ended => "ended_job_id_set",
        Jobs::Held => "held_job_id_set",
        Jobs::Waiting => "waiting_job_id_set",
        Jobs::Running => "running_job_id_set",
        Jobs::Suspended => "suspended_job_id_set",
        Jobs::Active => "active_job_id_set",
        Jobs::Updatable => "updatable_job_id_set",
        Jobs::Terminal => "terminal_job_id_set",
    }
}

pub(super) fn kind(value: commands::Value) -> Value {
    let name = match value {
        commands::Value::JobId(jobs) => job_id(jobs),
        commands::Value::JobIdSet(jobs) => job_id_set(jobs),
        commands::Value::JobOrPath(_) => "job_id_or_path",
        commands::Value::QueuePath => "queue_path",
        commands::Value::GroupPath => "group_path",
        commands::Value::ObjectPath => "object_path",
        commands::Value::File => "file",
        commands::Value::Dir => "dir",
        commands::Value::Network => "network",
        commands::Value::NetworkName => "network_name",
        commands::Value::Profile | commands::Value::Class => "preset",
        commands::Value::Signal => "signal",
        commands::Value::Program => "program",
        commands::Value::Host => "host",
        commands::Value::Label => "label",
        commands::Value::Session => "session",
        commands::Value::Device => "device",
        commands::Value::IoDevice(_) => "io_device",
        commands::Value::Attempt => "attempt",
        commands::Value::Monitor => "monitor",
        commands::Value::Operation => "operation",
        commands::Value::Service => "service",
        commands::Value::Image => "image",
        commands::Value::Integration => "integration",
        commands::Value::Key => "key",
        commands::Value::User => "user",
        commands::Value::Mandate => "mandate",
        commands::Value::Change => "change",
        commands::Value::SystemImage => "system_image",
        commands::Value::ImagePackage => "image_package",
        commands::Value::Partition => "partition",
        commands::Value::Package => "package",
        commands::Value::Free => "free",
        commands::Value::Words(lists) => {
            let words: Vec<&str> = lists.iter().flat_map(|list| list.iter().copied()).collect();
            return json!({"kind": "words", "words": words});
        }
        commands::Value::List { alone, items, .. } => {
            let words: Vec<&str> = alone.iter().chain(items).copied().collect();
            return json!({"kind": "words", "words": words});
        }
        commands::Value::Either(words) => {
            return json!({"kind": "free", "words": words});
        }
    };
    json!({"kind": name})
}

fn option(option: &Opt, german: bool) -> Value {
    json!({
        "long": option.long,
        "short": option.short,
        "arity": match option.arity {
            Arity::Flag => "flag",
            Arity::One => "one",
            Arity::Many => "many",
        },
        "value": kind(option.value),
        "meta": option.meta,
        "help": commands::message_in(german, option.help),
    })
}

fn groups(command: &Command, german: bool) -> Vec<Value> {
    let mut merged: Vec<(&str, bool, Vec<&Opt>)> = Vec::new();
    for group in command.groups() {
        let at = match merged
            .iter()
            .position(|(heading, legacy, _)| *heading == group.heading && *legacy == group.legacy)
        {
            Some(at) => at,
            None => {
                merged.push((group.heading, group.legacy, Vec::new()));
                merged.len() - 1
            }
        };
        for option in group.options {
            if !merged
                .iter()
                .any(|(_, _, known)| known.iter().any(|known| known.long == option.long))
            {
                merged[at].2.push(option);
            }
        }
    }
    merged
        .into_iter()
        .filter(|(_, _, options)| !options.is_empty())
        .map(|(heading, legacy, options)| {
            json!({
                "heading": commands::message_in(german, heading),
                "legacy": legacy,
                "options": options
                    .into_iter()
                    .map(|known| option(known, german))
                    .collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn section(section: Section) -> Option<&'static str> {
    match section {
        Section::Execution => Some("execution"),
        Section::Interaction => Some("interaction"),
        Section::Inspection => Some("inspection"),
        Section::Organization => Some("organization"),
        Section::Administration => Some("administration"),
        Section::Legacy => Some("legacy"),
        Section::Internal => None,
    }
}

fn described(command: &Command, german: bool) -> Option<Value> {
    if command.hidden {
        return None;
    }
    let section = section(command.section)?;
    Some(json!({
        "path": command.path,
        "short": command.short,
        "section": section,
        "summary": commands::message_in(german, command.summary),
        "usage": commands::synopsis(command).first().cloned().unwrap_or_default(),
        "groups": groups(command, german),
        "operands": command
            .operands
            .iter()
            .map(|operand| {
                json!({
                    "name": operand.name,
                    "value": kind(operand.value),
                    "required": operand.required,
                    "repeat": operand.repeat,
                    "help": commands::message_in(german, operand.help),
                })
            })
            .collect::<Vec<_>>(),
        "trailing_command": command.trailing_command,
        "end_of_options": command.end_of_options,
        "exits": command
            .exits
            .iter()
            .map(|(status, meaning)| json!([status, commands::message_in(german, meaning)]))
            .collect::<Vec<_>>(),
        "kind": command.kind,
        "available": command.available,
        "notes": command
            .notes
            .iter()
            .map(|note| commands::message_in(german, note))
            .collect::<Vec<_>>(),
    }))
}

pub fn answer(args: &Map<String, Value>) -> Result<Value, String> {
    let german = match args.get("language") {
        None => commands::german(),
        Some(Value::String(language)) if language == "en" => false,
        Some(Value::String(language)) if language == "de" => true,
        Some(_) => return Err(message("language is `en` or `de`")),
    };
    Ok(json!({
        "language": if german { "de" } else { "en" },
        "global": commands::global_options()
            .options
            .iter()
            .map(|known| option(known, german))
            .collect::<Vec<_>>(),
        "commands": commands::all()
            .filter_map(|command| described(command, german))
            .collect::<Vec<_>>(),
    }))
}
