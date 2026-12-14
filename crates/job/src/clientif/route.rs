use std::io;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::{Map, Number, Value, json};

use crate::daemon::{Claimed, Shared};
use crate::streams::Source;
use crate::streams::reader::Reader;

use super::record::{Chosen, chosen};
use super::{Lines, message, send};

const POLL: Duration = Duration::from_millis(25);
const FAILED: u8 = 125;
const FORCE: &str = "force";
const FILE_WAIT: Duration = Duration::from_secs(5);
const SECRET_WAIT: Duration = Duration::from_secs(300);
const SECRET_BYTES: i64 = 4096;

pub enum Carried {
    Refused,
    Ended(u8),
    Gone,
}

fn words_of(args: &Map<String, Value>) -> Result<Vec<String>, String> {
    let words = args
        .get("words")
        .and_then(Value::as_array)
        .filter(|words| !words.is_empty())
        .and_then(|words| {
            words
                .iter()
                .map(|word| word.as_str().map(str::to_owned))
                .collect::<Option<Vec<String>>>()
        })
        .ok_or_else(|| message("route needs `words`: the words of one line, as strings"))?;
    let mut words = words;
    if args.get("force").and_then(Value::as_bool) == Some(true)
        && !words.iter().any(|word| word == FORCE)
    {
        words.push(FORCE.to_owned());
    }
    Ok(words)
}

fn secret_of(
    id: &Number,
    lines: &mut Lines,
    writer: &mut UnixStream,
    keyword: &str,
) -> io::Result<Result<std::os::fd::OwnedFd, String>> {
    if !lines.reader.buffer().is_empty() || !lines.waiting.is_empty() || !lines.partial.is_empty() {
        return Ok(Err(message(
            "send nothing after a line that takes a secret until the service asks for it",
        )));
    }
    send(
        writer,
        &json!({"re": id, "ready": "secret", "keyword": keyword}).to_string(),
    )?;
    let stream = lines.reader.get_ref();
    stream.set_read_timeout(Some(SECRET_WAIT))?;
    let received = super::peer::received(stream);
    stream.set_read_timeout(None)?;
    let fd = match received {
        Ok(Some(fd)) => fd,
        Ok(None) => return Ok(Err(message("no secret came; nothing was carried out"))),
        Err(failure) => {
            return Ok(Err(message("no secret came within 5 minutes: {failure}")
                .replace("{failure}", &failure.to_string())));
        }
    };
    let raw = std::os::fd::AsRawFd::as_raw_fd(&fd);
    let seals = unsafe { libc::fcntl(raw, libc::F_GET_SEALS) };
    let wanted = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    let mut status: libc::stat = unsafe { std::mem::zeroed() };
    let sized = unsafe { libc::fstat(raw, &mut status) } == 0 && status.st_size <= SECRET_BYTES;
    if seals < 0 || seals & wanted != wanted || !sized {
        return Ok(Err(message(
            "the secret did not come as a sealed memory file of at most 4096 bytes",
        )));
    }
    Ok(Ok(fd))
}

fn file_of(
    id: &Number,
    lines: &mut Lines,
    writer: &mut UnixStream,
    path: &str,
) -> io::Result<Result<std::os::fd::OwnedFd, String>> {
    if !lines.reader.buffer().is_empty() || !lines.waiting.is_empty() || !lines.partial.is_empty() {
        return Ok(Err(message(
            "send nothing after a line that names a file until the service asks for its descriptor",
        )));
    }
    send(
        writer,
        &json!({"re": id, "ready": "descriptor", "path": path}).to_string(),
    )?;
    let stream = lines.reader.get_ref();
    stream.set_read_timeout(Some(FILE_WAIT))?;
    let received = super::peer::received(stream);
    stream.set_read_timeout(None)?;
    let fd = match received {
        Ok(Some(fd)) => fd,
        Ok(None) => {
            return Ok(Err(message(
                "no descriptor came with the next byte; open the file and send one byte with it attached (SCM_RIGHTS)",
            )));
        }
        Err(failure) => {
            return Ok(Err(message("no descriptor came within 5 s: {failure}")
                .replace("{failure}", &failure.to_string())));
        }
    };
    let mut status: libc::stat = unsafe { std::mem::zeroed() };
    let regular = unsafe { libc::fstat(std::os::fd::AsRawFd::as_raw_fd(&fd), &mut status) } == 0
        && status.st_mode & libc::S_IFMT == libc::S_IFREG;
    let flags = unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&fd), libc::F_GETFL) };
    if !regular || flags < 0 || flags & libc::O_ACCMODE != libc::O_RDONLY {
        return Ok(Err(message(
            "the descriptor for {path} is not a regular file opened for reading only",
        )
        .replace("{path}", path)));
    }
    Ok(Ok(fd))
}

