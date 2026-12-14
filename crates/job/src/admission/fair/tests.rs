use super::*;
use crate::admission::tests::{job, ledger};
use serde_json::Value;

fn graph() -> (Graph, u64, u64) {
    let mut graph = Graph::fresh();
    graph
        .nodes
        .get_mut(&ROOT)
        .unwrap()
        .config
        .insert("fair_share".into(), Value::from("cpu-request-time"));
    let a = graph.create("a", Kind::Queue, BTreeMap::new()).unwrap();
    let b = graph.create("b", Kind::Queue, BTreeMap::new()).unwrap();
    (graph, a, b)
}

fn work(id: u64, queue: u64, rate: u64, active: bool) -> Job {
    let mut job = job(id, None, rate);
    job.queue_id = Some(queue);
    if active {
        job.state = State::Running;
    }
    job
}

#[test]
fn exact_accounting_is_independent_of_checkpoint_frequency() {
    let mut once = Branch::new(3);
    let mut often = once.clone();
    once.charge(10000).unwrap();
    for _ in 0..10000 {
        often.charge(1).unwrap();
    }
    assert_eq!(once, often);
    assert_eq!(once.service.0, 3333);
    assert_eq!(once.remainder, 1);
}

#[test]
fn unequal_cpu_requests_receive_equal_normalized_service_not_equal_start_counts() {
    let (graph, a, b) = graph();
    let mut accounting = Accounting::default();
    let mut jobs = BTreeMap::from([(1, work(1, a, 4000, true)), (2, work(2, b, 1000, true))]);
    accounting.advance(&graph, &jobs, 0).unwrap();
    accounting.advance(&graph, &jobs, 100).unwrap();
    jobs.get_mut(&1).unwrap().state = State::Queued;
    jobs.get_mut(&2).unwrap().state = State::Queued;
    accounting.advance(&graph, &jobs, 0).unwrap();
    let ordered = checked_order(&accounting, &graph, &ledger(), jobs.values().collect());
    assert_eq!(ordered[0].id, 2);
    let scope = &accounting.scopes[&scope_key(ROOT, Resource::CpuRequestTime)];
    assert_eq!(scope.branches[&a].service.0, 400000);
    assert_eq!(scope.branches[&b].service.0, 100000);
}

#[test]
fn weights_divide_service_and_memory_accounting_uses_bytes() {
    let (mut graph, a, b) = graph();
    graph
        .nodes
        .get_mut(&ROOT)
        .unwrap()
        .config
        .insert("fair_share".into(), Value::from("memory-request-time"));
    graph
        .nodes
        .get_mut(&a)
        .unwrap()
        .config
        .insert("share_weight".into(), Value::from(2));
    let mut jobs = BTreeMap::from([(1, work(1, a, 0, true)), (2, work(2, b, 0, true))]);
    jobs.get_mut(&1).unwrap().reservation.vector.memory = 2000;
    jobs.get_mut(&2).unwrap().reservation.vector.memory = 1000;
    let mut accounting = Accounting::default();
    accounting.advance(&graph, &jobs, 0).unwrap();
    accounting.advance(&graph, &jobs, 100).unwrap();
    let scope = &accounting.scopes[&scope_key(ROOT, Resource::MemoryRequestTime)];
    assert_eq!(scope.branches[&a].service.0, scope.branches[&b].service.0);
    assert!(validate_job(&graph, &jobs[&1]).is_ok());
    jobs.get_mut(&1).unwrap().reservation.vector.memory = 0;
    assert!(validate_job(&graph, &jobs[&1]).is_err());
}

#[test]
fn a_batch_of_simultaneous_starts_does_not_all_go_to_one_queue() {
    let (graph, a, b) = graph();
    let jobs: Vec<_> = (1..=6)
        .map(|id| work(id, if id <= 3 { a } else { b }, 1000, false))
        .collect();
    let ordered = checked_order(
        &Accounting::default(),
        &graph,
        &ledger(),
        jobs.iter().collect(),
    );
    assert_eq!(
        ordered
            .iter()
            .map(|j| j.queue_id.unwrap())
            .collect::<Vec<_>>(),
        [a, b, a, b, a, b]
    );
}

