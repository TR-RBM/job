use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::model::{Job, State};
use crate::objects::{Graph, Kind, ROOT};

use super::{Ledger, message};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Counter(pub u128);

impl Serialize for Counter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for Counter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let value: u128 = text.parse().map_err(serde::de::Error::custom)?;
        if value.to_string() != text {
            return Err(serde::de::Error::custom(message(
                "invalid fair-share accounting",
            )));
        }
        Ok(Self(value))
    }
}

fn overflow() -> String {
    message("fair-share accounting overflow; admission stopped")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Resource {
    CpuRequestTime,
    MemoryRequestTime,
}

impl Resource {
    pub fn name(self) -> &'static str {
        match self {
            Self::CpuRequestTime => "cpu-request-time",
            Self::MemoryRequestTime => "memory-request-time",
        }
    }

    fn rate(self, job: &Job) -> u64 {
        match self {
            Self::CpuRequestTime => job.reservation.vector.cores_milli,
            Self::MemoryRequestTime => job.reservation.vector.memory,
        }
    }
}

pub fn mode(graph: &Graph, id: u64) -> Option<Resource> {
    match graph.nodes.get(&id)?.config.get("fair_share")?.as_str()? {
        "cpu-request-time" => Some(Resource::CpuRequestTime),
        "memory-request-time" => Some(Resource::MemoryRequestTime),
        _ => None,
    }
}

pub fn scopes(graph: &Graph, queue: u64) -> Vec<(u64, u64, Resource)> {
    graph
        .ancestors(queue)
        .windows(2)
        .filter_map(|pair| mode(graph, pair[1]).map(|resource| (pair[1], pair[0], resource)))
        .collect()
}

fn no_queue() -> String {
    message("a Job has no Queue")
}

pub fn validate_job(graph: &Graph, job: &Job) -> Result<(), String> {
    let queue = job.queue_id.ok_or_else(no_queue)?;
    for (scope, _, resource) in scopes(graph, queue) {
        if resource.rate(job) == 0 {
            return Err(format!(
                "{}: {} ({})",
                message("fair share requires a positive resource request"),
                graph.path(scope),
                resource.name()
            ));
        }
    }
    Ok(())
}

fn scope_key(id: u64, resource: Resource) -> String {
    format!("{id}:{}", resource.name())
}

type Key = (std::cmp::Reverse<i128>, u64, u64, u64);
type Path = Vec<(u64, u64, Resource)>;

fn key(graph: &Graph, ledger: &Ledger, job: &Job) -> Key {
    (
        std::cmp::Reverse(ledger.score(graph, job)),
        job.spec.declared.deadline_ms.unwrap_or(u64::MAX),
        job.waiting_since(),
        job.id,
    )
}

