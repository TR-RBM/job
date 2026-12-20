use core::ffi::CStr;
use core::fmt::{self, Write};

use crate::facts::Facts;
use crate::text::{self, Text};

const STAGES: usize = 64;
const OTHER_STAGES: usize = 8;

pub const STEPS: usize = STAGES.saturating_sub(OTHER_STAGES);

pub const PATH_BYTES: usize = 64;
const KERNEL_LINES: usize = 8;
const FRAME: usize = 32768;
const LOGIN_ROWS: usize = 5;
const UPDATE: usize = FRAME + 16 * MOST_ROWS + 64;
const SAID_SHOWN: usize = 6;
const MOST_COLUMNS: usize = 1024;
const MOST_ROWS: usize = 512;
const REDRAW_MS: u64 = 100;
const SNAPSHOT: &CStr = c"/run/job/boot.screen";
const SERVICES: usize = 16;
const SERVICE_STATUS: &CStr = c"/run/job/services";
const KEPT_WIDTH: usize = 160;
const KEPT_HEIGHT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Waiting,
    Running,
    Exit(i32),
    Signal(i32),
    TimedOut,
    NotStarted(i32),
    Ready,
    Done,
    Failed,
    Next,
}

impl Outcome {
    fn good(self) -> Option<bool> {
        match self {
            Outcome::Waiting | Outcome::Running | Outcome::Next => None,
            Outcome::Exit(code) => Some(code == 0),
            Outcome::Ready | Outcome::Done => Some(true),
            Outcome::Signal(_) | Outcome::TimedOut | Outcome::NotStarted(_) | Outcome::Failed => {
                Some(false)
            }
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Waiting => out.write_str("waiting"),
            Outcome::Running => out.write_str("running"),
            Outcome::Exit(code) => write!(out, "exit {code}"),
            Outcome::Signal(signal) => write!(out, "signal {signal}"),
            Outcome::TimedOut => out.write_str("time limit"),
            Outcome::NotStarted(errno) => write!(out, "no fork {errno}"),
            Outcome::Ready => out.write_str("ready"),
            Outcome::Done => out.write_str("ok"),
            Outcome::Failed => out.write_str("failed"),
            Outcome::Next => out.write_str("starting"),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Stage {
    pub name: Text<24>,
    pub command: Text<160>,
    pub pid: i32,
    pub start_ms: u64,
    pub end_ms: Option<u64>,
    pub outcome: Outcome,
    pub limit_ms: Option<u64>,
    pub on_failure: &'static str,
}

impl Stage {
    const fn new() -> Stage {
        Stage {
            name: Text::new(),
            command: Text::new(),
            pid: 0,
            start_ms: 0,
            end_ms: None,
            outcome: Outcome::Waiting,
            limit_ms: None,
            on_failure: "",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Booting,
    Emergency,
    Ready,
    Waiting,
    Network,
    Services,
    Input,
    Stopping(&'static str),
}

pub struct Kernel {
    lines: [Text<200>; KERNEL_LINES],
    next: usize,
    pub warnings: u32,
    pub errors: u32,
    pub total: u32,
    fd: libc::c_int,
    record: [u8; 2048],
}

impl Kernel {
    const fn new() -> Kernel {
        Kernel {
            lines: [Text::new(); KERNEL_LINES],
            next: 0,
            warnings: 0,
            errors: 0,
            total: 0,
            fd: -1,
            record: [0; 2048],
        }
    }

    fn open(&mut self) {
        // SAFETY: the path is a static NUL-terminated string.
        self.fd = unsafe {
            libc::open(
                c"/dev/kmsg".as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
    }

    fn drain(&mut self) {
        if self.fd < 0 {
            return;
        }
        for _ in 0..1024 {
            // SAFETY: record is a writable buffer of record.len() bytes that lives until the call returns.
            let got =
                unsafe { libc::read(self.fd, self.record.as_mut_ptr().cast(), self.record.len()) };
            if got < 0 {
                let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if error == libc::EPIPE {
                    continue;
                }
                return;
            }
            let Ok(used) = usize::try_from(got) else {
                return;
            };
            if used == 0 {
                return;
            }
            let record = self.record;
            self.take(record.get(..used).unwrap_or(&[]));
        }
    }

    pub fn take(&mut self, record: &[u8]) {
        let Some(separator) = record.iter().position(|byte| *byte == b';') else {
            return;
        };
        let head = record.get(..separator).unwrap_or(&[]);
        let message = record.get(separator.saturating_add(1)..).unwrap_or(&[]);
        let message = message.split(|byte| *byte == b'\n').next().unwrap_or(&[]);
        let mut fields = head.split(|byte| *byte == b',');
        let Some(priority) = fields.next().and_then(text::number) else {
            return;
        };
        let _sequence = fields.next();
        let micros = fields.next().and_then(text::number).unwrap_or(0);
        self.total = self.total.saturating_add(1);
        let facility = priority >> 3;
        let level = priority & 7;
        if facility != 0 || level > 4 {
            return;
        }
        if level == 4 {
            self.warnings = self.warnings.saturating_add(1);
        } else {
            self.errors = self.errors.saturating_add(1);
        }
        let Some(slot) = self.lines.get_mut(self.next % KERNEL_LINES) else {
            return;
        };
        slot.clear();
        let _ = write!(
            slot,
            "{} {:>5}.{:03} ",
            if level == 4 { "warn" } else { "err " },
            micros / 1_000_000,
            micros % 1_000_000 / 1000
        );
        slot.push_bytes(message);
        self.next = self.next.saturating_add(1);
    }

    pub fn latest(&self, count: usize) -> impl Iterator<Item = &Text<200>> {
        let kept = self.next.min(KERNEL_LINES).min(count);
        let first = self.next.saturating_sub(kept);
        (first..self.next).filter_map(|index| self.lines.get(index % KERNEL_LINES))
    }
}

pub struct Frame {
    bytes: [u8; FRAME],
    used: usize,
    rows: usize,
    limit: usize,
    full: bool,
}

impl Frame {
    const fn new() -> Frame {
        Frame {
            bytes: [0; FRAME],
            used: 0,
            rows: 0,
            limit: 0,
            full: false,
        }
    }

    fn clear(&mut self, limit: usize) {
        self.used = 0;
        self.rows = 0;
        self.limit = limit;
        self.full = false;
    }

    fn raw(&mut self, bytes: &[u8]) {
        if self.rows >= self.limit || self.full {
            return;
        }
        for byte in bytes {
            let Some(slot) = self.bytes.get_mut(self.used) else {
                self.full = true;
                return;
            };
            *slot = *byte;
            self.used = self.used.saturating_add(1);
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.used).unwrap_or(&[])
    }

    #[cfg(test)]
    fn rows(&self) -> usize {
        self.rows
    }

    fn row(&mut self, width: usize) -> Row<'_> {
        Row {
            start: self.used,
            frame: self,
            column: 0,
            width,
        }
    }
}

struct Row<'a> {
    frame: &'a mut Frame,
    start: usize,
    column: usize,
    width: usize,
}

const ROW_END: &[u8] = b"\x1b[0m\x1b[K\r\n";
const BOLD: &str = "1";
const DIM: &str = "2";
const INVERSE: &str = "7";
const RED: &str = "1;31";
const GREEN: &str = "32";
const YELLOW: &str = "33";
const CYAN: &str = "36";
const PLAIN: &str = "0";

impl Row<'_> {
    fn style(&mut self, code: &str) {
        self.frame.raw(b"\x1b[");
        self.frame.raw(code.as_bytes());
        self.frame.raw(b"m");
    }

    fn text(&mut self, text: &str) {
        for character in text.chars() {
            if self.column >= self.width {
                return;
            }
            let shown = if character.is_control() {
                ' '
            } else {
                character
            };
            let mut encoded = [0u8; 4];
            self.frame.raw(shown.encode_utf8(&mut encoded).as_bytes());
            self.column = self.column.saturating_add(1);
        }
    }

    fn to(&mut self, column: usize) {
        while self.column < column.min(self.width) {
            self.text(" ");
        }
    }

    fn cell(&mut self, text: &str, width: usize, right: bool) {
        let length = text.chars().count().min(width);
        let start = self.column;
        if right {
            self.to(start.saturating_add(width.saturating_sub(length)));
        }
        let cut = text.chars().count() > width && width > 1;
        let kept = if cut { width.saturating_sub(1) } else { width };
        for character in text.chars().take(kept) {
            let mut encoded = [0u8; 4];
            self.text(character.encode_utf8(&mut encoded));
        }
        if cut {
            self.text("~");
        }
        self.to(start.saturating_add(width));
    }

    fn labelled(&mut self, label: &str, value: &str) {
        self.style(DIM);
        self.text(label);
        self.style(PLAIN);
        self.text(value);
    }

    fn fill(&mut self) {
        let width = self.width;
        self.to(width);
    }
}

impl Write for Row<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.text(text);
        Ok(())
    }
}

impl Drop for Row<'_> {
    fn drop(&mut self) {
        if self.frame.rows < self.frame.limit {
            self.frame.raw(ROW_END);
            if self.frame.full {
                self.frame.used = self.start;
            } else {
                self.frame.rows = self.frame.rows.saturating_add(1);
            }
        }
    }
}

struct Sink<'a> {
    out: &'a mut [u8],
    used: usize,
    fits: bool,
}

impl Sink<'_> {
    fn bytes(&mut self, bytes: &[u8]) {
        let end = self.used.saturating_add(bytes.len());
        match self.out.get_mut(self.used..end) {
            Some(slot) => {
                slot.copy_from_slice(bytes);
                self.used = end;
            }
            None => self.fits = false,
        }
    }

