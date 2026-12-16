use std::collections::BTreeMap;

use job_proctrace::{Report, Step};
use serde_json::{Value, json};

pub const FILE: &str = "processes.jsonl";
pub const VERSION: u64 = 1;

const SIGNAL: u32 = 0x7f;
const CORE: u32 = 0x80;

#[derive(Default)]
pub struct Record {
    entries: u64,
    processes: u64,
    live: BTreeMap<(u32, u64), u64>,
    lines: String,
    full: bool,
}

pub fn head(boot: &str, unix_ms_at_boot: u64, job: u64, attempt: u64) -> String {
    let mut line = json!({
        "kind": "record",
        "version": VERSION,
        "job": job,
        "attempt": attempt,
        "boot": boot,
        "unix_ms_at_boot": unix_ms_at_boot,
        "source": "kernel",
    })
    .to_string();
    line.push('\n');
    line
}

pub fn full(at_ns: u64) -> String {
    let mut line = json!({"kind": "full", "at_ns": at_ns}).to_string();
    line.push('\n');
    line
}

fn name(report: &Report) -> String {
    let end = report
        .name
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(report.name.len());
    String::from_utf8_lossy(&report.name[..end]).into_owned()
}

impl Record {
    pub fn resume(text: &str) -> Self {
        let mut record = Self::default();
        let mut of: BTreeMap<u64, (u32, u64)> = BTreeMap::new();
        for line in text.lines() {
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if let Some(seq) = entry["seq"].as_u64() {
                record.entries = record.entries.max(seq);
            }
            if entry["kind"] == "full" {
                record.full = true;
            }
            let Some(process) = entry["process"].as_u64() else {
                continue;
            };
            record.processes = record.processes.max(process);
            match entry["kind"].as_str() {
                Some("started" | "seen") => {
                    if let (Some(pid), Some(start)) =
                        (entry["pid"].as_u64(), entry["start_ns"].as_u64())
                    {
                        let key = (pid as u32, start);
                        of.insert(process, key);
                        record.live.insert(key, process);
                    }
                }
                Some("ended") => {
                    if let Some(key) = of.remove(&process) {
                        record.live.remove(&key);
                    }
                }
                _ => {}
            }
        }
        record
    }

    pub fn idle(&self) -> bool {
        self.live.is_empty()
    }

    pub fn written(&mut self) -> String {
        std::mem::take(&mut self.lines)
    }

    pub fn pending(&self) -> bool {
        !self.lines.is_empty()
    }

    pub fn unwritten(&mut self, lines: String) {
        self.lines.insert_str(0, &lines);
    }

    pub fn fill(&mut self) {
        self.full = true;
        self.lines.clear();
    }

    fn entry(&mut self, at_ns: u64, mut entry: Value) {
        if self.full {
            return;
        }
        self.entries += 1;
        entry["seq"] = json!(self.entries);
        entry["at_ns"] = json!(at_ns);
        self.lines.push_str(&entry.to_string());
        self.lines.push('\n');
    }

    fn begin(
        &mut self,
        at_ns: u64,
        pid: u32,
        start_ns: u64,
        by: Option<(Option<u64>, u32)>,
        supervisor: Option<u32>,
    ) -> u64 {
        self.processes += 1;
        let process = self.processes;
        self.live.insert((pid, start_ns), process);
        let mut entry = json!({
            "kind": if by.is_some() { "started" } else { "seen" },
            "process": process,
            "pid": pid,
            "start_ns": start_ns,
        });
        if let Some((by, by_pid)) = by {
            entry["by"] = json!(by);
            if by.is_none() {
                entry["by_pid"] = json!(by_pid);
                if supervisor == Some(by_pid) {
                    entry["by_supervisor"] = json!(true);
                }
            }
        }
        self.entry(at_ns, entry);
        process
    }

    fn process(
        &mut self,
        report: &Report,
        outside: Option<&Report>,
        supervisor: Option<u32>,
    ) -> u64 {
        if let Some(&process) = self.live.get(&(report.pid, report.start_ns)) {
            return process;
        }
        match outside.map(|start| (start.at_ns, start.step)) {
            Some((at_ns, Step::Started { by_pid, .. })) => self.begin(
                at_ns,
                report.pid,
                report.start_ns,
                Some((None, by_pid)),
                supervisor,
            ),
            _ => self.begin(report.at_ns, report.pid, report.start_ns, None, None),
        }
    }

    pub fn take(&mut self, report: &Report, outside: Option<&Report>, supervisor: Option<u32>) {
        match report.step {
            Step::Started {
                by_pid,
                by_start_ns,
            } => {
                let by = self.live.get(&(by_pid, by_start_ns)).copied();
                self.begin(
                    report.at_ns,
                    report.pid,
                    report.start_ns,
                    Some((by, by_pid)),
                    None,
                );
            }
            Step::Runs => {
                let process = self.process(report, outside, supervisor);
                self.entry(
                    report.at_ns,
                    json!({"kind": "runs", "process": process, "name": name(report)}),
                );
            }
            Step::Ended { status } => {
                let process = self.process(report, outside, supervisor);
                self.live.remove(&(report.pid, report.start_ns));
                let mut entry = json!({"kind": "ended", "process": process});
                if status & SIGNAL == 0 {
                    entry["exit"] = json!((status >> 8) & 0xff);
                } else {
                    entry["signal"] = json!(status & SIGNAL);
                    if status & CORE != 0 {
                        entry["core"] = json!(true);
                    }
                }
                self.entry(report.at_ns, entry);
            }
        }
    }

