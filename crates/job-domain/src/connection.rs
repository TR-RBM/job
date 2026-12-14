use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

use crate::protocol::{Answer, Answered, Asked, Request};

const LINE: usize = 16 * 1024 * 1024;

fn sent<T: serde::Serialize>(stream: &mut UnixStream, value: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(value).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line)
}

fn line_of(reader: &mut BufReader<UnixStream>) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let read = reader
        .by_ref()
        .take(LINE as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if read == 0 {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a line was longer than 16 MiB or ended without a line feed",
        ));
    }
    line.pop();
    Ok(Some(line))
}

fn sent_with(
    stream: &mut UnixStream,
    value: &impl serde::Serialize,
    fd: BorrowedFd<'_>,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(value).map_err(io::Error::other)?;
    line.push(b'\n');
    let raw: RawFd = fd.as_raw_fd();
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    let mut control = vec![0u8; space];
    let mut part = libc::iovec {
        iov_base: line.as_mut_ptr().cast(),
        iov_len: line.len(),
    };
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = space;
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        if header.is_null() {
            return Err(io::Error::other("no room for the descriptor"));
        }
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
        std::ptr::write_unaligned(libc::CMSG_DATA(header).cast::<RawFd>(), raw);
    }
    let written = unsafe { libc::sendmsg(stream.as_raw_fd(), &message, libc::MSG_NOSIGNAL) };
    if written < 0 {
        return Err(io::Error::last_os_error());
    }
    stream.write_all(&line[written as usize..])
}

struct Received {
    stream: UnixStream,
    buffer: Vec<u8>,
    descriptors: VecDeque<OwnedFd>,
}

impl Received {
    fn fill(&mut self) -> io::Result<usize> {
        let mut chunk = vec![0u8; 64 * 1024];
        let space = unsafe { libc::CMSG_SPACE((8 * std::mem::size_of::<RawFd>()) as u32) } as usize;
        let mut control = vec![0u8; space];
        let mut part = libc::iovec {
            iov_base: chunk.as_mut_ptr().cast(),
            iov_len: chunk.len(),
        };
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space;
        let read = unsafe {
            libc::recvmsg(
                self.stream.as_raw_fd(),
                &mut message,
                libc::MSG_CMSG_CLOEXEC,
            )
        };
        if read < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(&message);
            while !header.is_null() {
                if (*header).cmsg_level == libc::SOL_SOCKET
                    && (*header).cmsg_type == libc::SCM_RIGHTS
                {
                    let data = libc::CMSG_DATA(header).cast::<RawFd>();
                    let length = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    for index in 0..length / std::mem::size_of::<RawFd>() {
                        let fd = std::ptr::read_unaligned(data.add(index));
                        self.descriptors.push_back(OwnedFd::from_raw_fd(fd));
                    }
                }
                header = libc::CMSG_NXTHDR(&message, header);
            }
        }
        self.buffer.extend_from_slice(&chunk[..read as usize]);
        Ok(read as usize)
    }

    fn line(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            if let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let mut line: Vec<u8> = self.buffer.drain(..=end).collect();
                line.pop();
                return Ok(Some(line));
            }
            if self.buffer.len() > LINE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a line was longer than 16 MiB or ended without a line feed",
                ));
            }
            if self.fill()? == 0 {
                return if self.buffer.is_empty() {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the connection ended inside a line",
                    ))
                };
            }
        }
    }
}

pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    if result == 0 {
        Ok(credentials.uid)
    } else {
        Err(io::Error::last_os_error())
    }
}

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
    language: Option<String>,
}

impl Client {
    pub fn connect(path: &Path) -> io::Result<Client> {
        Client::over(UnixStream::connect(path)?)
    }

    pub fn over(stream: UnixStream) -> io::Result<Client> {
        Ok(Client {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            next: 1,
            language: None,
        })
    }

    pub fn in_language(mut self, language: Option<&str>) -> Client {
        self.language = language.map(str::to_owned);
        self
    }

    fn asked(&mut self, request: Request) -> Asked {
        let id = self.next;
        self.next += 1;
        let language = match (&self.language, &request) {
            (Some(language), _) => Some(language.clone()),
            (None, Request::Grammar) => Some("en".to_owned()),
            (None, _) => None,
        };
        Asked {
            id,
            language,
            request,
        }
    }