    fn go_to_row(&mut self, index: usize) {
        let _ = write!(self, "\x1b[{};1H", index.saturating_add(1));
    }
}

impl Write for Sink<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.bytes(text.as_bytes());
        Ok(())
    }
}

fn rows_of(frame: &[u8]) -> impl Iterator<Item = &[u8]> {
    frame
        .split_inclusive(|byte| *byte == b'\n')
        .map(|row| row.strip_suffix(b"\r\n").unwrap_or(row))
}

fn update(shown: Option<&[u8]>, frame: &[u8], out: &mut [u8]) -> Option<usize> {
    let mut sink = Sink {
        out,
        used: 0,
        fits: true,
    };
    let rows = rows_of(frame).count();
    match shown {
        None => {
            sink.bytes(b"\x18\x1b[0m\x1b[H");
            sink.bytes(frame);
            sink.bytes(b"\x1b[J");
        }
        Some(shown) => {
            let mut before = rows_of(shown);
            for (index, row) in rows_of(frame).enumerate() {
                if before.next() != Some(row) {
                    sink.go_to_row(index);
                    sink.bytes(row);
                }
            }
            if before.next().is_some() {
                sink.go_to_row(rows);
                sink.bytes(b"\x1b[J");
            }
            if sink.used > 0 {
                sink.go_to_row(rows);
            }
        }
    }
    sink.fits.then_some(sink.used)
}

pub struct View<'a> {
    pub facts: &'a Facts,
    pub stages: &'a [Stage],
    pub services: &'a [ServiceRow],
    pub services_cut: bool,
    pub said: &'a [Text<200>],
    pub done: bool,
    pub prompt: &'a str,
    pub kernel: &'a Kernel,
    pub mode: Mode,
    pub now_ms: u64,
    pub init_ms: u64,
    pub footer: &'a str,
}

fn mode_word(mode: Mode) -> (&'static str, &'static str) {
    match mode {
        Mode::Booting => ("booting", YELLOW),
        Mode::Emergency => ("EMERGENCY", RED),
        Mode::Ready => ("ready", GREEN),
        Mode::Waiting => ("waiting for jobd", YELLOW),
        Mode::Network => ("waiting for an address", YELLOW),
        Mode::Services => ("starting services", YELLOW),
        Mode::Input => ("waiting for input", YELLOW),
        Mode::Stopping(name) => (name, YELLOW),
    }
}

fn render_header(frame: &mut Frame, view: &View<'_>, width: usize) {
    let facts = view.facts;
    let (word, colour) = mode_word(view.mode);
    let mut since: Text<16> = Text::new();
    text::seconds_ms(&mut since, view.now_ms);
    {
        let mut row = frame.row(width);
        row.style(INVERSE);
        row.style(BOLD);
        let _ = write!(row, " job-init  {} ", facts.host.as_str());
        row.style(PLAIN);
        row.style(INVERSE);
        let _ = write!(
            row,
            " Linux {} {} ",
            facts.release.as_str(),
            facts.machine.as_str()
        );
        let right = word
            .len()
            .saturating_add(since.as_str().len())
            .saturating_add(5);
        row.to(width.saturating_sub(right));
        row.style(PLAIN);
        row.style(colour);
        row.style(INVERSE);
        let _ = write!(row, " {word} ");
        row.style(PLAIN);
        row.style(INVERSE);
        let _ = write!(row, " {}s", since.as_str());
        row.fill();
    }
    let mut value: Text<64> = Text::new();
    text::seconds_ms(&mut value, view.init_ms);
    let _ = value.write_str(" s");
    pair(
        frame,
        width,
        ("time", facts.clock.as_str()),
        ("init at", value.as_str()),
    );
    pair(
        frame,
        width,
        ("machine", facts.product.as_str()),
        ("crng", facts.crng.as_str()),
    );
    pair(
        frame,
        width,
        ("cpu", facts.cpu.as_str()),
        ("tasks", facts.tasks.as_str()),
    );
}

const LABEL: usize = 8;

fn half_of(width: usize) -> usize {
    (width / 2).max(LABEL.saturating_mul(2))
}

fn cell_of(row: &mut Row<'_>, label: &str, value: &str, width: usize) {
    row.style(DIM);
    row.cell(label, LABEL, false);
    row.style(PLAIN);
    row.style(match value {
        "not ready" => YELLOW,
        _ => PLAIN,
    });
    row.cell(value, width.saturating_sub(LABEL), false);
    row.style(PLAIN);
}

fn pair(frame: &mut Frame, width: usize, left: (&str, &str), right: (&str, &str)) {
    let half = half_of(width);
    let mut row = frame.row(width);
    cell_of(&mut row, left.0, left.1, half.saturating_sub(1));
    row.to(half);
    cell_of(&mut row, right.0, right.1, width.saturating_sub(half));
}

fn render_system(frame: &mut Frame, facts: &Facts, width: usize, with_cmdline: bool) {
    let mut left: Text<64> = Text::new();
    let mut right: Text<64> = Text::new();
    text::size_pair(&mut left, facts.memory_available, facts.memory_total);
    let _ = left.write_str(" avail");
    pair(
        frame,
        width,
        ("memory", left.as_str()),
        ("load", facts.load.as_str()),
    );
    left.clear();
    text::size_pair(&mut left, facts.root_free, facts.root_size);
    let _ = left.write_str(" free");
    if facts.swap_total > 0 {
        text::size_pair(&mut right, facts.swap_free, facts.swap_total);
        let _ = right.write_str(" free");
    } else {
        let _ = right.write_str("none");
    }
    pair(
        frame,
        width,
        ("disk", left.as_str()),
        ("swap", right.as_str()),
    );
    left.clear();
    if facts.root.is_empty() {
        let _ = left.write_str(facts.root_missing);
    } else {
        let _ = left.write_str(facts.root.as_str());
    }
    if facts.tainted != 0 {
        let _ = write!(left, " tainted {}", facts.tainted);
    }
    pair(
        frame,
        width,
        ("root", left.as_str()),
        ("psi10", facts.pressure.as_str()),
    );
    if with_cmdline {
        let mut row = frame.row(width);
        cell_of(&mut row, "cmdline", facts.cmdline.as_str(), width);
    }
}