    pub fn gap(&mut self, at_ns: u64, lost: u64) {
        self.entry(at_ns, json!({"kind": "gap", "lost": lost}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(at_ns: u64, pid: u32, start_ns: u64, step: Step) -> Report {
        let mut name = [0u8; 16];
        name[..2].copy_from_slice(b"sh");
        Report {
            at_ns,
            cgroup: 7,
            pid,
            start_ns,
            name,
            step,
        }
    }

    fn lines(record: &mut Record) -> Vec<Value> {
        record
            .written()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    #[test]
    fn a_child_keeps_its_starter_after_the_starter_ended() {
        let mut record = Record::default();
        let outside = report(
            1,
            10,
            100,
            Step::Started {
                by_pid: 5,
                by_start_ns: 50,
            },
        );
        record.take(&report(2, 10, 100, Step::Runs), Some(&outside), Some(5));
        record.take(
            &report(
                3,
                11,
                110,
                Step::Started {
                    by_pid: 10,
                    by_start_ns: 100,
                },
            ),
            None,
            None,
        );
        record.take(
            &report(
                4,
                12,
                120,
                Step::Started {
                    by_pid: 11,
                    by_start_ns: 110,
                },
            ),
            None,
            None,
        );
        record.take(&report(5, 11, 110, Step::Ended { status: 0 }), None, None);
        record.take(&report(6, 12, 120, Step::Ended { status: 9 }), None, None);
        let found = lines(&mut record);
        assert_eq!(found[0]["kind"], "started");
        assert_eq!(found[0]["by"], Value::Null);
        assert_eq!(found[0]["by_pid"], 5);
        assert_eq!(found[0]["by_supervisor"], true);
        assert_eq!(found[0]["at_ns"], 1);
        assert_eq!(found[3]["by"], 2);
        assert_eq!(found[3]["process"], 3);
        assert_eq!(found[4]["exit"], 0);
        assert_eq!(found[5]["signal"], 9);
        assert_eq!(found[5]["seq"], 6);
    }

    #[test]
    fn a_process_whose_start_was_not_reported_is_seen_and_a_reused_pid_is_a_new_process() {
        let mut record = Record::default();
        record.take(&report(1, 10, 100, Step::Runs), None, None);
        record.take(
            &report(2, 10, 900, Step::Ended { status: 3 << 8 }),
            None,
            None,
        );
        record.take(
            &report(
                3,
                20,
                200,
                Step::Started {
                    by_pid: 10,
                    by_start_ns: 555,
                },
            ),
            None,
            None,
        );
        let found = lines(&mut record);
        assert_eq!(found[0]["kind"], "seen");
        assert_eq!(found[2]["kind"], "seen");
        assert_eq!(found[2]["process"], 2);
        assert_eq!(found[3]["exit"], 3);
        assert_eq!(found[4]["by"], Value::Null);
        assert_eq!(found[4]["by_pid"], 10);
    }

    #[test]
    fn a_record_read_again_goes_on_where_it_stopped() {
        let mut record = Record::default();
        record.take(&report(1, 10, 100, Step::Runs), None, None);
        record.take(
            &report(
                2,
                11,
                110,
                Step::Started {
                    by_pid: 10,
                    by_start_ns: 100,
                },
            ),
            None,
            None,
        );
        record.take(&report(3, 11, 110, Step::Ended { status: 0 }), None, None);
        record.gap(4, 5);
        let text = format!("{}{}", head("b", 1, 2, 3), record.written());
        let mut again = Record::resume(&text);
        assert!(!again.idle());
        again.take(
            &report(
                5,
                12,
                120,
                Step::Started {
                    by_pid: 10,
                    by_start_ns: 100,
                },
            ),
            None,
            None,
        );
        again.take(&report(6, 10, 100, Step::Ended { status: 0 }), None, None);
        let found = lines(&mut again);
        assert_eq!(found[0]["seq"], 6);
        assert_eq!(found[0]["process"], 3);
        assert_eq!(found[0]["by"], 1);
        assert_eq!(found[1]["process"], 1);
    }

    #[test]
    fn lines_that_were_not_written_come_before_the_later_ones() {
        let mut record = Record::default();
        record.take(&report(1, 10, 100, Step::Runs), None, None);
        let first = record.written();
        assert!(!record.pending());
        record.take(&report(2, 10, 100, Step::Ended { status: 0 }), None, None);
        record.unwritten(first);
        let found = lines(&mut record);
        assert_eq!(found[0]["seq"], 1);
        assert_eq!(found[2]["kind"], "ended");
    }

    #[test]
    fn a_full_record_takes_no_entry_also_when_it_is_read_again() {
        let mut record = Record::default();
        record.take(&report(1, 10, 100, Step::Runs), None, None);
        let text = format!("{}{}", record.written(), full(2));
        record.fill();
        record.take(&report(3, 10, 100, Step::Ended { status: 0 }), None, None);
        assert!(!record.pending());
        let mut again = Record::resume(&text);
        again.take(&report(3, 10, 100, Step::Ended { status: 0 }), None, None);
        assert!(!again.pending());
    }
}
