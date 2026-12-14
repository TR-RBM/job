use serde_json::Value;

use crate::model::{PROTOCOL, Request, Response};

pub const MIN_PROTOCOL: u32 = PROTOCOL;

fn unsupported() -> Response {
    Response::Unsupported {
        min: MIN_PROTOCOL,
        max: PROTOCOL,
        version: crate::daemon::version(),
    }
}

pub fn envelope(request: &Request) -> Request {
    match request {
        Request::Versioned { .. } => request.clone(),
        _ => Request::Versioned {
            protocol: PROTOCOL,
            min: Some(MIN_PROTOCOL),
            request: Box::new(request.clone()),
            language: Some(
                crate::reader::language().unwrap_or_else(crate::reader::from_environment),
            ),
        },
    }
}

pub fn language_of(line: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(line).ok()?;
    value
        .get("Versioned")?
        .get("language")?
        .as_str()
        .filter(|tag| crate::reader::well_shaped(tag))
        .map(str::to_owned)
}

pub enum Refusal {
    Unreadable(Box<Response>),
    Unknown(String, Box<Response>),
    Unsupported(Option<Box<Request>>, Box<Response>),
}

fn failure(text: String) -> Box<Response> {
    Box::new(Response::Error { message: text })
}

fn garbled(detail: &dyn std::fmt::Display) -> Refusal {
    Refusal::Unreadable(failure(format!("unreadable request: {detail}")))
}

fn name(raw: &Value) -> String {
    match raw {
        Value::String(name) => name.clone(),
        Value::Object(map) if map.len() == 1 => map.keys().next().cloned().unwrap_or_default(),
        _ => "?".to_owned(),
    }
}

fn spoken(text: &str, protocol: u64) -> String {
    super::message(text)
        .replace("{min}", &MIN_PROTOCOL.to_string())
        .replace("{max}", &PROTOCOL.to_string())
        .replace("{version}", &crate::daemon::version())
        .replace("{protocol}", &protocol.to_string())
}

fn unset(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(flag) => !flag,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
    }
}

pub fn unknown_fields(sent: &Value, read: &Value, path: &str, found: &mut Vec<String>) {
    match (sent, read) {
        (Value::Object(sent), Value::Object(read)) => {
            for (key, value) in sent {
                let here = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match read.get(key) {
                    Some(known) => unknown_fields(value, known, &here, found),
                    None if !unset(value) => found.push(here),
                    None => {}
                }
            }
        }
        (Value::Array(sent), Value::Array(read)) => {
            for (index, (value, known)) in sent.iter().zip(read).enumerate() {
                unknown_fields(value, known, &format!("{path}[{index}]"), found);
            }
        }
        _ => {}
    }
}

fn inner(protocol: u64, raw: &Value) -> Result<Request, Refusal> {
    let error = match serde_json::from_value::<Request>(raw.clone()) {
        Ok(request) => {
            let mut found = Vec::new();
            if let Ok(read) = serde_json::to_value(&request) {
                unknown_fields(raw, &read, "", &mut found);
            }
            if found.is_empty() {
                return Ok(request);
            }
            let name: String = name(raw).chars().take(64).collect();
            let message = spoken(
                "this service does not know the field {fields} of request {name} and would ignore it; it speaks request protocol {min} to {max} (version {version}) and the request came as protocol {protocol}; update the service",
                protocol,
            )
            .replace("{name}", &name)
            .replace("{fields}", &found.join(", "));
            return Err(Refusal::Unknown(name, failure(message)));
        }
        Err(error) => error.to_string(),
    };
    let name: String = name(raw).chars().take(64).collect();
    if error.starts_with("unknown variant") {
        let message = spoken(
            "this service does not know request {name}; it speaks request protocol {min} to {max} (version {version}) and the request came as protocol {protocol}",
            protocol,
        )
        .replace("{name}", &name);
        Err(Refusal::Unknown(name, failure(message)))
    } else {
        let message = spoken(
            "this service cannot read request {name} ({error}); it speaks request protocol {min} to {max} (version {version}) and the request came as protocol {protocol}",
            protocol,
        )
        .replace("{name}", &name)
        .replace("{error}", &error);
        Err(Refusal::Unknown(name, failure(message)))
    }
}

