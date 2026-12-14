use super::Daemon;
use crate::cli2::Answer;
use crate::integrations::call::{BindingView, Call, Report, View};
use crate::integrations::guard::{
    Clock, Entry, Requirement, ask, ending, expire, monotonic_ms, reconcile, request_id,
};
use crate::integrations::{Integration, Kind, Registry, accounts, expand};
use crate::model::Response;

fn answered(report: Report) -> Response {
    Response::Extended {
        answer: Box::new(Answer::Integration { report }),
    }
}

fn refused(message: String) -> Response {
    Response::Error { message }
}

impl Daemon {
    pub(super) fn integration(&mut self, call: Call) -> Response {
        match call {
            Call::List => answered(Report::Listed {
                integrations: self
                    .integrations
                    .integrations
                    .values()
                    .map(|integration| self.integration_view(integration))
                    .collect(),
            }),
            Call::Show { name } => match self.integrations.find(&name) {
                Ok(integration) => answered(Report::Shown {
                    integration: self.integration_view(integration),
                }),
                Err(message) => refused(message),
            },
            Call::Create {
                name,
                uid,
                credential_sha256,
            } => {
                if self.level == crate::service::level::Level::OnDemand {
                    return refused(crate::integrations::message(
                        "integrations need a service that keeps running; at level 1 the service ends when it is idle and an integration would find no socket between Jobs. Run the service at level 2 or 3.",
                    ));
                }
                if !super::integrations_connection::peer_pidfd_supported() {
                    return refused(crate::integrations::message(
                        "this kernel cannot name the process at the other end of a socket by a pidfd (SO_PEERPIDFD, Linux 6.5), so an external integration could not be told apart from a process that reuses its number",
                    ));
                }
                let actor = crate::service::access::actor_uid();
                let now = crate::shim::now_ms();
                self.changed_integrations(
                    |registry| registry.create_external(&name, uid, &credential_sha256, actor, now),
                    |daemon, id| Report::Created {
                        integration: daemon
                            .integration_view(&daemon.integrations.integrations[&id]),
                    },
                )
            }
            Call::Rotate {
                name,
                credential_sha256,
            } => {
                let now = crate::shim::now_ms();
                self.changed_integrations(
                    |registry| {
                        registry.rotate(&name, &credential_sha256, now)?;
                        Ok(registry.find(&name)?.id)
                    },
                    |daemon, id| Report::Rotated {
                        integration: daemon
                            .integration_view(&daemon.integrations.integrations[&id]),
                    },
                )
            }
            Call::Enable { name } => self.enabled_integration(&name, true),
            Call::Disable { name } => self.enabled_integration(&name, false),
            Call::Remove { name } => self.changed_integrations(
                |registry| registry.remove(&name),
                |_, _| Report::Removed { name: name.clone() },
            ),
            Call::Bind {
                name,
                scope,
                read,
                act,
                preset,
                guard,
                timeout_ms,
                on_failure,
                outstanding,
            } => {
                let scope = match self.integration_scope(&scope) {
                    Ok(scope) => scope,
                    Err(message) => return refused(message),
                };
                let rights = match expand(&read, &act, preset.as_deref(), guard) {
                    Ok(rights) => rights,
                    Err(message) => return refused(message),
                };
                let guard = match crate::integrations::guard_settings(
                    &rights,
                    timeout_ms,
                    on_failure.as_deref(),
                    outstanding,
                ) {
                    Ok(guard) => guard,
                    Err(message) => return refused(message),
                };
                let actor = crate::service::access::actor_uid();
                let now = crate::shim::now_ms();
                self.changed_integrations(
                    |registry| {
                        let binding = registry.bind(&name, scope, rights, guard, actor, now)?;
                        Ok((registry.find(&name)?.id, binding))
                    },
                    |daemon, (id, binding)| Report::Bound {
                        binding,
                        integration: daemon
                            .integration_view(&daemon.integrations.integrations[&id]),
                    },
                )
            }
            Call::Override { guard, job } => self.override_guard(&guard, job),
            Call::Unbind { name, binding } => self.changed_integrations(
                |registry| {
                    let removed = registry.unbind(&name, &binding)?;
                    Ok((registry.find(&name)?.id, removed))
                },
                |daemon, (id, binding)| Report::Unbound {
                    binding,
                    integration: daemon.integration_view(&daemon.integrations.integrations[&id]),
                },
            ),
        }
    }

