use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{Reach, message, reach, state};
use crate::durability::idempotency::{AUTOMATIC_ASKED, automatic};
use crate::model::Response;
use crate::service::level::{IN_JOB_WAIT, RETURN_WAIT};
use crate::service::record;

const ATTEMPTS: usize = 5;
const LOSSES: usize = 3;
const PAUSE: Duration = Duration::from_millis(100);
const CLOSING: Duration = Duration::from_secs(1);

static UNKNOWN: AtomicBool = AtomicBool::new(false);

pub fn unknown() -> bool {
    UNKNOWN.load(Ordering::Relaxed)
}

pub enum Ended {
    Unread,
    Unanswered,
    Failed(io::Error),
}

struct Lost {
    sent: Instant,
    noticed: Instant,
    count: usize,
}

pub struct Asking {
    key: Option<String>,
    reads_only: bool,
    on_demand: bool,
    closed: usize,
    sent: Instant,
    lost: Option<Lost>,
    absent: Option<Instant>,
}

impl Asking {
    pub fn new(key: Option<String>, reads_only: bool) -> Self {
        Self {
            key,
            reads_only,
            on_demand: matches!(reach(), Reach::OnDemand(_)),
            closed: 0,
            sent: Instant::now(),
            lost: None,
            absent: None,
        }
    }

    pub fn sending(&mut self) -> Result<(), String> {
        if self.outlived() {
            return Err(self.given_up(message("too much time has passed to ask again", &[])));
        }
        self.sent = Instant::now();
        Ok(())
    }

    pub fn answered(&self, response: Response) -> Result<Response, String> {
        match response {
            Response::Error { message: error } if self.lost.is_some() => Err(self.given_up(
                message("asked again, it refused: {error}", &[("error", error)]),
            )),
            other => Ok(other),
        }
    }

    pub fn unreachable(&mut self, reason: String) -> Result<(), String> {
        if self.waits() {
            std::thread::sleep(PAUSE);
            return Ok(());
        }
        Err(if self.lost.is_some() && !self.on_demand {
            self.unanswered()
        } else {
            self.given_up(reason)
        })
    }

    pub fn closed(&mut self, read: bool) -> Result<(), String> {
        self.closed += 1;
        self.lost_if(read);
        if self.key.is_none() && !self.reads_only {
            return Err(message(
                if read {
                    "the service ended before it answered; the request may have been carried out, so it is not repeated; look at the state before asking again"
                } else {
                    "the service closed the connection before it had read the request, so nothing was carried out; give the command again"
                },
                &[],
            ));
        }
        if self.waits() {
            std::thread::sleep(PAUSE);
            return Ok(());
        }
        if self.lost.is_some() && !self.on_demand {
            return Err(self.unanswered());
        }
        if self.absent.is_none() && self.closed < ATTEMPTS {
            return Ok(());
        }
        Err(self.given_up(message(
            "the service closed {count} connections in a row without an answer; nothing was repeated beyond that",
            &[("count", self.closed.to_string())],
        )))
    }

    pub fn unready(&mut self, reason: String, stream: &UnixStream) -> String {
        let waiting = self.key.is_some() && !refused_unread(stream);
        self.failed(reason, waiting)
    }

    pub fn failed(&mut self, reason: String, read: bool) -> String {
        self.lost_if(read);
        self.given_up(reason)
    }

    fn lost_if(&mut self, read: bool) {
        if read && self.key.is_some() {
            let sent = self.sent;
            self.lost
                .get_or_insert_with(|| Lost {
                    sent,
                    noticed: Instant::now(),
                    count: 0,
                })
                .count += 1;
        }
    }

    fn outlived(&self) -> bool {
        self.key.as_deref().is_some_and(automatic)
            && self
                .lost
                .as_ref()
                .is_some_and(|lost| lost.sent.elapsed() >= AUTOMATIC_ASKED)
    }

    fn waits(&mut self) -> bool {
        if self.key.is_none() || self.on_demand {
            return false;
        }
        if let Some(lost) = &self.lost {
            return lost.count < LOSSES && lost.noticed.elapsed() < IN_JOB_WAIT;
        }
        if self.absent.is_none() && crashed() {
            self.absent = Some(Instant::now());
        }
        self.absent
            .is_some_and(|absent| absent.elapsed() < RETURN_WAIT)
    }

    fn unanswered(&self) -> String {
        let count = self.lost.as_ref().map_or(0, |lost| lost.count);
        self.given_up(if count >= LOSSES {
            message(
                "it ended {count} times after it had read the submission",
                &[("count", count.to_string())],
            )
        } else {
            message(
                "none came within {seconds} s",
                &[("seconds", IN_JOB_WAIT.as_secs().to_string())],
            )
        })
    }

    fn given_up(&self, reason: String) -> String {
        let Some(key) = self.key.as_ref().filter(|_| self.lost.is_some()) else {
            return reason;
        };
        UNKNOWN.store(true, Ordering::Relaxed);
        message(
            if self.outlived() {
                "the submission may have been carried out: the service read it, but no answer arrived ({reason}); it was sent more than {minutes} minutes ago, so the service may soon forget its key {key}: look with `job list --all` whether the Job is there before you submit it again"
            } else if automatic(key) {
                "the submission may have been carried out: the service read it, but no answer arrived ({reason}); do not submit it again as it is: the same command with --idempotency-key {key}, given within {minutes} minutes from now, never runs twice"
            } else {
                "the submission may have been carried out: the service read it, but no answer arrived ({reason}); do not submit it again under another key: the same command with --idempotency-key {key} never runs twice"
            },
            &[
                ("key", key.clone()),
                ("minutes", (AUTOMATIC_ASKED.as_secs() / 60).to_string()),
                ("reason", reason),
            ],
        )
    }
}

fn crashed() -> bool {
    record::read(&state()).is_some_and(|named| !named.alive())
}

fn refused_unread(mut stream: &UnixStream) -> bool {
    let _ = stream.set_read_timeout(Some(CLOSING));
    stream
        .read(&mut [0u8; 1])
        .is_err_and(|error| error.kind() == io::ErrorKind::ConnectionReset)
}
