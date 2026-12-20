use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::streams::Recorder;

mod client;
pub mod key;
mod messages;
pub use client::{attach, require_terminal};
pub use messages::{help, message};

pub const PROTOCOL: u32 = 1;

const MAX_FRAME: usize = 1024 * 1024;
const MAX_PENDING: usize = 2 * MAX_FRAME;
const MAX_INPUT: usize = 64 * 1024;
const MAX_CLIENTS: usize = 64;
const HELD_BYTES: usize = 1024 * 1024;
const HISTORY_ROWS: usize = 2000;
const PARSE_STEP: usize = 512;
const INPUT: u8 = 1;
const RESIZE: u8 = 2;
const OUTPUT: u8 = 3;
const EXIT: u8 = 4;
const HISTORY: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub rows: u16,
    pub cols: u16,
}

impl Default for Size {
    fn default() -> Self {
        Self { rows: 24, cols: 80 }
    }
}

impl Size {
    pub fn valid(self) -> bool {
        self.rows > 0 && self.cols > 0 && self.rows <= 200 && self.cols <= 500
    }

    pub fn current() -> Self {
        // SAFETY: winsize holds only numbers, for which all zero bytes are a valid value.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: size is a winsize that TIOCGWINSZ fills.
        if unsafe { libc::ioctl(0, libc::TIOCGWINSZ, &mut size) } == 0
            && size.ws_row > 0
            && size.ws_col > 0
        {
            Self {
                rows: size.ws_row.clamp(1, 200),
                cols: size.ws_col.clamp(1, 500),
            }
        } else {
            Self::default()
        }
    }