    pub fn ask(&mut self, request: Request) -> io::Result<Answer> {
        let asked = self.asked(request);
        let id = asked.id;
        sent(&mut self.writer, &asked)?;
        loop {
            let line = line_of(&mut self.reader)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the domain closed the connection before it answered",
                )
            })?;
            let answered: Answered = serde_json::from_slice(&line)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            if answered.re == id {
                return Ok(answered.answer);
            }
        }
    }

    pub fn ask_with(&mut self, request: Request, fd: BorrowedFd<'_>) -> io::Result<Answer> {
        let asked = self.asked(request);
        let id = asked.id;
        sent_with(&mut self.writer, &asked, fd)?;
        loop {
            let line = line_of(&mut self.reader)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the domain closed the connection before it answered",
                )
            })?;
            let answered: Answered = serde_json::from_slice(&line)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            if answered.re == id {
                return Ok(answered.answer);
            }
        }
    }
}

pub fn serve_connection_with(
    stream: UnixStream,
    handle: &mut impl FnMut(Request, Option<OwnedFd>) -> Answer,
) -> io::Result<()> {
    serve_connection_in_language(stream, &mut |request, fd, _: &str| handle(request, fd))
}

pub fn serve_connection_in_language(
    stream: UnixStream,
    handle: &mut impl FnMut(Request, Option<OwnedFd>, &str) -> Answer,
) -> io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut received = Received {
        stream,
        buffer: Vec::new(),
        descriptors: VecDeque::new(),
    };
    while let Some(line) = received.line()? {
        let answered = match serde_json::from_slice::<Asked>(&line) {
            Ok(asked) => {
                let fd = match &asked.request {
                    Request::PrepareFile { .. } | Request::ActSecret { .. } => {
                        received.descriptors.pop_front()
                    }
                    _ => None,
                };
                let language = asked.language.unwrap_or_else(|| "en".to_owned());
                Answered {
                    re: asked.id,
                    answer: handle(asked.request, fd, &language),
                }
            }
            Err(error) => Answered {
                re: serde_json::from_slice::<serde_json::Value>(&line)
                    .ok()
                    .and_then(|value| value["id"].as_u64())
                    .unwrap_or(0),
                answer: Answer::Refused(crate::protocol::Refusal {
                    operation: None,
                    reason: format!("the line is not a request of the domain protocol: {error}"),
                    source: None,
                }),
            },
        };
        received.descriptors.clear();
        sent(&mut writer, &answered)?;
    }
    Ok(())
}

pub fn serve_with(
    listener: &UnixListener,
    allowed_uid: u32,
    mut handle: impl FnMut(Request, Option<OwnedFd>) -> Answer,
) -> io::Result<()> {
    serve_in_language(listener, allowed_uid, |request, fd, _: &str| {
        handle(request, fd)
    })
}

pub fn serve_in_language(
    listener: &UnixListener,
    allowed_uid: u32,
    mut handle: impl FnMut(Request, Option<OwnedFd>, &str) -> Answer,
) -> io::Result<()> {
    for stream in listener.incoming() {
        let stream = stream?;
        if peer_uid(&stream)? != allowed_uid {
            continue;
        }
        serve_connection_in_language(stream, &mut handle)?;
    }
    Ok(())
}

pub fn serve_connection(
    stream: UnixStream,
    handle: &mut impl FnMut(Request) -> Answer,
) -> io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    while let Some(line) = line_of(&mut reader)? {
        let answered = match serde_json::from_slice::<Asked>(&line) {
            Ok(asked) => Answered {
                re: asked.id,
                answer: handle(asked.request),
            },
            Err(error) => Answered {
                re: serde_json::from_slice::<serde_json::Value>(&line)
                    .ok()
                    .and_then(|value| value["id"].as_u64())
                    .unwrap_or(0),
                answer: Answer::Refused(crate::protocol::Refusal {
                    operation: None,
                    reason: format!("the line is not a request of the domain protocol: {error}"),
                    source: None,
                }),
            },
        };
        sent(&mut writer, &answered)?;
    }
    Ok(())
}

