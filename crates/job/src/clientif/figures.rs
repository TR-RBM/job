use std::collections::{HashMap, VecDeque};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::daemon::client_service::Subject;
use crate::procs::Stat;

pub const WORDS: [&str; 2] = ["memory", "cpu"];
pub const WINDOW: Duration = Duration::from_millis(250);
pub const BUDGET: Duration = Duration::from_millis(200);
pub const KEPT_READINGS: usize = 32;
pub const KEPT_FOR: Duration = Duration::from_secs(600);

const CGROUP: &str = "cgroup";
const PROCESSES: &str = "processes";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    Memory,
    Cpu,
}

impl Measure {
    pub fn named(word: &str) -> Option<Self> {
        match word {
            "memory" => Some(Self::Memory),
            "cpu" => Some(Self::Cpu),
            _ => None,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Cpu => "cpu",
        }
    }

    pub fn field(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Cpu => "cores_milli",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Figure {
    pub value: Result<u64, &'static str>,
    pub since_ms: Option<u64>,
    pub at_ms: Option<u64>,
    pub source: Option<&'static str>,
}

impl Figure {
    fn absent(word: &'static str) -> Self {
        Self {
            value: Err(word),
            since_ms: None,
            at_ms: None,
            source: None,
        }
    }

    pub fn written(&self, id: u64, measure: Measure) -> Value {
        let value = match self.value {
            Ok(number) => Value::from(number),
            Err(word) => Value::from(word),
        };
        let mut entry = json!({
            "id": id,
            measure.field(): value,
            "at_ms": self.at_ms,
            "source": self.source,
        });
        if measure == Measure::Cpu {
            entry["since_ms"] = json!(self.since_ms);
        }
        entry
    }
}

pub struct Reading {
    pub measure: Measure,
    pub at_ms: u64,
    pub figures: HashMap<u64, Figure>,
    pub out_of_time: usize,
    pub jobs: usize,
}

impl Reading {
    pub fn figure(&self, id: u64, active: bool) -> Figure {
        self.figures
            .get(&id)
            .cloned()
            .unwrap_or_else(|| Figure::absent(if active { "unknown" } else { "not_applicable" }))
    }

    pub fn summary(&self) -> Value {
        let mut summary = json!({
            "at_ms": self.at_ms,
            "jobs": self.jobs,
            "out_of_time": self.out_of_time,
        });
        if self.measure == Measure::Cpu {
            summary["window_ms"] = json!(WINDOW.as_millis() as u64);
        }
        summary
    }
}

struct Scan {
    stats: Vec<Stat>,
    children: HashMap<i32, Vec<usize>>,
    places: HashMap<i32, usize>,
    cpu_ticks: Vec<u64>,
    taken: Instant,
    taken_ms: u64,
}

impl Scan {
    fn take() -> Self {
        let taken = Instant::now();
        let taken_ms = crate::shim::now_ms();
        let mut stats = Vec::new();
        let mut cpu_ticks = Vec::new();
        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<i32>().ok())
                else {
                    continue;
                };
                let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
                    continue;
                };
                if let (Some(stat), Some(ticks)) = (crate::procs::parse_stat(&text), ticks(&text)) {
                    stats.push(stat);
                    cpu_ticks.push(ticks);
                }
            }
        }
        let places = stats
            .iter()
            .enumerate()
            .map(|(at, stat)| (stat.pid, at))
            .collect();
        let mut children: HashMap<i32, Vec<usize>> = HashMap::new();
        for (at, stat) in stats.iter().enumerate() {
            children.entry(stat.parent).or_default().push(at);
        }
        Self {
            stats,
            children,
            places,
            cpu_ticks,
            taken,
            taken_ms,
        }
    }

    fn tree(&self, root: i32) -> Vec<usize> {
        let mut found = Vec::new();
        let mut frontier = vec![root];
        while let Some(pid) = frontier.pop() {
            for at in self.children.get(&pid).into_iter().flatten() {
                found.push(*at);
                frontier.push(self.stats[*at].pid);
            }
        }
        found
    }
}

fn ticks(text: &str) -> Option<u64> {
    let (_, rest) = text.rsplit_once(')')?;
    rest.split_whitespace()
        .skip(11)
        .take(4)
        .map(|field| field.parse::<i64>().ok().map(|value| value.max(0) as u64))
        .try_fold(0u64, |sum, value| Some(sum.saturating_add(value?)))
}

fn ticks_per_second() -> u64 {
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks > 0 { ticks as u64 } else { 100 }
}

struct Counted {
    value: u64,
    source: &'static str,
    at: Instant,
    at_ms: u64,
}