fn render_done(frame: &mut Frame, view: &View<'_>, width: usize) {
    let jobd = view
        .stages
        .iter()
        .find(|stage| stage.name.as_str() == "jobd");
    let jobd_start = jobd.map_or(view.init_ms, |stage| stage.start_ms);
    let jobd_ready = jobd.and_then(|stage| stage.end_ms).unwrap_or(view.now_ms);
    let parts = [
        ("kernel ", view.init_ms),
        ("  job-init ", jobd_start.saturating_sub(view.init_ms)),
        ("  jobd ", jobd_ready.saturating_sub(jobd_start)),
        ("  services ", view.now_ms.saturating_sub(jobd_ready)),
    ];
    {
        let mut row = frame.row(width);
        row.style(GREEN);
        row.style(BOLD);
        row.cell("ready", LABEL, false);
        let mut value: Text<16> = Text::new();
        text::seconds_ms(&mut value, view.now_ms);
        row.text(value.as_str());
        row.text(" s");
        row.style(PLAIN);
        row.text("   ");
        for (label, ms) in parts {
            value.clear();
            text::seconds_ms(&mut value, ms);
            row.labelled(label, value.as_str());
        }
    }
    if !view.prompt.is_empty() {
        frame.limit = frame.limit.saturating_add(1);
        let mut row = frame.row(width);
        row.style(BOLD);
        row.text(view.prompt);
    }
}

fn render_rule(frame: &mut Frame, width: usize, title: &str) {
    let mut row = frame.row(width);
    row.style(DIM);
    row.text("\u{2500}\u{2500} ");
    row.style(PLAIN);
    row.style(BOLD);
    row.text(title);
    row.style(PLAIN);
    row.style(DIM);
    row.text(" ");
    while row.column < width {
        row.text("\u{2500}");
    }
}

fn render_services(frame: &mut Frame, view: &View<'_>, width: usize) {
    for service in view.services {
        let mut row = frame.row(width);
        row.cell(service.name.as_str(), 13, false);
        let mut cell: Text<24> = Text::new();
        if service.pid > 0 {
            let _ = write!(cell, "{}", service.pid);
        }
        row.style(DIM);
        row.cell(cell.as_str(), 6, true);
        cell.clear();
        let phase = service.phase.as_str();
        if !matches!(phase, "waiting" | "disabled" | "invalid") {
            cell.push_bytes(b"+");
            text::seconds_ms(&mut cell, service.start_ms);
        }
        row.cell(cell.as_str(), 8, true);
        row.cell("", 8, true);
        row.style(PLAIN);
        row.text("  ");
        row.style(match phase {
            "running" | "done" => GREEN,
            "failed" | "start-limit" | "invalid" => RED,
            "waiting" | "starting" => CYAN,
            _ => DIM,
        });
        row.cell(phase, 11, false);
        row.style(PLAIN);
        row.style(DIM);
        row.cell("", 5, true);
        row.text(" ");
        row.cell(
            if service.restart.is_empty() {
                "service"
            } else {
                service.restart.as_str()
            },
            10,
            false,
        );
        row.style(PLAIN);
        if service.job > 0 {
            let _ = write!(row, "Job {} ", service.job);
        }
        row.text(service.detail.as_str());
    }
    if view.services_cut {
        let mut row = frame.row(width);
        row.style(YELLOW);
        row.text("the service status is longer than is read or shown here; the rest is missing and the boot is not called settled by it");
    }
}

fn render_stages(frame: &mut Frame, view: &View<'_>, width: usize) {
    {
        let mut row = frame.row(width);
        row.style(DIM);
        row.cell("STAGE", 13, false);
        row.cell("PID", 6, true);
        row.cell("START", 8, true);
        row.cell("TOOK", 8, true);
        row.text("  ");
        row.cell("RESULT", 11, false);
        row.cell("LIMIT", 5, true);
        row.text(" ");
        row.cell("FAILURE", 10, false);
        row.text("COMMAND");
    }
    for stage in view.stages {
        let mut row = frame.row(width);
        row.cell(stage.name.as_str(), 13, false);
        let mut cell: Text<24> = Text::new();
        if stage.pid > 0 {
            let _ = write!(cell, "{}", stage.pid);
        }
        row.style(DIM);
        row.cell(cell.as_str(), 6, true);
        cell.clear();
        if !matches!(stage.outcome, Outcome::Waiting | Outcome::Next) {
            cell.push_bytes(b"+");
            text::seconds_ms(&mut cell, stage.start_ms);
        }
        row.cell(cell.as_str(), 8, true);
        row.style(PLAIN);
        cell.clear();
        if !matches!(stage.outcome, Outcome::Waiting | Outcome::Next) {
            let end = stage.end_ms.unwrap_or(view.now_ms);
            text::seconds_ms(&mut cell, end.saturating_sub(stage.start_ms));
        }
        let slow = stage.limit_ms.is_some_and(|limit| {
            stage.end_ms.is_none() && cell.as_str() != "" && {
                view.now_ms.saturating_sub(stage.start_ms) > limit / 2
            }
        });
        if slow {
            row.style(YELLOW);
        }
        row.cell(cell.as_str(), 8, true);
        row.style(PLAIN);
        row.text("  ");
        cell.clear();
        let _ = write!(cell, "{}", stage.outcome);
        row.style(match stage.outcome.good() {
            Some(true) => GREEN,
            Some(false) => RED,
            None if matches!(stage.outcome, Outcome::Running | Outcome::Next) => CYAN,
            None => DIM,
        });
        row.cell(cell.as_str(), 11, false);
        row.style(PLAIN);
        row.style(DIM);
        cell.clear();
        if let Some(limit) = stage.limit_ms {
            let _ = write!(cell, "{}s", limit / 1000);
        }
        row.cell(cell.as_str(), 5, true);
        row.text(" ");
        row.cell(stage.on_failure, 10, false);
        row.text(stage.command.as_str());
    }
}

fn render_network(frame: &mut Frame, facts: &Facts, width: usize, rows: usize, skip_lo: bool) {
    let room = rows.saturating_sub(1);
    let candidates = facts
        .interfaces
        .iter()
        .take(facts.interface_count)
        .filter(|interface| !(skip_lo && interface.name.as_str() == "lo"))
        .count();
    let all = facts
        .interface_count
        .saturating_add(facts.interfaces_not_shown);
    let shown = if candidates.min(room) < all {
        candidates.min(room.saturating_sub(1))
    } else {
        candidates
    };
    let interfaces = facts
        .interfaces
        .iter()
        .take(facts.interface_count)
        .filter(|interface| !(skip_lo && interface.name.as_str() == "lo"));
    for (index, interface) in interfaces.take(shown).enumerate() {
        let mut row = frame.row(width);
        row.style(DIM);
        row.text(if index == 0 { "net     " } else { "        " });
        row.style(PLAIN);
        row.style(BOLD);
        row.cell(interface.name.as_str(), 6, false);
        row.style(PLAIN);
        row.style(match interface.state.as_str() {
            "up" | "unknown" => GREEN,
            _ => RED,
        });
        row.cell(interface.state.as_str(), 8, false);
        row.style(PLAIN);
        if interface.name.as_str() != "lo" {
            row.style(DIM);
            let _ = write!(row, "{} ", interface.mac.as_str());
            if !interface.speed.is_empty() {
                let _ = write!(row, "{} ", interface.speed.as_str());
            }
            row.style(PLAIN);
        }
        if interface.addresses.is_empty() {
            row.style(YELLOW);
            row.text("no address");
        } else {
            row.text(interface.addresses.as_str());
        }
    }
    let more = all.saturating_sub(shown);
    if more > 0 {
        let mut row = frame.row(width);
        row.style(DIM);
        row.text(if shown == 0 { "net     " } else { "        " });
        let _ = write!(
            row,
            "{more} more interface{} not shown",
            if more == 1 { "" } else { "s" }
        );
    }
    let mut row = frame.row(width);
    row.style(DIM);
    row.text("route   ");
    row.style(PLAIN);
    if facts.gateway.is_empty() {
        row.style(YELLOW);
        row.text(facts.gateway_missing);
        row.style(PLAIN);
    } else {
        row.labelled("default ", facts.gateway.as_str());
    }
    row.text("  ");
    if facts.dns.is_empty() {
        row.style(YELLOW);
        row.text(facts.dns_missing);
    } else {
        row.labelled("dns ", facts.dns.as_str());
    }
}

