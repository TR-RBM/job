use std::collections::BTreeMap;

use serde_json::Value;

use crate::model::{Job, State};
use crate::objects::Graph;
use crate::resources::Vector;

use super::{Ledger, backfill, message};

#[derive(Clone, Debug)]
struct Slot {
    start: u64,
    end: Option<u64>,
    need: Vector,
    devices: Vec<String>,
    ancestors: Vec<u64>,
    owner: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Decision {
    pub id: u64,
    pub start: Option<u64>,
    pub reason: Option<String>,
}

fn duration(job: &Job) -> Option<u64> {
    match job.reservation.wall_limit_ms {
        Some(limit) => limit
            .checked_add(crate::daemon::GRACE_MS)
            .and_then(|duration| duration.checked_add(crate::daemon::TICK.as_millis() as u64)),
        None => job.reservation.predicted_ms,
    }
}

fn add_time(at: u64, duration: Option<u64>) -> Option<u64> {
    duration.and_then(|duration| at.checked_add(duration))
}

fn competes(graph: &Graph, earlier: &Slot, later: &Slot) -> bool {
    (earlier.need.cores_milli > 0 && later.need.cores_milli > 0)
        || (earlier.need.memory > 0 && later.need.memory > 0)
        || (earlier.need.pids > 0 && later.need.pids > 0)
        || earlier
            .devices
            .iter()
            .any(|device| later.devices.contains(device))
        || earlier.ancestors.iter().any(|id| {
            later.ancestors.contains(id)
                && (graph.nodes[id]
                    .config
                    .get("max_running")
                    .is_some_and(|value| value.as_u64().is_some())
                    || (earlier.owner == later.owner
                        && graph.nodes[id]
                            .config
                            .get("max_running_per_user")
                            .is_some_and(|value| value.as_u64().is_some())))
        })
}

struct Limits {
    max_running: Option<u64>,
    per_user: Option<u64>,
    budget: [u128; 3],
}

fn limits(graph: &Graph, id: u64) -> Limits {
    let config = &graph.nodes[&id].config;
    let value = |key: &str| config.get(key).and_then(|v| v.as_u64());
    Limits {
        max_running: value("max_running"),
        per_user: value("max_running_per_user"),
        budget: [
            u128::from(value("cores_milli").unwrap_or(u64::MAX)),
            u128::from(value("memory").unwrap_or(u64::MAX)),
            u128::from(u64::MAX),
        ],
    }
}

fn amounts(need: Vector) -> [u128; 3] {
    [
        u128::from(need.cores_milli),
        u128::from(need.memory),
        u128::from(need.pids),
    ]
}

fn within(used: &[u128; 3], need: &[u128; 3], cap: &[u128; 3]) -> bool {
    used.iter()
        .zip(need)
        .zip(cap)
        .all(|((used, need), cap)| used + need <= *cap)
}

#[derive(Clone, Default)]
struct Usage {
    running: u64,
    owned: u64,
    used: [u128; 3],
}

impl Usage {
    fn change(&mut self, slot: &Slot, owned: bool, add: bool) {
        let amounts = amounts(slot.need);
        for (used, amount) in self.used.iter_mut().zip(amounts) {
            *used = if add { *used + amount } else { *used - amount };
        }
        let step = |count: &mut u64| *count = if add { *count + 1 } else { *count - 1 };
        step(&mut self.running);
        if owned {
            step(&mut self.owned);
        }
    }
}

fn earliest(
    graph: &Graph,
    capacity: Vector,
    slots: &[Slot],
    candidate: &Slot,
    duration: Option<u64>,
    now: u64,
    open_now: bool,
) -> Option<u64> {
    let scopes: Vec<Limits> = candidate
        .ancestors
        .iter()
        .map(|&id| limits(graph, id))
        .collect();
    let need = amounts(candidate.need);
    let host = amounts(capacity);
    let mut starts: Vec<u64> = slots
        .iter()
        .filter_map(|slot| slot.end)
        .filter(|&at| at > now)
        .collect();
    starts.push(now);
    starts.sort_unstable();
    starts.dedup();
    let lasting = |slot: &Slot| slot.end.is_none_or(|end| end > slot.start);
    let mut points = starts.clone();
    points.extend(
        slots
            .iter()
            .filter(|slot| lasting(slot) && slot.start > now)
            .map(|slot| slot.start),
    );
    points.sort_unstable();
    points.dedup();
    let mut events: Vec<(u64, bool, usize)> = Vec::with_capacity(slots.len() * 2);
    for (index, slot) in slots.iter().enumerate().filter(|(_, slot)| lasting(slot)) {
        events.push((slot.start, true, index));
        if let Some(end) = slot.end {
            events.push((end, false, index));
        }
    }
    events.sort_unstable();
    let shared: Vec<Vec<usize>> = slots
        .iter()
        .map(|slot| {
            (0..candidate.ancestors.len())
                .filter(|&i| slot.ancestors.contains(&candidate.ancestors[i]))
                .collect()
        })
        .collect();
    let fits = |total: &Usage, scoped: &[Usage]| {
        within(&total.used, &need, &host)
            && scopes.iter().zip(scoped).all(|(limits, usage)| {
                !limits.max_running.is_some_and(|cap| usage.running >= cap)
                    && !limits.per_user.is_some_and(|cap| usage.owned >= cap)
                    && within(&usage.used, &need, &limits.budget)
            })
    };
    let mut total = Usage::default();
    let mut scoped = vec![Usage::default(); scopes.len()];
    let mut begun_before = Vec::with_capacity(points.len());
    let mut fitting = Vec::with_capacity(points.len());
    let mut next = 0;
    for &point in &points {
        for starts_here in [false, true] {
            while let Some(&(time, add, index)) = events.get(next)
                && (time < point || (time == point && (starts_here || !add)))
            {
                let slot = &slots[index];
                let owned = slot.owner == candidate.owner;
                total.change(slot, owned, add);
                for &scope in &shared[index] {
                    scoped[scope].change(slot, owned, add);
                }
                next += 1;
            }
            let fits_here = fits(&total, &scoped);
            if starts_here {
                fitting.push(fits_here);
            } else {
                begun_before.push(fits_here);
            }
        }
    }
    let mut first_unfitting = vec![None; points.len() + 1];
    for index in (0..points.len()).rev() {
        first_unfitting[index] = if fitting[index] {
            first_unfitting[index + 1]
        } else {
            Some(points[index])
        };
    }
    let devices: Vec<&Slot> = slots
        .iter()
        .filter(|slot| {
            slot.devices
                .iter()
                .any(|device| candidate.devices.contains(device))
        })
        .collect();
    starts.into_iter().find(|&start| {
        if start == now && !open_now {
            return false;
        }
        let end = add_time(start, duration);
        let index = points.partition_point(|&point| point < start);
        let room = if end == Some(start) {
            begun_before[index]
        } else {
            first_unfitting[index].is_none_or(|bad| end.is_some_and(|end| bad >= end))
        };
        room && !devices.iter().any(|slot| {
            end.is_none_or(|end| slot.start < end) && slot.end.is_none_or(|end| end > start)
        })
    })
}

fn fifo_predecessors(graph: &Graph, queued: &[&Job]) -> BTreeMap<u64, (u64, String)> {
    let strict = |id: &u64| graph.nodes[id].config.get("strict_fifo") == Some(&Value::Bool(true));
    let mut earliest: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    for job in queued {
        let Some(queue) = job.queue_id else { continue };
        for id in graph.ancestors(queue).into_iter().filter(strict) {
            let key = (job.waiting_since(), job.id);
            let first = earliest.entry(id).or_insert(key);
            if key < *first {
                *first = key;
            }
        }
    }
    let mut predecessors = BTreeMap::new();
    for job in queued {
        let Some(queue) = job.queue_id else { continue };
        let found = graph
            .ancestors(queue)
            .into_iter()
            .filter(strict)
            .find_map(|id| {
                let (_, first) = earliest[&id];
                (first != job.id).then(|| (first, graph.path(id)))
            });
        if let Some(found) = found {
            predecessors.insert(job.id, found);
        }
    }
    predecessors
}

fn exceeds(need: Vector, pool: Vector) -> Option<String> {
    let over: Vec<String> = [
        ("cores_milli", need.cores_milli, pool.cores_milli),
        ("memory", need.memory, pool.memory),
        ("pids", need.pids, pool.pids),
    ]
    .into_iter()
    .filter(|(_, need, cap)| need > cap)
    .map(|(key, need, cap)| format!("{key} {need} > {cap}"))
    .collect();
    (!over.is_empty()).then(|| {
        format!(
            "{}: {}",
            message("the request exceeds the pool"),
            over.join(", ")
        )
    })
}

pub fn plan(
    graph: &Graph,
    ledger: &Ledger,
    jobs: &BTreeMap<u64, Job>,
    capacity: Vector,
    now: u64,
    gates: &BTreeMap<u64, Result<(), (String, bool)>>,
) -> Vec<Decision> {
    let mut slots: Vec<_> = jobs
        .values()
        .filter(|job| job.state.active())
        .map(|job| {
            let start = job.durability.admitted_ms.or(job.started_ms).unwrap_or(now);
            let end = duration(job).and_then(|duration| {
                let at = start.checked_add(duration)?;
                if at > now {
                    Some(at)
                } else if job.reservation.wall_limit_ms.is_some() {
                    None
                } else {
                    Some(crate::schedule::extended_end(start, duration, now))
                }
            });
            Slot {
                start,
                end,
                need: job.reservation.vector,
                devices: job.reservation.devices.clone(),
                ancestors: job
                    .queue_id
                    .map(|queue| graph.ancestors(queue))
                    .unwrap_or_default(),
                owner: job.owner,
            }
        })
        .collect();
    let queued: Vec<_> = jobs
        .values()
        .filter(|job| job.state == State::Queued)
        .collect();
    let predecessors = fifo_predecessors(graph, &queued);
    let mut decisions = Vec::new();
    let mut barriers = Vec::<(u64, Slot)>::new();
    let mut eligible = Vec::new();
    for job in queued {
        if job.queue_id.is_none() {
            decisions.push(Decision {
                id: job.id,
                start: None,
                reason: Some(message("a Job has no Queue")),
            });
            continue;
        }
        if let Some((id, path)) = predecessors.get(&job.id) {
            decisions.push(Decision {
                id: job.id,
                start: None,
                reason: Some(format!(
                    "{} {id}: {path}",
                    message("strict FIFO waits for Job")
                )),
            });
            continue;
        }
        if let Some(Err((reason, false))) = gates.get(&job.id) {
            decisions.push(Decision {
                id: job.id,
                start: None,
                reason: Some(reason.clone()),
            });
            continue;
        }
        eligible.push(job);
    }
    let ordered = match ledger.fair.order(graph, ledger, eligible.clone()) {
        Ok(ordered) => ordered,
        Err(reason) => {
            decisions.extend(eligible.into_iter().map(|job| Decision {
                id: job.id,
                start: None,
                reason: Some(reason.clone()),
            }));
            return decisions;
        }
    };
    for job in ordered {
        if let Some(reason) = exceeds(job.reservation.vector, capacity) {
            decisions.push(Decision {
                id: job.id,
                start: None,
                reason: Some(reason),
            });
            continue;
        }
        let queue = job.queue_id.unwrap_or_default();
        let length = duration(job);
        let immediate = Slot {
            start: now,
            end: add_time(now, length),
            need: job.reservation.vector,
            devices: job.reservation.devices.clone(),
            ancestors: graph.ancestors(queue),
            owner: job.owner,
        };
        let protect = super::ordered(graph, job) || job.policy.legacy();
        let no_backfill = !backfill(graph, queue, job.policy.legacy());
        if let Some(id) = barriers
            .iter()
            .find(|(_, earlier)| competes(graph, earlier, &immediate))
            .map(|(id, _)| *id)
        {
            if protect {
                barriers.push((job.id, immediate));
            }
            decisions.push(Decision {
                id: job.id,
                start: None,
                reason: Some(format!("{} {id}", message("protected opportunity for Job"))),
            });
            continue;
        }
        let open_now = gates.get(&job.id).is_none_or(Result::is_ok);
        let at = earliest(graph, capacity, &slots, &immediate, length, now, open_now);
        let reason = if at == Some(now) {
            None
        } else {
            Some(
                gates
                    .get(&job.id)
                    .and_then(|gate| gate.as_ref().err())
                    .map_or_else(
                        || message("waiting for resources or an unknown running-job end"),
                        |(reason, _)| reason.clone(),
                    ),
            )
        };
        if protect || at == Some(now) {
            let mut protected = immediate.clone();
            if let Some(start) = at {
                protected.start = start;
                protected.end = add_time(start, length);
            } else {
                protected.end = None;
            }
            slots.push(protected);
        }
        if protect && at != Some(now) && no_backfill {
            barriers.push((job.id, immediate));
        }
        decisions.push(Decision {
            id: job.id,
            start: at,
            reason,
        });
    }
    decisions
}

#[cfg(test)]
mod tests;
