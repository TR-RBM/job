use super::*;
use crate::admission::tests::{job, ledger};
use crate::objects::{DEFAULT_QUEUE, Kind, ROOT};

fn previous_room(capacity: Vector, active: &[&Slot], need: Vector) -> bool {
    let used = active.iter().fold(
        [
            need.cores_milli as u128,
            need.memory as u128,
            need.pids as u128,
        ],
        |mut sum, slot| {
            sum[0] = sum[0].saturating_add(slot.need.cores_milli as u128);
            sum[1] = sum[1].saturating_add(slot.need.memory as u128);
            sum[2] = sum[2].saturating_add(slot.need.pids as u128);
            sum
        },
    );
    used[0] <= capacity.cores_milli as u128
        && used[1] <= capacity.memory as u128
        && used[2] <= capacity.pids as u128
}

fn previous_fits(graph: &Graph, capacity: Vector, slots: &[Slot], candidate: &Slot) -> bool {
    let overlaps = |slot: &&Slot| {
        candidate.end.is_none_or(|end| slot.start < end)
            && slot.end.is_none_or(|end| end > candidate.start)
    };
    let relevant: Vec<_> = slots.iter().filter(overlaps).collect();
    if relevant.iter().any(|slot| {
        slot.devices
            .iter()
            .any(|device| candidate.devices.contains(device))
    }) {
        return false;
    }
    let mut points = vec![candidate.start];
    points.extend(
        relevant
            .iter()
            .map(|slot| slot.start)
            .filter(|&time| time > candidate.start),
    );
    for time in points {
        let active: Vec<_> = relevant
            .iter()
            .copied()
            .filter(|slot| slot.start <= time && slot.end.is_none_or(|end| end > time))
            .collect();
        if !previous_room(capacity, &active, candidate.need) {
            return false;
        }
        for id in &candidate.ancestors {
            let config = &graph.nodes[id].config;
            let scoped: Vec<_> = active
                .iter()
                .copied()
                .filter(|slot| slot.ancestors.contains(id))
                .collect();
            if config
                .get("max_running")
                .and_then(|v| v.as_u64())
                .is_some_and(|cap| scoped.len() as u64 >= cap)
            {
                return false;
            }
            if config
                .get("max_running_per_user")
                .and_then(|v| v.as_u64())
                .is_some_and(|cap| {
                    scoped
                        .iter()
                        .filter(|slot| slot.owner == candidate.owner)
                        .count() as u64
                        >= cap
                })
            {
                return false;
            }
            let cap = Vector {
                cores_milli: config
                    .get("cores_milli")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(u64::MAX),
                memory: config
                    .get("memory")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(u64::MAX),
                pids: u64::MAX,
            };
            if !previous_room(cap, &scoped, candidate.need) {
                return false;
            }
        }
    }
    true
}

fn previous_earliest(
    graph: &Graph,
    capacity: Vector,
    slots: &[Slot],
    candidate: &Slot,
    duration: Option<u64>,
    now: u64,
    open_now: bool,
) -> Option<u64> {
    let at = |start| Slot {
        start,
        end: add_time(start, duration),
        ..candidate.clone()
    };
    let mut times: Vec<_> = slots
        .iter()
        .filter_map(|slot| slot.end)
        .filter(|&at| at > now)
        .collect();
    times.push(now);
    times.sort_unstable();
    times.dedup();
    times.into_iter().find(|&start| {
        previous_fits(graph, capacity, slots, &at(start)) && (start != now || open_now)
    })
}

fn checked_earliest(
    graph: &Graph,
    capacity: Vector,
    slots: &[Slot],
    candidate: &Slot,
    duration: Option<u64>,
    now: u64,
    open_now: bool,
) -> Option<u64> {
    let found = earliest(graph, capacity, slots, candidate, duration, now, open_now);
    let previous = previous_earliest(graph, capacity, slots, candidate, duration, now, open_now);
    assert_eq!(found, previous);
    found
}

fn cores(cores_milli: u64) -> Vector {
    Vector {
        cores_milli,
        memory: 0,
        pids: 0,
    }
}

fn slot(graph: &Graph, start: u64, end: Option<u64>, cores_milli: u64) -> Slot {
    Slot {
        start,
        end,
        need: cores(cores_milli),
        devices: Vec::new(),
        ancestors: graph.ancestors(DEFAULT_QUEUE),
        owner: None,
    }
}

struct Seeded(u64);

impl Seeded {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % bound
    }
}

fn seeded_slot(random: &mut Seeded, queues: &[u64], graph: &Graph) -> Slot {
    let start = random.below(100);
    let end = match random.below(10) {
        0 => None,
        1 => Some(start),
        2 => Some(start.saturating_sub(1)),
        _ => Some(start + random.below(50) + 1),
    };
    let devices = match random.below(8) {
        0 => vec!["gpu0".to_owned()],
        1 => vec!["gpu1".to_owned()],
        _ => Vec::new(),
    };
    Slot {
        start,
        end,
        need: Vector {
            cores_milli: random.below(3) * 1000,
            memory: random.below(3) * 512,
            pids: random.below(3),
        },
        devices,
        ancestors: graph.ancestors(queues[random.below(queues.len() as u64) as usize]),
        owner: [None, Some(1), Some(2)][random.below(3) as usize],
    }
}