    fn changed_integrations<T>(
        &mut self,
        change: impl FnOnce(&mut Registry) -> Result<T, String>,
        report: impl FnOnce(&Daemon, T) -> Report,
    ) -> Response {
        let mut registry = self.integrations.clone();
        let outcome = match change(&mut registry) {
            Ok(outcome) => outcome,
            Err(message) => return refused(message),
        };
        if let Err(error) = registry.save(&self.store) {
            return refused(error.to_string());
        }
        for (id, integration) in &self.integrations.integrations {
            let after = registry.integrations.get(id);
            if after.is_none_or(|after| !after.enabled || after.kind != integration.kind) {
                super::integrations_connection::close_integration(*id);
            }
        }
        self.integrations = registry;
        answered(report(self, outcome))
    }

    fn enabled_integration(&mut self, name: &str, enabled: bool) -> Response {
        self.changed_integrations(
            |registry| {
                let changed = registry.set_enabled(name, enabled)?;
                Ok((registry.find(name)?.id, changed))
            },
            |daemon, (id, changed)| Report::Changed {
                integration: daemon.integration_view(&daemon.integrations.integrations[&id]),
                changed,
            },
        )
    }

    fn integration_scope(&self, scope: &str) -> Result<u64, String> {
        use crate::objects::Kind as ObjectKind;
        let (kind, path) = match scope.split_once(':') {
            Some(("group", path)) => (ObjectKind::Group, path),
            Some(("queue", path)) => (ObjectKind::Queue, path),
            _ if scope == "root" => (ObjectKind::Group, "/"),
            _ => {
                return Err(crate::integrations::messages::with(
                    "a scope is group:PATH, queue:PATH or root, not `{scope}`",
                    &[("scope", scope.to_owned())],
                ));
            }
        };
        let id = self.objects.resolve(path)?;
        if self.objects.nodes.get(&id).map(|node| node.kind) != Some(kind) {
            return Err(crate::integrations::messages::with(
                "`{scope}` names an object of another kind",
                &[("scope", scope.to_owned())],
            ));
        }
        Ok(id)
    }

    pub(super) fn integration_view(&self, integration: &Integration) -> View {
        let uid = integration.uid();
        View {
            id: integration.id,
            name: integration.name.clone(),
            kind: match integration.kind {
                Kind::External { .. } => "external".to_owned(),
            },
            uid,
            user: accounts::user_name(uid),
            enabled: integration.enabled,
            bounded_by_identity: bounded_by_identity(uid),
            created_ms: integration.created_ms,
            credential_sha256_prefix: integration.credential_prefix().to_owned(),
            credential_set_ms: integration.credential_set_ms,
            connected: super::integrations_connection::connected(integration.id),
            bindings: integration
                .bindings
                .values()
                .map(|binding| BindingView {
                    id: integration.binding_name(binding.number),
                    scope_id: binding.scope,
                    scope_kind: match self.objects.nodes.get(&binding.scope).map(|node| node.kind) {
                        Some(crate::objects::Kind::Queue) => "queue".to_owned(),
                        _ => "group".to_owned(),
                    },
                    scope_path: self.objects.path(binding.scope),
                    rights: binding
                        .rights
                        .iter()
                        .map(|right| right.name().to_owned())
                        .collect(),
                    guard: binding.guard,
                    created_ms: binding.created_ms,
                })
                .collect(),
        }
    }
}

impl Daemon {
    pub(super) fn guard_requirements(&self, job: &crate::model::Job) -> Vec<Requirement> {
        let Some(queue) = job.queue_id else {
            return Vec::new();
        };
        let chain = self.objects.ancestors(queue);
        let chain = &chain;
        self.integrations
            .integrations
            .values()
            .flat_map(|integration| {
                integration.bindings.values().filter_map(move |binding| {
                    let settings = binding.guard?;
                    chain.contains(&binding.scope).then(|| Requirement {
                        integration: integration.id,
                        binding: binding.number,
                        name: integration.binding_name(binding.number),
                        settings,
                    })
                })
            })
            .collect()
    }