fn has_omitted(facts: &Facts) -> bool {
    !facts.noted_once.is_empty() || !facts.noted.is_empty()
}

fn render_omitted(frame: &mut Frame, facts: &Facts, width: usize) {
    if !has_omitted(facts) {
        return;
    }
    let mut joined: Text<330> = Text::new();
    let _ = joined.write_str(facts.noted_once.as_str());
    if !facts.noted_once.is_empty() && !facts.noted.is_empty() {
        let _ = joined.write_str("; ");
    }
    let _ = joined.write_str(facts.noted.as_str());
    let room = width.saturating_sub(LABEL);
    let cut =
        facts.noted_once.is_cut() || facts.noted.is_cut() || joined.as_str().chars().count() > room;
    let mut row = frame.row(width);
    row.style(DIM);
    row.text("omitted ");
    row.style(YELLOW);
    if cut {
        let kept: usize = joined
            .as_str()
            .chars()
            .take(room.saturating_sub(1))
            .map(char::len_utf8)
            .sum();
        row.text(joined.as_str().get(..kept).unwrap_or_default());
        row.text("\u{2026}");
    } else {
        row.text(joined.as_str());
    }
    row.style(PLAIN);
}

fn render_said(frame: &mut Frame, said: &[Text<200>], width: usize) {
    for line in said {
        let mut row = frame.row(width);
        row.style(DIM);
        row.text("said    ");
        row.style(PLAIN);
        row.text(line.as_str());
    }
}

fn render_kernel(frame: &mut Frame, kernel: &Kernel, width: usize, lines: usize) {
    {
        let mut row = frame.row(width);
        row.style(DIM);
        row.text("kernel  ");
        row.style(PLAIN);
        row.style(if kernel.errors > 0 { RED } else { PLAIN });
        let _ = write!(
            row,
            "{} error{}",
            kernel.errors,
            if kernel.errors == 1 { "" } else { "s" }
        );
        row.style(PLAIN);
        row.style(if kernel.warnings > 0 { YELLOW } else { PLAIN });
        let _ = write!(
            row,
            ", {} warning{}",
            kernel.warnings,
            if kernel.warnings == 1 { "" } else { "s" }
        );
        row.style(PLAIN);
        row.style(DIM);
        let _ = write!(row, " of {} messages this boot", kernel.total);
        if lines == 0 && kernel.errors.saturating_add(kernel.warnings) > 0 {
            row.text("   dmesg -l err,warn");
        }
    }
    for line in kernel.latest(lines) {
        let mut row = frame.row(width);
        let shown = line.as_str();
        row.style(if shown.starts_with("err") {
            RED
        } else {
            YELLOW
        });
        row.text("  ");
        row.text(shown);
    }
}

pub fn render(frame: &mut Frame, view: &View<'_>, width: usize, height: usize) {
    let budget = height.saturating_sub(LOGIN_ROWS).max(12);
    frame.clear(budget);
    let without_network = view
        .stages
        .len()
        .saturating_add(view.services.len())
        .saturating_add(usize::from(view.services_cut))
        .saturating_add(view.said.len())
        .saturating_add(usize::from(has_omitted(view.facts)))
        .saturating_add(10);
    let loopbacks = view
        .facts
        .interfaces
        .iter()
        .take(view.facts.interface_count)
        .filter(|interface| interface.name.as_str() == "lo")
        .count();
    let all_rows = view
        .facts
        .interface_count
        .saturating_add(1)
        .saturating_add(usize::from(view.facts.interfaces_not_shown > 0));
    let skip_lo = without_network.saturating_add(all_rows) > budget;
    let network_rows = if skip_lo {
        all_rows.saturating_sub(loopbacks)
    } else {
        all_rows
    };
    let fixed = without_network.saturating_add(network_rows);
    let noted = usize::try_from(view.kernel.errors.saturating_add(view.kernel.warnings))
        .unwrap_or(KERNEL_LINES)
        .min(KERNEL_LINES);
    let first_lines = noted.min(2).min(budget.saturating_sub(fixed));
    let with_cmdline = fixed.saturating_add(first_lines).saturating_add(1) <= budget;
    let after_cmdline = fixed.saturating_add(usize::from(with_cmdline));
    let with_rules = height >= 40 && after_cmdline.saturating_add(4 + 3) <= budget;
    let used = after_cmdline.saturating_add(if with_rules { 4 } else { 0 });
    let kernel_lines = budget.saturating_sub(used).min(KERNEL_LINES);
    let network_rows = network_rows.min(budget.saturating_sub(fixed.saturating_sub(network_rows)));
    render_header(frame, view, width);
    if with_rules {
        render_rule(frame, width, "system");
    }
    render_system(frame, view.facts, width, with_cmdline);
    render_omitted(frame, view.facts, width);
    if with_rules {
        render_rule(frame, width, "boot");
    }
    render_stages(frame, view, width);
    render_services(frame, view, width);
    render_said(frame, view.said, width);
    if with_rules {
        render_rule(
            frame,
            width,
            if view.done {
                "network at the end of boot"
            } else {
                "network"
            },
        );
    }
    render_network(frame, view.facts, width, network_rows.max(1), skip_lo);
    if with_rules {
        render_rule(frame, width, "kernel");
    }
    render_kernel(frame, view.kernel, width, kernel_lines);
    if view.done {
        render_done(frame, view, width);
    } else {
        let mut row = frame.row(width);
        row.style(DIM);
        row.text(view.footer);
    }
}

#[derive(Clone, Copy)]
pub struct ServiceRow {
    pub name: Text<24>,
    pub phase: Text<16>,
    pub pid: i32,
    pub job: u64,
    pub start_ms: u64,
    pub restart: Text<12>,
    pub detail: Text<120>,
}

impl ServiceRow {
    const fn new() -> ServiceRow {
        ServiceRow {
            name: Text::new(),
            phase: Text::new(),
            pid: 0,
            job: 0,
            start_ms: 0,
            restart: Text::new(),
            detail: Text::new(),
        }
    }
}

pub struct Services {
    rows: [ServiceRow; SERVICES],
    count: usize,
    expected: bool,
    seen: bool,
    cut: bool,
    buffer: [u8; 8192],
}

impl Services {
    const fn new() -> Services {
        Services {
            rows: [ServiceRow::new(); SERVICES],
            count: 0,
            expected: false,
            seen: false,
            cut: false,
            buffer: [0; 8192],
        }
    }

    fn read(&mut self, now_ms: u64) {
        self.read_from(SERVICE_STATUS, now_ms);
    }

    fn read_from(&mut self, path: &CStr, now_ms: u64) {
        // SAFETY: timespec holds only numbers, for which all zero bytes are a valid value.
        let mut clock: libc::timespec = unsafe { core::mem::zeroed() };
        // SAFETY: clock is a timespec the call fills.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut clock) };
        let wall_ms = u64::try_from(clock.tv_sec)
            .unwrap_or(0)
            .saturating_mul(1000)
            .saturating_add(u64::try_from(clock.tv_nsec).unwrap_or(0) / 1_000_000);
        if !self.expected {
            return;
        }
        let Ok(used) = crate::system::read_foreign(path, &mut self.buffer) else {
            return;
        };
        self.seen = true;
        let full = used >= self.buffer.len();
        let whole = self.buffer.get(..used).unwrap_or(&[]);
        let text = match whole.iter().rposition(|byte| *byte == b'\n') {
            Some(last) if full => whole.get(..last).unwrap_or(&[]),
            _ => whole,
        };
        let mut count = 0usize;
        let mut cut = full;
        for line in text.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let Some(row) = self.rows.get_mut(count) else {
                cut = true;
                break;
            };
            let mut fields = line.split(|byte| *byte == b'\t');
            row.name.set(fields.next().unwrap_or(&[]));
            row.phase.set(fields.next().unwrap_or(&[]));
            row.pid = fields
                .next()
                .and_then(text::number)
                .and_then(|pid| i32::try_from(pid).ok())
                .unwrap_or(0);
            let since = fields.next().and_then(text::number).unwrap_or(wall_ms);
            row.start_ms = now_ms.saturating_sub(wall_ms.saturating_sub(since));
            row.job = fields.next().and_then(text::number).unwrap_or(0);
            row.detail.set(fields.next().unwrap_or(&[]));
            row.restart.set(fields.next().unwrap_or(&[]));
            count = count.saturating_add(1);
        }
        self.count = count;
        self.cut = cut;
    }

    fn settled(&self) -> bool {
        if !self.expected {
            return true;
        }
        self.seen
            && !self.cut
            && self
                .rows
                .iter()
                .take(self.count)
                .all(|row| match row.phase.as_str() {
                    "waiting" => row.detail.as_str().starts_with("waits for "),
                    "starting" => false,
                    _ => true,
                })
    }
}