    fn apply(self, fd: i32) -> io::Result<()> {
        let size = libc::winsize {
            ws_row: self.rows,
            ws_col: self.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: size is a winsize that lives until the call returns.
        if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn nonblocking(fd: i32) -> io::Result<()> {
    // SAFETY: F_GETFL takes numbers only.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: F_SETFL takes numbers only.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub struct Pty {
    master: File,
    slave: Option<File>,
    listener: UnixListener,
    path: PathBuf,
    size: Size,
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Pty {
    pub fn open(path: &Path, size: Size) -> io::Result<Self> {
        if !size.valid() {
            return Err(io::Error::other(message("invalid terminal size", &[])));
        }
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: the call fills both ints, and the null name, settings and size ask for nothing.
        if unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openpty returned master as a new descriptor that nothing else owns.
        let master = unsafe { File::from_raw_fd(master) };
        // SAFETY: openpty returned slave as a new descriptor that nothing else owns.
        let slave = unsafe { File::from_raw_fd(slave) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            // SAFETY: F_SETFD takes numbers only.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        nonblocking(master.as_raw_fd())?;
        size.apply(master.as_raw_fd())?;
        let listener = UnixListener::bind(path)?;
        crate::service::access::shared().share_socket(path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            master,
            slave: Some(slave),
            listener,
            path: path.to_owned(),
            size,
        })
    }

    pub fn configure(&self, command: &mut Command) -> io::Result<()> {
        let slave = self
            .slave
            .as_ref()
            .ok_or_else(|| io::Error::other(message("terminal slave is closed", &[])))?;
        command
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave.try_clone()?))
            .env("TERM", "xterm-256color");
        Ok(())
    }

    pub fn serve(mut self, log: Recorder, ended: Receiver<i32>) -> crate::streams::Outcome {
        let log = OutputLog::start(log);
        drop(self.slave.take());
        let mut screens = Screens::new(self.size);
        let mut clients: Vec<Peer> = Vec::new();
        let mut input = VecDeque::new();
        let mut ending = None;
        let mut closed = false;
        let mut buffer = [0u8; 8192];
        crate::durability::failpoint::pause("capture-late");
        loop {
            if ending.is_none()
                && let Ok(code) = ended.try_recv()
            {
                ending = Some((code, Instant::now() + Duration::from_secs(1)));
                crate::durability::failpoint::pause("capture-late");
            }
            if ending.is_none() {
                for _ in 0..MAX_CLIENTS {
                    let Ok((stream, _)) = self.listener.accept() else {
                        break;
                    };
                    if clients.len() < MAX_CLIENTS
                        && own_user(&stream)
                        && stream.set_nonblocking(true).is_ok()
                    {
                        clients.push(Peer::new(stream));
                    }
                }
            }
            for peer in &mut clients {
                if peer.read().is_err() {
                    peer.dead = true;
                    continue;
                }
                for _ in 0..16 {
                    let message = match take_frame(&mut peer.rx) {
                        Ok(Some(message)) => message,
                        Ok(None) => break,
                        Err(_) => {
                            peer.dead = true;
                            break;
                        }
                    };
                    match message {
                        (HISTORY, bytes) if bytes.is_empty() && peer.size.is_none() => {
                            peer.history = true;
                        }
                        (RESIZE, bytes) if bytes.len() == 4 => {
                            let size = Size {
                                rows: u16::from_be_bytes([bytes[0], bytes[1]]),
                                cols: u16::from_be_bytes([bytes[2], bytes[3]]),
                            };
                            if !size.valid() {
                                peer.dead = true;
                                break;
                            }
                            if peer.size.is_none() {
                                if peer.history {
                                    let lines =
                                        history_lines(screens.parser.screen_mut(), screens.kept);
                                    peer.send(OUTPUT, &history_bytes(&lines, size.rows));
                                }
                                peer.send(OUTPUT, &screens.visible.screen().state_formatted());
                            }
                            peer.size = Some(size);
                        }
                        (INPUT, bytes)
                            if peer.size.is_some()
                                && bytes.len() <= 8192
                                && input.len() + bytes.len() <= MAX_INPUT =>
                        {
                            input.extend(bytes)
                        }
                        _ => {
                            peer.dead = true;
                            break;
                        }
                    }
                }
            }
            clients.retain(|peer| !peer.dead);
            let sizes: Vec<_> = clients.iter().filter_map(|peer| peer.size).collect();
            if !sizes.is_empty() {
                let size = Size {
                    rows: sizes.iter().map(|s| s.rows).min().unwrap_or_default(),
                    cols: sizes.iter().map(|s| s.cols).min().unwrap_or_default(),
                };
                if size != self.size && size.apply(self.master.as_raw_fd()).is_ok() {
                    lift(&mut screens, self.size, size, &mut clients);
                    self.size = size;
                    screens.set_size(size);
                    broadcast(&mut clients, &screens.visible.screen().state_formatted());
                }
            }
            if !input.is_empty() {
                match self.master.write(input.make_contiguous()) {
                    Ok(n) => {
                        input.drain(..n);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => {
                        input.clear();
                    }
                }
            }
            match self.master.read(&mut buffer) {
                Ok(0) => closed = true,
                Ok(n) => {
                    log.write(&buffer[..n]);
                    show(&mut screens, &buffer[..n], &mut clients);
                    let replies = std::mem::take(&mut screens.parser.callbacks_mut().bytes);
                    if input.len() + replies.len() <= MAX_INPUT {
                        input.extend(replies);
                    }
                }
                Err(e) if e.raw_os_error() == Some(libc::EIO) => closed = true,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => closed = true,
            }
            for peer in &mut clients {
                if peer.flush().is_err() {
                    peer.dead = true;
                }
                catch_up(peer, &mut screens.parser, false);
            }
            clients.retain(|peer| {
                !peer.dead
                    && (peer.size.is_some() || peer.connected.elapsed() < Duration::from_secs(10))
            });
            if let Some((code, deadline)) = ending
                && (closed || Instant::now() >= deadline)
            {
                let mut taken = 0;
                while !closed && taken <= HELD_BYTES {
                    match self.master.read(&mut buffer) {
                        Ok(0) => closed = true,
                        Ok(n) => {
                            taken += n;
                            log.write(&buffer[..n]);
                            show(&mut screens, &buffer[..n], &mut clients);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => closed = true,
                    }
                }
                for peer in &mut clients {
                    catch_up(peer, &mut screens.parser, true);
                    peer.send(EXIT, &code.to_be_bytes());
                }
                let deadline = Instant::now() + Duration::from_millis(200);
                while Instant::now() < deadline
                    && clients.iter().any(|peer| !peer.tx.is_empty() && !peer.dead)
                {
                    for peer in &mut clients {
                        if peer.flush().is_err() {
                            peer.dead = true;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                break;
            }
            let mut polls = vec![libc::pollfd {
                fd: if closed { -1 } else { self.master.as_raw_fd() },
                events: if closed { 0 } else { libc::POLLIN },
                revents: 0,
            }];
            polls.push(libc::pollfd {
                fd: self.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            polls.extend(clients.iter().map(|p| libc::pollfd {
                fd: p.stream.as_raw_fd(),
                events: libc::POLLIN | if p.tx.is_empty() { 0 } else { libc::POLLOUT },
                revents: 0,
            }));
            let _ = job_sys::process::poll(&mut polls, 20);
        }
        let mut outcome = log.finish();
        outcome.held_open = !closed;
        outcome
    }
}

struct OutputLog {
    sender: std::sync::mpsc::SyncSender<Vec<u8>>,
    omitted: std::sync::Arc<std::sync::atomic::AtomicU64>,
    writer: std::thread::JoinHandle<crate::streams::Outcome>,
}

impl OutputLog {
    fn start(mut log: Recorder) -> Self {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<Vec<u8>>(32);
        let omitted = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let losses = omitted.clone();
        let writer = std::thread::spawn(move || {
            for bytes in receiver {
                if log.write_all(&bytes).is_err() {
                    losses.fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
                }
            }
            let lost = losses.load(std::sync::atomic::Ordering::Relaxed);
            if lost > 0 {
                log.omit(lost);
                let _ = log.write_all(message("\n[job: terminal log omitted {lost} bytes because storage could not keep up]\n", &[("lost", lost.to_string())]).as_bytes());
            }
            log.finish()
        });
        Self {
            sender,
            omitted,
            writer,
        }
    }

    fn write(&self, bytes: &[u8]) {
        if self.sender.try_send(bytes.to_vec()).is_err() {
            self.omitted
                .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn finish(self) -> crate::streams::Outcome {
        drop(self.sender);
        self.writer
            .join()
            .unwrap_or_else(|_| crate::streams::Outcome::incomplete())
    }
}

fn own_user(stream: &UnixStream) -> bool {
    crate::service::access::shared().admits(stream).is_some()
}

fn history_len(screen: &mut vt100::Screen) -> usize {
    screen.set_scrollback(usize::MAX);
    let len = screen.scrollback();
    screen.set_scrollback(0);
    len
}

struct Screens {
    parser: vt100::Parser<Replies>,
    visible: vt100::Parser,
    kept: usize,
}

impl Screens {
    fn new(size: Size) -> Self {
        Self {
            parser: vt100::Parser::new_with_callbacks(
                size.rows,
                size.cols,
                HISTORY_ROWS,
                Replies::default(),
            ),
            visible: vt100::Parser::new(size.rows, size.cols, 0),
            kept: 0,
        }
    }

    fn set_size(&mut self, size: Size) {
        self.parser.screen_mut().set_size(size.rows, size.cols);
        self.visible.screen_mut().set_size(size.rows, size.cols);
    }
}

fn show(screens: &mut Screens, bytes: &[u8], clients: &mut [Peer]) {
    let previous = screens.visible.screen().clone();
    screens.visible.process(bytes);
    let diff = screens.visible.screen().state_diff(&previous);
    let parser = &mut screens.parser;
    let kept = &mut screens.kept;
    let mut scrolled = 0;
    let mut cleared = false;
    for step in bytes.chunks(PARSE_STEP) {
        let alternate = parser.screen().alternate_screen();
        let before = history_len(parser.screen_mut());
        if before > 0 {
            parser.screen_mut().set_scrollback(1);
        }
        parser.process(step);
        let switched = parser.screen().alternate_screen() != alternate;
        let offset = parser.screen().scrollback();
        let len = history_len(parser.screen_mut());
        let pushed_since = |from_offset: usize, from_len: usize| {
            if switched {
                0
            } else if before > 0 {
                offset.saturating_sub(from_offset)
            } else {
                len.saturating_sub(from_len)
            }
        };
        match parser.callbacks_mut().cleared.take() {
            Some((at_offset, at_len)) => {
                cleared = true;
                scrolled = pushed_since(at_offset, at_len).min(HISTORY_ROWS);
                *kept = scrolled;
            }
            None => {
                let pushed = pushed_since(1, 0);
                scrolled = (scrolled + pushed).min(HISTORY_ROWS);
                *kept = (*kept + pushed).min(HISTORY_ROWS);
            }
        }
    }
    for peer in clients.iter_mut() {
        if peer.size.is_none() {
            continue;
        }
        if peer.history {
            if cleared {
                peer.wiped = true;
                peer.owed = 0;
            }
            peer.owed = (peer.owed + scrolled).min(HISTORY_ROWS);
            if peer.owed > 0 || peer.wiped || (peer.stale && !diff.is_empty()) {
                peer.stale = true;
                catch_up(peer, parser, false);
                continue;
            }
        }
        if !diff.is_empty() {
            peer.send(OUTPUT, &diff);
        }
    }
}

fn catch_up(peer: &mut Peer, parser: &mut vt100::Parser<Replies>, force: bool) {
    let Some(size) = peer.size else {
        return;
    };
    if !peer.stale || (!force && peer.tx.len() > MAX_PENDING / 4) {
        return;
    }
    let mut bytes = if peer.wiped {
        b"\x1b[3J".to_vec()
    } else {
        Vec::new()
    };
    if peer.owed > 0 {
        bytes.extend(history_bytes(
            &history_lines(parser.screen_mut(), peer.owed),
            size.rows,
        ));
    }
    if !bytes.is_empty() {
        peer.send(OUTPUT, &bytes);
    }
    peer.send(OUTPUT, &parser.screen().state_formatted());
    peer.owed = 0;
    peer.wiped = false;
    peer.stale = false;
}

fn lift(screens: &mut Screens, from: Size, to: Size, clients: &mut [Peer]) {
    let (row, col) = screens.visible.screen().cursor_position();
    if screens.visible.screen().alternate_screen() || row < to.rows {
        return;
    }
    let rows = row + 1 - to.rows;
    let mut bytes = format!("\x1b[{};1H", from.rows).into_bytes();
    bytes.extend(std::iter::repeat_n(b'\n', usize::from(rows)));
    bytes.extend(format!("\x1b[{};{}H", row - rows + 1, col + 1).bytes());
    show(screens, &bytes, clients);
}

fn history_lines(screen: &mut vt100::Screen, count: usize) -> Vec<Vec<u8>> {
    let count = count.min(history_len(screen));
    let (_, cols) = screen.size();
    let mut lines = Vec::new();
    let mut size = 0;
    for back in 1..=count {
        screen.set_scrollback(back);
        let line = screen.rows_formatted(0, cols).next().unwrap_or_default();
        size += line.len() + 16;
        if size > MAX_FRAME / 2 {
            break;
        }
        lines.push(line);
    }
    screen.set_scrollback(0);
    lines.reverse();
    lines
}

fn history_bytes(lines: &[Vec<u8>], rows: u16) -> Vec<u8> {
    let mut out = Vec::new();
    for line in lines {
        out.extend_from_slice(b"\x1b[m\x1b[H\x1b[K");
        out.extend_from_slice(line);
        out.extend_from_slice(format!("\x1b[m\x1b[{rows};1H\n").as_bytes());
    }
    out
}

#[derive(Default)]
struct Replies {
    bytes: Vec<u8>,
    cleared: Option<(usize, usize)>,
}

impl vt100::Callbacks for Replies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        if (i1, c, first) == (None, 'J', 3) {
            let offset = screen.scrollback();
            screen.set_scrollback(usize::MAX);
            let len = screen.scrollback();
            screen.set_scrollback(offset);
            self.cleared = Some((offset, len));
            return;
        }
        if self.bytes.len() > MAX_INPUT {
            return;
        }
        match (i1, c, first) {
            (None, 'n', 5) => self.bytes.extend(b"\x1b[0n"),
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.bytes
                    .extend(format!("\x1b[{};{}R", row + 1, col + 1).bytes());
            }
            (None, 'c', 0) => self.bytes.extend(b"\x1b[?1;2c"),
            (Some(b'>'), 'c', 0) => self.bytes.extend(b"\x1b[>0;0;0c"),
            _ => {}
        }
    }
}

struct Peer {
    stream: UnixStream,
    size: Option<Size>,
    history: bool,
    owed: usize,
    wiped: bool,
    stale: bool,
    rx: Vec<u8>,
    tx: VecDeque<u8>,
    dead: bool,
    connected: Instant,
}

impl Peer {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            size: None,
            history: false,
            owed: 0,
            wiped: false,
            stale: false,
            rx: Vec::new(),
            tx: VecDeque::new(),
            dead: false,
            connected: Instant::now(),
        }
    }

    fn send(&mut self, kind: u8, bytes: &[u8]) {
        let bytes = frame(kind, bytes);
        if bytes.len() > MAX_FRAME + 5 || self.tx.len() + bytes.len() > MAX_PENDING {
            self.dead = true;
        } else {
            self.tx.extend(bytes);
        }
    }

    fn read(&mut self) -> io::Result<()> {
        let mut bytes = [0; 8192];
        match self.stream.read(&mut bytes) {
            Ok(0) => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(n) if self.rx.len() + n <= MAX_INPUT => {
                self.rx.extend_from_slice(&bytes[..n]);
                Ok(())
            }
            Ok(_) => Err(io::Error::other(message(
                "terminal input buffer exceeded",
                &[],
            ))),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.tx.is_empty() {
            return Ok(());
        }
        match self.stream.write(self.tx.make_contiguous()) {
            Ok(0) => Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => {
                self.tx.drain(..n);
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(e),
        }
    }
}

fn broadcast(clients: &mut [Peer], bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    for peer in clients.iter_mut().filter(|peer| peer.size.is_some()) {
        peer.send(OUTPUT, bytes);
    }
}

fn frame(kind: u8, bytes: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + bytes.len());
    frame.push(kind);
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(bytes);
    frame
}

fn take_frame(bytes: &mut Vec<u8>) -> io::Result<Option<(u8, Vec<u8>)>> {
    if bytes.len() < 5 {
        return Ok(None);
    }
    let Some(field) = bytes
        .get(1..5)
        .and_then(|field| <[u8; 4]>::try_from(field).ok())
    else {
        return Ok(None);
    };
    let len = u32::from_be_bytes(field) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::other(message("terminal frame too large", &[])));
    }
    if bytes.len() < 5 + len {
        return Ok(None);
    }
    let kind = bytes[0];
    let body = bytes[5..5 + len].to_vec();
    bytes.drain(..5 + len);
    Ok(Some((kind, body)))
}

pub fn printable(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if c.is_control() && c != '\t' {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_snapshot_restores_cursor_and_contents() {
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(b"\x1b[2J\x1b[10;12Hhello\x1b[4;5H");
        let mut restored = vt100::Parser::new(24, 80, 0);
        restored.process(&parser.screen().state_formatted());
        assert_eq!(restored.screen().contents(), parser.screen().contents());
        assert_eq!(restored.screen().cursor_position(), (3, 4));
    }

    #[test]
    fn cursor_queries_are_answered_once_by_the_server() {
        let mut parser = vt100::Parser::new_with_callbacks(24, 80, 0, Replies::default());
        parser.process(b"\x1b[3;7H\x1b[6n");
        assert_eq!(parser.callbacks().bytes, b"\x1b[3;7R");
        assert!(
            !parser
                .screen()
                .state_formatted()
                .windows(4)
                .any(|s| s == b"\x1b[6n")
        );
    }

    #[test]
    fn output_does_not_forward_clipboard_requests() {
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(b"safe\x1b]52;c;YWJj\x07");
        assert_eq!(parser.screen().contents(), "safe");
        assert!(
            !parser
                .screen()
                .state_formatted()
                .windows(3)
                .any(|s| s == b"]52")
        );
    }

    fn lines(from: u32, to: u32) -> Vec<u8> {
        (from..=to)
            .flat_map(|n| format!("LINE{n}\r\n").into_bytes())
            .collect()
    }

    #[test]
    fn lines_that_follow_a_clear_in_the_same_bytes_stay_in_the_history() {
        let size = Size { rows: 24, cols: 80 };
        let mut apart = Screens::new(size);
        show(&mut apart, &lines(1, 40), &mut []);
        assert_eq!(apart.kept, 17);
        show(&mut apart, b"\x1b[H\x1b[2J\x1b[3J", &mut []);
        assert_eq!(apart.kept, 0);
        show(&mut apart, &lines(41, 70), &mut []);
        assert_eq!(apart.kept, 7);
        let mut together = Screens::new(size);
        show(&mut together, &lines(1, 40), &mut []);
        let mut bytes = b"\x1b[H\x1b[2J\x1b[3J".to_vec();
        bytes.extend(lines(41, 70));
        show(&mut together, &bytes, &mut []);
        assert_eq!(together.kept, 7);
        let mut first = Screens::new(size);
        let mut bytes = b"\x1b[H\x1b[2J\x1b[3J".to_vec();
        bytes.extend(lines(1, 40));
        show(&mut first, &bytes, &mut []);
        assert_eq!(first.kept, 17);
        let mut twice = Screens::new(size);
        let mut bytes = lines(1, 40);
        bytes.extend(b"\x1b[3J");
        bytes.extend(lines(41, 70));
        bytes.extend(b"\x1b[3J");
        bytes.extend(lines(71, 72));
        show(&mut twice, &bytes, &mut []);
        assert_eq!(twice.kept, 2);
    }

    #[test]
    fn oversized_frames_are_rejected_before_allocation() {
        let mut bytes = vec![INPUT];
        bytes.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(take_frame(&mut bytes).is_err());
    }

    #[test]
    fn slow_client_is_disconnected_when_its_buffer_is_full() {
        let (stream, _other) = UnixStream::pair().unwrap();
        let mut peer = Peer::new(stream);
        peer.tx.resize(MAX_PENDING, 0);
        peer.send(OUTPUT, b"more");
        assert!(peer.dead);
        assert_eq!(peer.tx.len(), MAX_PENDING);
    }
}
