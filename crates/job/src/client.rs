use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::model::{Declared, Env, Request, Response, Spec};
use crate::ondemand::again::{Asking, Ended};

const PING_TIMEOUT_S: u64 = 2;

pub const ANSWER_WITHIN: &str = "JOB_ANSWER_WITHIN";

pub fn answer_within() -> Result<Option<Duration>, String> {
    let Some(text) = std::env::var_os(ANSWER_WITHIN) else {
        return Ok(None);
    };
    let text = text.to_string_lossy().into_owned();
    if text.is_empty() {
        return Ok(None);
    }
    let refused = |reason: String| {
        crate::ondemand::message(
            "{variable} must be a duration above 0, such as 5s: {reason}",
            &[("variable", ANSWER_WITHIN.to_owned()), ("reason", reason)],
        )
    };
    match crate::units::parse_duration_ms(&text) {
        Ok(0) => Err(refused(format!("`{text}`"))),
        Ok(ms) => Ok(Some(Duration::from_millis(ms))),
        Err(error) => Err(refused(error)),
    }
}

fn within(request: &Request, limit: Duration) -> Duration {
    match request {
        Request::Wait { timeout_ms, .. } => {
            limit.saturating_add(Duration::from_millis(*timeout_ms))
        }
        Request::Versioned { request, .. } => within(request, limit),
        _ => limit,
    }
}

fn shown(limit: Duration) -> String {
    crate::units::format_duration_ms(u64::try_from(limit.as_millis()).unwrap_or(u64::MAX))
}

fn late(limit: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        crate::ondemand::message(
            "the service did not answer within {limit}",
            &[("limit", shown(limit))],
        ),
    )
}

pub fn call(socket: &Path, request: &Request) -> io::Result<Response> {
    let limit =
        answer_within().map_err(|text| io::Error::new(io::ErrorKind::InvalidInput, text))?;
    exchange(socket, request, limit)
}

pub fn call_unbounded(socket: &Path, request: &Request) -> io::Result<Response> {
    exchange(socket, request, None)
}

pub fn call_within(socket: &Path, request: &Request, limit: Duration) -> io::Result<Response> {
    let own = answer_within().map_err(|text| io::Error::new(io::ErrorKind::InvalidInput, text))?;
    exchange(
        socket,
        request,
        Some(own.map_or(limit, |own| own.min(limit))),
    )
}

fn exchange(socket: &Path, request: &Request, limit: Option<Duration>) -> io::Result<Response> {
    crate::commands::output::contacted();
    let limit = limit.map(|limit| within(request, limit));
    let mut stream = job_sys::socket::connect_by(
        socket,
        limit.and_then(|limit| Instant::now().checked_add(limit)),
    )
    .map_err(|error| match error.kind() {
        io::ErrorKind::TimedOut => late(limit.unwrap_or_default()),
        _ => error,
    })?;
    let deadline = limit.and_then(|limit| Instant::now().checked_add(limit));
    let shown = limit.or_else(|| own_timeout(request));
    let timed_out = || late(shown.unwrap_or_default());
    match send(&mut stream, request, deadline) {
        Err(error) if waited(&error) => return Err(timed_out()),
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    receive(stream, deadline).map_err(|ended| match ended {
        Ended::Failed(error) if waited(&error) => timed_out(),
        Ended::Failed(error) => error,
        Ended::Unread | Ended::Unanswered => io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the service closed the connection without an answer",
        ),
    })
}

fn own_timeout(request: &Request) -> Option<Duration> {
    match request {
        Request::Ping => Some(Duration::from_secs(PING_TIMEOUT_S)),
        Request::Wait { timeout_ms, .. } if *timeout_ms <= 1000 => {
            Some(Duration::from_millis(timeout_ms + 1000))
        }
        Request::Versioned { request, .. } => own_timeout(request),
        _ => None,
    }
}

fn left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::from(io::ErrorKind::TimedOut));
    }
    Ok(left)
}

fn waited(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn send(stream: &mut UnixStream, request: &Request, deadline: Option<Instant>) -> io::Result<()> {
    let versioned = crate::durability::negotiation::envelope(request);
    if matches!(request, Request::Ping) {
        stream.set_read_timeout(Some(Duration::from_secs(PING_TIMEOUT_S)))?;
    }
    if let Request::Wait { timeout_ms, .. } = request
        && *timeout_ms <= 1000
    {
        stream.set_read_timeout(Some(Duration::from_millis(timeout_ms + 1000)))?;
        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    }
    let mut by_deadline = false;
    if let Some(deadline) = deadline {
        let left = left(deadline)?;
        let set = stream.write_timeout()?;
        by_deadline = set.is_none_or(|set| set >= left);
        stream.set_write_timeout(Some(set.map_or(left, |set| set.min(left))))?;
    }
    let mut bytes = serde_json::to_vec(&versioned)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).map_err(|error| {
        if by_deadline && waited(&error) {
            io::Error::from(io::ErrorKind::TimedOut)
        } else {
            error
        }
    })
}