pub struct Screen {
    path: [u8; PATH_BYTES],
    fd: libc::c_int,
    pub stages: [Stage; STAGES],
    pub count: usize,
    facts: Facts,
    kernel: Kernel,
    services: Services,
    frame: Frame,
    said: [Text<200>; SAID_SHOWN],
    said_count: usize,
    shown: [u8; FRAME],
    shown_used: usize,
    shown_for: Option<(usize, usize)>,
    kernel_seen: u32,
    out: [u8; UPDATE],
    mode: Mode,
    init_ms: u64,
    footer: Text<200>,
    prompt: Text<80>,
    done: bool,
    last_draw_ms: u64,
    paused: bool,
    finished: bool,
}

impl Screen {
    pub fn new(path: &CStr, init_ms: u64, services: &CStr) -> Box<Screen> {
        let mut screen = Box::new(Screen {
            path: [0; PATH_BYTES],
            fd: -1,
            stages: [Stage::new(); STAGES],
            count: 0,
            facts: Facts::new(),
            kernel: Kernel::new(),
            services: Services::new(),
            frame: Frame::new(),
            said: [Text::new(); SAID_SHOWN],
            said_count: 0,
            shown: [0; FRAME],
            shown_used: 0,
            shown_for: None,
            kernel_seen: 0,
            out: [0; UPDATE],
            mode: Mode::Booting,
            init_ms,
            footer: Text::new(),
            prompt: Text::new(),
            done: false,
            last_draw_ms: 0,
            paused: false,
            finished: true,
        });
        // SAFETY: stat holds only numbers, for which all zero bytes are a valid value.
        let mut status: libc::stat = unsafe { core::mem::zeroed() };
        // SAFETY: services a NUL-terminated string that lives until the call returns. and status is a stat the call fills.
        let found =
            !services.is_empty() && unsafe { libc::stat(services.as_ptr(), &mut status) } == 0;
        screen.services.expected = found && status.st_mode & libc::S_IFMT == libc::S_IFDIR;
        let bytes = path.to_bytes();
        if !bytes.is_empty()
            && bytes.len() < screen.path.len()
            && let Some(slot) = screen.path.get_mut(..bytes.len())
        {
            slot.copy_from_slice(bytes);
            screen.finished = false;
        }
        screen
    }

    pub fn active(&self) -> bool {
        !self.finished
    }

    pub fn path_c(&self) -> Option<&CStr> {
        self.path()
    }

    fn path(&self) -> Option<&CStr> {
        CStr::from_bytes_until_nul(&self.path)
            .ok()
            .filter(|path| !path.is_empty())
    }

    pub fn open(&mut self) {
        if self.finished {
            return;
        }
        let Some(path) = self.path() else {
            self.finished = true;
            return;
        };
        if self.fd >= 0 {
            // SAFETY: self.fd is the screen's own descriptor, replaced right below.
            unsafe { libc::close(self.fd) };
        }
        // SAFETY: path is a NUL-terminated string that lives until the call returns.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_WRONLY | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        // SAFETY: isatty takes a number only.
        let terminal = fd >= 0 && unsafe { libc::isatty(fd) } == 1;
        if fd >= 0 && !terminal {
            // SAFETY: fd was opened above, is owned here, and is not used after this.
            unsafe { libc::close(fd) };
            crate::say::say!(
                "the screen {} is not a terminal; no boot screen is drawn on it",
                path.to_string_lossy()
            );
        }
        if !terminal {
            self.fd = -1;
            self.finished = true;
            return;
        }
        self.fd = fd;
        if self.kernel.fd < 0 {
            self.kernel.open();
            self.facts.gather_once();
        }
        self.write(b"\x1b[0m\x1b[H\x1b[2J\x1b[?25l");
        self.shown_for = None;
    }

    pub fn prompt(&mut self) -> &mut Text<80> {
        &mut self.prompt
    }

    pub fn footer(&mut self) -> &mut Text<200> {
        &mut self.footer
    }

    pub fn add(
        &mut self,
        name: &str,
        command: &[impl AsRef<CStr>],
        limit_ms: Option<u64>,
        on_failure: &'static str,
    ) -> usize {
        let index = self.count;
        let Some(stage) = self.stages.get_mut(index) else {
            crate::say::say!(
                "the boot screen has no row left for the stage {name}; it runs and is not shown"
            );
            return STAGES;
        };
        *stage = Stage::new();
        stage.name.set(name.as_bytes());
        for (place, argument) in command.iter().enumerate() {
            if place > 0 {
                stage.command.push_bytes(b" ");
            }
            stage.command.push_bytes(argument.as_ref().to_bytes());
        }
        stage.limit_ms = limit_ms;
        stage.on_failure = on_failure;
        self.count = self.count.saturating_add(1);
        index
    }

    pub fn start(&mut self, index: usize, pid: i32, now_ms: u64) {
        if let Some(stage) = self.stages.get_mut(index) {
            stage.pid = pid.max(0);
            stage.start_ms = now_ms;
            stage.end_ms = None;
            stage.outcome = Outcome::Running;
        }
        self.draw(now_ms, true);
    }

    pub fn end(&mut self, index: usize, outcome: Outcome, now_ms: u64) {
        if let Some(stage) = self.stages.get_mut(index) {
            if stage.outcome == Outcome::Waiting {
                stage.start_ms = now_ms;
            }
            stage.end_ms = Some(now_ms);
            stage.outcome = outcome;
        }
        self.draw(now_ms, true);
        self.mirror(now_ms);
    }

    fn mirror(&mut self, now_ms: u64) {
        let Some(path) = crate::say::mirror_screen() else {
            return;
        };
        if crate::say::mirror_open() {
            self.compose(now_ms, KEPT_WIDTH, KEPT_HEIGHT);
            let _ = crate::system::write_small(
                path,
                self.frame.as_bytes(),
                0o644,
                crate::system::Keep::Durable,
            );
        }
    }

    pub fn mark(&mut self, index: usize, outcome: Outcome, now_ms: u64) {
        if let Some(stage) = self.stages.get_mut(index) {
            stage.outcome = outcome;
            if outcome == Outcome::Ready {
                stage.end_ms = Some(now_ms);
            }
        }
        self.draw(now_ms, true);
    }

    pub fn set_mode(&mut self, mode: Mode, now_ms: u64) {
        self.mode = mode;
        self.draw(now_ms, true);
    }

    pub fn services_settled(&self) -> bool {
        self.services.settled()
    }

