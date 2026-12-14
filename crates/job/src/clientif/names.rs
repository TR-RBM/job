use serde_json::{Value, json};

use crate::cli2::candidates::{LIMIT, Query};
use crate::daemon::{Shared, client_service};

use super::args::{self, Args};
use super::message;

const OP: &str = "names";

fn queried(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "queue_path" => &["queue"],
        "group_path" => &["group"],
        "object_path" => &["object"],
        "job_id" | "job_id_set" => &["job"],
        "any_job_id" | "any_job_id_set" => &["anyjob"],
        "ended_job_id" | "ended_job_id_set" => &["ended"],
        "held_job_id" | "held_job_id_set" => &["held"],
        "waiting_job_id" | "waiting_job_id_set" => &["waiting"],
        "running_job_id" | "running_job_id_set" => &["running"],
        "suspended_job_id" | "suspended_job_id_set" => &["suspended"],
        "active_job_id" | "active_job_id_set" => &["active"],
        "updatable_job_id" | "updatable_job_id_set" => &["updatable"],
        "terminal_job_id" | "terminal_job_id_set" => &["terminal"],
        "job_id_or_path" => &["target"],
        "network" => &["net"],
        "network_name" => &["netname"],
        "profile" => &["profile"],
        "class" => &["class"],
        "preset" => &["profile", "class"],
        "host" => &["host"],
        "label" => &["label"],
        "session" => &["session"],
        "device" => &["device"],
        "operation" => &["operation"],
        "service" => &["service"],
        "image" => &["image"],
        "integration" => &["integration"],
        "key" => &["key"],
        "user" => &["user"],
        "mandate" => &["mandate"],
        "change" => &["change"],
        "system_image" => &["system_image"],
        "image_package" => &["image_package"],
        "partition" => &["partition"],
        "package" => &["package"],
        _ => return None,
    })
}

const LINE_WORDS: usize = 64;

fn line_of(args: &Args) -> Result<Vec<String>, String> {
    let Some(line) = args.get("line") else {
        return Ok(Vec::new());
    };
    let words: Option<Vec<String>> = line.as_array().and_then(|words| {
        words
            .iter()
            .map(|word| word.as_str().map(str::to_owned))
            .collect()
    });
    match words {
        Some(words) if words.len() <= LINE_WORDS => Ok(words),
        _ => Err(message(
            "`line` in the arguments of names is a list of at most 64 words",
        )),
    }
}

pub fn caller(shared: &Shared, stream: &std::os::unix::net::UnixStream, uid: u32) -> Value {
    let facts = super::peer::facts(shared, stream).unwrap_or(Value::Null);
    super::peer::with_user(json!({
        "uid": facts.get("uid").cloned().unwrap_or(json!(uid)),
        "job": facts.get("job").cloned().unwrap_or(Value::Null),
        "management": facts.get("management").cloned().unwrap_or(Value::Null),
    }))
}

pub fn claimed(claimed: &crate::daemon::Claimed) -> Value {
    super::peer::with_user(
        json!({"uid": claimed.uid, "job": claimed.job, "management": claimed.label}),
    )
}

pub fn answer(
    shared: &Shared,
    args: &Args,
    viewer: Option<u32>,
    session: Option<&str>,
    peer: &Value,
) -> Result<String, String> {
    let kind = args::text(args, OP, "kind")?
        .ok_or_else(|| message("names needs `kind`: a value kind of grammar or commands"))?;
    let prefix = args::text(args, OP, "prefix")?.unwrap_or("");
    let name = args::text(args, OP, "name")?;
    let line = line_of(args)?;
    let limit = match args::number(args, OP, "limit")? {
        None => LIMIT,
        Some(limit) if (1..=LIMIT as u64).contains(&limit) => limit as usize,
        Some(_) => {
            return Err(
                message("`limit` in the arguments of names is from 1 to {limit}")
                    .replace("{limit}", &LIMIT.to_string()),
            );
        }
    };
    if viewer.is_some() && kind == "integration" {
        return Err(message(
            "a user lists no integrations; they are for root and the members of wheel",
        ));
    }
    let Some(sources) = queried(kind) else {
        if let Some(found) = crate::daemon::management_domains::names(
            shared, kind, prefix, name, &line, peer, session,
        ) {
            let mut found = found?;
            let more = found.len() >= limit;
            found.truncate(limit);
            return Ok(json!({
                "names": found
                    .into_iter()
                    .map(|(name, description)| json!({"name": name, "description": description}))
                    .collect::<Vec<Value>>(),
                "more": more,
            })
            .to_string());
        }
        return Err(message("the service lists no names of the kind `{kind}`")
            .replace("{kind}", &kind.chars().take(64).collect::<String>()));
    };
    let mut names = Vec::new();
    for source in sources {
        let query = Query {
            kind: (*source).to_owned(),
            prefix: prefix.to_owned(),
            job: None,
            name: name.map(str::to_owned),
        };
        for candidate in client_service::named(shared, &query, viewer) {
            if !names
                .iter()
                .any(|(value, _): &(String, String)| *value == candidate.value)
            {
                names.push((candidate.value, candidate.description));
            }
        }
    }
    let more = names.len() >= limit;
    names.truncate(limit);
    Ok(json!({
        "names": names
            .into_iter()
            .map(|(name, description)| json!({"name": name, "description": description}))
            .collect::<Vec<Value>>(),
        "more": more,
    })
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claimed_channel_names_its_person_s_uid_session_job_and_label() {
        let channel = crate::daemon::Claimed {
            job: 815,
            person: "tim".to_owned(),
            session: "7".to_owned(),
            uid: 4_000_000_000,
            label: "session-7".to_owned(),
            mandate: None,
        };
        assert_eq!(
            claimed(&channel),
            json!({"uid": 4_000_000_000_u32, "job": 815, "management": "session-7"})
        );
    }

    #[test]
    fn the_caller_is_named_by_its_user_beside_its_uid_when_it_has_one() {
        assert_eq!(
            super::super::peer::with_user(json!({"uid": 0, "job": null})),
            json!({"uid": 0, "user": "root", "job": null})
        );
        assert_eq!(
            super::super::peer::with_user(json!({"uid": 4_000_000_000_u32})),
            json!({"uid": 4_000_000_000_u32})
        );
    }
}
