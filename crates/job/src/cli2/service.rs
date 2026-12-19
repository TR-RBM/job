use super::Daemon;
use crate::cli2::listing::{Listing, Query, SCAN_LIMIT, STATES, ended, state_name};
use crate::cli2::{Answer, Call, message};
use crate::model::{Job, QueueEntry, Response};

fn refused(text: String) -> Response {
    Response::Error { message: text }
}

impl Daemon {
    pub(super) fn extended(&mut self, call: Call, owner: Option<u32>) -> Response {
        match call {
            Call::List { query } => self.listed(&query, owner),
            Call::Rows => {
                let mut view = self.queue_view();
                if let Some(owner) = owner {
                    view.jobs.retain(|entry| entry.job.owner == Some(owner));
                }
                for entry in &mut view.jobs {
                    crate::cli2::listing::brief(&mut entry.job);
                }
                Response::Extended {
                    answer: Box::new(Answer::Rows { view }),
                }
            }
            Call::Move { id, queue } => self.moved(id, &queue),
            Call::Complete { query } => Response::Extended {
                answer: Box::new(Answer::Candidates {
                    candidates: crate::cli2::candidates::answer(
                        &query,
                        &crate::cli2::candidates::Sources {
                            jobs: &self.jobs,
                            store: &self.store,
                            objects: &self.objects,
                            presets: &self.config.presets,
                            network: &self.config.network,
                            devices: &self.devices,
                            tree: self.tree.as_ref(),
                            updates: &self.resource_updates,
                            services: &self.services,
                            integrations: &self.integrations,
                            viewer: owner,
                        },
                    ),
                }),
            },
            Call::Set { .. } => refused(crate::idset::message("a set of Job IDs is needed")),
            Call::Integration { call } => self.integration(call),
            Call::Mandate { call } => self.mandate(call),
            Call::History { call } => self.history_call(call),
            Call::Metrics => refused(crate::metrics::message(
                "the service gave an unexpected answer",
            )),
            Call::Settings { path, key } => match self.objects.resolve(&path) {
                Ok(id) => Response::Extended {
                    answer: Box::new(Answer::Settings {
                        explanation: crate::cli2::settings::explain(
                            &self.objects,
                            id,
                            key.as_deref(),
                            &|file| self.tree.as_ref().is_some_and(|tree| tree.supports(file)),
                        ),
                    }),
                },
                Err(_) => refused(
                    message("there is no Queue or Group `{word}`")
                        .replace("{word}", path.trim_start_matches('/')),
                ),
            },
        }
    }

    fn listed(&self, query: &Query, owner: Option<u32>) -> Response {
        if let Some(word) = &query.order {
            return refused(
                message("--order: `{word}` is not an order; write memory or cpu")
                    .replace("{word}", word),
            );
        }
        let limit = usize::try_from(query.limit.clamp(1, crate::cli2::listing::MAX_LIMIT))
            .unwrap_or(usize::MAX);
        let mut jobs: Vec<QueueEntry> = Vec::new();
        let carried_asked = query
            .labels
            .iter()
            .any(|(key, _)| key == crate::management::CARRIED_LABEL);
        let more = match self.walked(query, false, |entry| {
            if owner.is_some() && entry.job.owner != owner {
                return true;
            }
            if !carried_asked && crate::management::carried(&entry.job) {
                return true;
            }
            if jobs.len() == limit {
                return false;
            }
            jobs.push(entry);
            true
        }) {
            Ok(more) => more,
            Err(text) => return refused(text),
        };
        jobs.reverse();
        Response::Extended {
            answer: Box::new(Answer::Jobs {
                listing: Listing {
                    schema_version: 1,
                    jobs,
                    more,
                    order: None,
                    figures: None,
                    reading: None,
                },
            }),
        }
    }