    pub fn settling(&self) -> bool {
        self.facts.waiting_for_address
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn pause(&mut self, paused: bool) {
        self.paused = paused;
        self.shown_for = None;
    }

    pub fn tick(&mut self, now_ms: u64) {
        self.draw(now_ms, false);
    }

    fn size(&self) -> (usize, usize) {
        // SAFETY: winsize holds only numbers, for which all zero bytes are a valid value.
        let mut size: libc::winsize = unsafe { core::mem::zeroed() };
        // SAFETY: size is a winsize that TIOCGWINSZ fills.
        if unsafe { libc::ioctl(self.fd, libc::TIOCGWINSZ, &mut size) } == 0 {
            bounded(usize::from(size.ws_col), usize::from(size.ws_row))
        } else {
            bounded(0, 0)
        }
    }

    fn draw(&mut self, now_ms: u64, forced: bool) {
        if self.finished || self.paused || self.fd < 0 {
            return;
        }
        if !forced && now_ms.saturating_sub(self.last_draw_ms) < REDRAW_MS {
            return;
        }
        self.last_draw_ms = now_ms;
        self.facts.gather();
        self.kernel.drain();
        if forced || self.kernel.total != self.kernel_seen {
            self.shown_for = None;
        }
        self.kernel_seen = self.kernel.total;
        self.services.read(now_ms);
        self.said_count = crate::say::said_while_muted(&mut self.said);
        let size = self.size();
        self.compose(now_ms, size.0.saturating_sub(1), size.1);
        let frame = self.frame.as_bytes();
        let shown = (self.shown_for == Some(size))
            .then(|| self.shown.get(..self.shown_used))
            .flatten();
        let taken = update(shown, frame, &mut self.out)
            .and_then(|length| self.out.get(..length))
            .is_some_and(|bytes| offer(self.fd, bytes));
        self.shown_for = None;
        if taken && let Some(kept) = self.shown.get_mut(..frame.len()) {
            kept.copy_from_slice(frame);
            self.shown_used = frame.len();
            self.shown_for = Some(size);
        }
    }

    fn compose(&mut self, now_ms: u64, width: usize, height: usize) {
        let view = View {
            facts: &self.facts,
            stages: self.stages.get(..self.count).unwrap_or(&[]),
            kernel: &self.kernel,
            mode: self.mode,
            now_ms,
            init_ms: self.init_ms,
            services: self.services.rows.get(..self.services.count).unwrap_or(&[]),
            services_cut: self.services.cut,
            said: self
                .said
                .get(..self.said_count)
                .filter(|_| matches!(self.mode, Mode::Stopping(_)))
                .unwrap_or(&[]),
            done: self.done,
            prompt: self.prompt.as_str(),
            footer: self.footer.as_str(),
        };
        render(&mut self.frame, &view, width, height);
    }

    fn write(&self, bytes: &[u8]) {
        write_all(self.fd, bytes);
    }

    pub fn finish(&mut self, mode: Mode, now_ms: u64, keep: bool) {
        if self.finished {
            return;
        }
        self.mode = mode;
        self.done = matches!(mode, Mode::Ready | Mode::Waiting);
        self.draw(now_ms, true);
        if keep {
            self.compose(now_ms, KEPT_WIDTH, KEPT_HEIGHT);
            let _ = crate::system::write_fresh(
                SNAPSHOT,
                self.frame.as_bytes(),
                0o644,
                crate::system::Keep::Volatile,
            );
        }
        self.mirror(now_ms);
        self.write(b"\x1b[?25h");
        if self.fd >= 0 {
            // SAFETY: self.fd is the screen's own descriptor, set to -1 right below.
            unsafe { libc::close(self.fd) };
        }
        self.fd = -1;
        self.finished = true;
    }

    pub fn reopen(&mut self, mode: Mode, now_ms: u64) {
        if self.path().is_none() {
            return;
        }
        self.finished = false;
        self.paused = false;
        self.done = false;
        self.mode = mode;
        self.open();
        self.draw(now_ms, true);
    }
}

fn bounded(columns: usize, rows: usize) -> (usize, usize) {
    if columns >= 40 && rows >= 16 {
        (columns.min(MOST_COLUMNS), rows.min(MOST_ROWS))
    } else {
        (80, 25)
    }
}

fn offer(fd: libc::c_int, bytes: &[u8]) -> bool {
    let mut rest = bytes;
    while !rest.is_empty() {
        // SAFETY: rest is a readable buffer of rest.len() bytes that lives until the call returns.
        let written = unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len()) };
        match usize::try_from(written) {
            Ok(count) if count > 0 => rest = rest.get(count..).unwrap_or(&[]),
            _ => return false,
        }
    }
    true
}