    pub(super) fn settle_guards(&mut self, now: u64) {
        let guarded = self.integrations.integrations.values().any(|integration| {
            integration
                .bindings
                .values()
                .any(|binding| binding.guard.is_some())
        });
        let boot = self.boot_id.clone();
        let clock = Clock {
            wall_ms: now,
            monotonic_ms: monotonic_ms(),
            boot: &boot,
        };
        let ids: Vec<u64> = self
            .jobs
            .values()
            .filter(|job| job.state == crate::model::State::Queued)
            .filter(|job| guarded || job.guard.iter().any(|entry| entry.active()))
            .map(|job| job.id)
            .collect();
        let mut work: Vec<(u64, Vec<Entry>)> = Vec::new();
        for id in ids {
            let Some(job) = self.jobs.get(&id) else {
                continue;
            };
            let requirements = self.guard_requirements(job);
            let Ok(digest) = crate::durability::idempotency::guard_digest(&job.spec) else {
                continue;
            };
            let attempt = job.attempt;
            let mut entries = job.guard.clone();
            reconcile(
                &mut entries,
                &requirements,
                |requirement| {
                    request_id(
                        id,
                        attempt,
                        &digest,
                        requirement.integration,
                        requirement.binding,
                    )
                },
                &clock,
            );
            work.push((id, entries));
        }
        let integrations = &self.integrations.integrations;
        ask(
            &mut work,
            |integration, binding| {
                integrations
                    .get(&integration)
                    .and_then(|integration| integration.bindings.get(&binding))
                    .and_then(|binding| binding.guard)
                    .map(|settings| settings.outstanding as usize)
            },
            &clock,
        );
        let mut ended = Vec::new();
        for (id, mut entries) in work {
            expire(&mut entries, &clock);
            let Some(job) = self.jobs.get_mut(&id) else {
                continue;
            };
            if job.guard != entries {
                let before = std::mem::replace(&mut job.guard, entries);
                if let Err(error) = self.store.save_job(job) {
                    job.guard = before;
                    crate::service::log::info(&format!(
                        "job daemon: the guard state of Job {id} is not saved: {error}"
                    ));
                    continue;
                }
            }
            let mut journalled = false;
            for index in 0..job.guard.len() {
                let entry = &job.guard[index];
                if !entry.unjournalled() {
                    continue;
                }
                let written = crate::durability::audit::guard_decision(
                    None,
                    &format!("{id}"),
                    serde_json::json!({
                        "integration": entry.integration,
                        "binding": entry.name,
                        "request": entry.request,
                        "outcome": entry.label(),
                        "reason": entry.reason,
                    }),
                );
                if let Err(error) = written {
                    crate::service::log::info(&format!(
                        "job daemon: a guard decision on Job {id} is not journalled yet: {error}"
                    ));
                    break;
                }
                job.guard[index].journalled = true;
                journalled = true;
            }
            if journalled && let Err(error) = self.store.save_job(job) {
                crate::service::log::info(&format!(
                    "job daemon: the guard state of Job {id} is not saved: {error}"
                ));
            }
            if let Some(end) = ending(&job.guard) {
                ended.push((id, end));
            }
        }
        for (id, (by_guard, line)) in ended {
            let kind = if by_guard {
                crate::model::StopKind::GuardRefused
            } else {
                crate::model::StopKind::GuardUnavailable
            };
            self.end_unstarted(id, kind, line, now);
        }
    }