#[test]
fn active_reservations_influence_new_starts_before_a_tick_elapses() {
    let (graph, a, b) = graph();
    let jobs = BTreeMap::from([
        (1, work(1, a, 1000, true)),
        (2, work(2, a, 1000, false)),
        (3, work(3, b, 1000, false)),
    ]);
    let mut accounting = Accounting::default();
    accounting.advance(&graph, &jobs, 0).unwrap();
    let ordered = checked_order(&accounting, &graph, &ledger(), vec![&jobs[&2], &jobs[&3]]);
    assert_eq!(ordered[0].id, 3);
}

#[test]
fn new_and_rejoining_queues_join_at_the_watermark_without_erasing_debt() {
    let (mut graph, a, b) = graph();
    let jobs = BTreeMap::from([(1, work(1, a, 1000, true))]);
    let mut accounting = Accounting::default();
    accounting.advance(&graph, &jobs, 0).unwrap();
    accounting.advance(&graph, &jobs, 100).unwrap();
    let fresh = graph.create("fresh", Kind::Queue, BTreeMap::new()).unwrap();
    let mut queued = jobs;
    queued.insert(2, work(2, b, 1000, false));
    queued.insert(3, work(3, fresh, 1000, false));
    accounting.advance(&graph, &queued, 0).unwrap();
    let scope = &accounting.scopes[&scope_key(ROOT, Resource::CpuRequestTime)];
    assert_eq!(scope.branches[&b].service.0, 100000);
    assert_eq!(scope.branches[&fresh].service.0, 100000);
    queued.remove(&2);
    accounting.advance(&graph, &queued, 0).unwrap();
    accounting.advance(&graph, &queued, 100).unwrap();
    queued.insert(2, work(2, b, 1000, false));
    accounting.advance(&graph, &queued, 0).unwrap();
    assert!(
        accounting.scopes[&scope_key(ROOT, Resource::CpuRequestTime)].branches[&b]
            .service
            .0
            >= 100000
    );
}

#[test]
fn child_queue_proliferation_does_not_multiply_the_groups_outer_share() {
    let mut graph = Graph::fresh();
    graph
        .nodes
        .get_mut(&ROOT)
        .unwrap()
        .config
        .insert("fair_share".into(), Value::from("cpu-request-time"));
    let group = graph
        .create(
            "team",
            Kind::Group,
            BTreeMap::from([("fair_share".into(), Value::from("cpu-request-time"))]),
        )
        .unwrap();
    let peer = graph.create("peer", Kind::Queue, BTreeMap::new()).unwrap();
    let mut jobs = BTreeMap::new();
    for id in 1..=10 {
        let queue = graph
            .create(&format!("team/q{id}"), Kind::Queue, BTreeMap::new())
            .unwrap();
        jobs.insert(id, work(id, queue, 1000, true));
    }
    jobs.insert(11, work(11, peer, 10000, true));
    let mut accounting = Accounting::default();
    accounting.advance(&graph, &jobs, 0).unwrap();
    accounting.advance(&graph, &jobs, 100).unwrap();
    let outer = &accounting.scopes[&scope_key(ROOT, Resource::CpuRequestTime)];
    assert_eq!(
        outer.branches[&group].service.0,
        outer.branches[&peer].service.0
    );
    assert_eq!(outer.branches[&group].service.0, 1000000);
}