fn write_all(fd: libc::c_int, bytes: &[u8]) {
    if fd < 0 {
        return;
    }
    let mut rest = bytes;
    let mut stalls = 0u32;
    while !rest.is_empty() {
        // SAFETY: rest is a readable buffer of rest.len() bytes that lives until the call returns.
        let written = unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len()) };
        if written < 0 {
            let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if error == libc::EAGAIN && stalls < 50 {
                stalls = stalls.saturating_add(1);
                // SAFETY: usleep takes a number only.
                unsafe { libc::usleep(2000) };
                continue;
            }
            return;
        }
        let Ok(count) = usize::try_from(written) else {
            return;
        };
        if count == 0 {
            return;
        }
        rest = rest.get(count..).unwrap_or(&[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible_widths(bytes: &[u8]) -> Vec<usize> {
        let text = String::from_utf8_lossy(bytes);
        text.split("\r\n")
            .map(|line| {
                let mut width = 0usize;
                let mut escape = false;
                for character in line.chars() {
                    if escape {
                        if character.is_ascii_alphabetic() {
                            escape = false;
                        }
                    } else if character == '\x1b' {
                        escape = true;
                    } else {
                        width = width.saturating_add(1);
                    }
                }
                width
            })
            .collect()
    }

    pub(super) fn sample() -> (Box<Facts>, Vec<Stage>, Box<Kernel>) {
        let mut facts = Box::new(Facts::new());
        facts.host.set(b"artix-job");
        facts.release.set(b"7.2.9-artix1-1");
        facts.machine.set(b"x86_64");
        facts.cmdline.set(
            b"root=UUID=8c5f6e2a rw init=/usr/bin/job-init console=tty0 console=ttyS0,115200 quiet",
        );
        facts
            .root
            .set(b"/dev/vda1 ext4 rw,relatime  5.1 GiB free of 7.8 GiB");
        facts.interface_count = 2;
        if let Some(interface) = facts.interfaces.get_mut(0) {
            interface.name.set(b"eth0");
            interface.state.set(b"up");
            interface.mac.set(b"52:54:00:12:34:56");
            interface.addresses.set(b"192.0.2.38/24");
        }
        if let Some(interface) = facts.interfaces.get_mut(1) {
            interface.name.set(b"lo");
            interface.state.set(b"unknown");
            interface.addresses.set(b"127.0.0.1/8 ::1/128");
        }
        let mut stages = Vec::new();
        for (name, outcome) in [
            ("api mounts", Outcome::Done),
            ("network", Outcome::Exit(0)),
            ("ssh", Outcome::Exit(1)),
            ("job-scan", Outcome::Running),
            ("jobd", Outcome::Waiting),
        ] {
            let mut stage = Stage::new();
            stage.name.set(name.as_bytes());
            stage
                .command
                .set(b"/usr/bin/dhcpcd --quiet --waitip --background eth0");
            stage.outcome = outcome;
            stage.pid = 142;
            stage.start_ms = 1214;
            stage.end_ms = Some(5085);
            stage.limit_ms = Some(45_000);
            stage.on_failure = "continue";
            stages.push(stage);
        }
        let mut kernel = Box::new(Kernel::new());
        kernel.take(b"4,412,512000,-;ACPI: _OSC evaluation failed\n SUBSYSTEM=acpi");
        kernel.take(b"3,413,1612000,-;ata1: link is slow to respond");
        kernel.take(b"6,414,1700000,-;eth0: link up");
        kernel.take(b"12,415,1800000,-;job-init: a user message");
        (facts, stages, kernel)
    }

    #[test]
    fn a_frame_fits_the_screen_and_leaves_room_for_the_login() {
        let (mut facts, stages, kernel) = sample();
        facts.noted.set(b"/proc/net/route cut at 16384 bytes");
        for (width, height) in [(79, 25), (127, 48), (40, 16)] {
            let mut frame = Box::new(Frame::new());
            let view = View {
                facts: &facts,
                stages: &stages,
                kernel: &kernel,
                mode: Mode::Booting,
                now_ms: 5085,
                init_ms: 1214,
                services: &[],
                services_cut: false,
                said: &[],
                done: false,
                prompt: "",
                footer: "crash: reboot after 10 s  emergency /usr/bin/sulogin  log /run/job/boot.log",
            };
            render(&mut frame, &view, width, height);
            assert!(frame.rows() <= height.saturating_sub(LOGIN_ROWS).max(12));
            let widths = visible_widths(frame.as_bytes());
            assert!(widths.iter().all(|w| *w <= width), "{width}: {widths:?}");
            let shown = String::from_utf8_lossy(frame.as_bytes()).into_owned();
            if height >= 25 {
                assert!(shown.contains("crash: reboot"), "{width}x{height}");
            }
        }
    }

    #[test]
    fn kernel_warnings_and_errors_are_counted_and_others_only_totalled() {
        let (_, _, kernel) = sample();
        assert_eq!((kernel.errors, kernel.warnings, kernel.total), (1, 1, 4));
        let lines: Vec<&str> = kernel.latest(8).map(Text::as_str).collect();
        assert_eq!(
            lines,
            vec![
                "warn     0.512 ACPI: _OSC evaluation failed",
                "err      1.612 ata1: link is slow to respond"
            ]
        );
    }

    #[test]
    fn a_wide_screen_shows_rules_the_command_line_and_the_kernel_lines() {
        let (facts, stages, kernel) = sample();
        let mut frame = Box::new(Frame::new());
        let view = View {
            facts: &facts,
            stages: &stages,
            kernel: &kernel,
            mode: Mode::Ready,
            now_ms: 5085,
            init_ms: 1214,
            services: &[],
            services_cut: false,
            said: &[],
            done: false,
            prompt: "",
            footer: "",
        };
        render(&mut frame, &view, 127, 48);
        let shown = String::from_utf8_lossy(frame.as_bytes()).into_owned();
        assert!(shown.contains("cmdline"));
        assert!(shown.contains("\u{2500}\u{2500} "));
        assert!(shown.contains("network"));
        assert!(shown.contains("ata1: link is slow"));
        assert!(shown.contains("/usr/bin/dhcpcd --quiet"));
        assert!(shown.contains("exit 1"));
    }

    #[test]
    fn a_finished_screen_says_its_network_is_from_the_end_of_boot() {
        let (facts, stages, kernel) = sample();
        let mut frame = Box::new(Frame::new());
        for (done, title) in [(false, "network"), (true, "network at the end of boot")] {
            let view = View {
                facts: &facts,
                stages: &stages,
                kernel: &kernel,
                mode: Mode::Ready,
                now_ms: 5_000,
                init_ms: 0,
                services: &[],
                services_cut: false,
                said: &[],
                done,
                prompt: "",
                footer: "",
            };
            render(&mut frame, &view, 127, 48);
            let shown = String::from_utf8_lossy(frame.as_bytes()).into_owned();
            assert!(shown.contains(title), "{title}");
            assert_eq!(shown.contains("at the end of boot"), done);
        }
    }

    fn shown_on(facts: &Facts, width: usize) -> String {
        let (_, stages, kernel) = sample();
        let mut frame = Box::new(Frame::new());
        let view = View {
            facts,
            stages: &stages,
            kernel: &kernel,
            mode: Mode::Ready,
            now_ms: 5085,
            init_ms: 1214,
            services: &[],
            services_cut: false,
            said: &[],
            done: false,
            prompt: "",
            footer: "",
        };
        render(&mut frame, &view, width, 48);
        let widths = visible_widths(frame.as_bytes());
        assert!(widths.iter().all(|w| *w <= width), "{width}: {widths:?}");
        String::from_utf8_lossy(frame.as_bytes()).into_owned()
    }

    #[test]
    fn a_missing_route_name_server_and_root_say_why() {
        let (mut facts, _, _) = sample();
        facts.root.clear();
        facts.root_missing = "mount table not read";
        facts.gateway_missing = "route table not read";
        facts.dns_missing = "no name server in the part of resolv.conf read";
        let shown = shown_on(&facts, 127);
        assert!(shown.contains("mount table not read"));
        assert!(shown.contains("route table not read"));
        assert!(shown.contains("no name server in the part of resolv.conf read"));
        assert!(!shown.contains("no default route"));
    }

    #[test]
    fn what_was_left_out_is_shown_on_its_own_row() {
        let (mut facts, _, _) = sample();
        assert!(!shown_on(&facts, 127).contains("omitted"));
        facts.noted_once.set(b"the kernel command line is cut");
        facts.noted.set(b"2 IPv6 addresses not shown");
        let shown = shown_on(&facts, 127);
        assert!(shown.contains("the kernel command line is cut; 2 IPv6 addresses not shown"));
    }

    #[test]
    fn an_omitted_row_wider_than_the_screen_ends_in_an_ellipsis() {
        let (mut facts, _, _) = sample();
        facts
            .noted
            .set(b"/proc/net/route cut at 16384 bytes; the addresses of eth0 are cut");
        let shown = shown_on(&facts, 40);
        assert!(shown.contains("/proc/net/route cut at 16384 by\u{2026}"));
        assert!(!shown.contains("the addresses of eth0"));
    }

    fn scratch_file(name: &str, content: &[u8]) -> (std::path::PathBuf, std::ffi::CString) {
        let path = std::env::temp_dir().join(format!("ji-{}-{name}", std::process::id()));
        assert!(std::fs::write(&path, content).is_ok());
        let c = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
            .unwrap_or_default();
        (path, c)
    }

    #[test]
    fn a_status_that_does_not_fit_is_not_called_settled() {
        let mut status = String::new();
        for index in 0..SERVICES {
            status.push_str(&format!("s{index}\trunning\t1\t0\t0\t\t\n"));
        }
        let (fits, fits_c) = scratch_file("status-fits", status.as_bytes());
        status.push_str("late\tstarting\t0\t0\t0\t\t\n");
        let (over, over_c) = scratch_file("status-over", status.as_bytes());
        let mut services = Services::new();
        services.expected = true;
        services.read_from(&fits_c, 0);
        assert!(services.settled());
        services.read_from(&over_c, 0);
        assert!(services.cut);
        assert!(!services.settled());
        let _ = std::fs::remove_file(fits);
        let _ = std::fs::remove_file(over);
    }

    #[test]
    fn a_screen_that_is_not_a_terminal_is_not_drawn_on() {
        let (file, path) = scratch_file("not-a-terminal", b"");
        let mut screen = Screen::new(&path, 0, c"");
        assert!(screen.active());
        screen.open();
        assert!(!screen.active());
        assert_eq!(std::fs::read(&file).ok(), Some(Vec::new()));
        let _ = std::fs::remove_file(file);
    }
    fn drawn(stages: &[Stage], now_ms: u64, width: usize, height: usize) -> Box<Frame> {
        let (facts, _, kernel) = sample();
        let mut frame = Box::new(Frame::new());
        let view = View {
            facts: &facts,
            stages,
            kernel: &kernel,
            mode: Mode::Booting,
            now_ms,
            init_ms: 1214,
            services: &[],
            services_cut: false,
            said: &[],
            done: false,
            prompt: "",
            footer: "",
        };
        render(&mut frame, &view, width, height);
        frame
    }

    fn written(terminal: &mut Vec<Vec<u8>>, bytes: &[u8]) {
        let (mut row, mut fresh, mut at) = (0usize, true, 0usize);
        while let Some(byte) = bytes.get(at).copied() {
            at = at.saturating_add(1);
            let mut piece = vec![byte];
            if byte == 0x1b {
                while let Some(next) = bytes.get(at).copied() {
                    at = at.saturating_add(1);
                    piece.push(next);
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            match piece.last().copied() {
                Some(b'H') if byte == 0x1b => {
                    let wanted =
                        String::from_utf8_lossy(piece.get(2..).unwrap_or(&[])).into_owned();
                    let line: usize = wanted
                        .split(';')
                        .next()
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(1);
                    (row, fresh) = (line.saturating_sub(1), true);
                }
                Some(b'J') if byte == 0x1b => terminal.truncate(row),
                Some(b'\n') => (row, fresh) = (row.saturating_add(1), true),
                Some(b'\r') | Some(0x18) => {}
                _ => {
                    while terminal.len() <= row {
                        terminal.push(Vec::new());
                    }
                    if let Some(line) = terminal.get_mut(row) {
                        if fresh {
                            line.clear();
                        }
                        line.extend_from_slice(&piece);
                    }
                    fresh = false;
                }
            }
        }
    }

    #[test]
    fn only_the_rows_that_changed_are_written() {
        let (_, stages, _) = sample();
        let first = drawn(&stages, 5085, 79, 25);
        let later = drawn(&stages, 5185, 79, 25);
        let fewer = drawn(stages.get(..3).unwrap_or(&[]), 5185, 79, 25);
        let rows = |frame: &Frame| {
            rows_of(frame.as_bytes())
                .map(<[u8]>::to_vec)
                .collect::<Vec<_>>()
        };
        let mut out = vec![0u8; UPDATE];
        let mut terminal: Vec<Vec<u8>> = Vec::new();
        let mut step = |shown: Option<&Frame>, frame: &Frame, terminal: &mut Vec<Vec<u8>>| {
            let length =
                update(shown.map(Frame::as_bytes), frame.as_bytes(), &mut out).unwrap_or(0);
            written(terminal, out.get(..length).unwrap_or(&[]));
            length
        };
        assert!(step(None, &first, &mut terminal) > first.as_bytes().len());
        assert_eq!(terminal, rows(&first));
        let changed = step(Some(&first), &later, &mut terminal);
        assert!(
            changed > 0 && changed < later.as_bytes().len() / 4,
            "{changed}"
        );
        assert_eq!(terminal, rows(&later));
        assert!(step(Some(&later), &fewer, &mut terminal) > 0);
        assert_eq!(terminal, rows(&fewer));
        assert_eq!(step(Some(&fewer), &fewer, &mut terminal), 0);
        assert_eq!(update(None, first.as_bytes(), &mut [0u8; 16]), None);
    }

    #[test]
    fn a_frame_ends_with_a_whole_row_whatever_the_size() {
        let (_, stages, _) = sample();
        let (columns, rows) = bounded(65_535, 65_535);
        assert_eq!((columns, rows), (MOST_COLUMNS, MOST_ROWS));
        assert_eq!(bounded(100, 30), (100, 30));
        assert_eq!(bounded(39, 30), (80, 25));
        for width in [columns, 4000] {
            let frame = drawn(&stages, 5085, width, rows);
            assert!(frame.as_bytes().ends_with(ROW_END), "{width}");
            assert!(rows_of(frame.as_bytes()).count() == frame.rows());
        }
    }

    #[test]
    fn a_terminal_that_takes_nothing_is_not_waited_for() {
        let mut ends = [0 as libc::c_int; 2];
        // SAFETY: ends is room for the two descriptors pipe2 writes.
        let made = unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        assert_eq!(made, 0);
        let (reading, writing) = (
            ends.first().copied().unwrap_or(-1),
            ends.get(1).copied().unwrap_or(-1),
        );
        assert!(offer(writing, b"a frame"));
        let block = [0u8; 4096];
        // SAFETY: block is a readable buffer of block.len() bytes that lives until the call returns.
        while unsafe { libc::write(writing, block.as_ptr().cast(), block.len()) } > 0 {}
        let started = std::time::Instant::now();
        assert!(!offer(writing, b"a frame"));
        assert!(started.elapsed().as_millis() < 50);
        // SAFETY: reading came from pipe2 above, is owned here, and is not used after this.
        unsafe { libc::close(reading) };
        // SAFETY: writing came from pipe2 above, is owned here, and is not used after this.
        unsafe { libc::close(writing) };
    }
    #[test]
    fn what_was_said_while_the_console_is_muted_is_on_the_screen() {
        let (facts, stages, kernel) = sample();
        let mut said = [Text::<200>::new(); 2];
        for (slot, line) in said.iter_mut().zip([
            "/run/sys-esp could not be unmounted: errno 16",
            "3 mapped and loop devices were set up: all 3 were taken down",
        ]) {
            slot.set(line.as_bytes());
        }
        let mut frame = Box::new(Frame::new());
        let view = View {
            facts: &facts,
            stages: &stages,
            kernel: &kernel,
            mode: Mode::Stopping("reboot"),
            now_ms: 5085,
            init_ms: 1214,
            services: &[],
            services_cut: false,
            said: &said,
            done: false,
            prompt: "",
            footer: "",
        };
        render(&mut frame, &view, 100, 25);
        let text = String::from_utf8_lossy(frame.as_bytes()).into_owned();
        assert!(text.contains("could not be unmounted: errno 16"));
        assert!(text.contains("all 3 were taken down"));
        assert!(frame.rows() <= 25usize.saturating_sub(LOGIN_ROWS));
    }
    fn taken_from(reading: libc::c_int) -> Vec<u8> {
        let mut all = Vec::new();
        let mut block = [0u8; 4096];
        loop {
            // SAFETY: block is a writable buffer of block.len() bytes that lives until the call returns.
            let got = unsafe { libc::read(reading, block.as_mut_ptr().cast(), block.len()) };
            match usize::try_from(got) {
                Ok(count) if count > 0 => all.extend_from_slice(block.get(..count).unwrap_or(&[])),
                _ => return all,
            }
        }
    }

    #[test]
    fn a_whole_frame_follows_what_others_may_have_written() {
        let mut ends = [0 as libc::c_int; 2];
        // SAFETY: ends is room for the two descriptors pipe2 writes.
        let made = unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        assert_eq!(made, 0);
        let (reading, writing) = (
            ends.first().copied().unwrap_or(-1),
            ends.get(1).copied().unwrap_or(-1),
        );
        let mut screen = Screen::new(c"/dev/tty1", 0, c"");
        screen.fd = writing;
        screen.add("a step", &[c"/bin/true"], None, "continue");
        screen.draw(1000, false);
        assert!(taken_from(reading).starts_with(b"\x18"));
        screen.draw(2000, false);
        let quiet = taken_from(reading);
        assert!(!quiet.starts_with(b"\x18"), "{}", quiet.len());
        screen
            .kernel
            .take(b"6,1,1000,-;a line the kernel may have printed over the frame");
        screen.draw(3000, false);
        assert!(taken_from(reading).starts_with(b"\x18"));
        screen.draw(4000, false);
        assert!(!taken_from(reading).starts_with(b"\x18"));
        screen.draw(5000, true);
        assert!(taken_from(reading).starts_with(b"\x18"));
        screen.fd = -1;
        // SAFETY: reading came from pipe2 above, is owned here, and is not used after this.
        unsafe { libc::close(reading) };
        // SAFETY: writing came from pipe2 above, is owned here, and is not used after this.
        unsafe { libc::close(writing) };
    }

    #[test]
    fn rows_added_to_a_frame_are_written() {
        let (_, stages, _) = sample();
        let fewer = drawn(stages.get(..3).unwrap_or(&[]), 5085, 79, 25);
        let more = drawn(&stages, 5085, 79, 25);
        let mut out = vec![0u8; UPDATE];
        let mut terminal: Vec<Vec<u8>> = Vec::new();
        let first = update(None, fewer.as_bytes(), &mut out).unwrap_or(0);
        written(&mut terminal, out.get(..first).unwrap_or(&[]));
        let second = update(Some(fewer.as_bytes()), more.as_bytes(), &mut out).unwrap_or(0);
        written(&mut terminal, out.get(..second).unwrap_or(&[]));
        let rows = rows_of(more.as_bytes())
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        assert_eq!(terminal, rows);
    }

    #[test]
    fn interfaces_not_shown_are_counted_on_the_screen() {
        let (mut facts, stages, kernel) = sample();
        facts.interfaces_not_shown = 3;
        let mut frame = Box::new(Frame::new());
        let view = View {
            facts: &facts,
            stages: &stages,
            kernel: &kernel,
            mode: Mode::Booting,
            now_ms: 5085,
            init_ms: 1214,
            services: &[],
            services_cut: false,
            said: &[],
            done: false,
            prompt: "",
            footer: "",
        };
        render(&mut frame, &view, 159, 64);
        let text = String::from_utf8_lossy(frame.as_bytes()).into_owned();
        assert!(text.contains("3 more interfaces not shown"), "{text}");
        assert!(text.contains("eth0"));
    }
}