pub fn serve(
    listener: &UnixListener,
    allowed_uid: u32,
    mut handle: impl FnMut(Request) -> Answer,
) -> io::Result<()> {
    for stream in listener.incoming() {
        let stream = stream?;
        if peer_uid(&stream)? != allowed_uid {
            continue;
        }
        serve_connection(stream, &mut handle)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch;
    use crate::pointer::Pointer;
    use crate::protocol::Version;
    use serde_json::json;

    #[test]
    fn a_client_and_a_domain_talk_over_a_socket() {
        let (near, far) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(_) => return,
        };
        let domain = std::thread::spawn(move || {
            let mut document = json!({"interface": {}});
            let mut counter = 0u64;
            let mut handle = |request: Request| match request {
                Request::Version => Answer::Version(Version {
                    counter,
                    digest: String::new(),
                }),
                Request::Apply { patch, .. } => match patch::apply(&document, &patch) {
                    Ok(changed) => {
                        let before = counter;
                        counter += 1;
                        document = changed;
                        Answer::Applied {
                            before: Version {
                                counter: before,
                                digest: String::new(),
                            },
                            after: Version {
                                counter,
                                digest: String::new(),
                            },
                            inverse: patch::inverse(&patch).unwrap_or_default(),
                            diff: Vec::new(),
                        }
                    }
                    Err(error) => Answer::Failed {
                        reason: error.to_string(),
                    },
                },
                _ => Answer::Failed {
                    reason: "not offered".to_owned(),
                },
            };
            serve_connection(far, &mut handle)
        });
        let mut client = match Client::over(near) {
            Ok(client) => client,
            Err(_) => return,
        };
        let create = vec![patch::Operation::Add {
            path: Pointer::root().child("interface").child("eth0"),
            value: json!({"mtu": 1500}),
        }];
        let applied = client.ask(Request::Apply {
            change: 1,
            version: Version {
                counter: 0,
                digest: String::new(),
            },
            patch: create.clone(),
        });
        assert!(
            matches!(&applied, Ok(Answer::Applied { after, .. }) if after.counter == 1),
            "{applied:?}"
        );
        let again = client.ask(Request::Apply {
            change: 2,
            version: Version {
                counter: 1,
                digest: String::new(),
            },
            patch: create,
        });
        assert!(
            matches!(&again, Ok(Answer::Failed { reason }) if reason.contains("exists already")),
            "{again:?}"
        );
        drop(client);
        assert!(domain.join().is_ok_and(|served| served.is_ok()));
    }

    #[test]
    fn a_domain_hears_the_reader_s_language_and_english_when_none_was_said() {
        let (near, far) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(_) => return,
        };
        let domain = std::thread::spawn(move || {
            let mut handle =
                |request: Request, _: Option<OwnedFd>, language: &str| Answer::Failed {
                    reason: format!("{} in {language}", matches!(request, Request::Grammar)),
                };
            serve_connection_in_language(far, &mut handle)
        });
        let mut client = match Client::over(near) {
            Ok(client) => client.in_language(Some("de-AT")),
            Err(_) => return,
        };
        let asked = client.ask(Request::Prepare {
            words: vec!["printer".to_owned()],
            candidate: Vec::new(),
        });
        assert!(
            matches!(&asked, Ok(Answer::Failed { reason }) if reason == "false in de-AT"),
            "{asked:?}"
        );
        let mut client = client.in_language(None);
        let asked = client.ask(Request::Version);
        assert!(
            matches!(&asked, Ok(Answer::Failed { reason }) if reason == "false in en"),
            "{asked:?}"
        );
        let grammar = client.ask(Request::Grammar);
        assert!(
            matches!(&grammar, Ok(Answer::Failed { reason }) if reason == "true in en"),
            "{grammar:?}"
        );
        drop(client);
        assert!(domain.join().is_ok_and(|served| served.is_ok()));
    }

    #[test]
    fn a_file_named_in_a_line_reaches_the_domain_as_a_descriptor() {
        let (near, far) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(_) => return,
        };
        let domain = std::thread::spawn(move || {
            let mut handle = |request: Request, fd: Option<OwnedFd>| match (request, fd) {
                (Request::PrepareFile { word, .. }, Some(fd)) => {
                    let mut text = String::new();
                    let read = std::fs::File::from(fd).read_to_string(&mut text);
                    Answer::Failed {
                        reason: format!("word {word}: {} {}", read.is_ok(), text.trim()),
                    }
                }
                _ => Answer::Failed {
                    reason: "no descriptor".to_owned(),
                },
            };
            serve_connection_with(far, &mut handle)
        });
        let mut client = match Client::over(near) {
            Ok(client) => client,
            Err(_) => return,
        };
        let (reading, mut writing) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(_) => return,
        };
        assert!(
            writing
                .write_all(b"example.org. 3600 IN SOA a b 1 2 3 4 5\n")
                .is_ok()
        );
        drop(writing);
        let request = Request::PrepareFile {
            words: ["zone", "example.org", "load", "file", "/z"]
                .map(str::to_owned)
                .to_vec(),
            candidate: Vec::new(),
            word: 4,
        };
        let answered = client.ask_with(request, std::os::fd::AsFd::as_fd(&reading));
        assert!(
            matches!(&answered, Ok(Answer::Failed { reason }) if reason == "word 4: true example.org. 3600 IN SOA a b 1 2 3 4 5"),
            "{answered:?}"
        );
        let plain = client.ask(Request::Version);
        assert!(
            matches!(&plain, Ok(Answer::Failed { reason }) if reason == "no descriptor"),
            "{plain:?}"
        );
        drop(client);
        assert!(domain.join().is_ok_and(|served| served.is_ok()));
    }
}
