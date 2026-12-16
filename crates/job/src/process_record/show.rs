use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Default)]
struct Process {
    by: Option<u64>,
    by_pid: Option<u64>,
    by_supervisor: bool,
    seen: bool,
    pid: u64,
    start_ns: u64,
    programs: Vec<String>,
    end: Option<(u64, String)>,
}

fn seconds(ns: u64) -> String {
    format!(
        "{}.{:03} s",
        ns / 1_000_000_000,
        ns % 1_000_000_000 / 1_000_000
    )
}

fn line(number: u64, process: &Process, first_ns: u64, depth: usize, out: &mut String) {
    let programs = if process.programs.is_empty() {
        "no program of its own".to_owned()
    } else {
        process.programs.join(", then ")
    };
    let ended = match &process.end {
        Some((at_ns, how)) => format!(
            "ran {}, {how}",
            seconds(at_ns.saturating_sub(process.start_ns))
        ),
        None => "no end recorded".to_owned(),
    };
    let origin = match (process.seen, process.by, process.by_pid) {
        (true, _, _) => "   start not recorded".to_owned(),
        (false, None, Some(_)) if process.by_supervisor => {
            "   started by the supervisor".to_owned()
        }
        (false, None, Some(pid)) => format!("   started by process {pid} outside the Job"),
        _ => String::new(),
    };
    out.push_str(&format!(
        "{}{number} {programs}   pid {}   +{}   {ended}{origin}\n",
        "  ".repeat(depth),
        process.pid,
        seconds(process.start_ns.saturating_sub(first_ns)),
    ));
}

pub fn tree(entries: &[Value]) -> String {
    let mut processes: BTreeMap<u64, Process> = BTreeMap::new();
    let mut lost = 0;
    let mut full = false;
    for entry in entries {
        let at_ns = entry["at_ns"].as_u64().unwrap_or(0);
        let kind = entry["kind"].as_str().unwrap_or("");
        full |= kind == "full";
        if kind == "gap" {
            lost += entry["lost"].as_u64().unwrap_or(0);
        }
        let Some(number) = entry["process"].as_u64() else {
            continue;
        };
        let process = processes.entry(number).or_default();
        match kind {
            "started" | "seen" => {
                process.seen = kind == "seen";
                process.by = entry["by"].as_u64();
                process.by_pid = entry["by_pid"].as_u64();
                process.by_supervisor = entry["by_supervisor"].as_bool().unwrap_or(false);
                process.pid = entry["pid"].as_u64().unwrap_or(0);
                process.start_ns = entry["start_ns"].as_u64().unwrap_or(at_ns);
            }
            "runs" => process
                .programs
                .push(entry["name"].as_str().unwrap_or("").to_owned()),
            "ended" => {
                let how = match (entry["exit"].as_u64(), entry["signal"].as_u64()) {
                    (Some(status), _) => format!("exit status {status}"),
                    (None, Some(signal)) => format!("signal {signal}"),
                    _ => "ended".to_owned(),
                };
                process.end = Some((at_ns, how));
            }
            _ => {}
        }
    }
    let first_ns = processes
        .values()
        .map(|process| process.start_ns)
        .min()
        .unwrap_or(0);
    let mut children: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    let mut roots = Vec::new();
    for (&number, process) in &processes {
        match process.by.filter(|by| processes.contains_key(by)) {
            Some(by) => children.entry(by).or_default().push(number),
            None => roots.push(number),
        }
    }
    let mut out = String::new();
    let mut todo: Vec<(u64, usize)> = roots.into_iter().rev().map(|root| (root, 0)).collect();
    while let Some((number, depth)) = todo.pop() {
        if let Some(process) = processes.get(&number) {
            line(number, process, first_ns, depth, &mut out);
        }
        if let Some(below) = children.get(&number) {
            todo.extend(below.iter().rev().map(|&child| (child, depth + 1)));
        }
    }
    if lost > 0 {
        out.push_str(&format!(
            "{lost} reports of the kernel were lost; processes and ends can be missing here\n"
        ));
    }
    if full {
        out.push_str("the record is full; later processes are not recorded\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_child_is_printed_below_its_starter_with_its_programs_and_its_end() {
        let entries = [
            json!({"seq":1,"at_ns":1_000_000_000u64,"kind":"started","process":1,"pid":10,"start_ns":1_000_000_000u64,"by":null,"by_pid":5}),
            json!({"seq":2,"at_ns":1_001_000_000u64,"kind":"runs","process":1,"name":"sh"}),
            json!({"seq":3,"at_ns":1_500_000_000u64,"kind":"started","process":2,"pid":11,"start_ns":1_500_000_000u64,"by":1}),
            json!({"seq":4,"at_ns":1_501_000_000u64,"kind":"runs","process":2,"name":"sleep"}),
            json!({"seq":5,"at_ns":3_500_000_000u64,"kind":"ended","process":2,"signal":9}),
            json!({"seq":6,"at_ns":3_600_000_000u64,"kind":"runs","process":1,"name":"true"}),
            json!({"seq":7,"at_ns":3_700_000_000u64,"kind":"gap","lost":4}),
            json!({"seq":8,"at_ns":3_800_000_000u64,"kind":"seen","process":3,"pid":12,"start_ns":3_000_000_000u64}),
        ];
        assert_eq!(
            tree(&entries),
            "1 sh, then true   pid 10   +0.000 s   no end recorded   started by process 5 outside the Job\n  \
             2 sleep   pid 11   +0.500 s   ran 2.000 s, signal 9\n\
             3 no program of its own   pid 12   +2.000 s   no end recorded   start not recorded\n\
             4 reports of the kernel were lost; processes and ends can be missing here\n"
        );
    }
}
