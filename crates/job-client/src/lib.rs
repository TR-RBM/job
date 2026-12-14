use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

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

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
    greeting: Value,
    language: Option<String>,
}

pub struct Ended {
    pub exit_status: u64,
    pub job: Option<u64>,
}

fn sealed(bytes: &[u8]) -> io::Result<std::fs::File> {
    use std::io::{Seek, Write};
    use std::os::fd::FromRawFd;
    let name = c"job-secret";
    let raw = unsafe {
        libc::memfd_create(
            name.as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING | libc::MFD_NOEXEC_SEAL,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(raw) };
    file.write_all(bytes)?;
    file.rewind()?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    if unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, seals) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

impl Client {
    pub fn connect(path: &Path, client: &str) -> Result<Client> {
        let writer = UnixStream::connect(path)?;
        let reader = BufReader::new(writer.try_clone()?);
        let mut connected = Client {
            reader,
            writer,
            next: 1,
            greeting: Value::Null,
            language: None,
        };
        connected.send(&json!({"hello": {"versions": {"min": 1, "max": 1}, "client": client}}))?;
        let greeting = connected.line()?;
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
        let mut line = value.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;
        Ok(())
    }

    fn send_descriptor(&mut self, file: Option<&std::fs::File>) -> Result<()> {
        use std::os::fd::AsRawFd;
        let mut byte = [0u8; 1];
        let mut part = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
        let mut control = vec![0u8; space];
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        if let Some(file) = file {
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = space;
            unsafe {
                let header = libc::CMSG_FIRSTHDR(&message);
                if header.is_null() {
                    return Err(Error::Protocol("no room for the descriptor".to_owned()));
                }
                (*header).cmsg_level = libc::SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                (*header).cmsg_len =
                    libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as usize;
                std::ptr::write_unaligned(
                    libc::CMSG_DATA(header).cast::<libc::c_int>(),
                    file.as_raw_fd(),
                );
            }
        }
        if unsafe { libc::sendmsg(self.writer.as_raw_fd(), &message, libc::MSG_NOSIGNAL) } != 1 {
            return Err(Error::Io(io::Error::last_os_error()));
        }
        Ok(())
    }

    fn line(&mut self) -> Result<Value> {
        let mut text = String::new();
        if self.reader.read_line(&mut text)? == 0 {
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
        loop {
            let line = self.line()?;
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
    let mut byte = *b"\n";
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    let mut control = vec![0u8; space];
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = space as _;
    unsafe {
        let first = libc::CMSG_FIRSTHDR(&header);
        (*first).cmsg_level = libc::SOL_SOCKET;
        (*first).cmsg_type = libc::SCM_RIGHTS;
        (*first).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
        std::ptr::write_unaligned(
            libc::CMSG_DATA(first).cast::<libc::c_int>(),
            connection.as_raw_fd(),
        );
    }
    let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &header, libc::MSG_NOSIGNAL) };
    if sent != 1 {
        return Err(Error::Io(io::Error::last_os_error()));
    }
    Ok(())
}

pub struct Subscription {
    client: Client,
}

impl Subscription {
    pub fn pushed(&mut self) -> Result<Value> {
        loop {
            let line = self.client.line()?;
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