fn columns_of(args: &Map<String, Value>) -> Option<u64> {
    args.get("terminal")
        .and_then(|terminal| terminal.get("cols"))
        .and_then(Value::as_u64)
        .filter(|columns| *columns > 0)
}

pub fn checked(words: &[String], management: bool) -> Result<crate::grammar::Carried, String> {
    let line = words.join(" ");
    let carried = crate::grammar::carried(words)?.ok_or_else(|| {
        message("route carries a line of the grammar, AREA [NAME] ACTION; `{line}` is not one")
            .replace("{line}", &line)
    })?;
    if carried.terminal {
        return Err(message(
            "`{line}` runs a program on a terminal of its own; route does not carry it",
        )
        .replace("{line}", &line));
    }
    if carried.administrative && !management {
        return Err(message(
            "`{line}` administers the system; it is carried on the management channel of an admin login",
        )
        .replace("{line}", &line));
    }
    Ok(carried)
}

pub fn within(
    shared: &Shared,
    mandate: u64,
    carried: &crate::grammar::Carried,
) -> Result<(), String> {
    let (found, current) = shared.mandate(mandate).ok_or_else(|| {
        message("mandate {id} no longer exists").replace("{id}", &mandate.to_string())
    })?;
    covered(&found, current, carried)
}

pub fn covered(
    found: &crate::management::mandate::Mandate,
    current: bool,
    carried: &crate::grammar::Carried,
) -> Result<(), String> {
    let mandate = found.id;
    if !current {
        return Err(message(
            "mandate {id} is revoked or has ended; a person grants a new one in the management portal",
        )
        .replace("{id}", &mandate.to_string()));
    }
    if !found.covers(&carried.area, &carried.action) {
        return Err(message("mandate {id} does not cover {area} {action}")
            .replace("{id}", &mandate.to_string())
            .replace("{area}", &carried.area)
            .replace("{action}", &carried.action));
    }
    Ok(())
}

struct Split {
    out: Vec<u8>,
    err: Vec<u8>,
}

struct Answer<'a> {
    id: &'a Number,
    writer: &'a mut UnixStream,
}

impl Answer<'_> {
    fn line(&mut self, text: &[u8], error: bool) -> io::Result<()> {
        let text = String::from_utf8_lossy(text);
        let text = text.strip_suffix('\r').unwrap_or(&text);
        let line = if error {
            json!({"re": self.id, "line": text, "stream": "err"})
        } else {
            json!({"re": self.id, "line": text})
        };
        send(self.writer, &line.to_string())
    }

    fn lines(&mut self, buffer: &mut Vec<u8>, bytes: &[u8], error: bool) -> io::Result<()> {
        buffer.extend_from_slice(bytes);
        while let Some(at) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=at).collect();
            self.line(&line[..at], error)?;
        }
        Ok(())
    }

    fn rest(&mut self, split: &mut Split) -> io::Result<()> {
        if !split.out.is_empty() {
            let out = std::mem::take(&mut split.out);
            self.line(&out, false)?;
        }
        if !split.err.is_empty() {
            let err = std::mem::take(&mut split.err);
            self.line(&err, true)?;
        }
        Ok(())
    }
}