fn file_number(path: &std::path::Path, name: &str) -> Option<u64> {
    fs::read_to_string(path.join(name))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn usage_micros(path: &std::path::Path) -> Option<u64> {
    let text = fs::read_to_string(path.join("cpu.stat")).ok()?;
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("usage_usec"))
            .then(|| words.next()?.parse().ok())
            .flatten()
    })
}

fn counted(measure: Measure, subject: &Subject, scan: &mut Option<Scan>) -> Option<Counted> {
    if let Some(path) = &subject.cgroup {
        let value = match measure {
            Measure::Memory => file_number(path, "memory.current")?,
            Measure::Cpu => usage_micros(path)?,
        };
        return Some(Counted {
            value,
            source: CGROUP,
            at: Instant::now(),
            at_ms: crate::shim::now_ms(),
        });
    }
    let root = subject.supervisor?;
    let scan = scan.get_or_insert_with(Scan::take);
    let tree = scan.tree(root);
    let value = match measure {
        Measure::Memory => tree
            .iter()
            .map(|at| crate::procs::page_bytes(scan.stats[*at].rss_pages))
            .sum(),
        Measure::Cpu => {
            let supervisor = scan.places.get(&root).map(|at| scan.cpu_ticks[*at]);
            let ticks: u64 =
                tree.iter().map(|at| scan.cpu_ticks[*at]).sum::<u64>() + supervisor.unwrap_or(0);
            ticks.saturating_mul(1_000_000) / ticks_per_second()
        }
    };
    Some(Counted {
        value,
        source: PROCESSES,
        at: scan.taken,
        at_ms: scan.taken_ms,
    })
}

pub fn read(measure: Measure, subjects: &[Subject], remote: &[u64]) -> Reading {
    let started = Instant::now();
    let mut reading = Reading {
        measure,
        at_ms: crate::shim::now_ms(),
        figures: HashMap::new(),
        out_of_time: 0,
        jobs: subjects.len(),
    };
    for id in remote {
        reading.figures.insert(*id, Figure::absent("not_measured"));
    }
    let mut scan = None;
    let mut first = Vec::new();
    for subject in subjects {
        if started.elapsed() > BUDGET {
            reading
                .figures
                .insert(subject.id, Figure::absent("unknown"));
            reading.out_of_time += 1;
            continue;
        }
        match (counted(measure, subject, &mut scan), measure) {
            (None, _) => {
                reading
                    .figures
                    .insert(subject.id, Figure::absent("unknown"));
            }
            (Some(count), Measure::Memory) => {
                reading.figures.insert(
                    subject.id,
                    Figure {
                        value: Ok(count.value),
                        since_ms: None,
                        at_ms: Some(count.at_ms),
                        source: Some(count.source),
                    },
                );
            }
            (Some(count), Measure::Cpu) => first.push((subject, count)),
        }
    }
    if first.is_empty() {
        return reading;
    }
    std::thread::sleep(WINDOW);
    let again = Instant::now();
    let mut scan = None;
    for (subject, before) in first {
        if again.elapsed() > BUDGET {
            reading
                .figures
                .insert(subject.id, Figure::absent("unknown"));
            reading.out_of_time += 1;
            continue;
        }
        let figure = match counted(Measure::Cpu, subject, &mut scan) {
            Some(after) if after.source == before.source => {
                let micros = after.at.duration_since(before.at).as_micros().max(1);
                let used = u128::from(after.value.saturating_sub(before.value));
                Figure {
                    value: Ok(u64::try_from(used * 1000 / micros).unwrap_or(u64::MAX)),
                    since_ms: Some(before.at_ms),
                    at_ms: Some(after.at_ms),
                    source: Some(after.source),
                }
            }
            _ => Figure::absent("unknown"),
        };
        reading.figures.insert(subject.id, figure);
    }
    reading
}

struct Kept {
    number: u64,
    made: Instant,
    reading: Arc<Reading>,
}

static NEXT: AtomicU64 = AtomicU64::new(1);
static KEPT: Mutex<VecDeque<Kept>> = Mutex::new(VecDeque::new());

pub fn keep(reading: Reading) -> (u64, Arc<Reading>) {
    let number = NEXT.fetch_add(1, Ordering::SeqCst);
    let reading = Arc::new(reading);
    let mut kept = KEPT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    kept.retain(|entry| entry.made.elapsed() < KEPT_FOR);
    while kept.len() >= KEPT_READINGS {
        kept.pop_front();
    }
    kept.push_back(Kept {
        number,
        made: Instant::now(),
        reading: Arc::clone(&reading),
    });
    (number, reading)
}

pub fn kept(number: u64, measure: Measure) -> Option<Arc<Reading>> {
    let kept = KEPT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    kept.iter()
        .find(|entry| {
            entry.number == number
                && entry.made.elapsed() < KEPT_FOR
                && entry.reading.measure == measure
        })
        .map(|entry| Arc::clone(&entry.reading))
}