fn seeded_case(seed: u64) -> (Graph, Vector, Vec<Slot>, Slot, Option<u64>, u64, bool) {
    let mut random = Seeded(seed);
    let mut graph = Graph::fresh();
    let mut queues = vec![DEFAULT_QUEUE];
    for index in 0..random.below(3) {
        let mut config = BTreeMap::new();
        let mut set = |key: &str, value: u64| {
            config.insert(key.to_owned(), Value::from(value));
        };
        if random.below(2) == 0 {
            set("max_running", random.below(3) + 1);
        }
        if random.below(2) == 0 {
            set("max_running_per_user", random.below(2) + 1);
        }
        if random.below(2) == 0 {
            set("cores_milli", (random.below(3) + 1) * 1000);
        }
        if random.below(2) == 0 {
            set("memory", (random.below(3) + 1) * 512);
        }
        graph
            .create(&format!("g{index}"), Kind::Group, config)
            .unwrap();
        queues.push(
            graph
                .create(&format!("g{index}/q"), Kind::Queue, BTreeMap::new())
                .unwrap(),
        );
    }
    let slots: Vec<Slot> = (0..random.below(12))
        .map(|_| seeded_slot(&mut random, &queues, &graph))
        .collect();
    let candidate = seeded_slot(&mut random, &queues, &graph);
    let duration = match random.below(8) {
        0 => None,
        1 => Some(u64::MAX - random.below(10)),
        _ => Some(random.below(60)),
    };
    let capacity = Vector {
        cores_milli: (random.below(4) + 1) * 1000,
        memory: (random.below(4) + 1) * 512,
        pids: random.below(5) + 1,
    };
    let now = random.below(60);
    let open_now = random.below(4) != 0;
    (graph, capacity, slots, candidate, duration, now, open_now)
}

#[test]
fn the_earliest_start_is_the_previous_search_on_seeded_slot_sets() {
    for seed in 0..3000 {
        let (graph, capacity, slots, candidate, duration, now, open_now) = seeded_case(seed);
        checked_earliest(
            &graph, capacity, &slots, &candidate, duration, now, open_now,
        );
    }
}

#[test]
fn a_slot_ending_where_the_window_starts_leaves_it_free() {
    let graph = Graph::fresh();
    let slots = [
        slot(&graph, 0, Some(10), 4000),
        slot(&graph, 15, Some(20), 4000),
    ];
    let candidate = slot(&graph, 0, None, 4000);
    let found = checked_earliest(&graph, cores(4000), &slots, &candidate, Some(5), 0, true);
    assert_eq!(found, Some(10));
}

#[test]
fn only_now_and_slot_ends_are_tried_as_starts() {
    let graph = Graph::fresh();
    let slots = [slot(&graph, 3, Some(9), 1000)];
    let candidate = slot(&graph, 0, None, 1000);
    let found = checked_earliest(&graph, cores(4000), &slots, &candidate, Some(1), 0, false);
    assert_eq!(found, Some(9));
}

#[test]
fn a_closed_gate_counts_only_now() {
    let graph = Graph::fresh();
    let slots = [slot(&graph, 0, Some(5), 1000)];
    let candidate = slot(&graph, 0, None, 1000);
    let open = checked_earliest(&graph, cores(4000), &slots, &candidate, Some(1), 0, true);
    let closed = checked_earliest(&graph, cores(4000), &slots, &candidate, Some(1), 0, false);
    assert_eq!((open, closed), (Some(0), Some(5)));
}

#[test]
fn a_window_without_end_meets_every_later_reservation() {
    let graph = Graph::fresh();
    let slots = [slot(&graph, 1000, Some(1010), 4000)];
    let candidate = slot(&graph, 0, None, 1000);
    let bounded = checked_earliest(&graph, cores(4000), &slots, &candidate, Some(5), 0, true);
    let unbounded = checked_earliest(&graph, cores(4000), &slots, &candidate, None, 0, true);
    let overflowing = checked_earliest(
        &graph,
        cores(4000),
        &slots,
        &candidate,
        Some(u64::MAX),
        1,
        true,
    );
    assert_eq!(
        (bounded, unbounded, overflowing),
        (Some(0), Some(1010), Some(1010))
    );
}

#[test]
fn a_device_conflicts_by_overlap_even_in_a_slot_that_is_never_active() {
    let graph = Graph::fresh();
    let mut held = slot(&graph, 3, Some(3), 0);
    held.devices = vec!["gpu0".to_owned()];
    let mut candidate = slot(&graph, 0, None, 1000);
    candidate.devices = vec!["gpu0".to_owned()];
    let found = checked_earliest(&graph, cores(4000), &[held], &candidate, Some(5), 0, true);
    assert_eq!(found, Some(3));
}