    fn walked(
        &self,
        query: &Query,
        live_only: bool,
        mut take: impl FnMut(QueueEntry) -> bool,
    ) -> Result<bool, String> {
        if let Some(unknown) = query
            .states
            .iter()
            .find(|name| !STATES.contains(&name.as_str()))
        {
            return Err(format!("unknown Job state {unknown}"));
        }
        let queue = match &query.queue {
            Some(path) => match self.objects.resolve(path) {
                Ok(id) if self.objects.nodes[&id].kind == crate::objects::Kind::Queue => {
                    Some(self.objects.path(id))
                }
                _ => {
                    return Err(message("there is no Queue `{word}`")
                        .replace("{word}", path.trim_start_matches('/')));
                }
            },
            None => None,
        };
        let wanted = |job: &Job| {
            query.states.iter().any(|name| name == state_name(job))
                && queue
                    .as_ref()
                    .is_none_or(|path| job.spec.queue.as_ref() == Some(path))
                && query.labels.iter().all(|(key, value)| {
                    job.spec
                        .declared
                        .labels
                        .get(key)
                        .is_some_and(|known| known == value)
                })
        };
        let now = crate::shim::now_ms();
        let stored = if !live_only && query.states.iter().any(|name| ended(name)) {
            self.store.job_ids()
        } else {
            Vec::new()
        };
        let mut ids: Vec<u64> = self.jobs.keys().copied().chain(stored).collect();
        ids.sort_unstable();
        ids.dedup();
        if let Some(text) = &query.ids {
            let set = crate::idset::parse(&[text.as_str()])?;
            ids.retain(|id| set.ids.binary_search(id).is_ok());
        }
        ids.reverse();
        let mut read = 0usize;
        for id in ids {
            let job = match self.jobs.get(&id) {
                Some(job) => {
                    let mut snapshot = job.clone();
                    snapshot.update_timing(now);
                    snapshot
                }
                None => {
                    if read == SCAN_LIMIT {
                        return Ok(true);
                    }
                    read += 1;
                    match self.store.load_job(id) {
                        Some(job) => job,
                        None => continue,
                    }
                }
            };
            let mut job = job;
            if job.state == crate::model::State::Finished {
                job.state = job.outcome();
            }
            if !wanted(&job) {
                continue;
            }
            if query.brief {
                crate::cli2::listing::brief(&mut job);
            }
            let entry = QueueEntry {
                predicted_start_ms: self.predicted_starts.get(&job.id).copied().flatten(),
                job,
            };
            if !take(entry) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn candidates(
        &self,
        query: &Query,
        owner: Option<u32>,
    ) -> Result<(Vec<QueueEntry>, Vec<QueueEntry>, bool), String> {
        let limit = usize::try_from(query.limit.clamp(1, crate::cli2::listing::MAX_LIMIT))
            .unwrap_or(usize::MAX);
        let mut active = Vec::new();
        self.walked(query, true, |entry| {
            if owner.is_some() && entry.job.owner != owner {
                return true;
            }
            if entry.job.state.active() {
                active.push(entry);
            }
            true
        })?;
        let mut others = Vec::new();
        let more = self.walked(query, false, |entry| {
            if entry.job.state.active() || (owner.is_some() && entry.job.owner != owner) {
                return true;
            }
            if others.len() == limit {
                return false;
            }
            others.push(entry);
            true
        })?;
        Ok((active, others, more))
    }

    pub(super) fn moved(&mut self, id: u64, queue: &str) -> Response {
        let Some(job) = self.load(id) else {
            return refused(message("there is no Job {id}").replace("{id}", &id.to_string()));
        };
        if !job.state.editable() {
            return refused(
                message("Job {id} is {state}; only held and queued Jobs can be moved")
                    .replace("{id}", &id.to_string())
                    .replace("{state}", state_name(&job)),
            );
        }
        let destination = match self.objects.resolve(queue) {
            Ok(target) if self.objects.nodes[&target].kind == crate::objects::Kind::Queue => target,
            _ => {
                return refused(
                    message("there is no Queue `{word}`")
                        .replace("{word}", queue.trim_start_matches('/')),
                );
            }
        };
        if job.queue_id == Some(destination) {
            return Response::Submitted { job };
        }
        let Some(env) = self.store.load_env(id) else {
            return refused(message(
                "the saved environment of the Job is unavailable; it was not moved",
            ));
        };
        let mut spec = job
            .requested_spec
            .clone()
            .unwrap_or_else(|| job.spec.clone());
        spec.queue = Some(self.objects.path(destination));
        self.put_job(
            spec,
            env,
            Some(id),
            job.state == crate::model::State::Held,
            false,
            None,
        )
    }
}

pub(super) fn ordered(
    daemon: std::sync::MutexGuard<'_, Daemon>,
    query: &Query,
    measure: crate::clientif::figures::Measure,
    owner: Option<u32>,
) -> Response {
    let (active, others, walked_more) = match daemon.candidates(query, owner) {
        Ok(found) => found,
        Err(text) => return refused(text),
    };
    let mut subjects: Vec<super::client_service::Subject> = active
        .iter()
        .filter(|entry| entry.job.spec.declared.on.is_none())
        .map(|entry| super::client_service::subject(&daemon, &entry.job))
        .collect();
    drop(daemon);
    subjects.sort_unstable_by_key(|subject| subject.id);
    let remote: Vec<u64> = active
        .iter()
        .filter(|entry| entry.job.spec.declared.on.is_some())
        .map(|entry| entry.job.id)
        .collect();
    let reading = crate::clientif::figures::read(measure, &subjects, &remote);
    let mut measured = Vec::new();
    let mut unmeasured = others;
    for entry in active {
        match reading.figure(entry.job.id, true).value {
            Ok(value) => measured.push((value, entry)),
            Err(_) => unmeasured.push(entry),
        }
    }
    measured.sort_by_key(|(value, entry)| (std::cmp::Reverse(*value), entry.job.id));
    let limit = usize::try_from(query.limit.clamp(1, crate::cli2::listing::MAX_LIMIT))
        .unwrap_or(usize::MAX);
    let room = limit.saturating_sub(measured.len());
    unmeasured.sort_by_key(|entry| std::cmp::Reverse(entry.job.id));
    let more = walked_more || measured.len() > limit || unmeasured.len() > room;
    measured.truncate(limit);
    unmeasured.truncate(room);
    unmeasured.sort_by_key(|entry| entry.job.id);
    let jobs: Vec<QueueEntry> = measured
        .into_iter()
        .map(|(_, entry)| entry)
        .chain(unmeasured)
        .collect();
    let figures = jobs
        .iter()
        .map(|entry| {
            reading
                .figure(entry.job.id, entry.job.state.active())
                .written(entry.job.id, measure)
        })
        .collect();
    Response::Extended {
        answer: Box::new(Answer::Jobs {
            listing: Listing {
                schema_version: 1,
                jobs,
                more,
                order: Some(measure.word().to_owned()),
                figures: Some(figures),
                reading: Some(reading.summary()),
            },
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(id: u64, owner: u32) -> Job {
        serde_json::from_value(serde_json::json!({
            "id": id, "attempt": 1, "queue_id": crate::objects::DEFAULT_QUEUE, "policy": "ordinary",
            "state": "Queued", "submitted_ms": id, "released_ms": id, "owner": owner,
            "spec": {"argv": ["true"], "cwd": "/", "session": "test", "declared": {"devices": []}},
            "key": "test", "backend": "Watch", "log": "/unused", "usage": crate::model::Usage::default(),
            "reservation": {"vector": {"cores_milli": 0, "memory": 0, "pids": 0}, "disk": 0, "devices": [],
                "cores_source": "Declared", "memory_source": "Unset", "disk_source": "Unset"}
        }))
        .unwrap()
    }

    #[test]
    fn a_user_ordering_the_list_sees_only_their_own_jobs() {
        let root = std::env::temp_dir().join(format!("job-ordered-owner-{}", std::process::id()));
        let store = crate::store::Store::open(root).unwrap();
        let all =
            crate::service::unfinished::Selection::All(crate::service::unfinished::Reason::Absent);
        let mut daemon = Daemon::new(store, None, &all).unwrap();
        for job in [owned(1, 1000), owned(2, 1001), owned(3, 0)] {
            daemon.jobs.insert(job.id, job);
        }
        let query = Query {
            states: vec!["queued".to_owned()],
            limit: 10,
            ..Default::default()
        };
        let shared = std::sync::Mutex::new(daemon);
        for measure in [
            crate::clientif::figures::Measure::Memory,
            crate::clientif::figures::Measure::Cpu,
        ] {
            let response = ordered(shared.lock().unwrap(), &query, measure, Some(1000));
            let Response::Extended { answer } = response else {
                panic!("unexpected answer {response:?}");
            };
            let Answer::Jobs { listing } = *answer else {
                panic!("unexpected answer");
            };
            let ids: Vec<u64> = listing.jobs.iter().map(|entry| entry.job.id).collect();
            assert_eq!(ids, vec![1]);
        }
    }
}
