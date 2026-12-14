use std::io;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::peer::{caller_service, received};
use super::{Lines, message, send};

use crate::daemon::Shared;

const WAIT: Duration = Duration::from_secs(5);

fn error(id: &serde_json::Number, text: String) -> String {
    json!({"re": id, "error": {"message": text}}).to_string()
}

fn service_name(session: &str) -> &str {
    session.strip_prefix("service:").unwrap_or(session)
}

pub fn verify(
    shared: &Arc<Shared>,
    id: &serde_json::Number,
    args: &Map<String, Value>,
    lines: &mut Lines,
    writer: &mut UnixStream,
) -> io::Result<()> {
    let Some(caller) = caller_service(shared).filter(|facts| facts.verifies_passwords) else {
        return send(
            writer,
            &error(
                id,
                message("verify is answered only to a service declared with verifies_passwords"),
            ),
        );
    };
    let Some(user) = args
        .get("user")
        .and_then(Value::as_str)
        .filter(|user| !user.is_empty() && user.len() <= 256)
    else {
        return send(
            writer,
            &error(
                id,
                message("verify needs `user`: the account whose password is checked"),
            ),
        );
    };
    if !lines.reader.buffer().is_empty() || !lines.waiting.is_empty() || !lines.partial.is_empty() {
        return send(
            writer,
            &error(
                id,
                message("send nothing after verify until it asks for the descriptor"),
            ),
        );
    }
    send(
        writer,
        &json!({"re": id, "ready": "descriptor"}).to_string(),
    )?;
    let stream = lines.reader.get_ref();
    stream.set_read_timeout(Some(WAIT))?;
    let secret = match received(stream) {
        Ok(Some(secret)) => secret,
        Ok(None) | Err(_) => {
            return send(
                writer,
                &error(
                    id,
                    message(
                        "no descriptor came within 5 s; send one byte with the secret's descriptor attached (SCM_RIGHTS)",
                    ),
                ),
            );
        }
    };
    let store = <Shared as crate::auth::Sessions>::store(shared);
    let ok = crate::auth::checked_for_service(
        &store,
        crate::durability::peer::current(),
        user,
        service_name(&caller.session),
        &secret,
    );
    send(writer, &json!({"re": id, "ok": {"ok": ok}}).to_string())
}

pub fn act(
    shared: &Arc<Shared>,
    id: &serde_json::Number,
    args: &Map<String, Value>,
    writer: &mut UnixStream,
) -> io::Result<()> {
    let Some(caller) = caller_service(shared).filter(|facts| !facts.may_act.is_empty()) else {
        return send(
            writer,
            &error(
                id,
                message("act is answered only to a service declared with may_act"),
            ),
        );
    };
    let domain = args
        .get("domain")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let words: Vec<String> = args
        .get("words")
        .and_then(Value::as_array)
        .map(|words| {
            words
                .iter()
                .filter_map(|word| word.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let answered = crate::daemon::management_domains::granted_act(
        shared,
        service_name(&caller.session),
        &caller.may_act,
        domain,
        &words,
    );
    match answered {
        Ok(lines) => send(
            writer,
            &json!({"re": id, "ok": {"lines": lines}}).to_string(),
        ),
        Err(text) => send(writer, &error(id, text)),
    }
}
