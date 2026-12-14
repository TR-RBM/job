use std::io::{PipeReader, Read};
use std::os::fd::AsRawFd;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use super::{HEADER, READ, Record, Recorder, Source, invalid, message};

const UNKNOWN_PIPE_SIZE: usize = 1 << 20;

struct Copy {
    log: Recorder,
    remote: bool,
    framed: Vec<u8>,
    invalid_frame: bool,
    remote_complete: bool,
}

impl Copy {
    fn take(&mut self, pipe: usize, bytes: &[u8]) {
        if !(self.remote && pipe == 0) {
            let source = if pipe == 0 {
                Source::Stdout
            } else if self.remote {
                Source::Diagnostic
            } else {
                Source::Stderr
            };
            self.log.write(source, bytes);
            return;
        }
        if self.invalid_frame {
            return;
        }
        self.framed.extend_from_slice(bytes);
        while self.framed.len() >= HEADER {
            let header: &[u8; HEADER] = self.framed[..HEADER].try_into().unwrap();
            let decoded = Record::length(header).and_then(|length| {
                if self.framed.len() < HEADER + length {
                    return Ok(None);
                }
                Record::decode(header, self.framed[HEADER..HEADER + length].to_vec())
                    .map(|r| Some((r, HEADER + length)))
            });
            match decoded {
                Ok(Some((record, length)))
                    if !self.remote_complete
                        && matches!(
                            record.source,
                            Source::Stdout
                                | Source::Stderr
                                | Source::Diagnostic
                                | Source::Gap
                                | Source::End
                        ) =>
                {
                    if record.source == Source::End {
                        self.remote_complete = true;
                    } else {
                        self.log.remote(&record);
                    }
                    self.framed.drain(..length);
                }
                Ok(None) => break,
                _ => {
                    self.log.error(invalid().to_string());
                    self.invalid_frame = true;
                    self.framed.clear();
                    break;
                }
            }
        }
    }

    fn read(&mut self, pipe: usize, reader: &mut PipeReader, buffer: &mut [u8]) -> Taken {
        match reader.read(buffer) {
            Ok(0) => Taken::Closed,
            Ok(n) => {
                self.take(pipe, &buffer[..n]);
                Taken::Bytes(n)
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Taken::Bytes(0),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Taken::Empty,
            Err(e) => {
                self.log.error(e.to_string());
                Taken::Closed
            }
        }
    }
}

enum Taken {
    Bytes(usize),
    Empty,
    Closed,
}

fn pipe_size(pipe: &PipeReader) -> usize {
    let size = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETPIPE_SZ) };
    usize::try_from(size).unwrap_or(UNKNOWN_PIPE_SIZE)
}

fn drained(
    pipes: &mut [PipeReader; 2],
    open: &mut [bool; 2],
    buffer: &mut [u8],
    copy: &mut Copy,
) -> bool {
    for pipe in 0..2 {
        let capacity = pipe_size(&pipes[pipe]);
        let mut taken = 0;
        while open[pipe] && taken <= capacity {
            match copy.read(pipe, &mut pipes[pipe], buffer) {
                Taken::Bytes(n) => taken += n,
                Taken::Empty => break,
                Taken::Closed => open[pipe] = false,
            }
        }
    }
    !open.iter().any(|v| *v)
}

pub fn pipes(
    stdout: PipeReader,
    stderr: PipeReader,
    log: Recorder,
    ended: Receiver<i32>,
    remote: bool,
) -> super::Outcome {
    let mut copy = Copy {
        log,
        remote,
        framed: Vec::new(),
        invalid_frame: false,
        remote_complete: false,
    };
    let mut pipes = [stdout, stderr];
    let mut open = [true, true];
    for pipe in &pipes {
        let fd = pipe.as_raw_fd();
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            copy.log.error(std::io::Error::last_os_error().to_string());
            return copy.log.finish();
        }
    }
    copy.log.paced();
    let mut deadline = None;
    let mut held_open = false;
    let mut buffer = vec![0; READ];
    crate::durability::failpoint::pause("capture-late");
    while open.iter().any(|v| *v) {
        if deadline.is_none() && ended.try_recv().is_ok() {
            deadline = Some(Instant::now() + Duration::from_secs(1));
            crate::durability::failpoint::pause("capture-late");
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            if !drained(&mut pipes, &mut open, &mut buffer, &mut copy) {
                copy.log
                    .error(message("output pipes remained open after workload exit"));
                held_open = true;
            }
            break;
        }
        let mut fds = std::array::from_fn::<_, 2, _>(|i| libc::pollfd {
            fd: if open[i] { pipes[i].as_raw_fd() } else { -1 },
            events: libc::POLLIN,
            revents: 0,
        });
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, 50) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            copy.log.error(error.to_string());
            break;
        }
        copy.log.tick();
        for i in 0..2 {
            if !open[i] || fds[i].revents == 0 {
                continue;
            }
            if let Taken::Closed = copy.read(i, &mut pipes[i], &mut buffer) {
                open[i] = false;
            }
        }
    }
    if remote && (!copy.framed.is_empty() || !copy.remote_complete) {
        copy.log.error(message("output recording is incomplete"));
    }
    let mut outcome = copy.log.finish();
    outcome.held_open = held_open;
    outcome
}