#[test]
fn reweighting_retains_prior_normalized_service_and_changes_only_future_rates() {
    let (mut graph, a, _) = graph();
    let jobs = BTreeMap::from([(1, work(1, a, 1000, true))]);
    let mut accounting = Accounting::default();
    accounting.advance(&graph, &jobs, 0).unwrap();
    accounting.advance(&graph, &jobs, 100).unwrap();
    graph
        .nodes
        .get_mut(&a)
        .unwrap()
        .config
        .insert("share_weight".into(), Value::from(2));
    accounting.advance(&graph, &jobs, 0).unwrap();
    accounting.advance(&graph, &jobs, 100).unwrap();
    assert_eq!(
        accounting.scopes[&scope_key(ROOT, Resource::CpuRequestTime)].branches[&a]
            .service
            .0,
        150000
    );
}

#[test]
fn retained_reservations_are_charged_while_suspended_but_paused_waiters_are_not() {
    let (mut graph, a, b) = graph();
    let mut jobs = BTreeMap::from([(1, work(1, a, 1000, true)), (2, work(2, b, 1000, false))]);
    jobs.get_mut(&1).unwrap().state = State::Suspended;
    graph.nodes.get_mut(&b).unwrap().paused = true;
    let mut accounting = Accounting::default();
    accounting.advance(&graph, &jobs, 0).unwrap();
    accounting.advance(&graph, &jobs, 100).unwrap();
    let scope = &accounting.scopes[&scope_key(ROOT, Resource::CpuRequestTime)];
    assert_eq!(scope.branches[&a].service.0, 100000);
    assert_eq!(scope.branches[&b].service.0, 0);
    assert!(!scope.branches[&b].competing);
}

#[test]
fn accounting_rejects_overflow_instead_of_wrapping_service() {
    let mut branch = Branch::new(1);
    branch.service = Counter(u128::MAX);
    assert!(branch.charge(1).is_err());
    assert_eq!(
        serde_json::from_str::<Counter>(&serde_json::to_string(&Counter(u128::MAX)).unwrap())
            .unwrap(),
        Counter(u128::MAX)
    );
}

fn reference_ranked_branch(
    accounting: &Accounting,
    graph: &Graph,
    scope: u64,
    child: u64,
    provisional: &BTreeMap<(u64, u64), u128>,
    reset: bool,
) -> Result<Branch, String> {
    let resource = mode(graph, scope).unwrap();
    let stored = accounting.scopes.get(&scope_key(scope, resource));
    let mut branch = stored
        .and_then(|s| s.branches.get(&child))
        .cloned()
        .unwrap_or_else(|| Branch::new(weight(graph, child)));
    let watermark = stored.map_or(0, |s| s.watermark.0);
    if !branch.competing {
        if reset && branch.service.0 < watermark {
            branch.remainder = 0;
        }
        branch.service.0 = branch.service.0.max(watermark);
    }
    let projected = branch
        .rate
        .0
        .checked_mul(crate::daemon::TICK.as_millis())
        .ok_or_else(overflow)?;
    branch.charge(
        projected
            .checked_add(provisional.get(&(scope, child)).copied().unwrap_or(0))
            .ok_or_else(overflow)?,
    )?;
    Ok(branch)
}

#[allow(clippy::too_many_arguments)]
fn reference_choose<'a>(
    accounting: &Accounting,
    graph: &Graph,
    ledger: &Ledger,
    pending: &[&'a Job],
    node: u64,
    provisional: &BTreeMap<(u64, u64), u128>,
    reset: bool,
) -> Result<Option<&'a Job>, String> {
    let priority = |job: &Job| {
        (
            std::cmp::Reverse(ledger.score(graph, job)),
            job.spec.declared.deadline_ms.unwrap_or(u64::MAX),
            job.waiting_since(),
            job.id,
        )
    };
    if graph.nodes[&node].kind == Kind::Queue {
        return Ok(pending
            .iter()
            .copied()
            .filter(|j| j.queue_id == Some(node))
            .min_by_key(|j| priority(j)));
    }
    let fair = mode(graph, node).is_some();
    let mut best: Option<(u64, &'a Job)> = None;
    for child in graph.nodes.values().filter(|n| n.parent == Some(node)) {
        let Some(job) = reference_choose(
            accounting,
            graph,
            ledger,
            pending,
            child.id,
            provisional,
            reset,
        )?
        else {
            continue;
        };
        let replace = match best {
            None => true,
            Some((other_id, other)) => {
                let order = if fair {
                    reference_ranked_branch(accounting, graph, node, child.id, provisional, reset)?
                        .compare(&reference_ranked_branch(
                            accounting,
                            graph,
                            node,
                            other_id,
                            provisional,
                            reset,
                        )?)
                } else {
                    Ordering::Equal
                };
                order
                    .then_with(|| priority(job).cmp(&priority(other)))
                    .is_lt()
            }
        };
        if replace {
            best = Some((child.id, job));
        }
    }
    Ok(best.map(|(_, job)| job))
}

