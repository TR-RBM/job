use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const SYSTEM_SOCKET: &str = "/run/job/job.sock";

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Refused(String),
    Protocol(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(error) => write!(f, "{error}"),
            Error::Refused(message) => write!(f, "{message}"),
            Error::Protocol(message) => write!(f, "the service answered unexpectedly: {message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Error::Io(error)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn socket() -> PathBuf {
    std::env::var_os("JOB_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(SYSTEM_SOCKET))
}

fn by(limit: Option<Duration>) -> Option<Instant> {
    limit.and_then(|limit| Instant::now().checked_add(limit))
}

fn waited(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
    greeting: Value,
    language: Option<String>,
    limit: Option<Duration>,
    broken: bool,
}

pub struct Ended {
    pub exit_status: u64,
    pub job: Option<u64>,
}

fn sealed(bytes: &[u8]) -> io::Result<std::fs::File> {
    use std::io::{Seek, Write};
    use std::os::fd::FromRawFd;
    let name = c"job-secret";
    // SAFETY: name is a NUL-terminated C string literal, and memfd_create only reads it.
    let raw = unsafe {
        libc::memfd_create(
            name.as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING | libc::MFD_NOEXEC_SEAL,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned raw as a new descriptor of this process that nothing else owns.
    let mut file = unsafe { std::fs::File::from_raw_fd(raw) };
    file.write_all(bytes)?;
    file.rewind()?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    // SAFETY: raw is the open descriptor that file owns, and F_ADD_SEALS takes a plain integer argument.
    if unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, seals) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

impl Client {
    pub fn connect(path: &Path, client: &str) -> Result<Client> {
        Client::greeted(path, client, None)
    }

    pub fn connect_within(path: &Path, client: &str, limit: Duration) -> Result<Client> {
        Client::greeted(path, client, Some(limit))
    }

    fn greeted(path: &Path, client: &str, limit: Option<Duration>) -> Result<Client> {
        let limit = limit.filter(|limit| !limit.is_zero());
        let writer = job_sys::socket::connect_by(path, by(limit))?;
        let deadline = by(limit);
        writer.set_write_timeout(limit)?;
        let reader = BufReader::new(writer.try_clone()?);
        let mut connected = Client {
            reader,
            writer,
            next: 1,
            greeting: Value::Null,
            language: None,
            limit,
            broken: false,
        };
        connected.send(&json!({"hello": {"versions": {"min": 1, "max": 1}, "client": client}}))?;
        let greeting = connected.line_by(deadline)?;
        if greeting.get("hello").is_none() {
            return Err(Error::Refused(
                greeting["error"]["message"]
                    .as_str()
                    .unwrap_or("the service refused the greeting")
                    .to_owned(),
            ));
        }
        connected.greeting = greeting["hello"].clone();
        Ok(connected)
    }

    pub fn within(mut self, limit: Option<Duration>) -> Result<Client> {
        self.limit = limit.filter(|limit| !limit.is_zero());
        self.writer.set_write_timeout(self.limit)?;
        Ok(self)
    }

    pub fn in_language(mut self, language: Option<&str>) -> Client {
        self.language = language.map(str::to_owned);
        self
    }

    pub fn greeting(&self) -> &Value {
        &self.greeting
    }

    pub fn can(&self, capability: &str) -> bool {
        self.greeting["capabilities"]
            .as_array()
            .is_some_and(|names| names.iter().any(|name| name == capability))
    }

    fn send(&mut self, value: &Value) -> Result<()> {
        self.usable()?;
        let mut line = value.to_string();
        line.push('\n');
        match self.writer.write_all(line.as_bytes()) {
            Ok(()) => Ok(()),
            Err(error) if self.limit.is_some() && waited(&error) => Err(self.timed_out()),
            Err(error) => Err(error.into()),
        }
    }

    fn usable(&self) -> Result<()> {
        if self.broken {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "an earlier call on this connection ran out of time",
            )));
        }
        Ok(())
    }

    fn timed_out(&mut self) -> Error {
        self.broken = true;
        Error::Io(io::Error::from(io::ErrorKind::TimedOut))
    }

    fn send_descriptor(&mut self, file: Option<&std::fs::File>) -> Result<()> {
        use std::os::fd::AsFd;
        let descriptors: Vec<_> = file.map(AsFd::as_fd).into_iter().collect();
        if job_sys::socket::send(self.writer.as_fd(), &[0], &descriptors)? != 1 {
            return Err(Error::Io(io::Error::other(
                "the byte with the descriptor was not sent",
            )));
        }
        Ok(())
    }

    fn line(&mut self) -> Result<Value> {
        self.line_by(None)
    }

    fn line_by(&mut self, deadline: Option<Instant>) -> Result<Value> {
        self.usable()?;
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(self.timed_out());
            }
            self.reader.get_ref().set_read_timeout(Some(left))?;
        } else {
            self.reader.get_ref().set_read_timeout(None)?;
        }
        let mut text = String::new();
        let read = match self.reader.read_line(&mut text) {
            Ok(read) => read,
            Err(error) if deadline.is_some() && waited(&error) => {
                return Err(self.timed_out());
            }
            Err(error) => return Err(error.into()),
        };
        if read == 0 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the service closed the connection",
            )));
        }
        serde_json::from_str(&text).map_err(|error| Error::Protocol(error.to_string()))
    }

    fn asked(&mut self, op: &str, args: Value) -> Result<u64> {
        let id = self.next;
        self.next += 1;
        let mut request = json!({"id": id, "op": op, "args": args});
        if let Some(language) = &self.language {
            request["language"] = json!(language);
        }
        self.send(&request)?;
        Ok(id)
    }

    fn answer_to(&mut self, id: u64) -> Result<Value> {
        let deadline = by(self.limit);
        loop {
            let line = self.line_by(deadline)?;
            if line["re"] != id {
                continue;
            }
            if let Some(error) = line.get("error") {
                return Err(Error::Refused(
                    error["message"].as_str().unwrap_or_default().to_owned(),
                ));
            }
            if let Some(refused) = line.get("refused") {
                return Err(Error::Refused(refused.to_string()));
            }
            return Ok(line.get("ok").cloned().unwrap_or(line));
        }
    }

    pub fn request(&mut self, op: &str, args: Value) -> Result<Value> {
        let id = self.asked(op, args)?;
        self.answer_to(id)
    }

    pub fn jobs(&mut self, args: Value) -> Result<Value> {
        self.request("jobs", args)
    }

    pub fn job(&mut self, id: u64) -> Result<Value> {
        self.request("job", json!({"id": id}))
    }

    pub fn tree(&mut self) -> Result<Value> {
        self.request("tree", json!({}))
    }

    pub fn totals(&mut self) -> Result<Value> {
        self.request("totals", json!({}))
    }

    pub fn processes(&mut self, id: u64) -> Result<Value> {
        self.request("processes", json!({"id": id}))
    }

    pub fn job_of(&mut self, pid: u32) -> Result<Option<u64>> {
        Ok(self.request("job_of", json!({"pid": pid}))?["job"].as_u64())
    }

    pub fn peer(&mut self, connection: &UnixStream) -> Result<Value> {
        let id = self.asked("peer", json!({}))?;
        let ready = self.answer_to(id)?;
        if ready["ready"] != "descriptor" {
            return Err(Error::Protocol(ready.to_string()));
        }
        descriptor_sent(&self.writer, connection)?;
        self.answer_to(id)
    }

    pub fn grammar(&mut self, language: &str) -> Result<Value> {
        self.request("grammar", json!({"language": language}))
    }

    pub fn names(&mut self, kind: &str, prefix: &str) -> Result<Vec<(String, String)>> {
        let answer = self.request("names", json!({"kind": kind, "prefix": prefix}))?;
        Ok(answer["names"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|name| {
                (
                    name["name"].as_str().unwrap_or_default().to_owned(),
                    name["description"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect())
    }

    pub fn route(&mut self, words: &[&str], line: impl FnMut(&str, bool)) -> Result<Ended> {
        self.route_with(words, line, |_| None)
    }

    pub fn route_with(
        &mut self,
        words: &[&str],
        mut line: impl FnMut(&str, bool),
        mut secret: impl FnMut(&str) -> Option<Vec<u8>>,
    ) -> Result<Ended> {
        let mut args = json!({"words": words});
        if let Some(cwd) = std::env::current_dir()
            .ok()
            .and_then(|cwd| cwd.to_str().map(str::to_owned))
        {
            args["cwd"] = json!(cwd);
        }
        let id = self.asked("route", args)?;
        loop {
            let answer = self.line()?;
            if answer["re"] != id {
                continue;
            }
            if let Some(error) = answer.get("error") {
                return Err(Error::Refused(
                    error["message"].as_str().unwrap_or_default().to_owned(),
                ));
            }
            if let Some(end) = answer.get("end") {
                return Ok(Ended {
                    exit_status: end["exit_status"].as_u64().unwrap_or(125),
                    job: end["job"].as_u64(),
                });
            }
            if answer["ready"] == "secret" {
                let keyword = answer["keyword"].as_str().unwrap_or("secret");
                match secret(keyword).map(|bytes| sealed(&bytes)) {
                    Some(Ok(file)) => self.send_descriptor(Some(&file))?,
                    Some(Err(error)) => {
                        line(&format!("{keyword}: {error}"), true);
                        self.send_descriptor(None)?;
                    }
                    None => self.send_descriptor(None)?,
                }
                continue;
            }
            if answer["ready"] == "descriptor"
                && let Some(path) = answer["path"].as_str()
            {
                match std::fs::File::open(path) {
                    Ok(file) => self.send_descriptor(Some(&file))?,
                    Err(error) => {
                        line(&format!("{path}: {error}"), true);
                        self.send_descriptor(None)?;
                    }
                }
                continue;
            }
            if let Some(text) = answer["line"].as_str() {
                line(text, answer["stream"] == "err");
            }
        }
    }

    pub fn subscribe(mut self, args: Value) -> Result<(Value, Subscription)> {
        let snapshot = self.request("subscribe", args)?;
        Ok((snapshot, Subscription { client: self }))
    }
}

fn descriptor_sent(stream: &UnixStream, connection: &UnixStream) -> Result<()> {
    use std::os::fd::AsFd;
    if job_sys::socket::send(stream.as_fd(), b"\n", &[connection.as_fd()])? != 1 {
        return Err(Error::Io(io::Error::other(
            "the byte with the descriptor was not sent",
        )));
    }
    Ok(())
}

pub struct Subscription {
    client: Client,
}

impl Subscription {
    pub fn pushed(&mut self) -> Result<Value> {
        let heartbeat = self.client.greeting["limits"]["heartbeat_ms"]
            .as_u64()
            .map(Duration::from_millis);
        loop {
            let deadline = by(self
                .client
                .limit
                .zip(heartbeat)
                .map(|(limit, heartbeat)| limit.saturating_add(heartbeat)));
            let line = self.client.line_by(deadline)?;
            if line.get("push").is_some() {
                return Ok(line);
            }
        }
    }

    pub fn interest(&mut self, jobs: &[u64]) -> Result<()> {
        self.client.asked("interest", json!({"jobs": jobs}))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_is_the_system_service_unless_named() {
        if std::env::var_os("JOB_SOCKET").is_none() {
            assert_eq!(socket(), PathBuf::from(SYSTEM_SOCKET));
        }
        let error = Error::Refused("no".to_owned());
        assert_eq!(error.to_string(), "no");
    }

    fn echoed(language: Option<&str>) -> Option<Value> {
        let directory = std::env::temp_dir().join(format!(
            "job-client-language-{}-{}",
            std::process::id(),
            language.unwrap_or("none")
        ));
        std::fs::create_dir_all(&directory).ok()?;
        let path = directory.join("socket");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).ok()?;
        let service = std::thread::spawn(move || -> Option<()> {
            let (stream, _) = listener.accept().ok()?;
            let mut reader = BufReader::new(stream.try_clone().ok()?);
            let mut writer = stream;
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            writer.write_all(b"{\"hello\":{}}\n").ok()?;
            line.clear();
            reader.read_line(&mut line).ok()?;
            let request: Value = serde_json::from_str(&line).ok()?;
            let answer = json!({"re": request["id"], "ok": request});
            writer.write_all(format!("{answer}\n").as_bytes()).ok()
        });
        let mut client = Client::connect(&path, "test").ok()?.in_language(language);
        let echoed = client.request("totals", json!({})).ok();
        let _ = service.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&directory);
        echoed
    }

    #[test]
    fn each_request_carries_the_reader_s_language_once_it_is_set() {
        let Some(german) = echoed(Some("de-DE")) else {
            return;
        };
        assert_eq!(german["language"], "de-DE");
        assert_eq!(german["op"], "totals");
        let Some(plain) = echoed(None) else {
            return;
        };
        assert!(plain.get("language").is_none(), "{plain}");
    }
}

#[cfg(test)]
mod secret_tests {
    use super::sealed;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;

    #[test]
    fn a_secret_travels_in_a_sealed_memory_file() {
        let Ok(mut file) = sealed(b"correct horse") else {
            return;
        };
        // SAFETY: the descriptor belongs to file, which is open for the whole call, and F_GET_SEALS takes no pointer.
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        let wanted =
            libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
        assert_eq!(seals & wanted, wanted);
        assert!(file.write_all(b"x").is_err());
        let mut read = String::new();
        assert!(file.read_to_string(&mut read).is_ok());
        assert_eq!(read, "correct horse");
    }
}