fn weight(graph: &Graph, id: u64) -> u64 {
    graph.nodes[&id]
        .config
        .get("share_weight")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Branch {
    pub service: Counter,
    pub remainder: u64,
    pub weight: u64,
    pub competing: bool,
    pub rate: Counter,
}

impl Branch {
    fn new(weight: u64) -> Self {
        Self {
            service: Counter(0),
            remainder: 0,
            weight,
            competing: false,
            rate: Counter(0),
        }
    }

    fn charge(&mut self, raw: u128) -> Result<(), String> {
        let quotient = raw / self.weight as u128;
        let remainder = (raw % self.weight as u128) as u64 + self.remainder;
        self.service.0 = self
            .service
            .0
            .checked_add(quotient)
            .and_then(|v| v.checked_add((remainder / self.weight) as u128))
            .ok_or_else(overflow)?;
        self.remainder = remainder % self.weight;
        Ok(())
    }

    fn ceiling(&self) -> Result<u128, String> {
        self.service
            .0
            .checked_add(u128::from(self.remainder != 0))
            .ok_or_else(overflow)
    }

    fn compare(&self, other: &Self) -> Ordering {
        self.service
            .cmp(&other.service)
            .then_with(|| (self.remainder * other.weight).cmp(&(other.remainder * self.weight)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub object_id: u64,
    pub resource: Resource,
    pub watermark: Counter,
    pub branches: BTreeMap<u64, Branch>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Accounting {
    pub scopes: BTreeMap<String, Scope>,
}

impl Accounting {
    pub fn validate(&self) -> Result<(), String> {
        for (key, scope) in &self.scopes {
            if scope.object_id == 0
                || *key != scope_key(scope.object_id, scope.resource)
                || scope.branches.iter().any(|(id, b)| {
                    *id == 0 || !(1..=10000).contains(&b.weight) || b.remainder >= b.weight
                })
            {
                return Err(message("invalid fair-share accounting"));
            }
        }
        Ok(())
    }

    pub fn active(&self) -> bool {
        self.scopes
            .values()
            .any(|s| s.branches.values().any(|b| b.competing || b.rate.0 != 0))
    }

    pub fn advance(
        &mut self,
        graph: &Graph,
        jobs: &BTreeMap<u64, Job>,
        delta: u64,
    ) -> Result<(), String> {
        for scope in self.scopes.values_mut() {
            for branch in scope.branches.values_mut() {
                branch.charge(
                    branch
                        .rate
                        .0
                        .checked_mul(delta as u128)
                        .ok_or_else(overflow)?,
                )?;
            }
            let minimum = scope
                .branches
                .values()
                .filter(|b| b.competing)
                .map(Branch::ceiling)
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .min();
            if let Some(minimum) = minimum {
                scope.watermark.0 = scope.watermark.0.max(minimum);
            }
        }
        let mut participants: BTreeMap<String, BTreeMap<u64, u128>> = BTreeMap::new();
        let mut queues: BTreeMap<u64, (bool, Path)> = BTreeMap::new();
        for job in jobs.values() {
            let Some(queue) = job.queue_id else { continue };
            if !job.state.active() && job.state != State::Queued {
                continue;
            }
            let (paused, path) = queues
                .entry(queue)
                .or_insert_with(|| (super::paused(graph, queue), scopes(graph, queue)));
            let participates = job.state.active()
                || (!*paused
                    && super::bounds(graph, queue, job.spec.declared.priority.unwrap_or(0))
                        .is_ok()
                    && path.iter().all(|&(_, _, resource)| resource.rate(job) != 0));
            if !participates {
                continue;
            }
            for &(id, child, resource) in path.iter() {
                let rate = participants
                    .entry(scope_key(id, resource))
                    .or_default()
                    .entry(child)
                    .or_default();
                if job.state.active() {
                    *rate = rate
                        .checked_add(resource.rate(job) as u128)
                        .ok_or_else(overflow)?;
                }
            }
        }
        for node in graph.nodes.values() {
            if let Some(resource) = mode(graph, node.id) {
                self.scopes
                    .entry(scope_key(node.id, resource))
                    .or_insert_with(|| Scope {
                        object_id: node.id,
                        resource,
                        watermark: Counter(0),
                        branches: BTreeMap::new(),
                    });
            }
        }
        for (key, scope) in &mut self.scopes {
            let current = participants.get(key);
            if mode(graph, scope.object_id) == Some(scope.resource) {
                for node in graph
                    .nodes
                    .values()
                    .filter(|n| n.parent == Some(scope.object_id))
                {
                    scope
                        .branches
                        .entry(node.id)
                        .or_insert_with(|| Branch::new(weight(graph, node.id)));
                }
            }
            for (&id, branch) in &mut scope.branches {
                let rate = current.and_then(|p| p.get(&id));
                let competing = rate.is_some();
                if competing && !branch.competing && branch.service.0 < scope.watermark.0 {
                    branch.service = scope.watermark;
                    branch.remainder = 0;
                }
                if graph.nodes.contains_key(&id) {
                    let next_weight = weight(graph, id);
                    if next_weight != branch.weight {
                        branch.service.0 = branch.ceiling()?;
                        branch.remainder = 0;
                        branch.weight = next_weight;
                    }
                }
                branch.competing = competing;
                branch.rate = Counter(rate.copied().unwrap_or(0));
            }
            scope
                .branches
                .retain(|id, b| graph.nodes.contains_key(id) || b.competing || b.rate.0 != 0);
        }
        Ok(())
    }

    fn ranked_branch(
        &self,
        graph: &Graph,
        scope: u64,
        child: u64,
        provisional: &BTreeMap<(u64, u64), u128>,
    ) -> Result<Branch, String> {
        let resource = mode(graph, scope)
            .ok_or_else(|| message("a Group in the fair-share path has no fair-share mode"))?;
        let stored = self.scopes.get(&scope_key(scope, resource));
        let mut branch = stored
            .and_then(|s| s.branches.get(&child))
            .cloned()
            .unwrap_or_else(|| Branch::new(weight(graph, child)));
        let watermark = stored.map_or(0, |s| s.watermark.0);
        if !branch.competing && branch.service.0 < watermark {
            branch.service.0 = watermark;
            branch.remainder = 0;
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

    fn pick<'a>(
        &self,
        graph: &Graph,
        children: &BTreeMap<u64, Vec<u64>>,
        waiting: &BTreeMap<u64, Vec<(Key, &'a Job)>>,
        node: u64,
        provisional: &BTreeMap<(u64, u64), u128>,
    ) -> Result<Option<(Key, &'a Job)>, String> {
        if graph.nodes[&node].kind == Kind::Queue {
            return Ok(waiting.get(&node).and_then(|list| list.last()).copied());
        }
        let mut candidates = Vec::new();
        for &child in children.get(&node).map_or(&[][..], Vec::as_slice) {
            if let Some(candidate) = self.pick(graph, children, waiting, child, provisional)? {
                candidates.push((child, candidate));
            }
        }
        if candidates.len() < 2 || mode(graph, node).is_none() {
            return Ok(candidates
                .into_iter()
                .map(|(_, candidate)| candidate)
                .min_by_key(|(key, _)| *key));
        }
        let mut best: Option<(Branch, (Key, &'a Job))> = None;
        for (child, candidate) in candidates {
            let branch = self.ranked_branch(graph, node, child, provisional)?;
            let better = best.as_ref().is_none_or(|(other, chosen)| {
                branch
                    .compare(other)
                    .then_with(|| candidate.0.cmp(&chosen.0))
                    .is_lt()
            });
            if better {
                best = Some((branch, candidate));
            }
        }
        Ok(best.map(|(_, candidate)| candidate))
    }

    pub fn order<'a>(
        &self,
        graph: &Graph,
        ledger: &Ledger,
        pending: Vec<&'a Job>,
    ) -> Result<Vec<&'a Job>, String> {
        let mut paths: BTreeMap<u64, Path> = BTreeMap::new();
        let mut keyed = Vec::with_capacity(pending.len());
        for job in pending {
            let queue = job.queue_id.ok_or_else(no_queue)?;
            paths.entry(queue).or_insert_with(|| scopes(graph, queue));
            keyed.push((key(graph, ledger, job), job));
        }
        if paths.values().all(Vec::is_empty) {
            keyed.sort_by_key(|(key, _)| *key);
            return Ok(keyed.into_iter().map(|(_, job)| job).collect());
        }
        let total = keyed.len();
        let mut waiting: BTreeMap<u64, Vec<(Key, &'a Job)>> = BTreeMap::new();
        for (key, job) in keyed {
            if let Some(queue) = job.queue_id {
                waiting.entry(queue).or_default().push((key, job));
            }
        }
        for list in waiting.values_mut() {
            list.sort_by_key(|(key, _)| std::cmp::Reverse(*key));
        }
        let mut children: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for node in graph.nodes.values() {
            if let Some(parent) = node.parent {
                children.entry(parent).or_default().push(node.id);
            }
        }
        let mut provisional = BTreeMap::<(u64, u64), u128>::new();
        let mut ordered = Vec::with_capacity(total);
        while ordered.len() < total {
            let (_, job) = self
                .pick(graph, &children, &waiting, ROOT, &provisional)?
                .ok_or_else(|| message("invalid fair-share accounting"))?;
            let queue = job.queue_id.ok_or_else(no_queue)?;
            if let Some(list) = waiting.get_mut(&queue) {
                list.pop();
            }
            for &(scope, child, resource) in paths.get(&queue).map_or(&[][..], Vec::as_slice) {
                let charge = (resource.rate(job) as u128)
                    .checked_mul(crate::daemon::TICK.as_millis())
                    .ok_or_else(overflow)?;
                let value = provisional.entry((scope, child)).or_default();
                *value = value.checked_add(charge).ok_or_else(overflow)?;
            }
            ordered.push(job);
        }
        Ok(ordered)
    }

    pub fn explain(&self, graph: &Graph, queue: u64) -> Vec<Explanation> {
        scopes(graph, queue)
            .into_iter()
            .map(|(scope, child, resource)| {
                let stored = self.scopes.get(&scope_key(scope, resource));
                let branch = stored.and_then(|s| s.branches.get(&child));
                Explanation {
                    scope_id: scope,
                    scope_path: graph.path(scope),
                    child_id: child,
                    child_path: graph.path(child),
                    resource,
                    weight: branch.map_or_else(|| weight(graph, child), |b| b.weight),
                    service: branch.map_or(Counter(0), |b| b.service),
                    remainder: branch.map_or(0, |b| b.remainder),
                    watermark: stored.map_or(Counter(0), |s| s.watermark),
                    active_rate: branch.map_or(Counter(0), |b| b.rate),
                    lookahead_ms: crate::daemon::TICK.as_millis() as u64,
                }
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Explanation {
    pub scope_id: u64,
    pub scope_path: String,
    pub child_id: u64,
    pub child_path: String,
    pub resource: Resource,
    pub weight: u64,
    pub service: Counter,
    pub remainder: u64,
    pub watermark: Counter,
    pub active_rate: Counter,
    pub lookahead_ms: u64,
}

pub fn scope_changes(before: &Graph, after: &Graph) -> BTreeSet<u64> {
    before
        .nodes
        .keys()
        .chain(after.nodes.keys())
        .copied()
        .filter(|&id| mode(before, id) != mode(after, id))
        .collect()
}

#[cfg(test)]
mod tests;