fn reference_order<'a>(
    accounting: &Accounting,
    graph: &Graph,
    ledger: &Ledger,
    mut pending: Vec<&'a Job>,
    reset: bool,
) -> Result<Vec<&'a Job>, String> {
    if !pending
        .iter()
        .any(|job| !scopes(graph, job.queue_id.unwrap()).is_empty())
    {
        pending.sort_by_key(|job| {
            (
                std::cmp::Reverse(ledger.score(graph, job)),
                job.spec.declared.deadline_ms.unwrap_or(u64::MAX),
                job.waiting_since(),
                job.id,
            )
        });
        return Ok(pending);
    }
    let mut provisional = BTreeMap::<(u64, u64), u128>::new();
    let mut ordered = Vec::new();
    while !pending.is_empty() {
        let job = reference_choose(
            accounting,
            graph,
            ledger,
            &pending,
            ROOT,
            &provisional,
            reset,
        )?
        .ok_or_else(|| message("invalid fair-share accounting"))?;
        for (scope, child, resource) in scopes(graph, job.queue_id.unwrap()) {
            let charge = (resource.rate(job) as u128)
                .checked_mul(crate::daemon::TICK.as_millis())
                .ok_or_else(overflow)?;
            let value = provisional.entry((scope, child)).or_default();
            *value = value.checked_add(charge).ok_or_else(overflow)?;
        }
        pending.retain(|j| j.id != job.id);
        ordered.push(job);
    }
    Ok(ordered)
}

fn ids(jobs: &[&Job]) -> Vec<u64> {
    jobs.iter().map(|job| job.id).collect()
}

fn checked_order<'a>(
    accounting: &Accounting,
    graph: &Graph,
    ledger: &Ledger,
    pending: Vec<&'a Job>,
) -> Vec<&'a Job> {
    let ordered = accounting.order(graph, ledger, pending.clone()).unwrap();
    let reference = reference_order(accounting, graph, ledger, pending, true).unwrap();
    assert_eq!(ids(&ordered), ids(&reference));
    ordered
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