pub fn receive(line: &[u8]) -> Result<Request, Refusal> {
    let value: Value = serde_json::from_slice(line).map_err(|error| garbled(&error))?;
    let body = match &value {
        Value::Object(map) if map.len() == 1 => map.get("Versioned"),
        _ => None,
    };
    let Some(body) = body else {
        let request: Request = serde_json::from_value(value).map_err(|error| garbled(&error))?;
        return if super::audit::mutating(&request) {
            Err(Refusal::Unsupported(
                Some(Box::new(request)),
                Box::new(unsupported()),
            ))
        } else {
            Ok(request)
        };
    };
    let missing = || garbled(&"Versioned needs protocol, an optional min and request");
    let protocol = body
        .get("protocol")
        .and_then(Value::as_u64)
        .ok_or_else(missing)?;
    let lowest = match body.get("min") {
        None | Some(Value::Null) => protocol,
        Some(min) => min.as_u64().ok_or_else(missing)?,
    };
    let raw = body.get("request").ok_or_else(missing)?;
    if lowest > protocol
        || lowest > u64::from(PROTOCOL)
        || protocol < u64::from(MIN_PROTOCOL)
        || name(raw) == "Versioned"
    {
        return Err(Refusal::Unsupported(
            serde_json::from_value(raw.clone()).ok().map(Box::new),
            Box::new(unsupported()),
        ));
    }
    inner(protocol, raw)
}

pub fn understood(response: Response) -> Response {
    match response {
        Response::Unsupported { min, max, version } => Response::Error {
            message: super::message(
                "this job speaks request protocol {own_min} to {own_max} (version {own_version}); the daemon speaks {min} to {max} (version {version}); restart the daemon from the same release, or install it for both",
            )
            .replace("{own_min}", &MIN_PROTOCOL.to_string())
            .replace("{own_max}", &PROTOCOL.to_string())
            .replace("{own_version}", &crate::daemon::version())
            .replace("{min}", &min.to_string())
            .replace("{max}", &max.to_string())
            .replace("{version}", &version),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::unknown_fields;
    use serde_json::json;

    fn found(sent: serde_json::Value, read: serde_json::Value) -> Vec<String> {
        let mut found = Vec::new();
        unknown_fields(&sent, &read, "", &mut found);
        found
    }

    #[test]
    fn a_field_the_service_dropped_is_named_with_its_path() {
        let sent = json!({"Submit": {"spec": {"argv": ["true"], "gpu": "0"}}});
        let read = json!({"Submit": {"spec": {"argv": ["true"]}}});
        assert_eq!(found(sent, read), vec!["Submit.spec.gpu"]);
    }

    #[test]
    fn an_unknown_field_left_unset_is_not_named() {
        let sent =
            json!({"Submit": {"spec": {"argv": ["true"], "gpu": null, "pin": false, "tags": []}}});
        let read = json!({"Submit": {"spec": {"argv": ["true"]}}});
        assert!(found(sent, read).is_empty());
    }

    #[test]
    fn fields_inside_lists_are_compared_by_position() {
        let sent = json!({"Edit": {"items": [{"id": 1}, {"id": 2, "weight": 3}]}});
        let read = json!({"Edit": {"items": [{"id": 1}, {"id": 2}]}});
        assert_eq!(found(sent, read), vec!["Edit.items[1].weight"]);
    }

    struct Xorshift(u64);

    impl Xorshift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound.max(1) as u64) as usize
        }
    }

    fn generated(valid: &[Vec<u8>], random: &mut Xorshift, round: usize) -> Vec<u8> {
        let mut line = valid[round % valid.len()].clone();
        match round % 4 {
            0 => {
                let length = random.below(513);
                line = (0..length).map(|_| random.next() as u8).collect();
            }
            1 => {
                let at = random.below(line.len());
                line[at] ^= 1 << random.below(8);
            }
            2 => line.truncate(random.below(line.len() + 1)),
            _ => {
                let start = random.below(line.len());
                let end = start + random.below(line.len() - start + 1);
                let span = line[start..end].to_vec();
                let at = random.below(line.len() + 1);
                line.splice(at..at, span);
            }
        }
        line
    }

    #[test]
    fn receive_never_panics_on_generated_lines() {
        let valid = [
            serde_json::to_vec(&super::envelope(&crate::model::Request::Ping)).unwrap(),
            json!({"Submit": {"spec": {"argv": ["true"]}}})
                .to_string()
                .into_bytes(),
            json!({"Edit": {"items": [{"id": 1}, {"id": 2, "weight": 3}]}})
                .to_string()
                .into_bytes(),
        ];
        let mut random = Xorshift(0x9E37_79B9_7F4A_7C15);
        let mut answered = 0;
        for round in 0..20000 {
            let line = generated(&valid, &mut random, round);
            let _ = super::receive(&line);
            answered += 1;
        }
        assert_eq!(answered, 20000);
    }
}