    fn lift_marks(&mut self, name: &str, id: u64, actor: u32, now: u64) -> Response {
        let Some(job) = self.jobs.get_mut(&id) else {
            return refused(crate::integrations::messages::with(
                "Job {id} is not waiting",
                &[("id", id.to_string())],
            ));
        };
        let attempt = job.attempt;
        let before = job.marks.clone();
        let mut binding = None;
        for mark in job.marks.iter_mut().filter(|mark| {
            mark.kind == crate::integrations::actions::Kind::Hold
                && mark.attempt == attempt
                && mark.lifted.is_none()
                && (mark.binding == name || mark.binding.split('/').next() == Some(name))
        }) {
            mark.lifted = Some(crate::integrations::guard::Override {
                uid: actor,
                ms: now,
            });
            binding = Some(mark.binding.clone());
        }
        let Some(binding) = binding else {
            return refused(crate::integrations::messages::with(
                "guard {guard} holds no attempt of Job {id}",
                &[("guard", name.to_owned()), ("id", id.to_string())],
            ));
        };
        if let Err(error) = self.store.save_job(job) {
            job.marks = before;
            return refused(error.to_string());
        }
        if let Err(error) = crate::durability::audit::guard_decision(
            None,
            &format!("{id}"),
            serde_json::json!({"binding": binding, "outcome": "hold-lifted", "uid": actor}),
        ) {
            job.marks = before;
            let _ = self.store.save_job(job);
            return refused(error.to_string());
        }
        self.admit(now);
        answered(Report::Overridden { job: id, binding })
    }

    fn override_guard(&mut self, guard: &str, id: u64) -> Response {
        let now = crate::shim::now_ms();
        let actor = crate::service::access::actor_uid();
        let Some(job) = self.jobs.get_mut(&id) else {
            return refused(crate::integrations::messages::with(
                "Job {id} is not waiting",
                &[("id", id.to_string())],
            ));
        };
        let holding: Vec<usize> = job
            .guard
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry.active()
                    && entry.outcome == crate::integrations::guard::Outcome::Held
                    && entry.overridden.is_none()
                    && (entry.name == guard || entry.name.split('/').next() == Some(guard))
            })
            .map(|(index, _)| index)
            .collect();
        let index = match holding.as_slice() {
            [] => return self.lift_marks(guard, id, actor, now),
            [index] => *index,
            several => {
                let names: Vec<String> = several
                    .iter()
                    .map(|index| job.guard[*index].name.clone())
                    .collect();
                return refused(crate::integrations::messages::with(
                    "guard {guard} holds Job {id} through several bindings: {names}; name the one to override",
                    &[
                        ("guard", guard.to_owned()),
                        ("id", id.to_string()),
                        ("names", names.join(", ")),
                    ],
                ));
            }
        };
        let before = job.guard.clone();
        let entry = &mut job.guard[index];
        entry.overridden = Some(crate::integrations::guard::Override {
            uid: actor,
            ms: now,
        });
        entry.journalled = false;
        let binding = entry.name.clone();
        let request = entry.request.clone();
        if let Err(error) = self.store.save_job(job) {
            job.guard = before;
            return refused(error.to_string());
        }
        if let Err(error) = crate::durability::audit::guard_decision(
            None,
            &format!("{id}"),
            serde_json::json!({"binding": binding, "request": request, "outcome": "overridden", "uid": actor}),
        ) {
            job.guard = before;
            let _ = self.store.save_job(job);
            return refused(error.to_string());
        }
        job.guard[index].journalled = true;
        let _ = self.store.save_job(job);
        self.admit(now);
        answered(Report::Overridden { job: id, binding })
    }

    pub(super) fn end_unstarted(
        &mut self,
        id: u64,
        kind: crate::model::StopKind,
        line: String,
        now: u64,
    ) {
        if let Some(job) = self.jobs.get_mut(&id) {
            job.stop = Some(crate::model::Stop { kind, line });
        }
        self.finalize(
            id,
            crate::model::ShimResult {
                finished_ms: now,
                ..crate::model::ShimResult::default()
            },
            now,
        );
    }
}

fn bounded_by_identity(uid: u32) -> bool {
    let policy = crate::service::access::shared();
    uid != 0
        && uid != policy.uid
        && policy
            .group
            .as_ref()
            .is_none_or(|(_, group)| !accounts::in_group(uid, *group))
}