#[test]
fn a_per_user_limit_counts_only_the_candidates_owner() {
    let mut graph = Graph::fresh();
    graph
        .nodes
        .get_mut(&DEFAULT_QUEUE)
        .unwrap()
        .config
        .insert("max_running_per_user".into(), Value::from(1));
    let mut running = slot(&graph, 0, Some(10), 1000);
    running.owner = Some(1);
    let mut other = slot(&graph, 0, None, 1000);
    other.owner = Some(2);
    let mut same = other.clone();
    same.owner = Some(1);
    let slots = [running];
    let for_other = checked_earliest(&graph, cores(4000), &slots, &other, Some(5), 0, true);
    let for_same = checked_earliest(&graph, cores(4000), &slots, &same, Some(5), 0, true);
    assert_eq!((for_other, for_same), (Some(0), Some(10)));
}

#[test]
fn a_reservation_outside_the_window_does_not_count() {
    let graph = Graph::fresh();
    let slots = [slot(&graph, 20, Some(30), 4000)];
    let candidate = slot(&graph, 0, None, 4000);
    let found = checked_earliest(&graph, cores(4000), &slots, &candidate, Some(20), 0, true);
    assert_eq!(found, Some(0));
}

#[test]
fn a_window_of_no_length_counts_only_slots_begun_before_its_start() {
    let graph = Graph::fresh();
    let slots = [
        slot(&graph, 0, Some(10), 4000),
        slot(&graph, 10, Some(20), 4000),
    ];
    let candidate = slot(&graph, 0, None, 1000);
    let found = checked_earliest(&graph, cores(4000), &slots, &candidate, Some(0), 5, true);
    assert_eq!(found, Some(10));
}

#[test]
fn fifo_predecessors_are_the_previous_scan_on_seeded_backlogs() {
    for seed in 0..300 {
        let mut random = Seeded(seed);
        let mut graph = Graph::fresh();
        let mut queues = vec![DEFAULT_QUEUE];
        for index in 0..random.below(3) + 1 {
            let config =
                BTreeMap::from([("strict_fifo".to_owned(), Value::Bool(random.below(2) == 0))]);
            graph
                .create(&format!("g{index}"), Kind::Group, config)
                .unwrap();
            queues.push(
                graph
                    .create(&format!("g{index}/q"), Kind::Queue, BTreeMap::new())
                    .unwrap(),
            );
        }
        if random.below(2) == 0 {
            graph
                .nodes
                .get_mut(&ROOT)
                .unwrap()
                .config
                .insert("strict_fifo".into(), Value::Bool(true));
        }
        let mut jobs = BTreeMap::new();
        for id in 1..=random.below(20) + 1 {
            let mut queued = job(id, None, 1000);
            queued.queue_id = Some(queues[random.below(queues.len() as u64) as usize]);
            queued.released_ms = Some(random.below(10));
            if random.below(5) == 0 {
                queued.state = State::Running;
            }
            jobs.insert(id, queued);
        }
        let queued: Vec<&Job> = jobs.values().filter(|j| j.state == State::Queued).collect();
        let found = fifo_predecessors(&graph, &queued);
        for job in &queued {
            assert_eq!(
                found.get(&job.id).cloned(),
                crate::admission::fifo_predecessor(&graph, &jobs, job)
            );
        }
    }
}

fn pool() -> Vector {
    Vector {
        cores_milli: 4000,
        memory: u64::MAX,
        pids: u64::MAX,
    }
}

#[test]
fn a_job_larger_than_the_pool_holds_no_reservation() {
    let graph = Graph::fresh();
    let mut huge = job(1, None, 8000);
    huge.policy = crate::config::Profile::Legacy;
    huge.reservation.predicted_ms = Some(1000);
    let mut small = job(2, None, 1000);
    small.policy = crate::config::Profile::Legacy;
    small.reservation.predicted_ms = Some(1000);
    let jobs = BTreeMap::from([(1, huge), (2, small)]);
    let plan = plan(&graph, &ledger(), &jobs, pool(), 10, &BTreeMap::new());
    assert_eq!(plan[0].start, None);
    assert_eq!(
        plan[0].reason,
        Some(format!(
            "{}: cores_milli 8000 > 4000",
            message("the request exceeds the pool")
        ))
    );
    assert_eq!(plan[1].start, Some(10));
}

#[test]
fn a_running_job_without_a_queue_still_takes_its_room() {
    let graph = Graph::fresh();
    let mut running = job(1, None, 4000);
    running.state = State::Running;
    running.started_ms = Some(0);
    running.queue_id = None;
    let jobs = BTreeMap::from([(1, running), (2, job(2, None, 1000))]);
    let plan = plan(&graph, &ledger(), &jobs, pool(), 10, &BTreeMap::new());
    assert_eq!((plan.len(), plan[0].id, plan[0].start), (1, 2, None));
}