fn seeded_backlog(seed: u64) -> (Graph, Accounting, BTreeMap<u64, Job>) {
    let mut random = Seeded(seed);
    let modes = ["off", "cpu-request-time", "memory-request-time"];
    let mut graph = Graph::fresh();
    graph.nodes.get_mut(&ROOT).unwrap().config.insert(
        "fair_share".into(),
        Value::from(modes[random.below(3) as usize]),
    );
    let mut groups = vec![String::new()];
    for index in 0..random.below(3) {
        let name = format!("g{index}");
        let config = BTreeMap::from([
            (
                "fair_share".into(),
                Value::from(modes[random.below(3) as usize]),
            ),
            ("share_weight".into(), Value::from(random.below(5) + 1)),
        ]);
        graph.create(&name, Kind::Group, config).unwrap();
        groups.push(format!("{name}/"));
    }
    let mut queues = vec![crate::objects::DEFAULT_QUEUE];
    for index in 0..random.below(5) + 1 {
        let parent = &groups[random.below(groups.len() as u64) as usize];
        let config = BTreeMap::from([("share_weight".into(), Value::from(random.below(7) + 1))]);
        queues.push(
            graph
                .create(&format!("{parent}q{index}"), Kind::Queue, config)
                .unwrap(),
        );
    }
    let mut jobs = BTreeMap::new();
    for id in 1..=random.below(40) + 1 {
        let mut job = job(id, Some(random.below(5) as i32 - 2), random.below(4000) + 1);
        job.queue_id = Some(queues[random.below(queues.len() as u64) as usize]);
        job.reservation.vector.memory = random.below(1_000_000) + 1;
        if random.below(3) == 0 {
            job.spec.declared.deadline_ms = Some(random.below(1000));
        }
        jobs.insert(id, job);
    }
    let mut accounting = Accounting::default();
    for _ in 0..random.below(4) + 1 {
        for job in jobs.values_mut() {
            job.state = if random.below(3) == 0 {
                State::Running
            } else {
                State::Queued
            };
        }
        accounting.advance(&graph, &jobs, 0).unwrap();
        accounting
            .advance(&graph, &jobs, random.below(500))
            .unwrap();
    }
    for job in jobs.values_mut() {
        if random.below(2) == 0 {
            job.state = State::Queued;
        }
    }
    accounting.advance(&graph, &jobs, 0).unwrap();
    (graph, accounting, jobs)
}

fn seeded_rejoin(seed: u64) -> (Graph, Accounting, BTreeMap<u64, Job>) {
    let mut random = Seeded(seed);
    let (mut graph, a, b) = graph();
    graph
        .nodes
        .get_mut(&a)
        .unwrap()
        .config
        .insert("share_weight".into(), Value::from(random.below(6) + 2));
    let mut queues = vec![a, b];
    for index in 0..random.below(3) {
        queues.push(
            graph
                .create(&format!("c{index}"), Kind::Queue, BTreeMap::new())
                .unwrap(),
        );
    }
    let mut accounting = Accounting::default();
    let both = BTreeMap::from([
        (1, work(1, a, random.below(4000) + 1, true)),
        (2, work(2, b, random.below(4000) + 1, true)),
    ]);
    accounting.advance(&graph, &both, 0).unwrap();
    accounting
        .advance(&graph, &both, random.below(5) + 1)
        .unwrap();
    let running = BTreeMap::from([(2, work(2, b, 1000, true))]);
    accounting.advance(&graph, &running, 0).unwrap();
    accounting.advance(&graph, &running, 100).unwrap();
    let waiting = BTreeMap::from([(2, work(2, b, 1000, false))]);
    accounting.advance(&graph, &waiting, 0).unwrap();
    let mut jobs = BTreeMap::from([(1, work(1, a, 1000, false)), (2, work(2, b, 1000, false))]);
    for id in 3..random.below(6) + 3 {
        let mut job = work(
            id,
            queues[random.below(queues.len() as u64) as usize],
            1000,
            false,
        );
        job.spec.declared.priority = Some(random.below(3) as i32 - 1);
        jobs.insert(id, job);
    }
    (graph, accounting, jobs)
}

#[test]
fn order_is_the_previous_order_on_seeded_backlogs() {
    for seed in 0..400 {
        let (graph, accounting, jobs) = seeded_backlog(seed);
        let pending = jobs.values().filter(|j| j.state == State::Queued).collect();
        checked_order(&accounting, &graph, &ledger(), pending);
    }
    let mut rejoins_ranked_differently = 0;
    for seed in 0..200 {
        let (graph, accounting, jobs) = seeded_rejoin(seed);
        let pending: Vec<&Job> = jobs.values().collect();
        let ordered = checked_order(&accounting, &graph, &ledger(), pending.clone());
        let before = reference_order(&accounting, &graph, &ledger(), pending, false).unwrap();
        if ids(&ordered) != ids(&before) {
            rejoins_ranked_differently += 1;
        }
    }
    assert!(rejoins_ranked_differently > 0);
}