fn receive(stream: UnixStream, deadline: Option<Instant>) -> Result<Response, Ended> {
    let set = stream.read_timeout().map_err(Ended::Failed)?;
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    let read = loop {
        let mut by_deadline = false;
        if let Some(deadline) = deadline {
            let left = left(deadline).map_err(Ended::Failed)?;
            by_deadline = set.is_none_or(|set| set >= left);
            reader
                .get_ref()
                .set_read_timeout(Some(set.map_or(left, |set| set.min(left))))
                .map_err(Ended::Failed)?;
        }
        match reader.read_until(b'\n', &mut line) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if by_deadline && waited(&error) => {}
            other => break other,
        }
    };
    match read {
        Err(error) if error.kind() != io::ErrorKind::ConnectionReset => {
            return Err(Ended::Failed(error));
        }
        Err(_) if line.is_empty() => return Err(Ended::Unread),
        _ => {}
    }
    match serde_json::from_slice(&line) {
        Ok(response) => Ok(crate::durability::negotiation::understood(response)),
        Err(_) if !line.ends_with(b"\n") => Err(Ended::Unanswered),
        Err(error) => Err(Ended::Failed(error.into())),
    }
}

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

fn keyed(request: &mut Request) -> Option<String> {
    match request {
        Request::Submit {
            idempotency_key, ..
        }
        | Request::Create {
            idempotency_key, ..
        } => Some(idempotency_key.get_or_insert_with(automatic_key).clone()),
        _ => None,
    }
}

pub const AUTOMATIC_KEY: &str = "auto:";

fn automatic_key() -> String {
    let mut bytes = [0u8; 16];
    if job_sys::memory::random(&mut bytes).is_err() {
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
    let key = keyed(&mut request);
    let reading = reads_only(&request);
    let keyed = key.is_some();
    let mut asking = Asking::new(key, reading);
    let limit = answer_within()?;
    let unanswered = |limit: Duration| {
        let values = [
            ("limit", shown(within(&request, limit))),
            ("variable", ANSWER_WITHIN.to_owned()),
        ];
        crate::ondemand::message(
            if reading {
                "the service did not answer within {limit} ({variable}); the request only reads, so nothing was changed"
            } else if keyed {
                "the service did not answer within {limit} ({variable})"
            } else {
                "the service did not answer within {limit} ({variable}); the request may have been carried out; look at the state before asking again"
            },
            &values,
        )
    };
    loop {
        let (mut stream, started) = match crate::ondemand::connect(socket) {
            Ok(connected) => connected,
            Err(reason) => {
                asking.unreachable(reason)?;
                continue;
            }
        };
        asking.sending()?;
        let deadline = limit.and_then(|limit| Instant::now().checked_add(within(&request, limit)));
        let sent = send(&mut stream, &request, deadline);
        if let Some(started) = started
            && let Err(reason) = started.confirm()
        {
            return Err(asking.unready(reason, &stream));
        }
        let whole = sent.is_ok();
        if let Err(error) = &sent
            && error.kind() == io::ErrorKind::TimedOut
        {
            let text = crate::ondemand::message(
                "the service did not take the request within {limit} ({variable}); it was not sent whole, so nothing was changed",
                &[
                    ("limit", shown(within(&request, limit.unwrap_or_default()))),
                    ("variable", ANSWER_WITHIN.to_owned()),
                ],
            );
            return Err(asking.failed(text, false));
        }
        if let Err(error) = sent
            && !matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            )
        {
            return Err(asking.failed(error.to_string(), false));
        }
        match receive(stream, deadline) {
            Ok(response) => return asking.answered(response),
            Err(Ended::Unread) => asking.closed(false)?,
            Err(Ended::Unanswered) => asking.closed(whole)?,
            Err(Ended::Failed(error)) if error.kind() == io::ErrorKind::TimedOut => {
                let text = unanswered(limit.unwrap_or_default());
                return Err(asking.failed(text, whole));
            }
            Err(Ended::Failed(error)) => return Err(asking.failed(error.to_string(), whole)),
        }
    }
}

pub fn unknown() -> bool {
    crate::ondemand::again::unknown()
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
