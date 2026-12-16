use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use crate::model::{Declared, Env, Request, Response, Spec};

const PING_TIMEOUT_S: u64 = 2;

pub fn call(socket: &Path, request: &Request) -> io::Result<Response> {
    crate::commands::output::contacted();
    let mut stream = UnixStream::connect(socket)?;
    send(&mut stream, request)?;
    receive(stream)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the service closed the connection without an answer",
        )
    })
}

fn send(stream: &mut UnixStream, request: &Request) -> io::Result<()> {
    let versioned = crate::durability::negotiation::envelope(request);
    if matches!(request, Request::Ping) {
        stream.set_read_timeout(Some(std::time::Duration::from_secs(PING_TIMEOUT_S)))?;
    }
    if let Request::Wait { timeout_ms, .. } = request
        && *timeout_ms <= 1000
    {
        stream.set_read_timeout(Some(std::time::Duration::from_millis(timeout_ms + 1000)))?;
        stream.set_write_timeout(Some(std::time::Duration::from_secs(1)))?;
    }
    let mut bytes = serde_json::to_vec(&versioned)?;
    bytes.push(b'\n');
    stream.write_all(&bytes)
}

fn receive(stream: UnixStream) -> io::Result<Option<Response>> {
    let mut line = String::new();
    match BufReader::new(stream).read_line(&mut line) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return Ok(None),
        Err(error) => return Err(error),
    }
    serde_json::from_str(&line)
        .map(crate::durability::negotiation::understood)
        .map(Some)
        .map_err(io::Error::other)
}

const ATTEMPTS: usize = 5;

pub fn reads_only(request: &Request) -> bool {
    match request {
        Request::Ping
        | Request::Host
        | Request::Status { .. }
        | Request::Wait { .. }
        | Request::Queue
        | Request::Explain { .. }
        | Request::Attempts { .. }
        | Request::History { .. }
        | Request::Pressure { .. }
        | Request::PressureControl
        | Request::Output { .. }
        | Request::LogQuery { .. }
        | Request::Attach { .. }
        | Request::Config { reload: false } => true,
        Request::ResourceUpdateStatus { abandon, .. } => !abandon,
        Request::Object { operation, .. } => matches!(
            operation,
            crate::objects::Operation::List | crate::objects::Operation::Show { .. }
        ),
        Request::Extended { call } => call.read_only(),
        Request::Versioned { request, .. } => reads_only(request),
        _ => false,
    }
}

fn keyed(request: &mut Request) -> bool {
    match request {
        Request::Submit {
            idempotency_key, ..
        }
        | Request::Create {
            idempotency_key, ..
        } => {
            if idempotency_key.is_none() {
                *idempotency_key = Some(automatic_key());
            }
            true
        }
        _ => false,
    }
}

pub const AUTOMATIC_KEY: &str = "auto:";

fn automatic_key() -> String {
    let mut bytes = [0u8; 16];
    let read = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    if read != bytes.len() as isize {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        bytes[..16].copy_from_slice(&(now ^ u128::from(std::process::id())).to_le_bytes());
    }
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{AUTOMATIC_KEY}{hex}")
}

pub fn request(socket: &Path, request: &Request) -> Result<Response, String> {
    crate::commands::output::contacted();
    let mut request = request.clone();
    let on_demand = matches!(
        crate::ondemand::reach(),
        crate::ondemand::Reach::OnDemand(_)
    );
    let keyed = if on_demand {
        keyed(&mut request)
    } else {
        matches!(
            &request,
            Request::Submit {
                idempotency_key: Some(_),
                ..
            } | Request::Create {
                idempotency_key: Some(_),
                ..
            }
        )
    };
    let repeatable = keyed || reads_only(&request);
    for _ in 0..ATTEMPTS {
        let (mut stream, started) = crate::ondemand::connect(socket)?;
        let sent = send(&mut stream, &request);
        if let Some(started) = started {
            started.confirm()?;
        }
        let answer = match sent {
            Ok(()) => receive(stream).map_err(|error| error.to_string())?,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => None,
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => None,
            Err(error) => return Err(error.to_string()),
        };
        if let Some(response) = answer {
            return Ok(response);
        }
        if !repeatable {
            return Err(crate::ondemand::message(
                "the service ended before it answered; the request may have been carried out, so it is not repeated; look at the state before asking again",
                &[],
            ));
        }
    }
    Err(crate::ondemand::message(
        "the service closed {count} connections in a row without an answer; nothing was repeated beyond that",
        &[("count", ATTEMPTS.to_string())],
    ))
}

pub fn argv_of(words: &[String]) -> Vec<String> {
    words.to_vec()
}

pub fn spec(
    words: &[String],
    cwd: PathBuf,
    session: String,
    declared: Declared,
    queue: Option<String>,
) -> Spec {
    Spec {
        argv: argv_of(words),
        cwd,
        session,
        declared,
        queue,
    }
}

pub fn env() -> Env {
    if let Some(env) = crate::clientif::invocation::env() {
        return env;
    }
    Env {
        vars: std::env::vars().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_argument_and_multiple_arguments_remain_literal() {
        assert_eq!(
            argv_of(&["cargo test | tail".to_string()]),
            vec!["cargo test | tail"]
        );
        assert_eq!(
            argv_of(&["cargo".to_string(), "test".to_string()]),
            vec!["cargo", "test"]
        );
    }

    #[test]
    fn resource_submissions_cannot_be_mistaken_for_legacy_requests() {
        use std::os::unix::net::UnixListener;
        let path =
            std::env::temp_dir().join(format!("job-version-envelope-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            writeln!(
                stream,
                "{{\"Error\":{{\"message\":\"unsupported envelope\"}}}}"
            )
            .unwrap();
            value
        });
        let request = Request::Submit {
            spec: Box::new(Spec {
                argv: vec!["true".to_owned()],
                cwd: std::env::temp_dir(),
                session: "test".to_owned(),
                queue: None,
                declared: Declared {
                    resources: crate::resource_policy::Controls {
                        cpu_limit_milli: Some(crate::resource_policy::Limit::Value(500)),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            }),
            env: Env { vars: Vec::new() },
            idempotency_key: None,
        };
        assert!(matches!(
            call(&path, &request).unwrap(),
            Response::Error { .. }
        ));
        let wire = peer.join().unwrap();
        assert!(wire.get("Submit").is_none());
        assert_eq!(wire["Versioned"]["protocol"], crate::model::PROTOCOL);
        assert_eq!(
            wire["Versioned"]["request"]["Submit"]["spec"]["declared"]["cpu_limit_milli"],
            500
        );
        std::fs::remove_file(path).unwrap();
    }
}