pub fn serve(
    shared: &Shared,
    id: &Number,
    args: &Map<String, Value>,
    lines: &mut Lines,
    writer: &mut UnixStream,
    uid: u32,
    management: Option<&Claimed>,
) -> io::Result<Carried> {
    let refused = |writer: &mut UnixStream, text: String| -> io::Result<Carried> {
        send(
            writer,
            &json!({"re": id, "error": {"message": text}}).to_string(),
        )?;
        Ok(Carried::Refused)
    };
    let words = match words_of(args) {
        Ok(words) => words,
        Err(text) => return refused(writer, text),
    };
    let mut submitted = None;
    let mut file = None;
    let mut secret = None;
    match crate::daemon::management_domains::needed(shared, &words) {
        Some(crate::daemon::management_domains::Needed::File { word, path }) => {
            match file_of(id, lines, writer, &path)? {
                Ok(fd) => file = Some((word, fd)),
                Err(text) => return refused(writer, text),
            }
        }
        Some(crate::daemon::management_domains::Needed::Secret { word, keyword }) => {
            match secret_of(id, lines, writer, &keyword)? {
                Ok(fd) => secret = Some((word, fd)),
                Err(text) => return refused(writer, text),
            }
        }
        Some(crate::daemon::management_domains::Needed::Typed { keyword }) => {
            return refused(
                writer,
                message("`{keyword}` takes a secret, which is never written into the line; leave the value out, and the client asks for it without echo")
                    .replace("{keyword}", &keyword),
            );
        }
        None => {}
    }
    if let Some(result) =
        crate::daemon::management_domains::line_with(shared, &words, uid, management, file, secret)
    {
        let mut carried = match result {
            Ok(carried) => carried,
            Err(text) => return refused(writer, text),
        };
        if let Some(submission) = carried.submit.take() {
            let cwd = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from);
            match shared.submit_for(uid, management, submission, cwd, columns_of(args)) {
                Ok(job) => submitted = Some(job),
                Err(text) => return refused(writer, text),
            }
        } else {
            let mut answer = Answer { id, writer };
            for line in &carried.lines {
                answer.line(line.as_bytes(), false)?;
            }
            let mut ended = json!({"exit_status": 0, "staged": carried.staged});
            if let Some(state) = state(shared, management) {
                ended["state"] = state;
            }
            send(answer.writer, &json!({"re": id, "end": ended}).to_string())?;
            return Ok(Carried::Ended(0));
        }
    }
    let job = 'job: {
        if let Some(job) = submitted {
            break 'job job;
        }
        let carried = match checked(&words, management.is_some()) {
            Ok(carried) => carried,
            Err(text) => return refused(writer, text),
        };
        if let Some(mandate) = management.and_then(|claimed| claimed.mandate)
            && let Err(text) = within(shared, mandate, &carried)
        {
            return refused(writer, text);
        }
        if let Some(claimed) = management {
            match crate::management::history::staged_of(&words) {
                Err(text) => return refused(writer, text),
                Ok(None) => {}
                Ok(Some(staged)) => {
                    let lines = if claimed.mandate.is_some() {
                        shared
                            .apply_now(staged, &claimed.person, &claimed.label, claimed.mandate)
                            .map(|change| {
                                let mut lines = vec![format!("applied as change {}", change.id)];
                                lines.extend(crate::management::history::diff_lines(
                                    &change.touched,
                                ));
                                lines
                            })
                    } else {
                        shared.stage(&claimed.label, staged).map(|count| {
                        vec![format!(
                            "staged in the candidate, which holds {count} change{}; configuration show diff shows it, configuration commit applies it",
                            if count == 1 { "" } else { "s" }
                        )]
                    })
                    };
                    let lines = match lines {
                        Ok(lines) => lines,
                        Err(text) => return refused(writer, text),
                    };
                    let mut answer = Answer { id, writer };
                    for line in &lines {
                        answer.line(line.as_bytes(), false)?;
                    }
                    let (candidate, confirm) = shared.session_state(&claimed.label);
                    send(
                        answer.writer,
                        &json!({"re": id, "end": {
                            "exit_status": 0,
                            "staged": claimed.mandate.is_none(),
                            "state": {"candidate": candidate, "confirm_seconds": confirm},
                        }})
                        .to_string(),
                    )?;
                    return Ok(Carried::Ended(0));
                }
            }
        }
        match shared.carry(uid, management, &words, columns_of(args)) {
            Ok(job) => job,
            Err(text) => return refused(writer, text),
        }
    };
    let store = match chosen(shared, job, None) {
        Chosen::Attempt { loaded, .. } => loaded.store,
        Chosen::Absent(_) => {
            return refused(
                writer,
                message("Job {id} that carries the line was not recorded")
                    .replace("{id}", &job.to_string()),
            );
        }
    };
    let mut reader = match Reader::open(&store, job, None) {
        Ok(reader) => reader,
        Err(error) => {
            shared.stop_carried(job);
            return refused(writer, error.to_string());
        }
    };
    let mut answer = Answer { id, writer };
    let mut split = Split {
        out: Vec::new(),
        err: Vec::new(),
    };
    let mut stopping: Option<Number> = None;
    loop {
        lines.poll(POLL);
        if lines.closed() {
            shared.stop_carried(job);
            return Ok(Carried::Gone);
        }
        if stopping.is_none()
            && let Some(request) = lines.stop(id)
        {
            shared.stop_carried(job);
            stopping = Some(request);
        }
        let batch = match reader.read() {
            Ok(batch) => batch,
            Err(error) => {
                answer.rest(&mut split)?;
                answer.line(error.to_string().as_bytes(), true)?;
                break end(
                    &mut answer,
                    job,
                    FAILED,
                    stopping,
                    state(shared, management),
                );
            }
        };
        for record in &batch.records {
            match record.source {
                Source::Stdout | Source::Terminal | Source::Combined => {
                    answer.lines(&mut split.out, &record.bytes, false)?;
                }
                Source::Stderr | Source::Diagnostic => {
                    answer.lines(&mut split.err, &record.bytes, true)?;
                }
                Source::Gap => {
                    let (_, bytes) = record.gap_counts();
                    answer.line(
                        message("{bytes} bytes of output were left out")
                            .replace("{bytes}", &bytes.to_string())
                            .as_bytes(),
                        true,
                    )?;
                }
                Source::End => {}
            }
        }
        if batch.error.is_some() || (batch.complete && batch.job.state.terminal()) {
            answer.rest(&mut split)?;
            if let Some(error) = &batch.error {
                answer.line(error.as_bytes(), true)?;
            }
            let status = crate::cli_contract::exit_status(&batch.job);
            break end(
                &mut answer,
                job,
                status,
                stopping,
                state(shared, management),
            );
        }
    }
}

fn state(shared: &Shared, management: Option<&Claimed>) -> Option<Value> {
    management.map(|claimed| {
        let (candidate, confirm) = shared.session_state(&claimed.label);
        json!({"candidate": candidate, "confirm_seconds": confirm})
    })
}

fn end(
    answer: &mut Answer<'_>,
    job: u64,
    status: u8,
    stopping: Option<Number>,
    state: Option<Value>,
) -> io::Result<Carried> {
    let mut ended = json!({"exit_status": status, "staged": false, "job": job});
    if let Some(state) = state {
        ended["state"] = state;
    }
    send(
        answer.writer,
        &json!({"re": answer.id, "end": ended}).to_string(),
    )?;
    if let Some(request) = stopping {
        send(
            answer.writer,
            &json!({"re": request, "ok": {"stopped": true}}).to_string(),
        )?;
    }
    Ok(Carried::Ended(status))
}