#[test]
fn an_idle_branch_below_the_watermark_ranks_at_it_without_its_old_remainder() {
    let (mut graph, a, b) = graph();
    graph
        .nodes
        .get_mut(&a)
        .unwrap()
        .config
        .insert("share_weight".into(), Value::from(3));
    let mut accounting = Accounting::default();
    let mut jobs = BTreeMap::from([(1, work(1, a, 1000, true)), (2, work(2, b, 1000, true))]);
    accounting.advance(&graph, &jobs, 0).unwrap();
    accounting.advance(&graph, &jobs, 1).unwrap();
    let running = BTreeMap::from([(2, work(2, b, 1000, true))]);
    accounting.advance(&graph, &running, 0).unwrap();
    accounting.advance(&graph, &running, 100).unwrap();
    let waiting = BTreeMap::from([(2, work(2, b, 1000, false))]);
    accounting.advance(&graph, &waiting, 0).unwrap();
    let scope = &accounting.scopes[&scope_key(ROOT, Resource::CpuRequestTime)];
    assert_eq!(
        (scope.branches[&a].service.0, scope.branches[&a].remainder),
        (333, 1)
    );
    assert_eq!(scope.watermark.0, scope.branches[&b].service.0);
    jobs.get_mut(&1).unwrap().state = State::Queued;
    jobs.get_mut(&2).unwrap().state = State::Queued;
    let pending: Vec<&Job> = jobs.values().collect();
    let before = reference_order(&accounting, &graph, &ledger(), pending.clone(), false).unwrap();
    assert_eq!(ids(&before), [2, 1]);
    assert_eq!(
        ids(&checked_order(&accounting, &graph, &ledger(), pending)),
        [1, 2]
    );
}

#[test]
fn a_branch_of_a_removed_child_leaves_the_ledger() {
    let (mut graph, a, b) = graph();
    let mut jobs = BTreeMap::from([(1, work(1, a, 1000, true)), (2, work(2, b, 1000, true))]);
    let mut accounting = Accounting::default();
    accounting.advance(&graph, &jobs, 0).unwrap();
    accounting.advance(&graph, &jobs, 100).unwrap();
    jobs.remove(&1);
    graph.nodes.remove(&a);
    accounting.advance(&graph, &jobs, 0).unwrap();
    let scope = &accounting.scopes[&scope_key(ROOT, Resource::CpuRequestTime)];
    assert!(!scope.branches.contains_key(&a));
    assert_eq!(scope.branches[&b].service.0, 100000);
}

#[test]
fn a_waiter_under_a_paused_group_does_not_compete() {
    let mut graph = Graph::fresh();
    graph
        .nodes
        .get_mut(&ROOT)
        .unwrap()
        .config
        .insert("fair_share".into(), Value::from("cpu-request-time"));
    let group = graph.create("team", Kind::Group, BTreeMap::new()).unwrap();
    let queue = graph
        .create("team/q", Kind::Queue, BTreeMap::new())
        .unwrap();
    graph.nodes.get_mut(&group).unwrap().paused = true;
    let jobs = BTreeMap::from([(1, work(1, queue, 1000, false))]);
    let mut accounting = Accounting::default();
    accounting.advance(&graph, &jobs, 0).unwrap();
    let scope = &accounting.scopes[&scope_key(ROOT, Resource::CpuRequestTime)];
    assert!(!scope.branches[&group].competing);
}

#[test]
fn a_waiting_job_without_a_queue_is_refused_not_ordered() {
    let (graph, a, _) = graph();
    let placed = work(1, a, 1000, false);
    let mut unplaced = work(2, a, 1000, false);
    unplaced.queue_id = None;
    let refused = Accounting::default().order(&graph, &ledger(), vec![&placed, &unplaced]);
    assert_eq!(refused.err(), Some(message("a Job has no Queue")));
    assert_eq!(
        validate_job(&graph, &unplaced),
        Err(message("a Job has no Queue"))
    );
}
