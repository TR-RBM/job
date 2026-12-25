use std::collections::HashSet;
use std::io;
use std::path::Path;

use crate::cgroup::Tree;
use crate::procs::Stat;

use super::{Handle, message};

/// Walks of one delivery. Chosen: each walk after the first reaches the
/// processes forked while the one before was signalled; the bound keeps a
/// workload that forks faster than the walk from holding the service.
const WALKS: usize = 16;

#[derive(Debug, Default)]
pub struct Delivery {
    pub delivered: usize,
    pub refused: Vec<i32>,
    pub failed: Vec<(i32, io::Error)>,
    pub signal: i32,
    pub by_cgroup: bool,
}

impl Delivery {
    pub fn settled(self, ended_by_cgroup: bool) -> io::Result<usize> {
        if let Some((_, error)) = self.failed.into_iter().next() {
            return Err(error);
        }
        if !self.refused.is_empty() && !ended_by_cgroup {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        Ok(self.delivered)
    }

    /// The line for the service log, only where it is true: a signal that
    /// asks to end, refused in a Job whose cgroup is killed at the
    /// termination deadline. SIGKILL and the probe say nothing, so the
    /// deadline pass that repeats them does not repeat a line.
    ///
    pub fn refusal(&self) -> Option<String> {
        (!self.refused.is_empty()
            && self.by_cgroup
            && self.signal != libc::SIGKILL
            && self.signal != 0)
            .then(|| {
                message(
                    "{count} processes refused the signal (first: {pid}); the Job's cgroup ends them at the termination deadline",
                    &[
                        ("count", self.refused.len().to_string()),
                        ("pid", self.refused[0].to_string()),
                    ],
                )
            })
    }

    fn add(&mut self, other: Delivery) {
        self.delivered += other.delivered;
        self.refused.extend(other.refused);
        self.failed.extend(other.failed);
    }
}

pub fn to_job(
    cgroup: Option<&Path>,
    supervisor: Option<&Handle>,
    signal: i32,
) -> io::Result<Delivery> {
    match cgroup {
        Some(path) => {
            if signal == libc::SIGKILL {
                let members = Tree::members(path).len();
                if Tree::kill(path).is_ok() {
                    return Ok(Delivery {
                        delivered: members,
                        signal,
                        by_cgroup: true,
                        ..Delivery::default()
                    });
                }
            }
            Ok(until_settled(
                || {
                    Tree::members(path)
                        .into_iter()
                        .filter_map(crate::procs::stat_of)
                        .collect()
                },
                cgroup,
                signal,
            ))
        }
        None => {
            let Some(supervisor) = supervisor.filter(|handle| handle.alive().unwrap_or(false))
            else {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            };
            let mut walks = 0;
            let mut gone = false;
            let delivery = until_settled(
                || {
                    walks += 1;
                    let targets = crate::procs::descendants(supervisor.pid, &crate::procs::all());
                    if supervisor.alive().unwrap_or(false) {
                        targets
                    } else {
                        gone |= walks == 1;
                        Vec::new()
                    }
                },
                None,
                signal,
            );
            if gone {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(delivery)
        }
    }
}

/// Signals what each walk finds and was not signalled before, until a walk
/// finds nothing new or `WALKS` walks are done; systemd's `cg_kill_items`
/// repeats the same way for forking processes.
///
pub fn until_settled(
    mut walk: impl FnMut() -> Vec<Stat>,
    cgroup: Option<&Path>,
    signal: i32,
) -> Delivery {
    let mut signalled = HashSet::new();
    let mut delivery = Delivery {
        signal,
        by_cgroup: cgroup.is_some(),
        ..Delivery::default()
    };
    for _ in 0..WALKS {
        let fresh: Vec<Stat> = walk()
            .into_iter()
            .filter(|stat| signalled.insert((stat.pid, stat.start_ticks)))
            .collect();
        if fresh.is_empty() {
            break;
        }
        delivery.add(to_processes(&fresh, cgroup, signal));
    }
    delivery
}

pub fn to_processes(targets: &[Stat], cgroup: Option<&Path>, signal: i32) -> Delivery {
    let mut delivery = Delivery {
        signal,
        by_cgroup: cgroup.is_some(),
        ..Delivery::default()
    };
    for stat in targets {
        let result = Handle::open(stat.pid, Some(stat.start_ticks)).and_then(|handle| {
            if let Some(path) = cgroup
                && !within(stat.pid, path)
            {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            handle.signal(signal)
        });
        match result {
            Ok(()) => delivery.delivered += 1,
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) if error.raw_os_error() == Some(libc::EPERM) && signal == 0 => {
                delivery.delivered += 1;
            }
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                delivery.refused.push(stat.pid);
            }
            Err(error) => delivery.failed.push((stat.pid, error)),
        }
    }
    delivery
}

pub(crate) fn within(pid: i32, path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return false;
    };
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|own| Path::new("/sys/fs/cgroup").join(own.trim().trim_start_matches('/')))
        .is_some_and(|own| own.starts_with(path))
}
