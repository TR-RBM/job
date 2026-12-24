use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::cgroup::{Limits, Tree};
use crate::estimate::{self, Context, HISTORY_WINDOW};
use crate::host;
use crate::model::{
    Backend, Env, HistoryEntry, HostInfo, Job, Net, Parallel, Queue, QueueChange, QueueEntry,
    QueueView, Request, Response, Settings, ShimResult, Spec, State, Stop, StopKind,
};
use crate::procs;
use crate::resources::{MILLI, Vector, format_cores};
use crate::schedule::{self, Candidate, Lane, Occupant, Placement, QueueHold};
use crate::shim::now_ms;
use crate::statelog::service::Ended;
use crate::store::Store;
use crate::units::{format_bytes, format_duration_ms};

pub const TICK: Duration = Duration::from_millis(250);
pub(crate) const GRACE_MS: u64 = 10_000;
const PRESSURE_LIMIT_PERCENT: f64 = 60.0;
const PRESSURE_DURATION_MS: u64 = 30_000;
const RESULT_POLL_MS: u64 = 250;
const ORDERING_WRITE_EVERY: Duration = Duration::from_secs(1);
const REMOTE_PIDS: u64 = 64;
const OWN_IMAGE: &str = "/proc/self/exe";
const ENDED_PER_LOCK: usize = 64;

/// How many ended Jobs are removed while the lock of the service is held.
const REMOVED_PER_LOCK: usize = 32;

/// How often the service looks for ended Jobs whose time is over.
const RETENTION_EVERY: Duration = Duration::from_secs(60);
const COUNTED_PER_LOCK: usize = 4096;

#[derive(Default)]
struct Watched {
    memory: u64,
    peak_memory: u64,
    peak_pids: u64,
    written: u64,
    refused_forks: u64,
}

pub struct Daemon {
    candidates: BTreeMap<String, Vec<crate::management::history::Staged>>,
    confirm_due: Option<u64>,
    candidate_base: BTreeMap<String, crate::objects::Graph>,
    confirm_started: bool,
    domain_candidates: BTreeMap<String, Vec<crate::management::history::DomainStaged>>,
    domain_rollbacks: Vec<management_service::Rollback>,
    boot_id: String,
    supervisors: HashMap<u64, crate::process::Handle>,
    config: crate::config::Config,
    config_source: Option<PathBuf>,
    objects: crate::objects::Graph,
    integrations: crate::integrations::Registry,
    level: crate::service::level::Level,
    ordering: crate::admission::Ledger,
    ordering_error: Option<String>,
    ordering_written: Option<std::time::Instant>,
    ordering_unwritten: bool,
    pressure_control: crate::pressure::control::Controller,
    store: Store,
    ids: crate::store::Ids,
    backend: Backend,
    tree: Option<Tree>,
    cores: u64,
    pool: Vector,
    devices: Vec<String>,
    jobs: BTreeMap<u64, Job>,
    cancellations: BTreeMap<String, crate::cancellation::Operation>,
    resource_updates: BTreeMap<String, crate::resource_update::Operation>,
    resource_worker: Option<std::thread::JoinHandle<io::Result<()>>>,
    queues: BTreeMap<String, Queue>,
    links: BTreeMap<String, crate::link::Link>,
    unisolated_links: std::collections::BTreeSet<String>,
    history: std::cell::OnceCell<HashMap<String, Vec<HistoryEntry>>>,
    watched: HashMap<u64, Watched>,
    limits: HashMap<u64, Limits>,
    terminating: HashMap<u64, u64>,
    predicted_starts: HashMap<u64, Option<u64>>,
    pressure_since: Option<u64>,
    shortages: crate::space_floor::Shortages,
    host_stop_pending: Option<u64>,
    host_cores_written: Option<Option<u64>>,
    launches: crate::pacing::Launches,
    pass_memory: std::cell::Cell<Option<host::MemInfo>>,
    cancel_retries: crate::pacing::Retries,
    restarts: crate::pacing::Restarts,
    services: crate::services::Manager,
    submitting_service: bool,
    machine_ending: bool,
    refused_for_space: bool,
    elevating: bool,
}

#[path = "cli2/service.rs"]
mod cli2_service;
#[path = "clientif/service.rs"]
pub mod client_service;
#[path = "idset/service.rs"]
mod idset_service;
#[path = "integrations/connection.rs"]
pub mod integrations_connection;
#[path = "integrations/files.rs"]
mod integrations_files;
#[path = "integrations/service.rs"]
mod integrations_service;
#[path = "management/domains.rs"]
pub mod management_domains;
#[path = "management/service.rs"]
mod management_service;

pub(crate) struct JobFacts {
    pub queue: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub session: String,
    pub verifies_passwords: bool,
    pub may_act: Vec<crate::services::domain::Grant>,
}

pub struct Shared {
    daemon: Mutex<Daemon>,
    changed: Condvar,
    claimed: Mutex<std::collections::BTreeSet<u64>>,
}

pub struct Claimed {
    pub job: u64,
    pub person: String,
    pub session: String,
    pub uid: u32,
    pub label: String,
    pub mandate: Option<u64>,
}

fn add(sum: [u128; 3], need: crate::resources::Vector) -> [u128; 3] {
    [
        sum[0].saturating_add(need.cores_milli as u128),
        sum[1].saturating_add(need.memory as u128),
        sum[2].saturating_add(need.pids as u128),
    ]
}

fn directory_gone(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(found) => !found.is_dir(),
        Err(error) => error.kind() != io::ErrorKind::PermissionDenied,
    }
}

fn session_uid(job: &Job) -> Option<u32> {
    let declared = &job.spec.declared;
    if !declared
        .labels
        .contains_key(crate::management::SESSION_LABEL)
        || declared.console.is_none()
    {
        return None;
    }
    declared.identity.as_ref().map(|identity| identity.uid)
}

fn cgroup_of(tree: &Option<Tree>, job: &Job) -> Option<PathBuf> {
    tree.as_ref()
        .map(|tree| crate::aggregate::leaf(tree, &job.aggregate_domains, job.id))
}

impl Daemon {
    fn checkpoint_ordering(&mut self) -> io::Result<()> {
        let result = self.ordering.checkpoint(
            &self.store,
            &self.objects,
            &self.jobs,
            &self.boot_id,
            self.ordering_unwritten,
        );
        self.ordering_error = result.as_ref().err().map(ToString::to_string);
        if result.as_ref().is_ok_and(|written| *written) {
            self.ordering_written = Some(std::time::Instant::now());
            self.ordering_unwritten = false;
        }
        result.map(|_| ())
    }

    fn catch_up_ordering(&mut self) -> io::Result<()> {
        let result = self
            .ordering
            .catch_up(&self.objects, &self.jobs, &self.boot_id);
        match &result {
            Ok(advanced) => self.ordering_unwritten |= advanced,
            Err(error) => self.ordering_error = Some(error.to_string()),
        }
        result.map(|_| ())
    }

    fn refresh_ordering(&mut self) -> io::Result<()> {
        if self
            .ordering_written
            .is_some_and(|written| written.elapsed() < ORDERING_WRITE_EVERY)
        {
            self.catch_up_ordering()
        } else {
            self.checkpoint_ordering()
        }
    }

    fn ordered_plan(&self, now: u64) -> Vec<crate::admission::planner::Decision> {
        let gates = self
            .jobs
            .values()
            .filter(|j| j.state == State::Queued)
            .map(|j| (j.id, self.admissible_now(j)))
            .collect();
        crate::admission::planner::plan(
            &self.objects,
            &self.ordering,
            &self.jobs,
            self.pool,
            now,
            &gates,
        )
    }

    fn explain(&self, job: &Job) -> crate::admission::Explanation {
        if !job.state.editable()
            && let Some(mut snapshot) = job.admission_snapshot.clone()
        {
            snapshot.state = job.state.clone();
            snapshot.blocking_reason = None;
            snapshot.fifo_predecessor = None;
            snapshot.network = job.network.clone();
            return snapshot;
        }
        let plan = self.ordered_plan(now_ms());
        self.explain_planned(job, plan.iter().find(|d| d.id == job.id))
    }

    fn explain_planned(
        &self,
        job: &Job,
        decision: Option<&crate::admission::planner::Decision>,
    ) -> crate::admission::Explanation {
        if !job.state.editable()
            && let Some(mut snapshot) = job.admission_snapshot.clone()
        {
            snapshot.state = job.state.clone();
            snapshot.blocking_reason = None;
            snapshot.fifo_predecessor = None;
            snapshot.network = job.network.clone();
            return snapshot;
        }
        let queue = job.queue_id.unwrap_or(crate::objects::DEFAULT_QUEUE);
        crate::admission::Explanation {
            schema_version: 1,
            id: job.id,
            attempt: job.attempt,
            state: job.state.clone(),
            ordering_enabled: crate::admission::ordered(&self.objects, job),
            priority: job.spec.declared.priority,
            priority_source: job.priority_source.clone(),
            bounds: crate::admission::described_bounds(&self.objects, queue),
            eligible_wait_ms: self.ordering.credit(job),
            aging: crate::admission::aging(&self.objects, queue),
            effective_priority: self.ordering.score(&self.objects, job).to_string(),
            fifo_predecessor: crate::admission::fifo_predecessor(&self.objects, &self.jobs, job),
            backfill: crate::admission::backfill(&self.objects, queue, job.policy.legacy()),
            blocking_reason: (job.state == State::Queued)
                .then(|| {
                    self.ordering_error
                        .clone()
                        .or_else(|| decision.and_then(|d| d.reason.clone()))
                        .or_else(|| job.waited_for.clone())
                })
                .flatten(),
            predicted_start_ms: decision.and_then(|d| d.start),
            caveat: crate::admission::message(
                "Priority and aging do not change kernel CPU or I/O weights. Predictions are advisory; indefinite running work or persistent holds can prevent a start.",
            ),
            fair_share: self.ordering.fair.explain(&self.objects, queue),
            pressure: self.pressure_control.views(&self.objects, job),
            network: crate::netpolicy::view(&self.config.network, job),
        }
    }

    fn reprioritize(&mut self, id: u64, attempt: u64, priority: i32) -> io::Result<Job> {
        self.checkpoint_ordering()?;
        let mut job = self
            .load(id)
            .ok_or_else(|| io::Error::other(crate::admission::message("no such Job")))?;
        if job.attempt != attempt {
            return Err(io::Error::other(crate::admission::message(
                "attempt changed before reprioritization",
            )));
        }
        if !job.state.editable() {
            return Err(io::Error::other(crate::admission::message(
                "only held or queued Jobs can be reprioritized",
            )));
        }
        let queue = job
            .queue_id
            .ok_or_else(|| io::Error::other(crate::admission::message("a Job has no Queue")))?;
        crate::admission::bounds(&self.objects, queue, priority).map_err(io::Error::other)?;
        job.priority_changes.push(crate::admission::PriorityChange {
            attempt,
            actor_uid: crate::service::access::actor_uid(),
            at_ms: now_ms(),
            before: job.spec.declared.priority,
            after: priority,
        });
        job.spec.declared.priority = Some(priority);
        if let Some(spec) = &mut job.requested_spec {
            spec.declared.priority = Some(priority);
        }
        job.priority_source = Some(crate::resource_policy::Origin::Job);
        self.store.save_job(&job)?;
        self.jobs.insert(id, job.clone());
        self.admit(now_ms());
        Ok(job)
    }

    fn update_pending(&self) -> bool {
        self.resource_updates.values().any(|op| op.pending())
    }

    fn accepts_update(&self, path: &Path, file: &str, actual: &str) -> bool {
        self.resource_updates
            .values()
            .any(|op| op.accepts(path, file, actual))
    }

    fn changed_limits(&self, path: &Path, limits: &Limits) -> Option<(String, String, String)> {
        if !self.update_pending() {
            return Tree::changed_limit(path, limits);
        }
        limits.files().into_iter().find_map(|(file, expected)| {
            let actual = crate::cgroup::changed_control(path, file, expected)?;
            (!self.accepts_update(path, file, &actual))
                .then(|| (file.to_owned(), expected.to_owned(), actual))
        })
    }

    fn changed_domains(&self, tree: &Tree, domains: &[crate::aggregate::Domain]) -> Option<String> {
        if !self.update_pending() {
            return crate::aggregate::changed(tree, domains);
        }
        crate::aggregate::changed_except(tree, domains, |path, file, actual| {
            self.accepts_update(path, file, actual)
        })
    }

    fn reconcile_resource_updates(&mut self, start_worker: bool) -> io::Result<()> {
        if self.resource_worker.is_none() && !self.update_pending() {
            return Ok(());
        }
        if self
            .resource_worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return Ok(());
        }
        if let Some(worker) = self.resource_worker.take() {
            let outcome = worker.join().map_err(|_| {
                io::Error::other(crate::resource_update::message(
                    "resource update is pending",
                ))
            })?;
            self.resource_updates = crate::resource_update::load(&self.store)?;
            outcome?;
        }
        let mut published = Vec::new();
        for operation in self
            .resource_updates
            .values_mut()
            .filter(|op| op.phase == crate::resource_update::Phase::Verified)
        {
            let mut next = operation.clone();
            if let Err(error) = crate::resource_update::publish(&self.store, &mut next) {
                operation.error = Some(error.to_string());
                let _ = crate::resource_update::save(&self.store, operation);
                return Err(error);
            }
            published.push(next);
        }
        if !published.is_empty() {
            self.objects = crate::objects::Graph::load(&self.store)?;
            self.queues = self.objects.queues();
            for job in self.jobs.values_mut() {
                crate::resource_update::refresh(job, &self.store);
                if job.state.active() {
                    self.limits.insert(
                        job.id,
                        Limits::for_job(job).with_recorded(&job.applied_resources)?,
                    );
                }
            }
            for operation in published {
                self.resource_updates
                    .insert(operation.plan.operation.clone(), operation);
            }
        }
        if start_worker
            && let Some(operation) = self
                .resource_updates
                .values()
                .find(|op| op.pending())
                .cloned()
        {
            let store = self.store.clone();
            self.resource_worker = Some(std::thread::spawn(move || {
                crate::service::access::enter_service();
                let mut operation = operation;
                if let Err(error) = crate::resource_update::execute(&store, &mut operation) {
                    let mut saved = crate::resource_update::load(&store)?
                        .remove(&operation.plan.operation)
                        .ok_or_else(|| {
                            io::Error::other(crate::resource_update::message(
                                "invalid resource update journal",
                            ))
                        })?;
                    saved.error = Some(error.to_string());
                    crate::resource_update::save(&store, &saved)?;
                    return Err(error);
                }
                Ok(())
            }));
        }
        Ok(())
    }

    fn cgroup(&self, id: u64) -> Option<PathBuf> {
        self.jobs
            .get(&id)
            .and_then(|job| cgroup_of(&self.tree, job))
    }

    fn clean_domains(&self) {
        if let Some(tree) = &self.tree {
            let protected = self
                .jobs
                .values()
                .filter(|job| job.state.active())
                .flat_map(|job| crate::aggregate::paths(tree, &job.aggregate_domains))
                .collect();
            crate::aggregate::cleanup(tree, &self.objects, &protected);
        }
    }

    #[cfg(test)]
    pub fn new(
        store: Store,
        tree: Option<Tree>,
        selection: &crate::service::unfinished::Selection,
    ) -> io::Result<Daemon> {
        Self::configured(store, tree, selection, crate::config::Config::load()?)
    }

    pub fn configured(
        store: Store,
        tree: Option<Tree>,
        selection: &crate::service::unfinished::Selection,
        loaded: (crate::config::Config, Option<PathBuf>),
    ) -> io::Result<Daemon> {
        crate::process::Handle::open(std::process::id() as i32, None)?.signal(0)?;
        let boot_id = crate::process::boot_id()?;
        crate::migration::aside::settle(&store, selection)?;
        crate::durability::boot::note(&store, &boot_id);
        let (config, config_source) = loaded;
        for id in selection.ids(&store) {
            let Some(job) = store.load_job(id) else {
                continue;
            };
            if let Some(contradiction) = job.contradiction() {
                crate::service::log::warning(&format!(
                    "job {id}: its record contradicts itself: {contradiction}"
                ));
            }
            if job.state.active() && job.supervisor_boot_id.is_none() {
                return Err(io::Error::other(crate::process::missing_boot_identity()));
            }
            if !job.state.terminal() && job.policy != config.profile {
                return Err(io::Error::other(crate::config::message(
                    "active Jobs use a different service policy; restart with their original profile and drain before changing it",
                    &[],
                )));
            }
        }
        if config_source.is_none()
            && (!store.load_queues()?.is_empty()
                || store
                    .job_ids()
                    .iter()
                    .filter_map(|&id| store.load_job(id))
                    .any(|j| j.policy.legacy()))
        {
            return Err(io::Error::other(crate::config::message(
                "legacy state requires an explicit service profile; create a legacy configuration and set JOB_CONFIG before starting this daemon",
                &[],
            )));
        }
        crate::migration::ensure_schema(&store)?;
        crate::removal::recover(&store)?;
        let mut resource_updates = crate::resource_update::load(&store)?;
        for operation in resource_updates.values_mut() {
            crate::resource_update::publish(&store, operation)?;
        }
        let ids = crate::migration::validate_runtime(&store, selection)?;
        let ordering = crate::admission::Ledger::load(&store)?;
        let pressure_control = crate::pressure::control::Controller::load(&store)?;
        let cancellations = crate::cancellation::load(&store)?;
        let mut objects = crate::objects::Graph::load(&store)?;
        crate::netsecret::settle_stored(&mut objects, &store.root).map_err(io::Error::other)?;
        config
            .presets
            .validate_graph(&objects)
            .map_err(io::Error::other)?;
        config
            .network
            .validate_graph(&objects)
            .map_err(io::Error::other)?;
        crate::presets::Registry::enroll(&store, &config.presets)?;
        objects.save(&store)?;
        let integrations = crate::integrations::Registry::load(&store)?;
        let cores = host::cores();
        let backend = if tree.is_some() {
            Backend::Cgroup
        } else {
            Backend::Watch
        };
        let pool = match (&tree, config.profile.legacy()) {
            (Some(tree), false) => tree.ordinary_pool(cores * MILLI),
            (None, false) => Vector {
                cores_milli: cores * MILLI,
                memory: host::read_meminfo().total,
                pids: host::pid_max(),
            },
            (Some(tree), true) => tree.pool(cores * MILLI),
            (None, true) => Vector {
                cores_milli: cores * MILLI,
                memory: host::read_meminfo().total / 4 * 3,
                pids: host::pid_max() / 2,
            },
        };
        let (links, unisolated_links) = crate::link::reload(&store);
        let queues = objects.queues();
        Ok(Daemon {
            boot_id,
            supervisors: HashMap::new(),
            config,
            config_source,
            objects,
            integrations,
            level: crate::service::level::Level::default(),
            ordering,
            ordering_error: None,
            ordering_written: None,
            ordering_unwritten: false,
            pressure_control,
            store,
            ids,
            backend,
            tree,
            cores,
            pool,
            devices: Vec::new(),
            jobs: BTreeMap::new(),
            cancellations,
            resource_updates,
            resource_worker: None,
            links,
            unisolated_links,
            queues,
            history: std::cell::OnceCell::new(),
            watched: HashMap::new(),
            limits: HashMap::new(),
            terminating: HashMap::new(),
            predicted_starts: HashMap::new(),
            pressure_since: None,
            shortages: crate::space_floor::Shortages::default(),
            host_stop_pending: None,
            host_cores_written: None,
            launches: Default::default(),
            pass_memory: Default::default(),
            cancel_retries: Default::default(),
            restarts: Default::default(),
            services: Default::default(),
            submitting_service: false,
            candidates: BTreeMap::new(),
            confirm_due: Some(0),
            candidate_base: BTreeMap::new(),
            confirm_started: false,
            domain_candidates: BTreeMap::new(),
            domain_rollbacks: Vec::new(),
            machine_ending: false,
            refused_for_space: false,
            elevating: false,
        })
    }

    pub fn reestimate(&mut self) {
        let ids: Vec<u64> = self.jobs.keys().copied().collect();
        for id in ids {
            let job = &self.jobs[&id];
            let env = self.store.load_env(id).unwrap_or(Env { vars: Vec::new() });
            let mut reservation = job.reservation.clone();
            match job.state {
                State::Queued => {
                    let fresh = self.reserve(&job.spec, &env);
                    if fresh.vector.first_excess(self.pool).is_none() {
                        reservation = fresh;
                    }
                }
                State::Running => {
                    if !job.policy.legacy() {
                        continue;
                    }
                    let mut spec = job.spec.clone();
                    spec.declared.cores_milli = Some(reservation.vector.cores_milli);
                    let fresh = self.reserve(&spec, &env);
                    if fresh.vector.memory < reservation.vector.memory {
                        reservation.vector.memory = fresh.vector.memory;
                        reservation.memory_source = fresh.memory_source;
                    }
                    if fresh.disk < reservation.disk {
                        reservation.disk = fresh.disk;
                        reservation.disk_source = fresh.disk_source;
                    }
                }
                _ => {}
            }
            if let Some(job) = self.jobs.get_mut(&id)
                && job.reservation != reservation
            {
                job.reservation = reservation;
                let _ = self.store.save_job(job);
            }
        }
    }

    pub fn recover(&mut self, selection: &crate::service::unfinished::Selection) -> io::Result<()> {
        for id in selection.ids(&self.store) {
            self.recover_job(id)?;
        }
        Ok(())
    }

    fn recover_job(&mut self, id: u64) -> io::Result<()> {
        let Some(mut job) = self.store.load_job(id) else {
            return Ok(());
        };
        let queue_id = job.queue_id.or_else(|| {
            self.objects
                .resolve(job.spec.queue.as_deref().unwrap_or("default"))
                .ok()
        });
        if let Some(queue_id) = queue_id {
            job.queue_id = Some(queue_id);
            job.spec.queue = Some(self.objects.path(queue_id));
        }
        crate::clientif::index::observe(&self.store, &job);
        if !job.state.terminal()
            && crate::netsecret::settle_record(&mut job, &self.store.job_dir(id))
                .map_err(io::Error::other)?
        {
            self.store.save_job(&job)?;
        }
        match job.state {
            State::Held | State::Queued => {
                self.jobs.insert(id, job);
            }
            State::Starting | State::Running | State::Suspended | State::Stopping => {
                if job.state == State::Starting
                    && crate::durability::launch::never_started(&self.store, &job)
                {
                    self.jobs.insert(id, job);
                    self.unstarted(
                        id,
                        &crate::durability::launch::unconfirmed_saying(&self.store, id),
                        now_ms(),
                    );
                    return Ok(());
                }
                let excused = crate::migration::aside::excused(&self.objects, &job);
                if excused
                    && job.supervisor_boot_id.as_deref() == Some(self.boot_id.as_str())
                    && !self.update_pending()
                    && crate::durability::exit::result(&self.store, &job).is_none()
                    && let Some(tree) = &self.tree
                    && crate::migration::aside::adopt(tree, &mut job)?
                {
                    self.store.save_job(&job)?;
                }
                if job.supervisor_boot_id.as_deref() == Some(self.boot_id.as_str())
                    && crate::durability::exit::result(&self.store, &job).is_none()
                    && (!job.aggregate_domains.is_empty()
                        || job
                            .queue_id
                            .is_some_and(|q| !crate::aggregate::chain(&self.objects, q).is_empty()))
                    && (!excused
                        && job.queue_id.is_none_or(|q| {
                            crate::aggregate::chain(&self.objects, q) != job.aggregate_domains
                        })
                        || job.workload_cgroup != cgroup_of(&self.tree, &job)
                        || self.tree.as_ref().is_none_or(|tree| {
                            self.changed_domains(tree, &job.aggregate_domains).is_some()
                        }))
                {
                    return Err(io::Error::other(crate::resource_policy::message(
                        "recovery requires the original aggregate resource domains",
                    )));
                }
                if job.spec.declared.on.is_none()
                    && job.supervisor_boot_id.as_deref() == Some(self.boot_id.as_str())
                    && crate::durability::exit::result(&self.store, &job).is_none()
                    && (!job.applied_resources.is_empty()
                        || job.resource_sources.iter().any(|(field, origin)| {
                            *origin != crate::resource_policy::Origin::Compatibility
                                && crate::resource_policy::kernel_file(field).is_some()
                        }))
                    && (job.workload_cgroup.is_none()
                        || job.workload_cgroup != cgroup_of(&self.tree, &job)
                        || self.tree.as_ref().is_none_or(|tree| {
                            job.applied_resources
                                .keys()
                                .any(|file| !tree.supports(file))
                                || job.resource_sources.iter().any(|(field, origin)| {
                                    *origin != crate::resource_policy::Origin::Compatibility
                                        && crate::resource_policy::kernel_file(field)
                                            .is_some_and(|file| !tree.supports(file))
                                })
                        }))
                {
                    return Err(io::Error::other(crate::resource_policy::message(
                        "recovery requires the original resource-control backend",
                    )));
                }
                if job.supervisor_boot_id.as_deref() == Some(self.boot_id.as_str())
                    && crate::durability::exit::result(&self.store, &job).is_none()
                    && (job.suspension.requested
                        || job.suspension.pending
                        || job.state == State::Suspended)
                    && (job.workload_cgroup.is_none()
                        || job.workload_cgroup != cgroup_of(&self.tree, &job)
                        || job
                            .workload_cgroup
                            .as_ref()
                            .is_some_and(|cgroup| crate::freezer::observed(cgroup).is_err()))
                {
                    return Err(io::Error::other(crate::freezer::message(
                        "recovery requires the original cgroup backend for suspended work",
                    )));
                }
                if job.state == State::Stopping {
                    self.terminating.insert(
                        id,
                        job.termination_deadline_ms
                            .unwrap_or_else(|| now_ms().saturating_add(GRACE_MS)),
                    );
                }
                if job.supervisor_boot_id.as_deref() == Some(self.boot_id.as_str())
                    && let Some((pid, ticks)) = shim_of(&job)
                {
                    match crate::process::Handle::open(pid, Some(ticks)) {
                        Ok(handle) => {
                            self.supervisors.insert(id, handle);
                        }
                        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                        Err(error) => return Err(error),
                    }
                }
                if let Some(tree) = &self.tree {
                    let path = crate::aggregate::leaf(tree, &job.aggregate_domains, id);
                    let limits = Limits::for_job(&job).with_recorded(&job.applied_resources)?;
                    if job.supervisor_boot_id.as_deref() == Some(self.boot_id.as_str())
                        && crate::durability::exit::result(&self.store, &job).is_none()
                        && (Tree::is_populated(&path)
                            || self
                                .supervisors
                                .get(&id)
                                .is_some_and(|handle| handle.alive().unwrap_or(true)))
                        && let Some((file, _, actual)) = self.changed_limits(&path, &limits)
                    {
                        return Err(io::Error::other(format!(
                            "{}: {file}: {actual}",
                            crate::resource_policy::message(
                                "recovery requires the original resource-control backend"
                            )
                        )));
                    }
                    self.limits.insert(id, limits);
                }
                self.jobs.insert(id, job);
            }
            _ => {}
        }
        Ok(())
    }

    fn learn_ended(
        &mut self,
        id: u64,
        read: Option<(Job, serde_json::Value)>,
        starts: &mut Vec<(u64, crate::operations::journal::Start)>,
    ) -> bool {
        if self.jobs.contains_key(&id) {
            return false;
        }
        let known = self.store.holds(id);
        let read = read.and_then(|(job, confirmation)| {
            if job.state.terminal() {
                return Some((job, confirmation));
            }
            // The Job may have ended after its record was read outside the lock.
            let job = self.store.read_job(id)?;
            let confirmation = crate::clientif::index::confirmation(&self.store, &job);
            Some((job, confirmation))
        });
        let Some((job, confirmation)) = read.filter(|_| known) else {
            if known {
                crate::service::log::warning(&format!(
                    "job daemon: {}",
                    crate::service::message(
                        "the record of Job {id} in the archive cannot be read; the service leaves it out until it is repaired",
                        &[("id", id.to_string())],
                    )
                ));
            }
            return false;
        };
        starts.extend(crate::operations::journal::learn(&job));
        if job.state.terminal() {
            crate::clientif::index::learn(&job, confirmation);
            return false;
        }
        crate::service::log::warning(&format!(
            "job daemon: {}",
            crate::service::message(
                "Job {id} is not ended but was missing from the index of unfinished Jobs; it is adopted now",
                &[("id", id.to_string())],
            )
        ));
        if let Err(error) = self.recover_job(id) {
            crate::service::log::error(&format!(
                "job daemon: {}",
                crate::service::message(
                    "Job {id} could not be adopted: {error}",
                    &[("id", id.to_string()), ("error", error.to_string())],
                )
            ));
        }
        true
    }

    fn history(&self) -> &HashMap<String, Vec<HistoryEntry>> {
        self.history.get_or_init(|| {
            let mut history: HashMap<String, Vec<HistoryEntry>> = HashMap::new();
            for entry in self.store.load_history() {
                let runs = history.entry(entry.key.clone()).or_default();
                runs.push(entry);
                if runs.len() > HISTORY_WINDOW {
                    runs.remove(0);
                }
            }
            history
        })
    }

    fn disk_context(&self, cwd: &Path) -> (u64, Option<PathBuf>) {
        match host::space_of(cwd) {
            Some((mount, space)) => (
                space.free.saturating_sub(if self.config.profile.legacy() {
                    host::filesystem_floor(space.size)
                } else {
                    0
                }),
                Some(mount.mount_point),
            ),
            None => (0, None),
        }
    }

    fn reserve(&self, spec: &Spec, env: &Env) -> crate::resources::Reservation {
        if !self.config.profile.legacy() {
            use crate::resources::{Reservation, Source};
            let source = |value: Option<u64>| {
                if value.is_some() {
                    Source::Declared
                } else {
                    Source::Unset
                }
            };
            return Reservation {
                vector: if spec.declared.on.is_some() {
                    Vector::default()
                } else {
                    Vector {
                        cores_milli: spec
                            .declared
                            .resources
                            .cpu_request_milli
                            .or(spec.declared.cores_milli)
                            .unwrap_or(0),
                        memory: spec
                            .declared
                            .resources
                            .memory_request
                            .or(spec.declared.memory)
                            .unwrap_or(0),
                        pids: spec.declared.pids.unwrap_or(0),
                    }
                },
                disk: spec.declared.disk.unwrap_or(0),
                devices: spec.declared.devices.clone(),
                cores_source: source(
                    spec.declared
                        .resources
                        .cpu_request_milli
                        .or(spec.declared.cores_milli),
                ),
                memory_source: source(
                    spec.declared
                        .resources
                        .memory_request
                        .or(spec.declared.memory),
                ),
                disk_source: source(spec.declared.disk),
                predicted_ms: None,
                wall_limit_ms: spec.declared.wall_ms,
            };
        }
        let key = estimate::history_key(spec);
        let cargo_build_jobs = env
            .vars
            .iter()
            .find(|(k, _)| k == "CARGO_BUILD_JOBS")
            .and_then(|(_, v)| v.parse().ok());
        let suffix = format!(" @ {}", estimate::repository_of(&spec.cwd).display());
        let own_cargo = estimate::cargo_rule(&spec.argv);
        let mut repository_cargo: Vec<HistoryEntry> = self
            .history()
            .iter()
            .filter(|(k, _)| {
                **k != key
                    && k.ends_with(&suffix)
                    && match (&own_cargo, estimate::cargo_rule_of_key(k)) {
                        (Some(own), Some(other)) => own.same_kind(&other),
                        _ => false,
                    }
            })
            .flat_map(|(_, runs)| runs.iter().cloned())
            .collect();
        repository_cargo.sort_by_key(|e| e.finished_ms);
        let context = Context {
            repository_cargo,
            cores: self.cores,
            cargo_build_jobs,
            pool: self.pool,
        };
        let history = self.history().get(&key).map(Vec::as_slice).unwrap_or(&[]);
        let mut reservation = estimate::estimate(spec, history, &context);
        if spec.declared.on.is_some()
            || spec
                .queue
                .as_ref()
                .and_then(|q| self.queues.get(q))
                .is_some_and(|q| q.settings.on.is_some())
        {
            reservation.vector = Vector {
                cores_milli: 0,
                memory: 0,
                pids: REMOTE_PIDS,
            };
            return reservation;
        }
        let settings = spec
            .queue
            .as_ref()
            .and_then(|q| self.queues.get(q))
            .map(|q| q.settings.clone())
            .unwrap_or_default();
        if spec.declared.cores_milli.is_none()
            && let Some(cap) = settings.cores_milli
        {
            reservation.vector.cores_milli = reservation.vector.cores_milli.min(cap);
        }
        if spec.declared.memory.is_none()
            && let Some(cap) = settings.memory
        {
            reservation.vector.memory = reservation.vector.memory.min(cap);
        }
        if let Some(request) = spec.declared.resources.cpu_request_milli {
            reservation.vector.cores_milli = request;
            reservation.cores_source = crate::resources::Source::Declared;
        }
        if let Some(request) = spec.declared.resources.memory_request {
            reservation.vector.memory = request;
            reservation.memory_source = crate::resources::Source::Declared;
        }
        reservation
    }

    fn resolve_settings(&self, spec: &mut Spec) -> Result<(), String> {
        let settings = spec
            .queue
            .as_ref()
            .and_then(|q| self.queues.get(q))
            .map(|q| q.settings.clone())
            .unwrap_or_default();
        spec.declared.on = spec.declared.on.clone().or(settings.on.clone());
        crate::netsecret::resolve(&mut spec.declared, &settings)?;
        if let Some(size) = spec.declared.terminal {
            if !size.valid() {
                return Err(crate::terminal::message("invalid terminal size", &[]));
            }
            if spec.declared.on.is_some() {
                return Err(crate::terminal::message(
                    "--pty is local to a job service; connect with SSH and run job there",
                    &[],
                ));
            }
        }
        if spec.declared.on.is_some() {
            spec.declared.dir = spec.declared.dir.clone().or(settings.dir.clone());
            spec.declared.net = spec.declared.net.clone().or(settings.net.clone());
            spec.declared.monitor = spec.declared.monitor.clone().or(settings.monitor.clone());
            spec.declared.bandwidth = spec
                .declared
                .bandwidth
                .or(settings.job_bandwidth)
                .or(settings.bandwidth);
            return Ok(());
        }
        if let Some(dir) = spec.declared.dir.clone().or(settings.dir.clone()) {
            spec.cwd = match (dir.strip_prefix("~"), std::env::var_os("HOME")) {
                (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
                _ => dir,
            };
        }
        let queue_link = settings.net.as_ref().is_some_and(Net::needs_link);
        if queue_link && spec.declared.net.is_some() && spec.declared.net != settings.net {
            return Err(format!(
                "queue {}'s jobs have {}; this job asks for {}; run it outside the queue",
                spec.queue.clone().unwrap_or_default(),
                settings.net.as_ref().map(Net::describe).unwrap_or_default(),
                spec.declared
                    .net
                    .as_ref()
                    .map(Net::describe)
                    .unwrap_or_default()
            ));
        }
        spec.declared.net = Some(
            spec.declared
                .net
                .clone()
                .or(settings.net.clone())
                .unwrap_or(Net::Host),
        );
        spec.declared.monitor = spec.declared.monitor.clone().or(settings.monitor.clone());
        crate::netpolicy::admit(
            &self.config.network,
            &spec.declared,
            &settings,
            spec.queue.as_deref().unwrap_or_default(),
        )?;
        if let Some(Net::WireGuard(path)) = &spec.declared.net {
            crate::wg::read(path)?;
        }
        if let Some(Net::OpenVpn(_)) = &spec.declared.net {
            return Err("openvpn: not yet; use wireguard:FILE or a proxy".to_string());
        }
        if spec.declared.on.is_none()
            && spec.declared.net == Some(Net::None)
            && !host::user_namespaces()
        {
            return Err(
                "this host does not let a user create namespaces, so it cannot run a job with --net none"
                    .to_string(),
            );
        }
        let shaped = spec.declared.bandwidth.is_some()
            || settings.bandwidth.is_some()
            || settings.job_bandwidth.is_some();
        let routed = spec.declared.net.as_ref().is_some_and(Net::needs_link);
        if shaped || routed {
            if spec.declared.net == Some(Net::None) {
                return Err(
                    "a job with no network has no bandwidth to cap; drop --net none or the bandwidth"
                        .to_string(),
                );
            }
            let missing = crate::link::missing_tools();
            if !missing.is_empty() {
                return Err(format!(
                    "this host cannot give a job its own network: it lacks {}",
                    missing.join(", ")
                ));
            }
            if !host::user_namespaces() {
                return Err(
                    "this host does not let a user create namespaces, so it cannot give a job its own network"
                        .to_string(),
                );
            }
        }
        let name = spec.queue.clone().unwrap_or_default();
        let over =
            |declared: Option<u64>, cap: Option<u64>| declared.zip(cap).filter(|(d, c)| d > c);
        if let Some((declared, cap)) = over(spec.declared.cores_milli, settings.cores_milli) {
            return Err(format!(
                "this job declares {}, and queue {name} holds {} for all its jobs",
                crate::resources::format_cores(declared),
                crate::resources::format_cores(cap)
            ));
        }
        if let Some((declared, cap)) = over(spec.declared.memory, settings.memory) {
            return Err(format!(
                "this job declares {} memory, and queue {name} holds {} for all its jobs",
                format_bytes(declared),
                format_bytes(cap)
            ));
        }
        Ok(())
    }

    fn submit(&mut self, spec: Spec, env: Env, held: bool, key: Option<String>) -> Response {
        let key = match crate::durability::idempotency::key(key, &spec, held) {
            Ok(key) => key,
            Err(message) => return Response::Error { message },
        };
        if let Some(key) = &key {
            match crate::durability::idempotency::lookup(&self.store, key) {
                Ok(crate::durability::idempotency::Lookup::Fresh) => {}
                Ok(crate::durability::idempotency::Lookup::Existing(id)) => {
                    return match self.load(id) {
                        Some(mut job) => {
                            job.durability.replayed = true;
                            Response::Submitted { job }
                        }
                        None => Response::Error {
                            message: format!("job {id} was not recorded"),
                        },
                    };
                }
                Err(error) => {
                    return Response::Error {
                        message: error.to_string(),
                    };
                }
            }
        }
        self.put_job(spec, env, None, held, false, key)
    }

    fn retry(
        &mut self,
        id: u64,
        expected_attempt: u64,
        held: bool,
        env: Option<Env>,
        queue: Option<String>,
        allow_lost: bool,
    ) -> Response {
        let result = (|| -> Result<Response, String> {
            let previous = self
                .load(id)
                .ok_or_else(|| crate::lifecycle::message("no such Job"))?;
            if previous.attempt != expected_attempt || !previous.state.terminal() {
                return Err(crate::lifecycle::message(
                    "retry requires the expected completed attempt",
                ));
            }
            if previous.state == State::Lost && !allow_lost {
                return Err(crate::lifecycle::message(
                    "lost work may still exist; retry requires --allow-lost",
                ));
            }
            if previous
                .supervisor_boot_id
                .as_ref()
                .is_none_or(|boot| boot == &self.boot_id)
                && let Some(pid) = previous.shim_pid
            {
                match crate::process::Handle::open(pid, previous.shim_start_ticks) {
                    Ok(handle) if handle.alive().map_err(|e| e.to_string())? => {
                        return Ok(Response::RetryPending);
                    }
                    Ok(_) => {}
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            if previous
                .workload_cgroup
                .as_ref()
                .is_some_and(|path| Tree::is_populated(path))
            {
                return Err(crate::lifecycle::message(
                    "previous workload cgroup is still populated",
                ));
            }
            let env = env.or_else(|| self.store.load_env(id)).ok_or_else(|| {
                crate::lifecycle::message(
                    "saved environment is unavailable; use --current-env to replace it",
                )
            })?;
            let mut spec = previous
                .requested_spec
                .clone()
                .unwrap_or_else(|| previous.spec.clone());
            spec.queue = match queue {
                Some(path) => Some(path),
                None => match previous
                    .queue_id
                    .filter(|id| self.objects.nodes.contains_key(id))
                {
                    Some(id) => Some(self.objects.path(id)),
                    None => {
                        return Err(crate::lifecycle::message(
                            "original Queue was removed; choose --queue PATH",
                        ));
                    }
                },
            };
            let ran = previous.started_ms.is_some()
                || crate::attempts::list(&self.store, id)
                    .is_ok_and(|all| all.iter().any(|attempt| attempt.started_ms.is_some()));
            if ran {
                spec.declared.after.retain(|after| {
                    self.jobs.contains_key(&after.id) || self.load(after.id).is_some()
                });
            }
            Ok(self.put_job(spec, env, Some(id), held, true, None))
        })();
        result.unwrap_or_else(|message| Response::Error { message })
    }

    fn put_job(
        &mut self,
        mut spec: Spec,
        env: Env,
        existing_id: Option<u64>,
        held: bool,
        retry: bool,
        idempotency: Option<crate::durability::idempotency::Key>,
    ) -> Response {
        if !self.machine_ending
            && let Some(message) = crate::statelog::reserve::refusal()
        {
            self.refused_for_space = true;
            return Response::Error { message };
        }
        let previous = existing_id.and_then(|id| self.load(id));
        let actor = crate::service::access::actor_uid();
        let role = crate::users::role(actor);
        if spec.declared.identity.is_some()
            && !self.submitting_service
            && !(retry
                && previous
                    .as_ref()
                    .is_some_and(|job| job.spec.declared.identity == spec.declared.identity))
        {
            return Response::Error {
                message: crate::services::message(
                    "a Job runs as another user only when a service declaration in /etc/job/services says so",
                ),
            };
        }
        if let Some(bound) = spec.declared.bound_to
            && !self
                .jobs
                .get(&bound)
                .is_some_and(|other| !other.state.terminal())
        {
            return Response::Error {
                message: format!(
                    "--bound-to names Job {bound}, which is not held, queued or running"
                ),
            };
        }
        if spec.declared.state_directory.is_some() && !self.submitting_service {
            return Response::Error {
                message: "a state directory is given only by a service declaration".to_owned(),
            };
        }
        if spec.declared.runtime_directory.is_some() && !self.submitting_service {
            return Response::Error {
                message: "a runtime directory is given only by a service declaration".to_owned(),
            };
        }
        if !spec.declared.listen.is_empty() && !self.submitting_service {
            return Response::Error {
                message: "sockets to listen on are given only by a service declaration".to_owned(),
            };
        }
        if spec.declared.console.is_some()
            && !self.submitting_service
            && !(retry
                && previous
                    .as_ref()
                    .is_some_and(|job| job.spec.declared.console == spec.declared.console))
        {
            return Response::Error {
                message: crate::services::message(
                    "a Job takes a terminal device only as a login service declared in /etc/job/services or as the session it opens",
                ),
            };
        }
        if spec.declared.run_as.is_some()
            && let Some(message) = crate::isolation::subordinate::refusal(&spec.declared)
        {
            return Response::Error {
                message: message.to_owned(),
            };
        }
        if spec.declared.run_as.is_some()
            && crate::isolation::kernel::hidden_by_containment(&spec.cwd)
        {
            return Response::Error {
                message: format!(
                    "a dynamic Job has /tmp, /var/tmp and /dev/shm of its own, which hide the working directory {}; choose one outside them",
                    spec.cwd.display()
                ),
            };
        }
        if let Some(missing) = spec.declared.after.iter().find(|dependency| {
            Some(dependency.id) == existing_id
                || (!self.jobs.contains_key(&dependency.id) && self.load(dependency.id).is_none())
        }) {
            return Response::Error {
                message: format!(
                    "--after names Job {}, which this service does not have",
                    missing.id
                ),
            };
        }
        if let Some(message) = crate::images::views_refusal(&spec.declared) {
            return Response::Error {
                message: message.to_owned(),
            };
        }
        if spec.declared.image.is_some()
            && let Some(message) = crate::images::refusal(&spec.declared)
        {
            return Response::Error {
                message: message.to_owned(),
            };
        }
        if let Some(name) = spec
            .declared
            .as_user
            .clone()
            .filter(|_| !(retry && spec.declared.identity.is_some()))
        {
            if !crate::broker::active() && job_sys::ids::euid() != 0 {
                return Response::Error {
                    message: "--as NAME needs the system service; your own service runs everything as you".to_owned(),
                };
            }
            if matches!(role, crate::users::Role::User(_)) && !self.elevating {
                return Response::Error {
                    message: format!(
                        "{} is not a member of {}; only root and its members run Jobs as another account, others with --elevated where a rule in /etc/job/rules.toml names the account",
                        crate::users::describe(actor),
                        crate::users::ADMIN_GROUP
                    ),
                };
            }
            if spec.declared.run_as.is_some() || spec.declared.identity.is_some() {
                return Response::Error {
                    message: "--as NAME is not combined with --as dynamic or a service identity"
                        .to_owned(),
                };
            }
            match crate::services::identity::resolve(Path::new("/"), &name, &[]) {
                Ok(mut identity) => {
                    let admins = crate::users::group_id(crate::users::ADMIN_GROUP);
                    identity.groups.retain(|group| Some(*group) != admins);
                    spec.declared.identity = Some(Box::new(identity));
                }
                Err(message) => return Response::Error { message },
            }
        }
        if !self.submitting_service
            && !self.elevating
            && spec.declared.identity.is_none()
            && let Some(account) = identity_account(
                retry,
                previous.as_ref().and_then(|job| job.owner),
                actor,
                crate::users::role,
            )
        {
            match crate::services::identity::resolve_uid(std::path::Path::new("/"), account) {
                Ok(mut identity) => {
                    let admins = crate::users::group_id(crate::users::ADMIN_GROUP);
                    identity.groups.retain(|group| Some(*group) != admins);
                    spec.declared.identity = Some(Box::new(identity));
                }
                Err(message) => return Response::Error { message },
            }
        }
        if existing_id.is_some()
            && !previous.as_ref().is_some_and(|job| {
                if retry {
                    job.state.terminal()
                } else {
                    job.state.editable()
                }
            })
        {
            return Response::Error {
                message: crate::lifecycle::message("only held or queued Jobs can be edited"),
            };
        }
        let net_secret = match crate::netsecret::take_for_job(
            &mut spec.declared,
            existing_id.map(|id| self.store.job_dir(id)).as_deref(),
        ) {
            Ok(secret) => secret,
            Err(message) => return Response::Error { message },
        };
        let mut requested = spec.clone();
        let path = spec.queue.as_deref().unwrap_or("default");
        let queue_id = match self.objects.resolve(path) {
            Ok(id) if self.objects.nodes[&id].kind == crate::objects::Kind::Queue => id,
            _ => {
                return Response::Error {
                    message: format!(
                        "there is no queue {path}; create it with: job queue create {path} (legacy: job queue add {path})"
                    ),
                };
            }
        };
        let view = self.objects.view(queue_id);
        let preset_snapshot = match crate::presets::resolve(
            &self.config.presets,
            &self.objects,
            queue_id,
            &mut spec.declared,
        ) {
            Ok(snapshot) => snapshot,
            Err(message) => return Response::Error { message },
        };
        let mut priority_source =
            match crate::admission::resolve(&mut spec.declared.priority, &view.effective) {
                Ok(source) => source,
                Err(message) => return Response::Error { message },
            };
        if let Some(origin) = preset_snapshot
            .as_ref()
            .and_then(|s| s.applied.get("priority"))
        {
            priority_source = Some(origin.clone());
        }
        if let Err(message) =
            crate::admission::bounds(&self.objects, queue_id, spec.declared.priority.unwrap_or(0))
        {
            return Response::Error { message };
        }
        if !view.closed_by.is_empty()
            && (retry
                || previous
                    .as_ref()
                    .is_none_or(|job| job.queue_id != Some(queue_id)))
        {
            return Response::Error {
                message: format!(
                    "queue {path} takes no new jobs: closed by {}",
                    view.closed_by.join(", ")
                ),
            };
        }
        if let Some(message) =
            self.waiting_full_for_attempt(queue_id, retry, previous.as_ref(), actor)
        {
            return Response::Error { message };
        }
        spec.queue = Some(self.objects.path(queue_id));
        let mut resource_sources =
            match crate::resource_policy::resolve(&mut spec.declared, &view.effective) {
                Ok(sources) => sources,
                Err(message) => return Response::Error { message },
            };
        match crate::process_policy::resolve(&mut spec.declared, &view.effective) {
            Ok(sources) => resource_sources.extend(sources),
            Err(message) => return Response::Error { message },
        }
        match crate::security::resolve(&mut spec.declared, &view.effective) {
            Ok(sources) => resource_sources.extend(sources),
            Err(message) => return Response::Error { message },
        }
        match crate::isolation::resolve(&mut spec.declared, &view.effective) {
            Ok(sources) => resource_sources.extend(sources),
            Err(message) => return Response::Error { message },
        }
        match crate::streams::quota::resolve(
            &mut spec.declared,
            &view.effective,
            &self.config.output,
        ) {
            Ok(sources) => resource_sources.extend(sources),
            Err(message) => return Response::Error { message },
        }
        if let Some(snapshot) = &preset_snapshot {
            for (field, origin) in &snapshot.applied {
                if resource_sources.contains_key(field) {
                    resource_sources.insert(field.clone(), origin.clone());
                }
            }
        }
        if let Some(name) = &spec.queue
            && !self.queues.contains_key(name)
        {
            return Response::Error {
                message: format!(
                    "there is no queue {name}; {}; create it with: job queue add {name}",
                    self.queue_names()
                ),
            };
        }
        if let Err(message) = self.resolve_settings(&mut spec) {
            return Response::Error { message };
        }
        if spec.declared.on.is_some()
            && self.objects.ancestors(queue_id).iter().any(|id| {
                crate::pressure::control::local(&self.objects, *id)
                    .iter()
                    .any(|r| r.required)
            })
        {
            return Response::Error {
                message: crate::pressure::message("remote workload PSI is unavailable locally"),
            };
        }
        if let Err(message) = crate::aggregate::available(
            self.tree.as_ref(),
            &crate::aggregate::chain(&self.objects, queue_id),
            spec.declared.on.is_some(),
        ) {
            return Response::Error { message };
        }
        if spec.declared.on.is_none() {
            if let Err(message) = crate::isolation::kernel::admissible(&spec.declared, &spec.cwd) {
                return Response::Error { message };
            }
            if let Err(message) = crate::security::kernel::Prepared::new(
                &spec.declared.security,
                spec.declared.isolation.enters_user_namespace(),
            ) {
                return Response::Error { message };
            }
            if let Err(message) =
                crate::process_policy::kernel::Prepared::new(&spec.declared.process)
            {
                return Response::Error { message };
            }
            for (file, value) in Limits::for_controls(&spec.declared.resources).files() {
                if let Err(message) = crate::io_policy::available(file, value) {
                    return Response::Error { message };
                }
            }
            for (field, source) in &resource_sources {
                if *source == crate::resource_policy::Origin::Compatibility {
                    continue;
                }
                if let Some(file) = crate::resource_policy::kernel_file(field)
                    && self.tree.as_ref().is_none_or(|tree| !tree.supports(file))
                {
                    return Response::Error {
                        message: format!(
                            "{}: {file}",
                            crate::resource_policy::message(
                                "requested resource control is unavailable"
                            )
                        ),
                    };
                }
            }
            if !held
                && let Err(message) = crate::operations::mode::refuse(
                    self.backend,
                    self.config.profile,
                    &spec.declared,
                    &resource_sources,
                )
            {
                return Response::Error { message };
            }
        }
        if spec.argv.is_empty() {
            return Response::Error {
                message: "the command is empty".to_string(),
            };
        }
        if !spec.cwd.is_absolute() || directory_gone(&spec.cwd) {
            return Response::Error {
                message: format!(
                    "the working directory {} does not exist",
                    spec.cwd.display()
                ),
            };
        }
        if let Some(device) = spec
            .declared
            .devices
            .iter()
            .find(|d| !crate::resources::hold_name(d))
        {
            return Response::Error {
                message: format!(
                    "`{device}` is not the name of a hold: use 1 to 64 letters, digits, dots, colons, underscores and dashes"
                ),
            };
        }
        if let Some(name) = &spec.queue {
            match self.queues.get(name) {
                None => {
                    return Response::Error {
                        message: format!(
                            "there is no queue {name}; {}; create it with: job queue add {name}",
                            self.queue_names()
                        ),
                    };
                }
                Some(queue) if queue.draining => {
                    return Response::Error {
                        message: format!(
                            "queue {name} is being removed and takes no new jobs; it ends when its last job ends"
                        ),
                    };
                }
                Some(_) => {}
            }
        }
        let key = estimate::history_key(&spec);
        let reservation = self.reserve(&spec, &env);
        for ancestor in self.objects.ancestors(queue_id) {
            for (key, need) in [
                ("cores_milli", reservation.vector.cores_milli),
                ("memory", reservation.vector.memory),
            ] {
                if let Some(cap) = self.objects.nodes[&ancestor]
                    .config
                    .get(key)
                    .and_then(|v| v.as_u64())
                    && need > cap
                {
                    return Response::Error {
                        message: format!(
                            "request {need} exceeds {key} admission budget {cap} at {}",
                            self.objects.path(ancestor)
                        ),
                    };
                }
            }
        }
        for (key, need, cap) in [
            (
                "cores_milli",
                reservation.vector.cores_milli,
                self.pool.cores_milli,
            ),
            ("memory", reservation.vector.memory, self.pool.memory),
            ("pids", reservation.vector.pids, self.pool.pids),
        ] {
            if need > cap {
                return Response::Error {
                    message: format!(
                        "{}: {key} {need} > {cap}",
                        crate::admission::message("the request exceeds the pool")
                    ),
                };
            }
        }
        if let Some(declared) = spec.declared.disk.filter(|_| spec.declared.on.is_none()) {
            let (room, mount) = self.disk_context(&spec.cwd);
            if declared > room {
                return Response::Error {
                    message: format!(
                        "this job declares {} of disk; {} has {} free above its floor",
                        format_bytes(declared),
                        mount.map_or_else(
                            || "its filesystem".to_string(),
                            |m| m.display().to_string()
                        ),
                        format_bytes(room)
                    ),
                };
            }
        }
        if let Some(excess) = reservation.vector.first_excess(self.pool) {
            return Response::Error {
                message: format!(
                    "this job needs {excess}; declare less, or run it on a larger host"
                ),
            };
        }
        let id = match existing_id.map_or_else(|| self.ids.take(&self.store), Ok) {
            Ok(id) => id,
            Err(e) => {
                return Response::Error {
                    message: format!("cannot allocate a job id: {e}"),
                };
            }
        };
        if net_secret.is_some() {
            let path = crate::netsecret::private_path(&self.store.job_dir(id));
            spec.declared.net_secret_file = Some(path.clone());
            requested.declared.net_secret_file = Some(path);
        }
        let preempted_attempts = previous.as_ref().map_or(0, |job| {
            job.preempted_attempts + u64::from(job.preempted_for.is_some())
        });
        let job = Job {
            preempted_for: None,
            preempted_attempts,
            owner: owner_of_attempt(retry, previous.as_ref().and_then(|job| job.owner), actor),
            dynamic: None,
            durability: crate::durability::idempotency::record(
                idempotency.as_ref(),
                previous.as_ref(),
            ),
            output_mode: Some(if spec.declared.terminal.is_some() {
                crate::streams::Mode::Pty
            } else {
                crate::streams::Mode::Pipe
            }),
            preset_snapshot,
            guard: Vec::new(),
            marks: Vec::new(),
            priority_source,
            admission_snapshot: None,
            priority_changes: previous
                .as_ref()
                .filter(|_| !retry)
                .map_or_else(Vec::new, |job| job.priority_changes.clone()),
            resource_sources,
            applied_resources: Default::default(),
            workload_cgroup: None,
            aggregate_domains: Vec::new(),
            suspension: Default::default(),
            timing: Default::default(),
            attempt: match previous.as_ref() {
                Some(job) if retry => match job.attempt.checked_add(1) {
                    Some(attempt) => attempt,
                    None => {
                        return Response::Error {
                            message: crate::lifecycle::message("attempt counter exhausted"),
                        };
                    }
                },
                Some(job) => job.attempt,
                None => 1,
            },
            attempt_submitted_ms: if retry {
                Some(now_ms())
            } else {
                previous
                    .as_ref()
                    .and_then(|job| job.attempt_submitted_ms)
                    .or_else(|| Some(now_ms()))
            },
            submitted_spec: match &previous {
                Some(job) => job.submitted_spec.clone(),
                None => Some(requested.clone()),
            },
            requested_spec: Some(requested),
            effective_spec: None,
            released_ms: if held {
                None
            } else if retry {
                Some(now_ms())
            } else {
                previous
                    .as_ref()
                    .and_then(|job| job.released_ms)
                    .or_else(|| Some(now_ms()))
            },
            policy: self.config.profile,
            queue_id: Some(queue_id),
            id,
            log: self.store.log_file(id),
            spec,
            key,
            reservation,
            backend: self.backend,
            state: if held { State::Held } else { State::Queued },
            submitted_ms: previous
                .as_ref()
                .map_or_else(now_ms, |job| job.submitted_ms),
            started_ms: None,
            finished_ms: None,
            shim_pid: None,
            shim_start_ticks: None,
            supervisor_boot_id: None,
            termination_deadline_ms: None,
            waited_for: None,
            restart_at_ms: None,
            stop: None,
            result: None,
            usage: Default::default(),
            link: None,
            network: None,
        };
        if let Err(message) = crate::admission::fair::validate_job(&self.objects, &job) {
            return Response::Error { message };
        }
        let idempotency = idempotency.filter(|_| previous.is_none());
        if let Some(key) = &idempotency
            && let Err(e) = crate::durability::idempotency::reserve(&self.store, key, id)
        {
            return Response::Error {
                message: format!("cannot record the job: {e}"),
            };
        }
        crate::durability::failpoint("submit-after-index");
        if let Err(e) = self.store.publish_submission(
            &job,
            &env,
            previous.is_some(),
            retry,
            net_secret.as_deref(),
        ) {
            if let Some(key) = &idempotency {
                crate::durability::idempotency::release(&self.store, key);
            }
            return Response::Error {
                message: format!("cannot record the job: {e}"),
            };
        }
        crate::durability::failpoint("submit-after-publish");
        self.jobs.insert(id, job);
        self.admit_briefly(now_ms());
        match self.load(id) {
            Some(job) => Response::Submitted { job },
            None => Response::Error {
                message: format!("job {id} was not recorded"),
            },
        }
    }

    fn load(&self, id: u64) -> Option<Job> {
        let mut job = self
            .jobs
            .get(&id)
            .cloned()
            .or_else(|| self.store.load_job(id))?;
        self.learn_start(&mut job);
        job.update_timing(now_ms());
        Some(job)
    }

    fn learn_start(&self, job: &mut Job) {
        if job.started_ms.is_none() && job.state.active() && job.state != State::Starting {
            job.started_ms = crate::durability::launch::confirmed_at(&self.store, job);
        }
    }

    fn publish_start(&self, job: &mut Job) {
        if job.started_ms.is_none() {
            self.learn_start(job);
            if job.started_ms.is_some() {
                crate::clientif::index::learned(&self.store, job);
            }
        }
    }

    fn request_freezer(&mut self, id: u64, frozen: bool) -> Result<(), String> {
        let mut job = self
            .load(id)
            .ok_or_else(|| crate::freezer::message("no such control target"))?;
        if !matches!(job.state, State::Running | State::Suspended) {
            return Err(crate::freezer::message(
                "only running or suspended Jobs can be controlled",
            ));
        }
        let path = self
            .cgroup(id)
            .filter(|path| Some(path) == job.workload_cgroup.as_ref())
            .filter(|_| job.spec.declared.on.is_none())
            .ok_or_else(|| {
                crate::freezer::message("suspension requires a local cgroup v2 workload")
            })?;
        crate::freezer::observed(&path).map_err(|e| e.to_string())?;
        crate::freezer::requested(&path).map_err(|e| e.to_string())?;
        if job.suspension.requested != frozen || job.suspension.generation == 0 {
            job.suspension.generation = job
                .suspension
                .generation
                .checked_add(1)
                .ok_or_else(|| crate::freezer::message("invalid cgroup freezer value"))?;
        }
        job.suspension.requested = frozen;
        job.suspension.pending = true;
        job.suspension.error = None;
        job.suspension.actor_uid = Some(crate::service::access::actor_uid());
        self.store.save_job(&job).map_err(|e| e.to_string())?;
        self.jobs.insert(id, job);
        self.reconcile_freezer(id, now_ms());
        Ok(())
    }

    fn reconcile_freezer(&mut self, id: u64, now: u64) {
        let Some(mut job) = self.jobs.get(&id).cloned() else {
            return;
        };
        if !job.state.active() || job.spec.declared.on.is_some() {
            return;
        }
        let Some(path) = job
            .workload_cgroup
            .clone()
            .filter(|path| Some(path) == self.cgroup(id).as_ref())
        else {
            return;
        };
        if job.started_ms.is_none() {
            self.publish_start(&mut job);
            if job.started_ms.is_some() {
                self.jobs.insert(id, job.clone());
            }
        }
        let before = (job.state.clone(), job.suspension.clone());
        let update = (|| -> io::Result<()> {
            let local = crate::freezer::requested(&path)?;
            if (job.suspension.pending || job.suspension.requested)
                && local != job.suspension.requested
            {
                crate::freezer::write(&path, job.suspension.requested)?;
                job.suspension.pending = true;
            }
            let frozen = crate::freezer::observed(&path)?;
            job.suspension.observe(frozen, now);
            if job.suspension.pending && frozen == job.suspension.requested {
                job.suspension.pending = false;
            }
            if matches!(job.state, State::Running | State::Suspended) {
                job.state = if frozen {
                    State::Suspended
                } else {
                    State::Running
                };
            }
            Ok(())
        })();
        job.suspension.error = update.err().map(|error| {
            format!(
                "{}: {error}",
                crate::freezer::message("request saved; kernel control failed")
            )
        });
        if before != (job.state.clone(), job.suspension.clone()) {
            job.update_timing(now);
            if let Err(error) = self.store.save_job(&job) {
                job.suspension.error = Some(format!(
                    "{}: {error}",
                    crate::freezer::message("kernel state changed; recording failed")
                ));
            }
            self.jobs.insert(id, job);
        }
    }

    fn running_ids(&self) -> Vec<u64> {
        self.jobs
            .values()
            .filter(|j| j.state.active())
            .map(|j| j.id)
            .collect()
    }

    fn current_memory(&self, id: u64) -> u64 {
        match (&self.tree, self.backend) {
            (Some(_), Backend::Cgroup) => self
                .cgroup(id)
                .map_or(0, |path| Tree::memory_current(&path)),
            _ => self.watched.get(&id).map_or(0, |w| w.memory),
        }
    }

    fn current_written(&self, id: u64) -> u64 {
        match (&self.tree, self.backend) {
            (Some(_), Backend::Cgroup) => self.cgroup(id).map_or(0, |path| Tree::written(&path)),
            _ => self.watched.get(&id).map_or(0, |w| w.written),
        }
    }

    fn waiting_full_for_attempt(
        &self,
        queue_id: u64,
        retry: bool,
        previous: Option<&Job>,
        actor: u32,
    ) -> Option<String> {
        let owner =
            owner_of_attempt(retry, previous.and_then(|job| job.owner), actor).unwrap_or(actor);
        self.waiting_full(queue_id, owner, previous.map(|job| job.id))
    }

    fn waiting_full(&self, queue_id: u64, owner: u32, replaced: Option<u64>) -> Option<String> {
        self.objects
            .ancestors(queue_id)
            .into_iter()
            .find_map(|ancestor| {
                let cap = self.objects.nodes[&ancestor]
                    .config
                    .get("max_waiting_per_user")
                    .and_then(|v| v.as_u64())?;
                let waiting = self
                    .jobs
                    .values()
                    .filter(|j| {
                        Some(j.id) != replaced
                            && matches!(j.state, State::Queued | State::Held)
                            && j.owner == Some(owner)
                            && j.queue_id.is_some_and(|q| self.objects.within(q, ancestor))
                    })
                    .count() as u64;
                (waiting >= cap).then(|| {
                format!(
                    "{} already holds {waiting} waiting Jobs of {}; max-waiting-per-user is {cap}",
                    self.objects.path(ancestor),
                    crate::users::describe(owner)
                )
            })
            })
    }

    fn dependency_wait(&self, job: &Job) -> Option<String> {
        job.spec.declared.after.iter().find_map(|dependency| {
            let other = self.jobs.get(&dependency.id).cloned();
            let other = other.or_else(|| self.load(dependency.id))?;
            if dependency.started {
                return (!matches!(other.state, State::Running | State::Suspended))
                    .then(|| format!("waiting for Job {} to run", dependency.id));
            }
            (!other.state.terminal()).then(|| format!("waiting for Job {} to end", dependency.id))
        })
    }

    fn unmet_dependency(&self, job: &Job) -> Option<String> {
        if job
            .spec
            .declared
            .deadline_ms
            .is_some_and(|deadline| now_ms() > deadline)
        {
            return Some("its deadline passed before it could start".to_owned());
        }
        job.spec.declared.after.iter().find_map(|dependency| {
            match self
                .jobs
                .get(&dependency.id)
                .cloned()
                .or_else(|| self.load(dependency.id))
            {
                None => Some(format!(
                    "Job {} it waits for was removed before this one started",
                    dependency.id
                )),
                Some(other) if dependency.started => (other.state.terminal()
                    && self.restarts.waits(other.id).is_none())
                .then(|| {
                    format!(
                        "Job {} it waits for ended {}; --after-started starts it only while that one runs",
                        dependency.id,
                        crate::clientif::spell::state(&other)
                    )
                }),
                Some(other) if !dependency.any && other.state.terminal() && !other.succeeded() => {
                    Some(format!(
                        "Job {} it waits for ended {}; --after starts it only after a success",
                        dependency.id,
                        crate::clientif::spell::state(&other)
                    ))
                }
                Some(_) => None,
            }
        })
    }

    fn retry_failed(&mut self) {
        for (id, attempt) in std::mem::take(&mut self.launches.retries) {
            self.refused_for_space = false;
            match self.retry(id, attempt, false, None, None, false) {
                Response::RetryPending => self.launches.retries.push((id, attempt)),
                Response::Error { .. } if self.refused_for_space => {
                    self.launches.retries.push((id, attempt));
                }
                Response::Error { message } => crate::service::log::warning(&format!(
                    "job {id}: the automatic retry after attempt {attempt} was not made: {message}"
                )),
                _ => {}
            }
        }
    }

    /// The ended Jobs that unfinished work still refers to.
    ///
    fn needed_ended(&self) -> std::collections::BTreeSet<u64> {
        self.jobs
            .values()
            .filter(|job| !job.state.terminal())
            .flat_map(|job| job.spec.declared.after.iter().map(|after| after.id))
            .chain(self.launches.retries.iter().map(|(id, _)| *id))
            .chain(self.restarts.ids())
            .collect()
    }

    fn restart_ended(&mut self, now: u64) {
        for (id, attempt) in self.restarts.due(now) {
            if self.load(id).is_none_or(|job| self.outlives_bound(&job)) {
                self.restarts.forget(id);
                continue;
            }
            self.refused_for_space = false;
            match self.retry(id, attempt, false, None, None, false) {
                Response::RetryPending => self.restarts.later(id, attempt, now),
                Response::Error { .. } if self.refused_for_space => {
                    self.restarts.later(id, attempt, now);
                }
                Response::Error { message } => {
                    self.restarts.forget(id);
                    crate::service::log::warning(&format!(
                        "job {id}: not started again after attempt {attempt}: {message}"
                    ));
                }
                _ => {}
            }
        }
    }

    fn outlives_bound(&self, job: &Job) -> bool {
        job.spec.declared.bound_to.is_some_and(|bound| {
            self.jobs
                .get(&bound)
                .is_none_or(|other| other.state.terminal())
        })
    }

    fn drop_unmet_dependencies(&mut self, now: u64) {
        let unmet: Vec<(u64, String)> = self
            .jobs
            .values()
            .filter(|job| matches!(job.state, State::Queued | State::Held))
            .filter_map(|job| self.unmet_dependency(job).map(|reason| (job.id, reason)))
            .collect();
        for (id, reason) in unmet {
            if let Some(job) = self.jobs.get_mut(&id) {
                job.state = State::Running;
            }
            self.finalize(
                id,
                ShimResult {
                    start_error: Some(reason),
                    finished_ms: now,
                    ..ShimResult::default()
                },
                now,
            );
        }
    }

    fn admissible_now(&self, job: &Job) -> Result<(), (String, bool)> {
        if let Some(reason) = self.dependency_wait(job) {
            return Err((reason, false));
        }
        crate::integrations::guard::gate(&job.guard).map_err(|reason| (reason, false))?;
        crate::integrations::actions::gate(&job.marks, job.attempt)
            .map_err(|reason| (reason, false))?;
        self.pressure_control
            .gate(&self.objects, &self.jobs, job)
            .map_err(|reason| (reason, false))?;
        crate::admission::fair::validate_job(&self.objects, job)
            .map_err(|reason| (reason, false))?;
        if let Some(error) = &self.ordering_error {
            return Err((error.clone(), false));
        }
        if let Some(queue) = job.queue_id {
            crate::admission::bounds(
                &self.objects,
                queue,
                job.spec.declared.priority.unwrap_or(0),
            )
            .map_err(|error| (error, false))?;
        }
        if self.update_pending() {
            return Err((
                crate::resource_update::message("resource update is pending"),
                false,
            ));
        }
        if self.cancellations.values().any(|op| {
            !op.complete
                && op
                    .selection
                    .members
                    .iter()
                    .any(|member| member.id == job.id && member.attempt == job.attempt)
        }) {
            return Err((
                crate::cancellation::message("cancellation is pending"),
                false,
            ));
        }
        if job.spec.declared.on.is_none() {
            for (file, value) in Limits::for_job(job).files() {
                crate::io_policy::available(file, value).map_err(|reason| (reason, false))?;
            }
        }
        if let Some(id) = job.queue_id {
            crate::aggregate::available(
                self.tree.as_ref(),
                &crate::aggregate::chain(&self.objects, id),
                job.spec.declared.on.is_some(),
            )
            .map_err(|message| (message, false))?;
            for ancestor in self.objects.ancestors(id) {
                let node = &self.objects.nodes[&ancestor];
                if node.paused {
                    return Err((
                        format!("admission paused by {}", self.objects.path(ancestor)),
                        false,
                    ));
                }
                if let Some(cap) = node.config.get("max_running").and_then(|v| v.as_u64()) {
                    let running = self
                        .jobs
                        .values()
                        .filter(|j| {
                            j.state.active()
                                && j.queue_id.is_some_and(|q| self.objects.within(q, ancestor))
                        })
                        .count() as u64;
                    if running >= cap {
                        return Err((
                            format!("max-running {cap} at {}", self.objects.path(ancestor)),
                            true,
                        ));
                    }
                }
                if let Some(cap) = node
                    .config
                    .get("max_running_per_user")
                    .and_then(|v| v.as_u64())
                {
                    let running = self
                        .jobs
                        .values()
                        .filter(|j| {
                            j.state.active()
                                && j.owner == job.owner
                                && j.queue_id.is_some_and(|q| self.objects.within(q, ancestor))
                        })
                        .count() as u64;
                    if running >= cap {
                        return Err((
                            format!(
                                "max-running-per-user {cap} at {}",
                                self.objects.path(ancestor)
                            ),
                            true,
                        ));
                    }
                }
                for (key, needed) in [
                    ("cores_milli", job.reservation.vector.cores_milli),
                    ("memory", job.reservation.vector.memory),
                ] {
                    if let Some(cap) = node.config.get(key).and_then(|v| v.as_u64()) {
                        let used = self
                            .jobs
                            .values()
                            .filter(|j| {
                                j.state.active()
                                    && j.queue_id.is_some_and(|q| self.objects.within(q, ancestor))
                            })
                            .fold(needed, |sum, j| {
                                sum.saturating_add(if key == "memory" {
                                    j.reservation.vector.memory
                                } else {
                                    j.reservation.vector.cores_milli
                                })
                            });
                        if used > cap {
                            return Err((
                                format!(
                                    "{key} admission budget {cap} at {}",
                                    self.objects.path(ancestor)
                                ),
                                needed <= cap,
                            ));
                        }
                    }
                }
            }
        }
        let meminfo = self.pass_memory.get().unwrap_or_else(host::read_meminfo);
        let growth: u64 = self
            .running_ids()
            .iter()
            .map(|&id| {
                let reserved = self.jobs[&id].reservation.vector.memory;
                reserved.saturating_sub(self.current_memory(id))
            })
            .sum();
        let memory_room = (if job.policy.legacy() {
            meminfo.room_above_floor()
        } else {
            meminfo.available
        })
        .saturating_sub(growth);
        if job.reservation.vector.memory > memory_room {
            let released: u64 = self
                .running_ids()
                .iter()
                .map(|&id| {
                    self.jobs[&id]
                        .reservation
                        .vector
                        .memory
                        .max(self.current_memory(id))
                })
                .sum();
            return Err((
                format!(
                    "host memory: {} available for jobs, it needs {}",
                    format_bytes(memory_room),
                    format_bytes(job.reservation.vector.memory)
                ),
                memory_room + released >= job.reservation.vector.memory,
            ));
        }
        if job.spec.declared.disk.is_none() || job.spec.declared.on.is_some() {
            return Ok(());
        }
        let (disk_room, mount) = self.disk_context(&job.spec.cwd);
        let pending: u64 = self
            .running_ids()
            .iter()
            .filter(|&&id| self.jobs[&id].spec.declared.disk.is_some())
            .filter(|&&id| self.disk_context(&self.jobs[&id].spec.cwd).1 == mount)
            .map(|&id| {
                self.jobs[&id]
                    .reservation
                    .disk
                    .saturating_sub(self.current_written(id))
            })
            .sum();
        let disk_room = disk_room.saturating_sub(pending);
        if job.reservation.disk > disk_room {
            return Err((
                format!(
                    "disk on {}: {} free for jobs, it declared {}",
                    mount.map_or_else(|| "its filesystem".to_string(), |m| m.display().to_string()),
                    format_bytes(disk_room),
                    format_bytes(job.reservation.disk)
                ),
                disk_room + pending >= job.reservation.disk,
            ));
        }
        Ok(())
    }

    fn wait_reason(&self, job: &Job, admissible: &Result<(), (String, bool)>) -> String {
        if let Err((reason, _)) = admissible {
            return reason.clone();
        }
        let running: Vec<&Job> = self.jobs.values().filter(|j| j.state.active()).collect();
        let used = running.iter().fold(job.reservation.vector, |sum, j| {
            sum.add(j.reservation.vector)
        });
        let holders = |held: &dyn Fn(&Job) -> bool| -> String {
            running
                .iter()
                .filter(|j| held(j))
                .map(|j| j.id.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        if let Some(device) = job
            .reservation
            .devices
            .iter()
            .find(|d| running.iter().any(|j| j.reservation.devices.contains(d)))
        {
            return format!(
                "{device} held by job {}",
                holders(&|j| j.reservation.devices.contains(device))
            );
        }
        if used.cores_milli > self.pool.cores_milli {
            return format!(
                "cores held by jobs {}",
                holders(&|j| j.reservation.vector.cores_milli > 0)
            );
        }
        if used.memory > self.pool.memory {
            return format!(
                "memory held by jobs {}",
                holders(&|j| j.reservation.vector.memory > 0)
            );
        }
        if used.pids > self.pool.pids {
            return format!(
                "processes held by jobs {}",
                holders(&|j| j.reservation.vector.pids > 0)
            );
        }
        let earlier: Vec<String> = self
            .jobs
            .values()
            .filter(|j| j.state == State::Queued && j.id < job.id)
            .map(|j| j.id.to_string())
            .collect();
        format!("jobs queued before it: {}", earlier.join(", "))
    }

    fn admit(&mut self, now: u64) {
        self.admit_within(now, 0, false);
    }

    fn admit_briefly(&mut self, now: u64) {
        self.admit_within(now, crate::pacing::STARTS_PER_PASS, true);
    }

    fn admit_later(&mut self, now: u64) {
        self.admit_within(now, 0, true);
    }

    pub fn idle_now(&self) -> bool {
        if self.update_pending()
            || self.resource_worker.is_some()
            || self.restarts.waiting()
            || self
                .cancellations
                .values()
                .any(|operation| !operation.complete)
            || crate::removal::pending(&self.store)
        {
            return false;
        }
        self.jobs.values().all(|job| match &job.state {
            State::Held => true,
            State::Queued => job.queue_id.is_some_and(|queue| {
                self.objects.ancestors(queue).iter().any(|ancestor| {
                    self.objects
                        .nodes
                        .get(ancestor)
                        .is_some_and(|node| node.paused)
                })
            }),
            state => state.terminal(),
        })
    }

    fn admit_within(&mut self, now: u64, starts: u32, brief: bool) {
        self.launches.begin(starts, brief);
        self.pass_memory.set(Some(host::read_meminfo()));
        self.admit_pass(now);
        self.pass_memory.set(None);
        self.finish_starts(now);
        self.launches.settle();
    }

    fn wait_turn(&mut self, id: u64) {
        if let Some(job) = self.jobs.get_mut(&id) {
            self.launches.wait_turn(id, &mut job.waited_for);
        }
    }

    fn admit_pass(&mut self, now: u64) {
        self.drop_unmet_dependencies(now);
        let no_space = crate::statelog::reserve::refusal();
        if no_space.is_none() {
            self.retry_failed();
            self.restart_ended(now);
        }
        self.pressure_control.checkpoint(
            &self.store,
            &self.objects,
            &self.jobs,
            &self.config.pressure,
            self.tree.as_ref().map(|t| t.jobs()).as_deref(),
            &self.boot_id,
        );
        if self.refresh_ordering().is_err() {
            return;
        }
        let waits = if self.update_pending() {
            Some(crate::resource_update::message(
                "resource update is pending",
            ))
        } else {
            no_space
        };
        if let Some(reason) = waits {
            for job in self
                .jobs
                .values_mut()
                .filter(|job| job.state == State::Queued)
            {
                if job.waited_for.as_ref() != Some(&reason) {
                    job.waited_for = Some(reason.clone());
                }
                self.predicted_starts.insert(job.id, None);
            }
            return;
        }
        let stranded: Vec<(u64, PathBuf)> = self
            .jobs
            .values()
            .filter(|j| j.state == State::Queued && directory_gone(&j.spec.cwd))
            .map(|j| (j.id, j.spec.cwd.clone()))
            .collect();
        for (id, cwd) in stranded {
            if let Some(job) = self.jobs.get_mut(&id) {
                job.stop = Some(Stop {
                    kind: StopKind::WorkingDirectoryGone,
                    line: format!(
                        "did not start: its working directory {} no longer exists",
                        cwd.display()
                    ),
                });
            }
            self.finalize(
                id,
                ShimResult {
                    finished_ms: now,
                    ..ShimResult::default()
                },
                now,
            );
        }
        self.settle_guards(now);
        if crate::admission::enabled(&self.objects, &self.jobs) {
            self.admit_ordered(now);
            return;
        }
        if !self.config.profile.legacy() {
            self.admit_ordinary(now);
            return;
        }
        loop {
            let mut reasons: HashMap<u64, String> = HashMap::new();
            let running: Vec<Occupant> = self
                .jobs
                .values()
                .filter(|j| j.state.active())
                .map(|j| {
                    let start = j.durability.admitted_ms.or(j.started_ms).unwrap_or(now);
                    Occupant {
                        need: j.reservation.vector,
                        devices: j.reservation.devices.clone(),
                        start,
                        end: j
                            .reservation
                            .predicted_ms
                            .map(|p| schedule::extended_end(start, p, now)),
                        queue: j.spec.queue.clone(),
                    }
                })
                .collect();
            let mut waiting: Vec<_> = self
                .jobs
                .values()
                .filter(|j| j.state == State::Queued)
                .collect();
            waiting.sort_by_key(|j| (j.waiting_since(), j.id));
            let queued: Vec<Candidate> = waiting
                .into_iter()
                .map(|j| (j, self.admissible_now(j)))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|(j, admissible)| {
                    let candidate = Candidate {
                        id: j.id,
                        need: j.reservation.vector,
                        devices: j.reservation.devices.clone(),
                        duration: j.reservation.predicted_ms,
                        admissible_now: admissible.is_ok(),
                        holds_place: admissible
                            .as_ref()
                            .err()
                            .is_none_or(|(_, relievable)| *relievable),
                        queue: j.spec.queue.clone(),
                    };
                    reasons.insert(j.id, self.wait_reason(j, &admissible));
                    candidate
                })
                .collect();
            let plan = schedule::plan(now, self.pool, &self.lanes(), &running, &queued);
            self.predicted_starts = plan
                .iter()
                .map(|planned| {
                    let start = match planned.placement {
                        Placement::Now => Some(now),
                        Placement::At(t) => Some(t),
                        Placement::AfterUnknownEnd => None,
                    };
                    (planned.id, start)
                })
                .collect();
            for planned in &plan {
                if planned.placement == Placement::Now {
                    continue;
                }
                let reason = match planned.hold {
                    Some(hold) => self.queue_reason(planned.id, hold),
                    None => reasons.remove(&planned.id),
                };
                if let (Some(job), Some(reason)) = (self.jobs.get_mut(&planned.id), reason)
                    && job.waited_for.as_ref() != Some(&reason)
                {
                    job.waited_for = Some(reason);
                }
            }
            let Some(id) = plan
                .into_iter()
                .find(|p| p.placement == Placement::Now)
                .map(|p| p.id)
            else {
                break;
            };
            if !self.launches.take() {
                self.wait_turn(id);
                break;
            }
            self.start(id, now);
        }
    }

    fn admit_ordinary(&mut self, now: u64) {
        self.predicted_starts.clear();
        let mut queued = self
            .jobs
            .values()
            .filter(|j| j.state == State::Queued)
            .map(|j| j.id)
            .collect::<Vec<_>>();
        queued.sort_by_key(|id| (self.jobs[id].waiting_since(), *id));
        for id in queued {
            let job = &self.jobs[&id];
            let admissible = self.admissible_now(job);
            let used = self
                .jobs
                .values()
                .filter(|j| j.state.active())
                .fold(job.reservation.vector, |sum, j| {
                    sum.add(j.reservation.vector)
                });
            let device_busy = self.jobs.values().filter(|j| j.state.active()).any(|j| {
                j.reservation
                    .devices
                    .iter()
                    .any(|device| job.reservation.devices.contains(device))
            });
            let reason = match admissible {
                Err((reason, _)) => Some(reason),
                Ok(()) if !used.fits_within(self.pool) || device_busy => {
                    Some(self.wait_reason(job, &Ok(())))
                }
                Ok(()) => None,
            };
            if let Some(reason) = reason {
                if let Some(job) = self.jobs.get_mut(&id)
                    && job.waited_for.as_ref() != Some(&reason)
                {
                    job.waited_for = Some(reason);
                }
            } else if self.launches.take() {
                self.start(id, now);
            } else {
                self.wait_turn(id);
                if self.launches.brief() {
                    break;
                }
            }
        }
    }

    fn admit_ordered(&mut self, now: u64) {
        loop {
            let plan = self.ordered_plan(now);
            self.predicted_starts = plan.iter().map(|d| (d.id, d.start)).collect();
            for decision in &plan {
                if let Some(reason) = &decision.reason
                    && let Some(job) = self.jobs.get_mut(&decision.id)
                    && job.waited_for.as_ref() != Some(reason)
                {
                    job.waited_for = Some(reason.clone());
                }
            }
            let Some(decision) = plan.into_iter().find(|d| d.start == Some(now)) else {
                break;
            };
            if !self.launches.take() {
                self.wait_turn(decision.id);
                break;
            }
            self.start_planned(decision.id, now, Some(&decision));
        }
        let _ = self.refresh_ordering();
    }

    fn start(&mut self, id: u64, now: u64) {
        self.start_planned(id, now, None);
    }

    fn start_planned(
        &mut self,
        id: u64,
        now: u64,
        decision: Option<&crate::admission::planner::Decision>,
    ) {
        let Some(mut job) = self.jobs.get(&id).cloned() else {
            return;
        };
        self.launches.turn_came(id, &mut job.waited_for);
        self.clean_domains();
        if crate::admission::ordered(&self.objects, &job)
            || !self.pressure_control.views(&self.objects, &job).is_empty()
        {
            job.admission_snapshot = Some(match decision {
                Some(decision) => self.explain_planned(&job, Some(decision)),
                None => self.explain(&job),
            });
        }
        let Some(queue_id) = job.queue_id else {
            return;
        };
        job.aggregate_domains = crate::aggregate::chain(&self.objects, queue_id);
        job.dynamic = None;
        if job.spec.declared.run_as.is_some() {
            let used: std::collections::BTreeSet<u32> = self
                .jobs
                .values()
                .filter(|other| other.id != id && other.state.active())
                .filter_map(|other| other.dynamic.map(|dynamic| dynamic.uid))
                .collect();
            let mut released = crate::isolation::subordinate::Released::new();
            for other in self.jobs.values().filter(|other| other.state.terminal()) {
                if let (Some(dynamic), Some(at)) = (other.dynamic, other.finished_ms) {
                    let last = released.entry(dynamic.uid).or_insert(at);
                    *last = (*last).max(at);
                }
            }
            let chosen = if crate::broker::active() || job_sys::ids::euid() == 0 {
                crate::isolation::subordinate::pick_from_pool(&used, &released, |uid| {
                    crate::users::by_uid(uid).is_some()
                })
                .ok_or_else(|| {
                    "every uid of the dynamic pool is in use by a running Job or known to the name service"
                        .to_owned()
                })
            } else {
                crate::isolation::subordinate::pick_subordinate(&used, &released)
            };
            match chosen {
                Ok(dynamic) => job.dynamic = Some(dynamic),
                Err(message) => {
                    job.state = State::Running;
                    self.jobs.insert(id, job);
                    self.finalize(
                        id,
                        ShimResult {
                            start_error: Some(message),
                            finished_ms: now,
                            ..Default::default()
                        },
                        now,
                    );
                    return;
                }
            }
        }
        job.state = State::Starting;
        job.workload_cgroup = cgroup_of(&self.tree, &job);
        job.started_ms = None;
        job.durability.admitted_ms = Some(now);
        job.supervisor_boot_id = Some(self.boot_id.clone());
        job.effective_spec = Some(job.spec.clone());
        job.durability.launch_gated = true;
        if let Err(error) = self.store.save_job_unsynced(&job) {
            self.finalize(
                id,
                ShimResult {
                    start_error: Some(error.to_string()),
                    finished_ms: now,
                    ..Default::default()
                },
                now,
            );
            return;
        }
        self.jobs.insert(id, job);
        self.launches.batch.push(id);
    }

    fn finish_starts(&mut self, now: u64) {
        let batch = std::mem::take(&mut self.launches.batch);
        if batch.is_empty() {
            return;
        }
        let synced = self.store.sync_job_records(&batch, false).and_then(|()| {
            crate::durability::failpoint("launch-after-starting");
            self.checkpoint_ordering()
        });
        if let Err(error) = synced {
            for id in batch {
                self.finalize(
                    id,
                    ShimResult {
                        start_error: Some(error.to_string()),
                        finished_ms: now,
                        ..Default::default()
                    },
                    now,
                );
            }
            return;
        }
        let mut spawned = Vec::new();
        for id in batch {
            if let Some(launched) = self.launch(id, now) {
                spawned.push(launched);
            }
        }
        if spawned.is_empty() {
            return;
        }
        let ids: Vec<u64> = spawned.iter().map(|(job, _, _)| job.id).collect();
        let recorded = self.store.sync_job_records(&ids, true);
        for (job, handle, gate) in spawned {
            let id = job.id;
            let confirmed = recorded
                .as_ref()
                .map_err(|error| io::Error::new(error.kind(), error.to_string()))
                .and_then(|()| {
                    crate::durability::failpoint("launch-after-identity");
                    gate.open()
                });
            match confirmed {
                Ok(()) => {
                    self.supervisors.insert(id, handle);
                    self.jobs.insert(id, job);
                    crate::service::idle::launched();
                }
                Err(error) => {
                    let _ = handle.signal(libc::SIGKILL);
                    self.jobs.insert(id, job);
                    self.unstarted(id, &error.to_string(), now);
                }
            }
        }
    }

    fn launch(
        &mut self,
        id: u64,
        now: u64,
    ) -> Option<(Job, crate::process::Handle, crate::durability::launch::Gate)> {
        let mut job = self.jobs.get(&id).cloned()?;
        let env = match crate::migration::aside::environment(&self.store, id) {
            Ok(Some(env)) => env,
            missing => {
                job.state = State::Running;
                self.jobs.insert(id, job);
                let said =
                    |text: &str| crate::migration::message(text).replace("{id}", &id.to_string());
                match missing {
                    Err(error) => {
                        let reason = said(
                            "the environment stored for this Job cannot be read: {error}; job retry {id} --current-env starts it with the environment you run that command in",
                        );
                        self.unstarted(id, &reason.replace("{error}", &error.to_string()), now);
                    }
                    Ok(_) => {
                        let result = ShimResult {
                            start_error: Some(said(
                                "the environment stored for this Job is damaged or missing, so the command was not started; job retry {id} --current-env starts it with the environment you run that command in",
                            )),
                            finished_ms: now,
                            ..ShimResult::default()
                        };
                        self.finalize(id, result, now);
                    }
                }
                return None;
            }
        };
        match self.connect(&mut job) {
            Ok(link) => {
                if link != job.link || job.network.is_some() {
                    job.link = link;
                    let _ = self.store.save_job(&job);
                    self.jobs.insert(id, job.clone());
                }
            }
            Err(e) => {
                let result = ShimResult {
                    start_error: Some(format!("cannot give it its own network: {e}")),
                    finished_ms: now,
                    ..ShimResult::default()
                };
                job.state = State::Running;
                self.jobs.insert(id, job);
                self.finalize(id, result, now);
                return None;
            }
        }
        let cgroup = match &self.tree {
            Some(tree) => {
                let limits = Limits::for_job(&job);
                match crate::aggregate::prepare(tree, &job.aggregate_domains).and_then(|()| {
                    Tree::create_at(
                        job.workload_cgroup.as_ref().expect(
                            "cgroup_of gives a path whenever the tree exists, and it was set above",
                        ),
                        &limits,
                    )
                }) {
                    Ok(path) => {
                        job.applied_resources = limits
                            .files()
                            .iter()
                            .map(|(file, value)| (file.to_string(), value.to_string()))
                            .collect();
                        self.limits.insert(id, limits);
                        Some(path)
                    }
                    Err(e) => {
                        let result = ShimResult {
                            start_error: Some(format!("cannot create its cgroup: {e}")),
                            finished_ms: now,
                            ..ShimResult::default()
                        };
                        job.state = State::Running;
                        self.jobs.insert(id, job);
                        self.finalize(id, result, now);
                        return None;
                    }
                }
            }
            None => None,
        };
        let spawned = self
            .store
            .make_run_dir(id)
            .and_then(|()| {
                job.log = self.store.log_file(id);
                crate::durability::launch::sealed_record(&job, Some(&env))
            })
            .and_then(|record| {
                spawn_shim(
                    &self.store,
                    id,
                    cgroup.as_deref(),
                    self.tree.as_ref().map(Tree::shims),
                    &record,
                )
            });
        crate::durability::failpoint("launch-after-spawn");
        job.state = State::Running;
        match spawned {
            Ok((handle, gate)) => {
                job.shim_pid = Some(handle.pid);
                job.shim_start_ticks = Some(handle.start_ticks);
                job.supervisor_boot_id = Some(self.boot_id.clone());
                let written = crate::durability::failpoint::fails("launch-identity-save")
                    .and_then(|()| self.store.save_job_unsynced(&job));
                match written {
                    Ok(()) => Some((job, handle, gate)),
                    Err(error) => {
                        let _ = handle.signal(libc::SIGKILL);
                        self.jobs.insert(id, job);
                        self.unstarted(id, &error.to_string(), now);
                        None
                    }
                }
            }
            Err(e) => {
                self.jobs.insert(id, job);
                let result = ShimResult {
                    start_error: Some(format!("cannot start its supervisor: {e}")),
                    finished_ms: now,
                    ..ShimResult::default()
                };
                self.finalize(id, result, now);
                None
            }
        }
    }

    fn unstarted(&mut self, id: u64, reason: &str, now: u64) {
        let Some(mut job) = self.jobs.get(&id).cloned() else {
            return;
        };
        if !crate::durability::launch::retry(&job) {
            self.finalize(id, crate::durability::launch::failed(reason, now), now);
            return;
        }
        crate::service::log::warning(&format!(
            "job {id}: {}: {reason}",
            crate::durability::message("the launch could not be recorded; the Job stays queued")
        ));
        if let Some(link) = job.link.clone() {
            self.disconnect(&link, id);
        }
        if let Some(path) = &job.workload_cgroup {
            let _ = Tree::remove(path);
        }
        self.limits.remove(&id);
        self.supervisors.remove(&id);
        self.watched.remove(&id);
        crate::durability::launch::reset(&mut job);
        let _ = self.store.save_job(&job);
        self.jobs.insert(id, job);
    }

    fn finalize(&mut self, id: u64, mut result: ShimResult, now: u64) {
        let _ = self.catch_up_ordering();
        let Some(mut job) = self.jobs.remove(&id) else {
            return;
        };
        job.durability.command_ended = None;
        let asked = crate::durability::exit::drop_late_stop(&mut job, &result);
        let _ = self.checkpoint_ordering();
        let watched = self.watched.remove(&id).unwrap_or_default();
        self.supervisors.remove(&id);
        if let Some(link) = job.link.clone() {
            self.disconnect(&link, id);
        }
        self.limits.remove(&id);
        self.terminating.remove(&id);
        let mut usage = result.usage.clone();
        usage.peak_memory = usage.peak_memory.max(watched.peak_memory);
        usage.peak_pids = usage.peak_pids.max(watched.peak_pids);
        usage.written = usage.written.max(watched.written);
        let reservation = &job.reservation;
        let below_only = result.exit_code == Some(0)
            && result.own_oom == Some(0)
            && result.own_oom_kill == Some(0);
        if job.stop.is_none() && result.oom_kill > 0 && below_only {
            result.notes.push(
                crate::resource_policy::message(
                    "{count} processes in cgroups that this Job made below its own were killed for memory; the command itself exited 0",
                )
                .replace("{count}", &result.oom_kill.to_string()),
            );
        }
        if job.stop.is_none() && (result.oom_group_kill > 0 || result.oom_kill > 0) && !below_only {
            job.stop = Some(Stop {
                kind: StopKind::Memory,
                line: crate::resource_policy::message(
                    "stopped: kernel OOM kill; inspect Job, aggregate and enclosing memory controls",
                ),
            });
        }
        if job.stop.is_none() && result.pids_max_events > 0 && result.exit_code != Some(0) {
            job.stop = Some(Stop {
                kind: StopKind::Processes,
                line: format!(
                    "failed at its limit of {} processes; forks were refused",
                    reservation.vector.pids
                ),
            });
        }
        if job.started_ms.is_none() {
            job.started_ms = crate::durability::launch::confirmed_at(&self.store, &job);
        }
        job.finished_ms = Some(result.finished_ms.max(job.started_ms.unwrap_or(0)));
        job.suspension
            .observe(false, job.finished_ms.unwrap_or(now));
        job.suspension.pending = false;
        job.update_timing(now);
        job.usage = usage.clone();
        job.result = Some(result);
        job.state = job.outcome();
        match self.launches.finals.as_mut() {
            Some(finals)
                if !crate::durability::failpoint::configured("finalize-save")
                    && self.store.save_job_unsynced(&job).is_ok() =>
            {
                finals.push(job.id)
            }
            _ => crate::durability::exit::save_terminal(&self.store, &job),
        }
        let retried = !asked
            && job.state == State::Failed
            && job.spec.declared.retries.is_some_and(|retries| {
                job.attempt.saturating_sub(job.preempted_attempts) <= u64::from(retries)
            })
            && !self.outlives_bound(&job)
            && self.unmet_dependency(&job).is_none();
        let preempted = job.preempted_for.is_some() && job.state != State::Succeeded;
        if retried || preempted {
            self.launches.retries.push((job.id, job.attempt));
        } else if !asked
            && !self.machine_ending
            && job
                .spec
                .declared
                .restart
                .is_some_and(|again| again.after(&job))
            && self.unmet_dependency(&job).is_none()
        {
            let ran_ms = job
                .finished_ms
                .unwrap_or(now)
                .saturating_sub(job.started_ms.unwrap_or(now));
            if self.restarts.ended(job.id, job.attempt, ran_ms, now)
                == crate::pacing::Again::Limited
            {
                crate::service::log::warning(&format!(
                    "job {}: not started again: it ended {} times within {} s",
                    job.id,
                    crate::services::LIMIT_STARTS,
                    crate::services::LIMIT_WINDOW_MS / 1000
                ));
            }
        } else {
            self.restarts.forget(job.id);
        }
        if let Some(name) = self.services.ended(&job, now) {
            for id in self.services.dependents_to_restart(&name) {
                if let Some(job) = self.jobs.get_mut(&id).filter(|job| job.stop.is_none()) {
                    job.durability.stop_bound = job.state.active();
                }
                self.stop(
                    id,
                    StopKind::Cancelled,
                    format!("restarted because {name}, which it requires, ended"),
                    true,
                    now,
                );
            }
        }
        self.end_session_runtime(&job);
        let wall_ms = job
            .finished_ms
            .unwrap_or(now)
            .saturating_sub(job.started_ms.unwrap_or(now));
        let started = job.started_ms.is_some()
            && job.result.as_ref().is_some_and(|r| r.start_error.is_none());
        if started {
            let entry = HistoryEntry {
                job_id: Some(id),
                attempt: Some(job.attempt),
                key: job.key.clone(),
                finished_ms: now,
                wall_ms,
                usage,
                stop: job.stop.as_ref().map(|s| s.kind),
                memory_limit: job.reservation.vector.memory,
                succeeded: job.succeeded(),
            };
            let _ = self.store.append_history(&entry);
            if let Some(history) = self.history.get_mut() {
                let runs = history.entry(entry.key.clone()).or_default();
                runs.push(entry);
                if runs.len() > HISTORY_WINDOW {
                    runs.remove(0);
                }
            }
        }
        let confined = (job.spec.declared.confine && job.spec.declared.on.is_none())
            .then(|| job.result.as_ref().and_then(|result| result.exit_code));
        if job.succeeded() || confined.is_some() {
            crate::after_end::hand_over(
                &self.store,
                crate::after_end::Ended {
                    id,
                    key: job.key.clone(),
                    log: fs::File::open(&job.log).ok(),
                    terminal: job.spec.declared.terminal.is_some(),
                    succeeded: job.succeeded(),
                    confined,
                },
            );
        }
        if self.host_stop_pending == Some(id) {
            self.host_stop_pending = None;
        }
        self.decide_budget(now);
    }

    fn decide_budget(&mut self, now: u64) {
        let running = self.running_ids();
        let jobs = &self.jobs;
        crate::streams::budget::decide(
            &self.store,
            self.config.output.budget(),
            &running,
            &|id| jobs.contains_key(&id),
            now,
        );
    }

    fn stop(&mut self, id: u64, kind: StopKind, line: String, graceful: bool, now: u64) {
        let _ = self.stop_checked(id, kind, line, graceful, now);
    }

    fn stop_checked(
        &mut self,
        id: u64,
        kind: StopKind,
        line: String,
        graceful: bool,
        now: u64,
    ) -> io::Result<()> {
        let Some(mut job) = self.jobs.get(&id).cloned() else {
            return Ok(());
        };
        if job.stop.is_some() {
            return Ok(());
        }
        self.publish_start(&mut job);
        job.stop = Some(Stop { kind, line });
        job.durability.stop_ordered_ms = Some(now_ms());
        job.suspension.requested = false;
        job.suspension.pending = job.workload_cgroup.is_some();
        job.state = State::Stopping;
        let deadline = if graceful {
            now.saturating_add(GRACE_MS)
        } else {
            now
        };
        job.termination_deadline_ms = Some(deadline);
        self.store.save_job(&job)?;
        self.terminating.insert(id, deadline);
        self.jobs.insert(id, job);
        let cgroup = self.cgroup(id);
        if graceful {
            if let Some(path) = &cgroup {
                crate::freezer::write(path, false)?;
            }
            signal_job(cgroup.as_deref(), self.supervisors.get(&id), libc::SIGTERM)?;
        } else {
            if let Some(path) = &cgroup {
                let _ = Tree::freeze(path);
                let _ = Tree::kill(path);
            }
            let _ = signal_job(cgroup.as_deref(), self.supervisors.get(&id), libc::SIGKILL);
        }
        Ok(())
    }

    fn collect_finished(&mut self, now: u64) {
        self.launches.finals = Some(Vec::new());
        self.collect_each(now);
        self.end_bound(now);
        self.preempt(now);
        let finals = self.launches.finals.take().unwrap_or_default();
        if !finals.is_empty() && self.store.sync_job_records(&finals, true).is_err() {
            for id in finals {
                if let Some(job) = self.jobs.get(&id) {
                    crate::durability::exit::save_terminal(&self.store, job);
                }
            }
        }
    }

    fn preempt(&mut self, now: u64) {
        if crate::statelog::reserve::refusal().is_some() {
            return;
        }
        let pending = self
            .jobs
            .values()
            .any(|job| job.preempted_for.is_some() && !job.state.terminal());
        if pending
            || !self
                .jobs
                .values()
                .any(|job| job.state.active() && job.spec.declared.preemptible)
        {
            return;
        }
        let used = self
            .jobs
            .values()
            .filter(|job| job.state.active())
            .fold([0u128; 3], |sum, job| add(sum, job.reservation.vector));
        let capacity = [
            self.pool.cores_milli as u128,
            self.pool.memory as u128,
            self.pool.pids as u128,
        ];
        let fits = |freed: [u128; 3], need: [u128; 3]| {
            (0..3).all(|at| used[at].saturating_sub(freed[at]) + need[at] <= capacity[at])
        };
        let priority = |job: &Job| job.spec.declared.priority.unwrap_or(0);
        let mut waiters: Vec<&Job> = self
            .jobs
            .values()
            .filter(|job| job.state == State::Queued && job.reservation.devices.is_empty())
            .filter(|job| self.unmet_dependency(job).is_none())
            .filter(|job| {
                job.queue_id.is_some_and(|queue| {
                    !self
                        .objects
                        .ancestors(queue)
                        .iter()
                        .any(|at| self.objects.nodes.get(at).is_some_and(|node| node.paused))
                })
            })
            .collect();
        waiters.sort_by_key(|job| {
            (
                std::cmp::Reverse(priority(job)),
                job.waiting_since(),
                job.id,
            )
        });
        for waiter in waiters {
            let need = add([0; 3], waiter.reservation.vector);
            if fits([0; 3], need) {
                continue;
            }
            let mut victims: Vec<&Job> = self
                .jobs
                .values()
                .filter(|job| job.state.active() && job.stop.is_none())
                .filter(|job| job.spec.declared.preemptible && job.queue_id == waiter.queue_id)
                .filter(|job| priority(job) < priority(waiter))
                .collect();
            victims.sort_by_key(|job| {
                (
                    priority(job),
                    std::cmp::Reverse(job.started_ms.unwrap_or(now)),
                    job.id,
                )
            });
            let mut freed = [0u128; 3];
            let mut chosen = Vec::new();
            for stopped in victims {
                if fits(freed, need) {
                    break;
                }
                freed = add(freed, stopped.reservation.vector);
                chosen.push((stopped.id, stopped.attempt, priority(stopped)));
            }
            if !fits(freed, need) {
                continue;
            }
            let (waiter_id, waiter_priority) = (waiter.id, priority(waiter));
            for (id, attempt, victim_priority) in chosen {
                if let Some(job) = self.jobs.get_mut(&id) {
                    job.preempted_for = Some(waiter_id);
                    let _ = self.store.save_job(job);
                }
                crate::durability::audit::preempted(
                    id,
                    attempt,
                    waiter_id,
                    (victim_priority, waiter_priority),
                );
                if let Err(error) = self.cancel_unasked(id, now) {
                    crate::service::log::warning(&format!(
                        "job {id}: chosen to make room for Job {waiter_id}, but not stopped: {error}"
                    ));
                }
            }
            return;
        }
    }

    fn end_session_runtime(&self, ended: &Job) {
        let Some(uid) = session_uid(ended) else {
            return;
        };
        let others = self.jobs.values().any(|job| {
            job.id != ended.id && !job.state.terminal() && session_uid(job) == Some(uid)
        });
        if others
            || !crate::broker::active()
            || !std::path::Path::new("/run/user")
                .join(uid.to_string())
                .is_dir()
        {
            return;
        }
        if let Err(error) = crate::broker::remove_runtime(uid) {
            crate::service::log::warning(&format!(
                "job {}: the last session of uid {uid} ended, but its runtime directory stays: {error}",
                ended.id
            ));
        }
    }

    fn end_bound(&mut self, now: u64) {
        let orphans: Vec<u64> = self
            .jobs
            .values()
            .filter(|job| !job.state.terminal() && job.stop.is_none())
            .filter(|job| self.outlives_bound(job))
            .map(|job| job.id)
            .collect();
        for id in orphans {
            if let Some(job) = self.jobs.get_mut(&id) {
                job.durability.stop_bound = job.state.active();
            }
            if let Err(error) = self.cancel_unasked(id, now) {
                crate::service::log::warning(&format!(
                    "job {id}: the Job it is bound to ended, but it was not cancelled: {error}"
                ));
            }
        }
    }

    fn collect_each(&mut self, now: u64) {
        for id in self.running_ids() {
            if let Some(mut unstarted) = self
                .jobs
                .get(&id)
                .filter(|job| job.started_ms.is_none())
                .cloned()
            {
                self.publish_start(&mut unstarted);
                if unstarted.started_ms.is_some() {
                    self.jobs.insert(id, unstarted);
                }
            }
            let Some(current) = self.jobs.get(&id) else {
                continue;
            };
            if let Some(result) = crate::durability::exit::result(&self.store, current) {
                self.finalize(id, result, now);
                continue;
            }
            let alive = match self.supervisors.get(&id) {
                Some(handle) => crate::durability::launch::probe(handle.alive()),
                None => Some(false),
            };
            if alive == Some(true) {
                if current.durability.command_ended.is_none()
                    && let Some(ended) = crate::durability::exit::ended(&self.store, current)
                    && let Some(job) = self.jobs.get_mut(&id)
                {
                    job.durability.command_ended = Some(ended);
                }
                self.release_host_stop(id);
                continue;
            }
            if alive == Some(false) {
                use crate::durability::exit::Left;
                match crate::durability::exit::left(&self.store, current) {
                    Err(_) => continue,
                    Ok(Left::Result(result)) => {
                        self.finalize(id, result, now);
                        continue;
                    }
                    Ok(Left::Exit(result)) => {
                        if let Some(path) = self.cgroup(id) {
                            let _ = Tree::kill(&path);
                            let _ = Tree::remove(&path);
                        }
                        self.finalize(id, result, now);
                        continue;
                    }
                    Ok(Left::NeverStarted) => {
                        self.unstarted(
                            id,
                            &crate::durability::launch::unconfirmed_saying(&self.store, id),
                            now,
                        );
                        continue;
                    }
                    Ok(Left::Nothing) => {}
                }
                if let Some(job) = self.jobs.get_mut(&id) {
                    let line = crate::durability::boot::lost(&self.store, job, &self.boot_id);
                    job.stop.get_or_insert(Stop {
                        kind: StopKind::DaemonLost,
                        line,
                    });
                }
                self.finalize(
                    id,
                    ShimResult {
                        finished_ms: now,
                        ..ShimResult::default()
                    },
                    now,
                );
            }
        }
    }

    fn release_host_stop(&mut self, id: u64) {
        if self.host_stop_pending == Some(id)
            && matches!(
                signal_job(self.cgroup(id).as_deref(), self.supervisors.get(&id), 0),
                Ok(0)
            )
        {
            self.host_stop_pending = None;
        }
    }

    fn sample(&mut self, id: u64, census: &procs::Census) {
        let path = self.cgroup(id);
        let entry = self.watched.entry(id).or_default();
        match (&self.tree, self.backend, path) {
            (Some(_), Backend::Cgroup, Some(path)) => {
                let c = Tree::sampled(&path);
                entry.refused_forks = c.pids_max_events;
                entry.memory = c.memory_current;
                entry.peak_memory = entry.peak_memory.max(c.memory_peak.max(c.memory_current));
                entry.peak_pids = entry.peak_pids.max(c.pids_peak.max(c.pids_current));
                entry.written = entry.written.max(c.written());
            }
            _ => {
                let Some(usage) = self
                    .supervisors
                    .get(&id)
                    .filter(|handle| handle.alive().unwrap_or(false))
                    .and_then(|handle| {
                        census.usage(procs::Root {
                            key: id,
                            pid: handle.pid,
                            start_ticks: handle.start_ticks,
                        })
                    })
                else {
                    return;
                };
                entry.memory = usage.memory;
                entry.peak_memory = entry.peak_memory.max(usage.memory);
                entry.peak_pids = entry.peak_pids.max(usage.threads);
                entry.written = entry.written.max(usage.written);
            }
        }
    }

    pub fn census_roots(&self) -> Vec<procs::Root> {
        if matches!((&self.tree, self.backend), (Some(_), Backend::Cgroup)) {
            return Vec::new();
        }
        self.running_ids()
            .into_iter()
            .filter_map(|id| {
                let handle = self.supervisors.get(&id)?;
                Some(procs::Root {
                    key: id,
                    pid: handle.pid,
                    start_ticks: handle.start_ticks,
                })
            })
            .collect()
    }

    fn watch(&mut self, now: u64, census: &procs::Census) {
        for id in self.running_ids() {
            self.sample(id, census);
            let job = &self.jobs[&id];
            let (reservation, started_ms) = (job.reservation.clone(), job.started_ms);
            let already_stopped = job.stop.is_some();
            let here = job.spec.declared.on.is_none();
            let declared_disk = here && job.spec.declared.disk.is_some();
            let declared_memory = here && job.spec.declared.memory.is_some();
            let (memory, pids, written, refused_forks) =
                self.watched.get(&id).map_or((0, 0, 0, 0), |w| {
                    (w.memory, w.peak_pids, w.written, w.refused_forks)
                });
            if let Some(&deadline) = self.terminating.get(&id) {
                if now >= deadline {
                    let cgroup = self.cgroup(id);
                    if let Some(path) = &cgroup {
                        let _ = Tree::kill(path);
                    }
                    let _ = signal_job(cgroup.as_deref(), self.supervisors.get(&id), libc::SIGKILL);
                }
                continue;
            }
            if already_stopped {
                continue;
            }
            if let (Some(tree), Some(limits)) = (&self.tree, self.limits.get(&id)) {
                if let Some(line) = self.changed_domains(tree, &job.aggregate_domains) {
                    self.stop(id, StopKind::LimitChanged, line, false, now);
                    continue;
                }
                if let Some((file, expected, actual)) = self.changed_limits(
                    &crate::aggregate::leaf(tree, &job.aggregate_domains, id),
                    limits,
                ) {
                    let line = format!(
                        "stopped: its {file} was changed from {expected} to {actual} by something other than the service"
                    );
                    self.stop(id, StopKind::LimitChanged, line, false, now);
                    continue;
                }
                if refused_forks > 0 {
                    let line = format!(
                        "stopped: reached {} processes, its limit",
                        reservation.vector.pids
                    );
                    self.stop(id, StopKind::Processes, line, false, now);
                    continue;
                }
            } else {
                if declared_memory && memory > reservation.vector.memory {
                    let line = format!(
                        "stopped: memory reached {}, past its reservation of {}",
                        format_bytes(memory),
                        format_bytes(reservation.vector.memory)
                    );
                    self.stop(id, StopKind::Memory, line, false, now);
                    continue;
                }
                if (job.policy.legacy() || (here && job.spec.declared.pids.is_some()))
                    && pids > reservation.vector.pids
                {
                    let line = format!(
                        "stopped: reached {pids} processes and threads, past its limit of {}",
                        reservation.vector.pids
                    );
                    self.stop(id, StopKind::Processes, line, false, now);
                    continue;
                }
            }
            if declared_disk && written > reservation.disk {
                let line = format!(
                    "stopped: wrote {}, past its disk reservation of {}",
                    format_bytes(written),
                    format_bytes(reservation.disk)
                );
                self.stop(id, StopKind::Disk, line, false, now);
                continue;
            }
            if let Some(deadline) = job.spec.declared.deadline_ms
                && now > deadline
            {
                let line = "stopped: reached its deadline".to_owned();
                self.stop(id, StopKind::WallTime, line, true, now);
                continue;
            }
            if let (Some(limit), Some(started)) = (reservation.wall_limit_ms, started_ms)
                && now.saturating_sub(started) > limit
            {
                let line = format!(
                    "stopped: ran past its time limit of {}",
                    format_duration_ms(limit)
                );
                self.stop(id, StopKind::WallTime, line, true, now);
            }
        }
        if self.config.profile.legacy() {
            self.watch_host(now);
        }
    }

    fn largest_memory_job(&self) -> Option<(u64, u64)> {
        self.running_ids()
            .into_iter()
            .filter(|id| self.jobs[id].stop.is_none())
            .map(|id| (id, self.watched.get(&id).map_or(0, |w| w.memory)))
            .max_by_key(|&(_, memory)| memory)
    }

    fn watch_host(&mut self, now: u64) {
        if self.host_stop_pending.is_none() {
            let meminfo = host::read_meminfo();
            let floor = host::host_memory_floor(meminfo.total);
            if meminfo.below_floor()
                && let Some((id, memory)) = self.largest_memory_job()
            {
                let line = format!(
                    "stopped: the host's available memory fell to {}, below the floor of {}; this job held {}, the most of any job",
                    format_bytes(meminfo.available),
                    format_bytes(floor),
                    format_bytes(memory)
                );
                self.stop(id, StopKind::HostMemory, line, false, now);
                self.host_stop_pending = Some(id);
            }
        }
        let pressure = host::read_memory_pressure();
        if pressure.full_avg10 >= PRESSURE_LIMIT_PERCENT {
            let since = *self.pressure_since.get_or_insert(now);
            if now.saturating_sub(since) >= PRESSURE_DURATION_MS
                && self.host_stop_pending.is_none()
                && let Some((id, memory)) = self.largest_memory_job()
            {
                let line = format!(
                    "stopped: memory pressure stayed at {:.0} % (full, avg10) for {}; this job held {}, the most of any job",
                    pressure.full_avg10,
                    format_duration_ms(now - since),
                    format_bytes(memory)
                );
                self.stop(id, StopKind::MemoryPressure, line, false, now);
                self.host_stop_pending = Some(id);
                self.pressure_since = None;
            }
        } else {
            self.pressure_since = None;
        }
        self.watch_space(now);
    }

    fn watch_space(&mut self, now: u64) {
        let mut short: BTreeMap<
            crate::space_floor::FileSystem,
            (host::Mount, host::Space, Vec<u64>),
        > = BTreeMap::new();
        for id in self.running_ids() {
            if let Some((mount, space)) = host::space_of(&self.jobs[&id].spec.cwd)
                && space.free < host::filesystem_floor(space.size)
            {
                let device = mount.device;
                short
                    .entry(device)
                    .or_insert_with(|| (mount, space, Vec::new()))
                    .2
                    .push(id);
            }
        }
        let devices: Vec<_> = short.keys().copied().collect();
        self.shortages.ended(&devices);
        for (device, (mount, space, ids)) in short {
            let floor = host::filesystem_floor(space.size);
            let place = mount.mount_point.display();
            if self.shortages.begins(device) {
                crate::service::log::warning(&format!(
                    "{place} has {} free, below the floor of {}; a Job that goes on filling it is stopped",
                    format_bytes(space.free),
                    format_bytes(floor)
                ));
            }
            let stopping: Vec<u64> = ids
                .iter()
                .copied()
                .filter(|id| {
                    self.jobs[id]
                        .stop
                        .as_ref()
                        .is_some_and(|stop| stop.kind == StopKind::FilesystemFloor)
                })
                .collect();
            if !stopping.is_empty() {
                if space.free < floor / 2 {
                    for id in stopping {
                        self.terminating.insert(id, now);
                    }
                }
                continue;
            }
            let writers: Vec<_> = ids
                .iter()
                .filter(|id| self.jobs[id].stop.is_none())
                .map(|id| crate::space_floor::Writer {
                    id: *id,
                    written: self.watched.get(id).map_or(0, |w| w.written),
                    lasting: self.jobs[id].spec.declared.lasting,
                })
                .collect();
            if let Some(filler) = self.shortages.filler(device, space.free, floor, &writers) {
                let line = format!(
                    "stopped: {place} fell to {} free, below the floor of {}; this job wrote {} while the free space fell by {}",
                    format_bytes(space.free),
                    format_bytes(floor),
                    format_bytes(filler.wrote),
                    format_bytes(filler.fell)
                );
                self.stop(filler.id, StopKind::FilesystemFloor, line, true, now);
            }
        }
    }

    fn cancel_member(
        &mut self,
        member: &crate::cancellation::Member,
        now: u64,
        batch: Option<&mut Vec<Job>>,
    ) -> io::Result<Option<State>> {
        let Some(mut job) = self.load(member.id) else {
            return Err(io::Error::other(crate::cancellation::message(
                "invalid Job record",
            )));
        };
        if job.attempt != member.attempt {
            return Err(io::Error::other(crate::cancellation::message(
                "selected attempt is no longer current",
            )));
        }
        if job.state.terminal() {
            return Ok(Some(job.state));
        }
        if job.state.editable() {
            job.stop = Some(Stop {
                kind: StopKind::Cancelled,
                line: crate::cancellation::message("cancelled before it started"),
            });
            job.state = State::Cancelled;
            job.finished_ms = Some(now);
            job.result = Some(ShimResult {
                finished_ms: now,
                ..ShimResult::default()
            });
            job.update_timing(now);
            self.jobs.remove(&job.id);
            self.predicted_starts.remove(&job.id);
            match batch {
                Some(batch) => batch.push(job),
                None => {
                    if let Err(error) = self.store.save_job(&job) {
                        self.restore_unsaved(&[job]);
                        return Err(error);
                    }
                }
            }
            return Ok(Some(State::Cancelled));
        }
        if job
            .stop
            .as_ref()
            .is_none_or(|stop| stop.kind != StopKind::Cancelled)
        {
            self.stop_checked(
                job.id,
                StopKind::Cancelled,
                crate::cancellation::message("stopped: cancellation requested"),
                true,
                now,
            )?;
        } else {
            let cgroup = cgroup_of(&self.tree, &job);
            if let Some(path) = &cgroup {
                crate::freezer::write(path, false)?;
            }
            signal_job(
                cgroup.as_deref(),
                self.supervisors.get(&job.id),
                libc::SIGTERM,
            )?;
        }
        Ok(Some(State::Stopping))
    }

    fn restore_unsaved(&mut self, jobs: &[Job]) {
        for job in jobs {
            if let Some(recorded) = self.store.load_job(job.id)
                && !recorded.state.terminal()
            {
                self.jobs.insert(recorded.id, recorded);
            }
        }
    }

    fn reconcile_cancellations(&mut self, now: u64, asked: Option<&str>) {
        let pending: Vec<_> = self
            .cancellations
            .values()
            .filter(|op| !op.complete)
            .filter(|op| {
                asked == Some(op.operation.as_str()) || self.cancel_retries.due(&op.operation, now)
            })
            .cloned()
            .collect();
        for mut operation in pending {
            let recovering = self.cancel_retries.recovering(&operation.operation);
            if let Err(error) = crate::cancellation::save(&self.store, &operation) {
                operation.persistence_error = Some(error.to_string());
                self.cancel_retries
                    .failure(&operation.operation, now, &error.to_string());
                self.cancellations
                    .insert(operation.operation.clone(), operation);
                continue;
            }
            let waiting = operation
                .selection
                .members
                .iter()
                .filter(|member| {
                    self.jobs
                        .get(&member.id)
                        .is_some_and(|job| job.attempt == member.attempt && job.state.editable())
                })
                .count();
            let mut batch = (waiting >= crate::pacing::BATCH_FROM).then(Vec::new);
            let applied: HashMap<(u64, u64), crate::cancellation::Outcome> = operation
                .results
                .iter()
                .filter(|result| !result.pending)
                .map(|result| ((result.id, result.attempt), result.clone()))
                .collect();
            operation.results = operation
                .selection
                .members
                .iter()
                .map(|member| {
                    if let Some(applied) = applied.get(&(member.id, member.attempt)) {
                        return applied.clone();
                    }
                    let result = self.cancel_member(member, now, batch.as_mut());
                    let superseded = self
                        .load(member.id)
                        .is_none_or(|job| job.attempt != member.attempt);
                    crate::cancellation::Outcome {
                        id: member.id,
                        attempt: member.attempt,
                        state: result.as_ref().ok().cloned().flatten(),
                        pending: result.is_err() && !superseded,
                        error: result.err().map(|error| error.to_string()),
                    }
                })
                .collect();
            let mut failure = None;
            if let Some(batch) = batch
                && let Err(error) = crate::pacing::settle_records(&self.store, &batch)
            {
                let text = format!(
                    "{}: {error}",
                    crate::pacing::message("cannot make the cancelled records durable")
                );
                self.restore_unsaved(&batch);
                let staged: std::collections::HashSet<u64> =
                    batch.iter().map(|job| job.id).collect();
                for result in &mut operation.results {
                    if staged.contains(&result.id) {
                        result.state = None;
                        result.pending = true;
                        result.error = Some(text.clone());
                    }
                }
                failure = Some(text);
            }
            if recovering && failure.is_none() {
                let ended: Vec<Job> = operation
                    .selection
                    .members
                    .iter()
                    .filter(|member| !self.jobs.contains_key(&member.id))
                    .filter_map(|member| self.store.load_job(member.id))
                    .filter(|job| job.state.terminal())
                    .collect();
                let ids: Vec<u64> = ended.iter().map(|job| job.id).collect();
                if let Err(error) = crate::pacing::sync_job_directories(&self.store, &ids)
                    .and_then(|()| crate::operations::journal::ensure_terminal(&ended).map(|_| ()))
                {
                    failure = Some(error.to_string());
                }
            }
            crate::operations::journal::flush();
            if failure.is_none() {
                failure = operation
                    .results
                    .iter()
                    .find(|result| result.pending)
                    .map(|result| result.error.clone().unwrap_or_default());
            }
            operation.complete = failure.is_none();
            operation.persistence_error = None;
            if let Err(error) = crate::cancellation::save(&self.store, &operation) {
                operation.complete = false;
                operation.persistence_error = Some(error.to_string());
                failure = Some(error.to_string());
            }
            match &failure {
                Some(error) => {
                    if operation.persistence_error.is_none()
                        && operation.results.iter().all(|result| !result.pending)
                    {
                        operation.persistence_error = Some(error.clone());
                    }
                    self.cancel_retries
                        .failure(&operation.operation, now, error)
                }
                None => self.cancel_retries.done(&operation.operation),
            }
            self.cancellations
                .insert(operation.operation.clone(), operation);
        }
    }

    fn commit_cancellation(
        &mut self,
        selection: crate::cancellation::Selection,
        now: u64,
    ) -> io::Result<crate::cancellation::Operation> {
        for member in &selection.members {
            if let Some(job) = self.jobs.get_mut(&member.id)
                && job.attempt == member.attempt
                && crate::durability::exit::ask(job)
                && let Err(error) = self.store.save_job(job)
            {
                job.durability.stop_asked = false;
                return Err(error);
            }
        }
        self.record_cancellation(selection, now)
    }

    fn cancel_unasked(&mut self, id: u64, now: u64) -> io::Result<()> {
        let target = crate::cancellation::Target::Job { id };
        crate::cancellation::select(&self.store, &self.objects, &target, false)
            .and_then(|selection| self.record_cancellation(selection, now))
            .map(|_| ())
    }

    fn record_cancellation(
        &mut self,
        selection: crate::cancellation::Selection,
        now: u64,
    ) -> io::Result<crate::cancellation::Operation> {
        let mut operation = crate::cancellation::Operation::new(selection, now);
        let key = operation.operation.clone();
        if !self.cancellations.contains_key(&key) {
            let saved = crate::cancellation::save(&self.store, &operation);
            if let Err(error) = saved {
                if self
                    .store
                    .root
                    .join("cancellations")
                    .join(format!("{key}.json"))
                    .exists()
                {
                    operation.persistence_error = Some(error.to_string());
                    self.cancellations.insert(key, operation.clone());
                    return Ok(operation);
                }
                return Err(error);
            }
            self.cancel_retries.created(&key);
            self.cancellations.insert(key.clone(), operation);
        }
        self.reconcile_cancellations(now, Some(&key));
        Ok(self.cancellations[&key].clone())
    }

    fn cancel(&mut self, id: u64, _session: &str, now: u64) -> Response {
        if self.restarts.waits(id).is_some() {
            self.restarts.forget(id);
            if let Some(job) = self.load(id).filter(|job| job.state.terminal()) {
                return Response::Cancelled { job };
            }
        }
        let result = (|| -> io::Result<Response> {
            let selection = crate::cancellation::select(
                &self.store,
                &self.objects,
                &crate::cancellation::Target::Job { id },
                false,
            )?;
            let operation = self.commit_cancellation(selection, now)?;
            if !operation.complete
                || operation
                    .results
                    .iter()
                    .any(|result| result.error.is_some())
            {
                return Ok(Response::Cancellation { operation });
            }
            self.admit(now);
            self.load(id)
                .map(|job| Response::Cancelled { job })
                .ok_or_else(|| io::Error::other(crate::cancellation::message("invalid Job record")))
        })();
        result.unwrap_or_else(|error| Response::Error {
            message: error.to_string(),
        })
    }

    fn queue_view(&self) -> QueueView {
        QueueView {
            jobs: self
                .jobs
                .values()
                .map(|job| QueueEntry {
                    job: {
                        let mut snapshot = job.clone();
                        snapshot.update_timing(now_ms());
                        snapshot
                    },
                    predicted_start_ms: self.predicted_starts.get(&job.id).copied().flatten(),
                })
                .collect(),
            queues: self.queues.values().cloned().collect(),
            backend: self.backend,
            pool: self.pool,
        }
    }

    fn link_plan(&self, job: &Job) -> Option<(String, Option<u64>, Option<u64>, Net)> {
        let settings = job
            .spec
            .queue
            .as_ref()
            .and_then(|q| self.queues.get(q))
            .map(|q| q.settings.clone())
            .unwrap_or_default();
        if job.spec.declared.on.is_some() {
            return None;
        }
        let own = job.spec.declared.bandwidth.or(settings.job_bandwidth);
        let net = job.spec.declared.net.clone().unwrap_or(Net::Host);
        let queue_link =
            settings.bandwidth.is_some() || settings.net.as_ref().is_some_and(Net::needs_link);
        match &job.spec.queue {
            Some(queue) if queue_link => {
                let rate = settings.bandwidth;
                let cap = match (own, rate) {
                    (Some(own), Some(rate)) => Some(own.min(rate)),
                    (own, rate) => own.or(rate),
                };
                Some((queue.clone(), rate, cap, net))
            }
            _ if own.is_some() || net.needs_link() => {
                Some((format!("job-{}", job.id), own, own, net))
            }
            _ => None,
        }
    }

    fn linked_jobs(&self, name: &str, except: u64) -> Vec<(u32, Option<u64>)> {
        self.jobs
            .values()
            .filter(|j| j.id != except && j.state.active())
            .filter_map(|j| j.link.as_ref())
            .filter(|l| l.name == name)
            .map(|l| (l.job.index, l.cap))
            .collect()
    }

    fn rates(link: &crate::link::Link, jobs: &[(u32, Option<u64>)]) -> Vec<(u32, u64)> {
        jobs.iter()
            .map(|&(index, cap)| (index, cap.or(link.rate).unwrap_or(u64::MAX)))
            .collect()
    }

    fn connect(&mut self, job: &mut Job) -> Result<Option<crate::model::LinkRef>, String> {
        job.network = crate::netpolicy::apply(&self.config.network, job)?;
        let route = job.network.as_ref().map(crate::netpolicy::Applied::route);
        let plan = match &route {
            Some(route) => route
                .as_ref()
                .map(|r| (r.name.clone(), r.rate, r.cap, r.egress.clone())),
            None => self.link_plan(job),
        };
        let Some((name, rate, cap, egress)) = plan else {
            return Ok(None);
        };
        let route = route.flatten();
        let filter = route
            .as_ref()
            .map(|route| route.filter.clone())
            .unwrap_or_default();
        let others = self.linked_jobs(&name, job.id);
        let existing = self
            .links
            .get(&name)
            .filter(|l| crate::link::alive(l))
            .filter(|l| l.egress.as_ref() == Some(&egress) || !others.is_empty())
            .cloned();
        let link = match existing {
            Some(mut link) => {
                crate::link::admit(&link, &mut self.unisolated_links)?;
                if link.rate != rate && link.rate.is_some() && rate.is_some() {
                    link.rate = rate;
                    crate::link::set_total(&link).map_err(|e| e.to_string())?;
                    let _ = self.store.save_link(&link);
                }
                link
            }
            None => {
                self.unisolated_links.remove(&name);
                if let Some(stale) = self.links.remove(&name) {
                    crate::link::destroy(&stale);
                }
                let link =
                    crate::link::create(&name, rate, &egress, &self.store.link_log(&name), &filter)
                        .map_err(|e| e.to_string())?;
                let _ = self.store.save_link(&link);
                link
            }
        };
        let index = (crate::link::FIRST_INDEX..=crate::link::LAST_INDEX)
            .find(|i| others.iter().all(|(used, _)| used != i))
            .ok_or_else(|| format!("link {name} has no free address for another job"))?;
        let attached = crate::link::attach(&link, index).map_err(|e| e.to_string())?;
        let mut all = others;
        all.push((index, cap));
        crate::link::set_rates(&link, &Self::rates(&link, &all)).map_err(|e| e.to_string())?;
        let (env, resolver) = crate::link::job_view(&link).map_err(|e| e.to_string())?;
        let resolver = route.and_then(|route| route.resolver).unwrap_or(resolver);
        let egress = link.egress.clone();
        let link_rate = link.rate;
        self.links.insert(name.clone(), link);
        Ok(Some(crate::model::LinkRef {
            name,
            job: attached,
            cap,
            link_rate,
            egress,
            env,
            resolver,
        }))
    }

    fn disconnect(&mut self, reference: &crate::model::LinkRef, id: u64) {
        let Some(link) = self.links.get(&reference.name).cloned() else {
            return;
        };
        crate::link::detach(&link, &reference.job);
        let others = self.linked_jobs(&reference.name, id);
        if reference.name.starts_with("job-")
            || (others.is_empty() && !self.queue_has_link(&reference.name))
        {
            crate::link::destroy(&link);
            self.links.remove(&reference.name);
            self.store.remove_link(&reference.name);
        } else {
            let _ = crate::link::set_rates(&link, &Self::rates(&link, &others));
        }
    }

    fn drop_link(&mut self, name: &str) {
        if let Some(link) = self.links.remove(name) {
            crate::link::destroy(&link);
            self.store.remove_link(name);
        }
    }

    fn sweep_net_secrets(&self) {
        let used: Vec<PathBuf> = self
            .queues
            .values()
            .filter_map(|q| q.settings.net_secret_file.clone())
            .chain(
                self.objects
                    .nodes
                    .values()
                    .filter_map(|n| n.config.get("net_secret_file"))
                    .filter_map(|v| v.as_str().map(PathBuf::from)),
            )
            .chain(
                self.jobs
                    .values()
                    .filter_map(|j| j.spec.declared.net_secret_file.clone()),
            )
            .chain(crate::migration::aside::net_secrets(
                &self.store,
                &self.objects,
            ))
            .collect();
        crate::netsecret::sweep(&self.store.root, &used);
    }

    fn queue_has_link(&self, name: &str) -> bool {
        self.queues.get(name).is_some_and(|q| {
            q.settings.bandwidth.is_some() || q.settings.net.as_ref().is_some_and(Net::needs_link)
        })
    }

    fn lanes(&self) -> HashMap<String, Lane> {
        self.queues
            .values()
            .map(|q| {
                (
                    q.name.clone(),
                    Lane {
                        parallel: q.parallel,
                        paused: q.paused,
                        cap: Vector {
                            cores_milli: q.settings.cores_milli.unwrap_or(u64::MAX),
                            memory: q.settings.memory.unwrap_or(u64::MAX),
                            pids: u64::MAX,
                        },
                    },
                )
            })
            .collect()
    }

    fn queue_names(&self) -> String {
        if self.queues.is_empty() {
            "there are no queues".to_string()
        } else {
            format!(
                "the queues are {}",
                self.queues.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        }
    }

    fn jobs_in(&self, name: &str, state: State) -> Vec<u64> {
        self.jobs
            .values()
            .filter(|j| {
                (if state == State::Running {
                    j.state.active()
                } else if state == State::Queued {
                    j.state.editable()
                } else {
                    j.state == state
                }) && j.spec.queue.as_deref() == Some(name)
            })
            .map(|j| j.id)
            .collect()
    }

    fn queue_reason(&self, id: u64, hold: QueueHold) -> Option<String> {
        let name = self.jobs.get(&id)?.spec.queue.clone()?;
        let queue = self.queues.get(&name)?;
        Some(match hold {
            QueueHold::Paused => format!("queue {name}, which is paused"),
            QueueHold::Behind(before) => format!("job {before}, before it in queue {name}"),
            QueueHold::Places => {
                let running = self.jobs_in(&name, State::Running);
                let places = match queue.parallel {
                    Some(1) => "its 1 place".to_string(),
                    Some(n) => format!("its {n} places"),
                    None => "its places".to_string(),
                };
                format!(
                    "a place in queue {name}; {places} held by {}",
                    job_list(&running)
                )
            }
            QueueHold::Share => format!(
                "the {} of queue {name}, held by {}",
                describe_caps(&queue.settings),
                job_list(&self.jobs_in(&name, State::Running))
            ),
        })
    }

    fn queue_add(&mut self, name: String, mut change: QueueChange) -> Response {
        if let Err(message) = check_queue_name(&name) {
            return Response::Error { message };
        }
        if let Err(message) = crate::netsecret::settle(&mut change.settings, &self.store.root) {
            return Response::Error { message };
        }
        if self.queues.contains_key(&name) {
            return Response::Error {
                message: format!(
                    "queue {name} exists already; change it with: job queue set {name} --parallel N"
                ),
            };
        }
        let queue = Queue {
            name: name.clone(),
            parallel: change.parallel.and_then(Parallel::limit),
            paused: change.paused.unwrap_or(false),
            draining: false,
            created_ms: now_ms(),
            settings: Settings::default(),
        };
        let queue = match apply_settings(queue, &change.settings) {
            Ok(queue) => queue,
            Err(message) => return Response::Error { message },
        };
        if let Err(message) = self.config.network.settle(&queue.settings) {
            return Response::Error { message };
        }
        self.save_queue(queue, "added", change.parallel == Some(Parallel::All))
    }

    fn save_queue(&mut self, queue: Queue, verb: &str, unlimited: bool) -> Response {
        let mut objects = self.objects.clone();
        let id = match objects.resolve(&queue.name) {
            Ok(id) => id,
            Err(_) => {
                match objects.create(&queue.name, crate::objects::Kind::Queue, Default::default()) {
                    Ok(id) => id,
                    Err(message) => return Response::Error { message },
                }
            }
        };
        if let Err(message) = objects.update_queue(id, &queue) {
            return Response::Error { message };
        }
        let node = match objects.node_mut(id) {
            Ok(node) => node,
            Err(message) => return Response::Error { message },
        };
        crate::netsecret::shadow(&mut node.config);
        if unlimited {
            node.config.insert(
                "max_running".to_owned(),
                serde_json::Value::from("unlimited"),
            );
        }
        if let Err(e) = objects.save(&self.store) {
            return Response::Error {
                message: format!("cannot record queue {}: {e}", queue.name),
            };
        }
        let line = format!("queue {} {verb}: {}", queue.name, describe_queue(&queue));
        self.objects = objects;
        self.queues = self.objects.queues();
        self.sweep_net_secrets();
        self.admit(now_ms());
        Response::Done { line }
    }

    fn existing_queue(&self, name: &str) -> Result<Queue, String> {
        self.queues
            .get(name)
            .cloned()
            .ok_or_else(|| format!("there is no queue {name}; {}", self.queue_names()))
    }

    fn queue_set(&mut self, name: String, mut change: QueueChange) -> Response {
        let current = match self.existing_queue(&name) {
            Ok(queue) => queue,
            Err(message) => return Response::Error { message },
        };
        if let Err(message) = crate::netsecret::settle(&mut change.settings, &self.store.root) {
            return Response::Error { message };
        }
        let change_names_net = change.settings.net.is_some();
        let change_names_secret = change.settings.net_secret_file.is_some();
        match apply_settings(current, &change.settings) {
            Ok(queue) => {
                if let Err(message) = self.config.network.settle(&queue.settings) {
                    return Response::Error { message };
                }
            }
            Err(message) => return Response::Error { message },
        }
        let id = match self.objects.resolve(&name) {
            Ok(id) => id,
            Err(message) => return Response::Error { message },
        };
        let mut graph = self.objects.clone();
        let node = match graph.node_mut(id) {
            Ok(node) => node,
            Err(message) => return Response::Error { message },
        };
        if let Some(parallel) = change.parallel {
            node.config.insert(
                "max_running".to_owned(),
                parallel.limit().map_or(
                    serde_json::Value::from("unlimited"),
                    serde_json::Value::from,
                ),
            );
        }
        if let Some(paused) = change.paused {
            node.paused = paused;
        }
        for (key, value) in crate::json::fields(&change.settings) {
            if !value.is_null() {
                node.config.insert(key.clone(), value.clone());
            }
        }
        if change_names_net {
            if !change_names_secret {
                node.config.remove("net_secret_file");
            }
            crate::netsecret::shadow(&mut node.config);
        }
        if let Err(message) = self.config.network.validate_graph(&graph) {
            return Response::Error { message };
        }
        if let Err(e) = graph.save(&self.store) {
            return Response::Error {
                message: format!("cannot record queue {name}: {e}"),
            };
        }
        self.objects = graph;
        self.queues = self.objects.queues();
        self.sweep_net_secrets();
        self.admit(now_ms());
        Response::Done {
            line: format!(
                "queue {name} changed: {}",
                describe_queue(&self.queues[&name])
            ),
        }
    }

    fn queue_remove(&mut self, name: String, drain: bool) -> Response {
        let mut queue = match self.existing_queue(&name) {
            Ok(queue) => queue,
            Err(message) => return Response::Error { message },
        };
        let waiting = self.jobs_in(&name, State::Queued);
        let running = self.jobs_in(&name, State::Running);
        if waiting.is_empty() && running.is_empty() {
            return match self.remove_queue_object(&name) {
                Ok(()) => {
                    self.queues.remove(&name);
                    self.drop_link(&name);
                    Response::Done {
                        line: format!("queue {name} removed"),
                    }
                }
                Err(e) => Response::Error {
                    message: format!("cannot remove queue {name}: {e}"),
                },
            };
        }
        let holding = format!(
            "{} waiting and {} running",
            job_list(&waiting),
            job_list(&running)
        );
        if !drain {
            return Response::Error {
                message: format!(
                    "queue {name} holds jobs ({holding}); remove it when they end with: job queue rm {name} --when-empty, or empty it first with: job queue clear {name}"
                ),
            };
        }
        queue.draining = true;
        let mut graph = self.objects.clone();
        let id = match graph.resolve(&name) {
            Ok(id) => id,
            Err(message) => return Response::Error { message },
        };
        match graph.node_mut(id) {
            Ok(node) => node.draining = true,
            Err(message) => return Response::Error { message },
        }
        if let Err(e) = graph.save(&self.store) {
            return Response::Error {
                message: format!("cannot record queue {name}: {e}"),
            };
        }
        self.objects = graph;
        self.queues = self.objects.queues();
        Response::Done {
            line: format!(
                "queue {name} takes no new jobs and is removed when its jobs end ({holding})"
            ),
        }
    }

    fn queue_clear(&mut self, name: String) -> Response {
        if let Err(message) = self.existing_queue(&name) {
            return Response::Error { message };
        }
        let now = now_ms();
        let waiting = self.jobs_in(&name, State::Queued);
        if !waiting.is_empty() {
            let selection = crate::cancellation::Selection {
                scope_id: self.objects.resolve(&name).ok(),
                members: waiting
                    .iter()
                    .filter_map(|id| self.jobs.get(id))
                    .map(crate::cancellation::Member::from)
                    .collect(),
                set: None,
            };
            match self.commit_cancellation(selection, now) {
                Ok(operation)
                    if operation.complete
                        && operation.results.iter().all(|r| r.error.is_none()) => {}
                Ok(operation) => return Response::Cancellation { operation },
                Err(error) => {
                    return Response::Error {
                        message: error.to_string(),
                    };
                }
            }
        }
        let running = self.jobs_in(&name, State::Running);
        let mut line = if waiting.is_empty() {
            format!("queue {name} had no waiting jobs")
        } else {
            format!("queue {name} cleared: cancelled {}", job_list(&waiting))
        };
        if !running.is_empty() {
            line.push_str(&format!(
                "; still running: {}, stopped only by job cancel",
                job_list(&running)
            ));
        }
        self.admit(now);
        Response::Done { line }
    }

    fn remove_queue_object(&mut self, name: &str) -> io::Result<()> {
        if let Ok(id) = self.objects.resolve(name)
            && self.integrations.scopes().contains(&id)
        {
            return Err(io::Error::other(crate::integrations::message(
                "an integration is bound to this object; unbind it first",
            )));
        }
        let mut graph = self.objects.clone();
        graph
            .change(
                crate::objects::Kind::Queue,
                &crate::objects::Operation::Remove {
                    path: name.to_owned(),
                },
            )
            .map_err(io::Error::other)?;
        graph.save(&self.store)?;
        self.objects = graph;
        Ok(())
    }

    fn remove_drained_queues(&mut self) {
        let drained: Vec<String> = self
            .queues
            .values()
            .filter(|q| q.draining)
            .filter(|q| {
                !self
                    .jobs
                    .values()
                    .any(|j| j.spec.queue.as_ref() == Some(&q.name))
            })
            .map(|q| q.name.clone())
            .collect();
        for name in drained {
            if self.remove_queue_object(&name).is_ok() {
                self.queues.remove(&name);
                self.drop_link(&name);
            }
        }
    }

    fn host_info(&self) -> HostInfo {
        let meminfo = host::read_meminfo();
        let count = |state: State| {
            self.jobs
                .values()
                .filter(|j| {
                    if state == State::Running {
                        j.state.active()
                    } else {
                        j.state.editable()
                    }
                })
                .count()
        };
        let io_devices = crate::io_policy::capabilities(self.tree.as_ref());
        HostInfo {
            isolation_controls: Some(crate::isolation::kernel::capabilities()),
            security_controls: crate::security::kernel::capabilities(),
            process_controls: crate::process_policy::kernel::capabilities(),
            output_protocol: Some(crate::streams::PROTOCOL),
            io_devices: io_devices.clone(),
            resource_controls: crate::resource_policy::Controls::default()
                .fields()
                .keys()
                .filter_map(|name| {
                    crate::resource_policy::kernel_file(name).map(|file| {
                        (
                            file.to_owned(),
                            self.tree.as_ref().is_some_and(|tree| tree.supports(file))
                                && match file {
                                    "io.max" => io_devices.iter().any(|device| device.io_max),
                                    "io.weight" => io_devices.iter().any(|device| device.io_weight),
                                    "io.bfq.weight" => {
                                        io_devices.iter().any(|device| device.io_bfq_weight)
                                    }
                                    _ => true,
                                },
                        )
                    })
                })
                .collect(),
            freezer: self.tree.as_ref().is_some_and(|tree| {
                crate::freezer::observed(&tree.jobs()).is_ok()
                    && tree.jobs().join("cgroup.freeze").exists()
            }),
            protocol: crate::model::PROTOCOL,
            terminal_protocol: Some(crate::terminal::PROTOCOL),
            pidfd: true,
            service: crate::service::published(),
            unreadable_records: crate::streams::budget::unreadable(),
            activity: Some(crate::pacing::activity()),
            health: Some(crate::operations::health::report(
                &self.store,
                &self.jobs,
                self.backend,
            )),
            surrounding_limits: Some(crate::operations::limits::read_own()),
            filesystem_quota: Some(crate::cli2::capability::filesystem_quota()),
            integrations: self
                .integrations
                .integrations
                .values()
                .map(|integration| self.integration_view(integration))
                .collect(),
            network: crate::netpolicy::report(&self.config.network),
            version: version(),
            hostname: host::hostname(),
            kernel: host::kernel_release(),
            cores: self.cores,
            memory_total: meminfo.total,
            memory_available: meminfo.available,
            backend: self.backend,
            pool: self.pool,
            devices: self.devices.clone(),
            queues: self.queues.values().cloned().collect(),
            running: count(State::Running),
            waiting: count(State::Queued),
        }
    }

    fn reload_removed_state(&mut self) -> io::Result<()> {
        self.objects = crate::objects::Graph::load(&self.store)?;
        self.queues = self.objects.queues();
        self.links = self
            .store
            .load_links()
            .into_iter()
            .map(|link| (link.name.clone(), link))
            .collect();
        self.history = std::cell::OnceCell::new();
        Ok(())
    }

    fn reconcile_removal(&mut self) -> io::Result<()> {
        if crate::removal::recover(&self.store)? {
            self.reload_removed_state()?;
        }
        Ok(())
    }

    pub fn tick(&mut self, census: &procs::Census) {
        let updates_ready = self.reconcile_resource_updates(true).is_ok() && !self.update_pending();
        let removal_ready = self.reconcile_removal().is_ok();
        let now = now_ms();
        self.reconcile_cancellations(now, None);
        self.collect_finished(now);
        if updates_ready {
            self.clean_domains();
        }
        for id in self.running_ids() {
            self.reconcile_freezer(id, now);
        }
        self.watch(now, census);
        if removal_ready {
            let jobs = &self.jobs;
            self.launches.keep(|id| jobs.contains_key(&id));
            self.admit_within(now, crate::pacing::STARTS_PER_PASS, false);
        }
        if removal_ready && updates_ready {
            self.remove_drained_queues();
        }
        self.hold_host_cores();
        self.step_services(now);
        self.step_confirmations(now);
    }

    fn step_services(&mut self, now: u64) {
        if !self.services.active() || self.machine_ending {
            return;
        }
        self.services.observe(&self.jobs);
        if crate::statelog::reserve::refusal().is_some() {
            self.write_services_status(now);
            return;
        }
        self.submit_service_cleanups(now);
        let starts = self.services.due(now);
        if !starts.is_empty() {
            self.services_queue();
        }
        for start in starts {
            let result = self.submit_for_service(start.spec, start.env);
            self.services.submitted(&start.name, result, now);
        }
        self.write_services_status(now);
    }

    fn services_queue(&mut self) {
        if self.queues.contains_key(crate::services::QUEUE) {
            return;
        }
        let _ = self.queue_add(
            crate::services::QUEUE.to_owned(),
            QueueChange {
                parallel: Some(Parallel::All),
                ..QueueChange::default()
            },
        );
    }

    fn submit_for_service(&mut self, spec: Spec, env: Env) -> Result<u64, String> {
        self.submitting_service = true;
        let response = self.submit(spec, env, false, None);
        self.submitting_service = false;
        match response {
            Response::Submitted { job } => Ok(job.id),
            Response::Error { message } => Err(message),
            other => Err(format!("{other:?}")),
        }
    }

    fn submit_service_cleanups(&mut self, now: u64) -> Vec<u64> {
        let cleanups = self.services.cleanups();
        if !cleanups.is_empty() {
            self.services_queue();
        }
        let mut ids = Vec::new();
        for cleanup in cleanups {
            let result = self.submit_for_service(cleanup.spec, cleanup.env);
            if let Ok(id) = &result {
                ids.push(*id);
            }
            self.services.cleanup_submitted(&cleanup.name, result, now);
        }
        ids
    }

    fn write_services_status(&self, now: u64) {
        let jobs = &self.jobs;
        self.services.write_status(now, |id| {
            crate::services::main_pid(jobs.get(&id).and_then(|job| job.shim_pid))
        });
    }

    fn services_request(&mut self, verb: &str, name: Option<&str>) -> Response {
        let now = now_ms();
        if !self.services.active() {
            return Response::Error {
                message: crate::services::message(
                    "this jobd runs no services: they are run by the system service of a machine whose process 1 is job-init, from /etc/job/services",
                ),
            };
        }
        let jobs = &self.jobs;
        let pid_of =
            |id: u64| crate::services::main_pid(jobs.get(&id).and_then(|job| job.shim_pid));
        let answer = match (verb, name) {
            ("list", None) => Ok(self.services.table(now, pid_of)),
            ("status", Some(name)) => {
                let pid = self.services.job_of(name).and_then(pid_of);
                self.services.describe(name, now, pid)
            }
            ("start", Some(name)) => self.services.start(name, now),
            ("stop", Some(name)) => self.services.stop(name, now).map(|(line, job)| {
                if let Some(id) = job {
                    self.stop(
                        id,
                        StopKind::Cancelled,
                        format!("stopped by job system stop {name}"),
                        true,
                        now,
                    );
                }
                line
            }),
            ("restart", Some(name)) => self.services.restart(name, now).map(|(line, job)| {
                if let Some(id) = job {
                    self.stop(
                        id,
                        StopKind::Cancelled,
                        format!("stopped by job system restart {name}"),
                        true,
                        now,
                    );
                }
                line
            }),
            ("job", Some(name)) => self.services.job_of(name).map(|id| id.to_string()).ok_or_else(|| {
                let state = self.services.entries.get(name).map(|entry| entry.phase.word());
                match state {
                    Some(word) => format!(
                        "{name} has no Job now ({word}); job system status {name} names its last end"
                    ),
                    None => format!("no service {name} is declared in {}", crate::services::DIRECTORY),
                }
            }),
            ("enable", Some(name)) => self.services.enable(name, true, now),
            ("disable", Some(name)) => self.services.enable(name, false, now),
            ("reset", Some(name)) => self.services.reset(name, now),
            _ => Err(crate::services::message(
                "usage: job system list|status|start|stop|restart|enable|disable|reset [NAME]",
            )),
        };
        self.step_services(now);
        match answer {
            Ok(line) => Response::Done { line },
            Err(message) => Response::Error { message },
        }
    }

    pub fn load_services(&mut self, runtime: &Path) {
        let Some(directory) =
            std::env::var_os(crate::services::DIRECTORY_VARIABLE).map(PathBuf::from)
        else {
            return;
        };
        if self.level != crate::service::level::Level::System || !directory.is_dir() {
            return;
        }
        let directory = directory.as_path();
        let now = now_ms();
        self.services = crate::services::Manager::load(
            directory,
            Path::new("/"),
            runtime,
            &self.store.root,
            now,
        );
        self.services.adopt(self.jobs.values(), now);
        self.step_services(now);
    }

    pub fn host_cores_held(&self) -> Option<(u64, String)> {
        self.queues
            .values()
            .filter(|q| !self.jobs_in(&q.name, State::Running).is_empty())
            .filter_map(|q| Some((q.settings.host_cores_milli?, q.name.clone())))
            .min()
    }

    fn hold_host_cores(&mut self) {
        let Some(tree) = &self.tree else {
            return;
        };
        let held = self.host_cores_held().map(|(milli, _)| milli);
        if self.host_cores_written == Some(held)
            || (held.is_none()
                && self.host_cores_written.is_none()
                && !self.config.profile.legacy())
        {
            return;
        }
        if std::fs::write(tree.jobs().join("cpu.max"), cpu_max(held)).is_ok() {
            self.host_cores_written = Some(held);
        }
    }
}

pub fn cpu_max(held_milli: Option<u64>) -> String {
    const PERIOD_US: u64 = 100_000;
    match held_milli {
        Some(milli) => format!("{} {PERIOD_US}", (milli * PERIOD_US / MILLI).max(1000)),
        None => format!("max {PERIOD_US}"),
    }
}

pub fn version() -> String {
    match option_env!("JOB_COMMIT") {
        Some(commit) => format!("{} ({commit})", env!("CARGO_PKG_VERSION")),
        None => env!("CARGO_PKG_VERSION").to_string(),
    }
}

fn job_list(ids: &[u64]) -> String {
    match ids {
        [] => "no job".to_string(),
        [one] => format!("job {one}"),
        _ => format!(
            "jobs {}",
            ids.iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

const QUEUE_VERBS: [&str; 8] = [
    "add", "set", "rm", "clear", "pause", "resume", "help", "default",
];
const QUEUE_NAME_LIMIT: usize = 32;

pub fn check_queue_name(name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name.len() <= QUEUE_NAME_LIMIT
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && name.as_bytes()[0].is_ascii_lowercase();
    if !valid {
        return Err(format!(
            "`{name}` is not a queue name; a name starts with a lowercase letter and has at most {QUEUE_NAME_LIMIT} lowercase letters, digits, - and _"
        ));
    }
    if QUEUE_VERBS.contains(&name) {
        return Err(format!(
            "`{name}` is a word of the queue command and cannot name a queue"
        ));
    }
    Ok(())
}

fn apply_settings(mut queue: Queue, change: &Settings) -> Result<Queue, String> {
    if let Some(dir) = &change.dir {
        let here = change.on.is_none() && queue.settings.on.is_none();
        if here && (!dir.is_absolute() || !dir.is_dir()) {
            return Err(format!("the directory {} does not exist", dir.display()));
        }
        queue.settings.dir = Some(dir.clone());
    }
    if change.cores_milli.is_some() {
        queue.settings.cores_milli = change.cores_milli;
    }
    if change.memory.is_some() {
        queue.settings.memory = change.memory;
    }
    if change.net.is_some() {
        queue.settings.net = change.net.clone();
        queue.settings.net_secret_file = change.net_secret_file.clone();
    } else if change.net_secret_file.is_some() {
        queue.settings.net_secret_file = change.net_secret_file.clone();
    }
    if change.on.is_some() {
        queue.settings.on = change.on.clone();
    }
    if change.bandwidth.is_some() {
        queue.settings.bandwidth = change.bandwidth;
    }
    if change.job_bandwidth.is_some() {
        queue.settings.job_bandwidth = change.job_bandwidth;
    }
    if change.monitor.is_some() {
        queue.settings.monitor = change.monitor.clone();
    }
    if change.host_cores_milli.is_some() {
        queue.settings.host_cores_milli = change.host_cores_milli;
    }
    Ok(queue)
}

fn describe_caps(settings: &Settings) -> String {
    let mut caps = Vec::new();
    if let Some(cores) = settings.cores_milli {
        caps.push(crate::resources::format_cores(cores));
    }
    if let Some(memory) = settings.memory {
        caps.push(format!("{} memory", format_bytes(memory)));
    }
    caps.join(" and ")
}

pub fn describe_queue(queue: &Queue) -> String {
    let mut parts = vec![match queue.parallel {
        Some(1) => "one job at a time".to_string(),
        Some(n) => format!("{n} jobs at a time"),
        None => "as many jobs at a time as the pool admits".to_string(),
    }];
    parts.push("in the order they came".to_string());
    let caps = describe_caps(&queue.settings);
    if !caps.is_empty() {
        parts.push(format!("holding at most {caps} together"));
    }
    if let Some(dir) = &queue.settings.dir {
        parts.push(format!("in {}", dir.display()));
    }
    if let Some(net) = &queue.settings.net {
        parts.push(net.describe());
    }
    if let Some(remote) = &queue.settings.on {
        parts.push(format!("on {}", remote.target));
    }
    if let Some(rate) = queue.settings.bandwidth {
        parts.push(format!(
            "{} together each way",
            crate::units::format_rate(rate)
        ));
    }
    if let Some(rate) = queue.settings.job_bandwidth {
        parts.push(format!("{} per job", crate::units::format_rate(rate)));
    }
    if let Some(monitor) = &queue.settings.monitor {
        parts.push(format!("on monitor {monitor}"));
    }
    if let Some(milli) = queue.settings.host_cores_milli {
        parts.push(format!(
            "holding this host's jobs to {} together while one of its jobs runs",
            format_cores(milli)
        ));
    }
    if queue.paused {
        parts.push("paused".to_string());
    }
    if queue.draining {
        parts.push("removed when its jobs end".to_string());
    }
    parts.join(", ")
}

fn shim_of(job: &Job) -> Option<(i32, u64)> {
    job.shim_pid.zip(job.shim_start_ticks)
}

fn signal_job(
    cgroup: Option<&Path>,
    supervisor: Option<&crate::process::Handle>,
    signal: i32,
) -> io::Result<usize> {
    let targets = match cgroup {
        Some(path) => Tree::processes(path)
            .into_iter()
            .filter_map(procs::stat_of)
            .collect(),
        None => {
            let Some(supervisor) = supervisor.filter(|handle| handle.alive().unwrap_or(false))
            else {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            };
            let targets = procs::descendants(supervisor.pid, &procs::all());
            if !supervisor.alive().unwrap_or(false) {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            targets
        }
    };
    let mut delivered = 0;
    for stat in targets {
        let result =
            crate::process::Handle::open(stat.pid, Some(stat.start_ticks)).and_then(|handle| {
                if let Some(path) = cgroup
                    && !Tree::processes(path).contains(&stat.pid)
                {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                handle.signal(signal)
            });
        match result {
            Ok(()) => delivered += 1,
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(delivered)
}

fn spawn_shim(
    store: &Store,
    id: u64,
    cgroup: Option<&Path>,
    shims: Option<PathBuf>,
    record: &std::os::fd::OwnedFd,
) -> io::Result<(crate::process::Handle, crate::durability::launch::Gate)> {
    let mut command = Command::new(OWN_IMAGE);
    command
        .arg("shim")
        .arg("--state")
        .arg(&store.root)
        .arg("--id")
        .arg(id.to_string())
        .args(crate::service::access::supervisor_arguments());
    if let Some(path) = cgroup {
        command.arg("--cgroup").arg(path);
    }
    if let Some(path) = crate::operations::access::supervisor_argument(store, id)? {
        command.arg("--terminal-socket").arg(path);
    }
    let errors = fs::File::create(store.job_dir(id).join("shim.err"))?;
    if crate::broker::active() {
        let terminal = crate::operations::access::supervisor_argument(store, id)?;
        let (gate, reader) = crate::durability::launch::gate_pipe()?;
        let (pid, pidfd) =
            crate::broker::spawn(id, cgroup, terminal.as_deref(), &reader, &errors, record)?;
        drop(reader);
        return Ok((crate::process::Handle::adopt(pidfd, pid)?, gate));
    }
    let handed = record.as_raw_fd();
    command
        .arg("--record")
        .arg(handed.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(errors);
    let shims_procs = shims.and_then(|p| {
        std::ffi::CString::new(p.join("cgroup.procs").as_os_str().as_encoded_bytes()).ok()
    });
    let detached = move || {
        let _ = job_sys::process::new_session();
        job_sys::process::restore_open_files()?;
        job_sys::fs::inherit(handed)?;
        if let Some(file) = &shims_procs {
            let _ = job_sys::fs::write(file, b"0");
        }
        Ok(())
    };
    // SAFETY: the closure makes system calls on values moved into it and allocates nothing, so a lock another thread held at the fork does not matter.
    unsafe { command.pre_exec(detached) };
    let (gate, held) = crate::durability::launch::gate(&mut command)?;
    let mut child = command.spawn()?;
    drop(held);
    let pid = child.id() as i32;
    let handle = match crate::process::Handle::open(pid, None) {
        Ok(handle) => handle,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    std::thread::spawn(move || child.wait());
    Ok((handle, gate))
}

fn handle(shared: &Arc<Shared>, stream: UnixStream) -> io::Result<()> {
    let admitted = crate::service::access::shared().admits(&stream);
    let peer_ok = admitted.is_some();
    if let Some(uid) = admitted {
        crate::service::access::enter(uid);
    }
    let peer = crate::durability::peer::of(&stream).filter(|_| peer_ok);
    crate::durability::peer::enter(peer);
    crate::management::enter(
        crate::management::required() && peer.is_some_and(|peer| shared.managed(peer.pid)),
    );
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let limit = if peer_ok {
        REQUEST_LIMIT
    } else {
        REFUSED_REQUEST_LIMIT
    };
    let line = match read_request(&mut reader, limit)? {
        Ok(line) => line,
        Err(read) => {
            if !peer_ok {
                let message = crate::service::access::shared().refusal();
                crate::durability::audit::refused(crate::durability::peer::of(&writer), &message);
            }
            let response = Response::Error {
                message: format!(
                    "the request is longer than {} bytes ({read} read); it was refused unread",
                    limit
                ),
            };
            let mut bytes = serde_json::to_vec(&response).unwrap_or_default();
            bytes.push(b'\n');
            return writer.write_all(&bytes);
        }
    };
    reader.get_ref().set_read_timeout(None)?;
    if crate::clientif::greeted(&line) {
        return crate::clientif::serve(shared, &line, reader, writer, peer_ok);
    }
    let language = crate::durability::negotiation::language_of(&line);
    crate::reader::within(language.as_deref(), || {
        answer_native(shared, &line, reader, writer, peer_ok)
    })
}

fn answer_native(
    shared: &Arc<Shared>,
    line: &[u8],
    reader: BufReader<UnixStream>,
    mut writer: UnixStream,
    peer_ok: bool,
) -> io::Result<()> {
    let inflight = crate::service::stop::inflight();
    if crate::service::stop::stopping() {
        return Ok(());
    }
    let response = if !peer_ok {
        let message = crate::service::access::shared().refusal();
        crate::durability::audit::refused(crate::durability::peer::of(&writer), &message);
        Response::Error { message }
    } else {
        match crate::durability::negotiation::receive(line) {
            Ok(request) if crate::operations::output::wanted(&request) => {
                match foreign_output(shared, &request) {
                    Some(id) => Response::Error {
                        message: crate::users::foreign_job(id),
                    },
                    None => {
                        let store = shared
                            .daemon
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .store
                            .clone();
                        drop(inflight);
                        return crate::operations::output::serve(&store, request, writer);
                    }
                }
            }
            Ok(request) if crate::auth::wanted(&request) => {
                drop(inflight);
                return crate::auth::serve(shared.as_ref(), request, reader, writer);
            }
            received => {
                crate::durability::answered(line, received, |request| respond(shared, request))
            }
        }
    };
    let mut bytes = crate::netsecret::rendered(&response)?;
    bytes.push(b'\n');
    let sent = writer.write_all(&bytes);
    drop(writer);
    crate::durability::audit::flush();
    crate::operations::journal::flush();
    drop(inflight);
    sent
}

fn foreign_output(shared: &Shared, request: &Request) -> Option<u64> {
    let id = crate::operations::output::job_of(request)?;
    let viewer = crate::users::restricted(crate::service::access::actor_uid());
    shared.foreign(id, viewer).then_some(id)
}

const REQUEST_LIMIT: u64 = 4 << 20;
const REFUSED_REQUEST_LIMIT: u64 = 4096;

fn read_request<R: BufRead>(reader: &mut R, limit: u64) -> io::Result<Result<Vec<u8>, u64>> {
    let mut line = Vec::new();
    let read =
        std::io::Read::take(&mut *reader, limit.saturating_add(1)).read_until(b'\n', &mut line)?;
    let read = read as u64;
    if read > limit {
        return Ok(Err(read));
    }
    Ok(Ok(line))
}

impl Shared {
    pub(crate) fn claim(
        &self,
        pid: i32,
        uid: u32,
        terminal: &Path,
    ) -> Result<Claimed, crate::management::Condition> {
        use crate::management::Condition;
        let cgroup =
            std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|_| Condition::Gone)?;
        let id = crate::management::job_of(&cgroup).ok_or(Condition::NotLoginShell)?;
        let (person, session, registered, shim, console, owner, peer) = {
            let daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
            let job = daemon.jobs.get(&id).ok_or(Condition::NotLoginShell)?;
            if !job.state.active() {
                return Err(Condition::NotLoginShell);
            }
            let person = job
                .spec
                .declared
                .labels
                .get(crate::management::SESSION_LABEL)
                .cloned()
                .ok_or(Condition::NotLoginShell)?;
            let owner = job
                .spec
                .declared
                .identity
                .as_ref()
                .map_or(0, |identity| identity.uid);
            let registered = job
                .spec
                .session
                .strip_prefix("ssh:")
                .and_then(|rest| rest.rsplit(':').next())
                .and_then(|word| word.parse::<i32>().ok());
            (
                person,
                job.spec.session.clone(),
                registered,
                job.shim_pid,
                job.spec.declared.console.clone(),
                owner,
                job.spec
                    .declared
                    .labels
                    .get(crate::management::PEER_LABEL)
                    .cloned(),
            )
        };
        if owner != uid {
            return Err(Condition::NotLoginShell);
        }
        if uid != 0 && !crate::users::in_group(uid, crate::users::ADMIN_GROUP) {
            return Err(Condition::NotAdmin);
        }
        let parent_of = |pid: i32| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|text| crate::management::stat(&text))
                .map(|stat| stat.parent)
        };
        let parent = parent_of(pid).ok_or(Condition::Gone)?;
        let own_shell = match (registered, console) {
            (Some(registered), _) => {
                parent_of(parent) == Some(registered)
                    && terminal.to_string_lossy().starts_with("/dev/pts/")
            }
            (None, Some(console)) => shim == Some(parent) && console.as_path() == terminal,
            (None, None) => false,
        };
        if !own_shell {
            return Err(Condition::NotLoginShell);
        }
        if registered.is_some() && !peer.as_deref().is_some_and(crate::management::remote) {
            return Err(Condition::LocalPeer);
        }
        if !self
            .claimed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id)
        {
            return Err(Condition::Claimed);
        }
        Ok(Claimed {
            job: id,
            person,
            session,
            uid,
            label: id.to_string(),
            mandate: None,
        })
    }

    pub(crate) fn mandate(&self, id: u64) -> Option<(crate::management::mandate::Mandate, bool)> {
        let daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let mandate = crate::management::mandate::load(&daemon.store)
            .mandates
            .into_iter()
            .find(|mandate| mandate.id == id)?;
        let active = daemon
            .jobs
            .get(&mandate.session)
            .is_some_and(|job| job.state.active());
        let current = mandate.current(now_ms(), active);
        Some((mandate, current))
    }

    pub(crate) fn claim_mandate(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<Claimed, crate::management::Condition> {
        use crate::management::Condition;
        let process = crate::management::read(pid);
        if process.executable.is_none() && process.stat.is_none() {
            return Err(Condition::Unreadable);
        }
        let own = std::env::current_exe().map_err(|_| Condition::Unreadable)?;
        if process.executable.as_deref() != Some(own.as_path()) {
            return Err(Condition::NotServer);
        }
        let cgroup =
            std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|_| Condition::Gone)?;
        let session = crate::management::job_of(&cgroup).ok_or(Condition::NoMandate)?;
        let daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let job = daemon
            .jobs
            .get(&session)
            .filter(|job| job.state.active())
            .ok_or(Condition::NoMandate)?;
        let owner = job
            .spec
            .declared
            .identity
            .as_ref()
            .map_or(job.owner.unwrap_or(job_sys::ids::euid()), |identity| {
                identity.uid
            });
        if owner != uid {
            return Err(Condition::NoMandate);
        }
        let now = now_ms();
        let mandate = crate::management::mandate::load(&daemon.store)
            .mandates
            .into_iter()
            .rev()
            .find(|mandate| mandate.session == session && mandate.current(now, true))
            .ok_or(Condition::NoMandate)?;
        Ok(Claimed {
            job: session,
            person: mandate.person.clone(),
            session: format!("mandate:{}", mandate.id),
            uid: mandate.person_uid,
            label: format!("mandate:{}", mandate.id),
            mandate: Some(mandate.id),
        })
    }

    pub(crate) fn stage(
        &self,
        label: &str,
        staged: crate::management::history::Staged,
    ) -> Result<usize, String> {
        let mut daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        daemon.stage(label, staged)
    }

    pub(crate) fn apply_now(
        &self,
        staged: crate::management::history::Staged,
        person: &str,
        session: &str,
        mandate: Option<u64>,
    ) -> Result<crate::management::history::Change, String> {
        let mut daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let change = daemon.apply_change(
            &[staged],
            person,
            session,
            mandate,
            "",
            None,
            Vec::new(),
            Vec::new(),
        );
        drop(daemon);
        self.changed.notify_all();
        change
    }

    pub(crate) fn session_ended(&self, label: &str) {
        let mut daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let lines = daemon.session_ended(label);
        drop(daemon);
        for line in lines {
            crate::service::log::info(&line);
        }
        self.changed.notify_all();
    }

    pub(crate) fn session_state(&self, label: &str) -> (usize, Option<u64>) {
        let daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        (
            daemon.candidate_count(label),
            daemon.confirm_left_ms(label).map(|ms| ms / 1000),
        )
    }

    pub(crate) fn job_of_cgroup(&self, cgroup: &str) -> Option<u64> {
        let line = cgroup
            .lines()
            .find_map(|line| line.strip_prefix("0::"))?
            .trim_end()
            .to_owned();
        let parts: Vec<&str> = line.split('/').collect();
        let candidates: Vec<u64> = parts
            .windows(2)
            .filter(|pair| pair[0] == "jobs")
            .filter_map(|pair| pair[1].parse().ok())
            .collect();
        let daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        candidates.into_iter().find(|id| {
            daemon
                .jobs
                .get(id)
                .and_then(|job| job.workload_cgroup.clone())
                .is_some_and(|recorded| {
                    let recorded = recorded.to_string_lossy().into_owned();
                    let relative = recorded
                        .strip_prefix("/sys/fs/cgroup")
                        .unwrap_or(&recorded)
                        .to_owned();
                    line == relative || line.starts_with(&format!("{relative}/"))
                })
        })
    }

    pub(crate) fn job_facts(&self, id: u64) -> Option<JobFacts> {
        let daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let job = daemon.jobs.get(&id)?;
        Some(JobFacts {
            queue: job.spec.queue.clone(),
            labels: job.spec.declared.labels.clone(),
            session: job.spec.session.clone(),
            verifies_passwords: job.spec.declared.verifies_passwords,
            may_act: job.spec.declared.may_act.clone(),
        })
    }

    pub(crate) fn foreign(&self, id: u64, viewer: Option<u32>) -> bool {
        viewer.is_some()
            && self
                .daemon
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .load(id)
                .is_some_and(|job| crate::users::foreign(job.owner, viewer))
    }

    pub(crate) fn carry(
        &self,
        uid: u32,
        management: Option<&Claimed>,
        words: &[String],
        columns: Option<u64>,
    ) -> Result<u64, String> {
        let image = std::env::current_exe().map_err(|error| error.to_string())?;
        let argv = std::iter::once(image.display().to_string())
            .chain(words.iter().cloned())
            .collect();
        self.carry_argv(
            uid,
            management,
            argv,
            PathBuf::from("/"),
            crate::services::QUEUE,
            "route",
            columns,
        )
    }

    pub(crate) fn submit_for(
        &self,
        uid: u32,
        management: Option<&Claimed>,
        submission: management_domains::Submission,
        cwd: Option<PathBuf>,
        columns: Option<u64>,
    ) -> Result<u64, String> {
        {
            let daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
            if !daemon.queues.contains_key(&submission.queue) {
                return Err(format!(
                    "{} submits into the queue {}, which does not exist; it is made with the domain's configuration",
                    submission.domain, submission.queue
                ));
            }
        }
        let cwd = cwd
            .filter(|cwd| cwd.is_absolute())
            .unwrap_or_else(|| PathBuf::from("/"));
        self.carry_argv(
            uid,
            management,
            submission.argv,
            cwd,
            &submission.queue,
            &format!("domain:{}", submission.domain),
            columns,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate input of the call; no existing type groups them"
    )]
    fn carry_argv(
        &self,
        uid: u32,
        management: Option<&Claimed>,
        argv: Vec<String>,
        cwd: PathBuf,
        queue: &str,
        carrier: &str,
        columns: Option<u64>,
    ) -> Result<u64, String> {
        let own = job_sys::ids::euid();
        let identity = if uid == 0 || uid == own {
            None
        } else {
            let mut identity = crate::services::identity::resolve_uid(Path::new("/"), uid)?;
            let admins = crate::users::group_id(crate::users::ADMIN_GROUP);
            identity.groups.retain(|group| Some(*group) != admins);
            Some(Box::new(identity))
        };
        let mut labels = BTreeMap::new();
        labels.insert(
            crate::management::CARRIED_LABEL.to_owned(),
            carrier.to_owned(),
        );
        if let Some(claimed) = management {
            labels.insert(
                crate::management::MANAGEMENT_LABEL.to_owned(),
                claimed.label.clone(),
            );
        }
        let spec = Spec {
            argv,
            cwd,
            session: management
                .map_or_else(|| format!("route:{uid}"), |claimed| claimed.session.clone()),
            declared: crate::model::Declared {
                labels,
                identity,
                ..crate::model::Declared::default()
            },
            queue: Some(queue.to_owned()),
        };
        let mut vars = vec![
            ("PATH".to_owned(), "/usr/local/bin:/usr/bin".to_owned()),
            ("TERM".to_owned(), "dumb".to_owned()),
        ];
        if let Some(account) = crate::users::account_of(uid) {
            vars.push(("HOME".to_owned(), account.home.display().to_string()));
        }
        if let Some(columns) = columns {
            vars.push(("COLUMNS".to_owned(), columns.to_string()));
        }
        if let Some(language) = crate::reader::language() {
            vars.push(("LANG".to_owned(), crate::reader::posix_of(&language)));
        }
        for name in crate::management::CARRIED_ENVIRONMENT {
            if let Some(value) = std::env::var_os(name) {
                vars.push((name.to_owned(), value.to_string_lossy().into_owned()));
            }
        }
        let actor = crate::service::access::actor_uid();
        crate::service::access::enter(uid);
        let mut daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        if queue == crate::services::QUEUE && !daemon.queues.contains_key(crate::services::QUEUE) {
            let _ = daemon.queue_add(
                crate::services::QUEUE.to_owned(),
                QueueChange {
                    parallel: Some(Parallel::All),
                    ..QueueChange::default()
                },
            );
        }
        daemon.submitting_service = true;
        let response = daemon.submit(spec, Env { vars }, false, None);
        daemon.submitting_service = false;
        drop(daemon);
        crate::service::access::enter(actor);
        self.changed.notify_all();
        match response {
            Response::Submitted { job } => Ok(job.id),
            Response::Error { message } => Err(message),
            other => Err(format!("{other:?}")),
        }
    }

    pub(crate) fn managed(&self, pid: i32) -> bool {
        let Some(id) = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .ok()
            .and_then(|cgroup| crate::management::job_of(&cgroup))
        else {
            return false;
        };
        let daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let Some(label) = daemon
            .jobs
            .get(&id)
            .filter(|job| job.state.active())
            .and_then(|job| {
                job.spec
                    .declared
                    .labels
                    .get(crate::management::MANAGEMENT_LABEL)
            })
            .cloned()
        else {
            return false;
        };
        if let Some(mandate) = label
            .strip_prefix("mandate:")
            .and_then(|id| id.parse::<u64>().ok())
        {
            let now = now_ms();
            return crate::management::mandate::load(&daemon.store)
                .mandates
                .iter()
                .find(|found| found.id == mandate)
                .is_some_and(|found| {
                    let active = daemon
                        .jobs
                        .get(&found.session)
                        .is_some_and(|job| job.state.active());
                    found.current(now, active)
                });
        }
        let Ok(login) = label.parse::<u64>() else {
            return false;
        };
        daemon
            .jobs
            .get(&login)
            .is_some_and(|job| job.state.active())
    }

    pub(crate) fn stop_carried(&self, id: u64) {
        let mut daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let _ = daemon.cancel(id, "", now_ms());
        drop(daemon);
        self.changed.notify_all();
    }
}

const SSH_SESSION_START: std::time::Duration = std::time::Duration::from_secs(10);

impl crate::auth::Sessions for Shared {
    fn store(&self) -> Store {
        self.daemon
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .store
            .clone()
    }

    fn login_console(&self, pid: i32) -> Result<PathBuf, String> {
        let refused = || {
            format!(
                "process {pid} is not a login service; only a service declared with login = true opens sessions"
            )
        };
        let cgroup =
            std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|_| refused())?;
        let path = cgroup
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .ok_or_else(refused)?;
        let mut parts = path.split('/').skip_while(|part| *part != "jobs").skip(1);
        let id: u64 = parts
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or_else(refused)?;
        let daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let job = daemon.jobs.get(&id).ok_or_else(refused)?;
        let name = job
            .spec
            .declared
            .labels
            .get(crate::services::LABEL)
            .ok_or_else(refused)?;
        let declared = daemon
            .services
            .entries
            .get(name)
            .and_then(|entry| entry.declaration.as_ref().ok())
            .ok_or_else(refused)?;
        if !declared.file.login || daemon.services.job_of(name) != Some(id) {
            return Err(refused());
        }
        job.spec.declared.console.clone().ok_or_else(refused)
    }

    fn open(&self, user: &str, console: &Path) -> Result<u64, String> {
        let account =
            crate::users::account(user).ok_or_else(|| format!("there is no user {user}"))?;
        let identity = if account.uid == 0 {
            None
        } else {
            let mut identity = crate::services::identity::resolve_uid(Path::new("/"), account.uid)?;
            let admins = crate::users::group_id(crate::users::ADMIN_GROUP);
            identity.groups.retain(|group| Some(*group) != admins);
            Some(Box::new(identity))
        };
        let home = account.home.display().to_string();
        let mut labels = BTreeMap::new();
        labels.insert(crate::management::SESSION_LABEL.to_owned(), user.to_owned());
        let spec = Spec {
            argv: vec![account.shell.clone(), "-l".to_owned()],
            cwd: Some(account.home.clone())
                .filter(|path| path.is_dir())
                .unwrap_or_else(|| PathBuf::from("/")),
            session: format!("login:{user}:{}", console.display()),
            declared: crate::model::Declared {
                labels,
                identity,
                console: Some(console.to_path_buf()),
                security: crate::users::session_security(),
                ..crate::model::Declared::default()
            },
            queue: Some(crate::services::QUEUE.to_owned()),
        };
        let vars = vec![
            ("PATH".to_owned(), "/usr/local/bin:/usr/bin".to_owned()),
            ("TERM".to_owned(), "linux".to_owned()),
            ("HOME".to_owned(), home),
            ("USER".to_owned(), user.to_owned()),
            ("LOGNAME".to_owned(), user.to_owned()),
            ("SHELL".to_owned(), account.shell),
            (
                "XDG_RUNTIME_DIR".to_owned(),
                crate::users::runtime_dir(account.uid).display().to_string(),
            ),
        ];
        let actor = crate::service::access::actor_uid();
        crate::service::access::enter(account.uid);
        let mut daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        daemon.submitting_service = true;
        let response = daemon.submit(spec, Env { vars }, false, None);
        daemon.submitting_service = false;
        drop(daemon);
        crate::service::access::enter(actor);
        self.changed.notify_all();
        match response {
            Response::Submitted { job } => Ok(job.id),
            Response::Error { message } => Err(message),
            other => Err(format!("{other:?}")),
        }
    }

    fn elevated(&self, spec: Spec, env: Env) -> Response {
        let mut daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        daemon.elevating = true;
        let response = daemon.submit(spec, env, false, None);
        daemon.elevating = false;
        drop(daemon);
        self.changed.notify_all();
        response
    }

    fn open_ssh(
        &self,
        user: &str,
        pid: i32,
        peer: Option<&str>,
        local: Option<&str>,
    ) -> Result<u64, String> {
        if pid <= 1 {
            return Err(format!("pid {pid} is not an SSH session's process"));
        }
        let start_ticks = crate::procs::stat_of(pid)
            .map(|stat| stat.start_ticks)
            .ok_or_else(|| format!("pid {pid} does not exist"))?;
        let account =
            crate::users::account(user).ok_or_else(|| format!("there is no user {user}"))?;
        let identity = if account.uid == 0 {
            None
        } else {
            let mut identity = crate::services::identity::resolve_uid(Path::new("/"), account.uid)?;
            let admins = crate::users::group_id(crate::users::ADMIN_GROUP);
            identity.groups.retain(|group| Some(*group) != admins);
            Some(Box::new(identity))
        };
        let image = std::env::current_exe().map_err(|error| error.to_string())?;
        let mut labels = BTreeMap::new();
        labels.insert(crate::management::SESSION_LABEL.to_owned(), user.to_owned());
        if let Some(peer) = peer {
            labels.insert(crate::management::PEER_LABEL.to_owned(), peer.to_owned());
        }
        if let Some(local) = local.filter(|local| local.parse::<std::net::IpAddr>().is_ok()) {
            labels.insert(crate::management::LOCAL_LABEL.to_owned(), local.to_owned());
        }
        let spec = Spec {
            argv: vec![
                image.display().to_string(),
                "hold".to_owned(),
                pid.to_string(),
            ],
            cwd: PathBuf::from("/"),
            session: format!("ssh:{user}:{pid}"),
            declared: crate::model::Declared {
                labels,
                identity,
                security: crate::users::session_security(),
                ..crate::model::Declared::default()
            },
            queue: Some(crate::services::QUEUE.to_owned()),
        };
        let vars = vec![("PATH".to_owned(), "/usr/local/bin:/usr/bin".to_owned())];
        let actor = crate::service::access::actor_uid();
        crate::service::access::enter(account.uid);
        let mut daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
        daemon.submitting_service = true;
        let response = daemon.submit(spec, Env { vars }, false, None);
        daemon.submitting_service = false;
        drop(daemon);
        crate::service::access::enter(actor);
        self.changed.notify_all();
        let id = match response {
            Response::Submitted { job } => job.id,
            Response::Error { message } => return Err(message),
            other => return Err(format!("{other:?}")),
        };
        let deadline = std::time::Instant::now() + SSH_SESSION_START;
        let cgroup = loop {
            let found = {
                let daemon = self.daemon.lock().unwrap_or_else(|p| p.into_inner());
                daemon.jobs.get(&id).map(|job| {
                    (
                        job.state == crate::model::State::Running,
                        job.workload_cgroup.clone(),
                        job.state.terminal(),
                    )
                })
            };
            match found {
                Some((true, Some(cgroup), _)) => break cgroup,
                Some((_, _, false)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                _ => {
                    return Err(format!(
                        "the session Job {id} of {user} did not start within {} s",
                        SSH_SESSION_START.as_secs()
                    ));
                }
            }
        };
        if crate::broker::active() {
            crate::broker::join_cgroup(pid, start_ticks, &cgroup)
                .map_err(|error| error.to_string())?;
        } else {
            std::fs::write(cgroup.join("cgroup.procs"), pid.to_string())
                .map_err(|error| format!("{}: {error}", cgroup.display()))?;
        }
        Ok(id)
    }

    fn running(&self, id: u64) -> bool {
        self.daemon
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .jobs
            .get(&id)
            .is_some_and(|job| !job.state.terminal())
    }
}

fn reads_only(request: &Request) -> bool {
    crate::cli2::read_only(request)
        || matches!(
            request,
            Request::Wait { .. }
                | Request::Status { .. }
                | Request::Explain { .. }
                | Request::Queue
                | Request::Ping
        )
}

fn reads_ended(request: &Request) -> bool {
    matches!(
        request,
        Request::Host
            | Request::Object {
                operation: crate::objects::Operation::Show { .. },
                ..
            }
    )
}

fn respond(shared: &Shared, request: Request) -> Response {
    crate::durability::failpoint::pause("request-pause");
    crate::durability::failpoint("request-crash");
    crate::durability::failpoint::panics("request-panic");
    if reads_ended(&request) {
        crate::service::unfinished::awaited();
    }
    let arrival = crate::pacing::TURNS.arrive();
    let mut daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
    drop(arrival);
    let mut listing_owner = None;
    if let crate::users::Role::User(uid) = crate::users::role(crate::service::access::actor_uid()) {
        match crate::users::allowed(&request) {
            crate::users::Allowed::Always => {}
            crate::users::Allowed::Listing => listing_owner = Some(uid),
            crate::users::Allowed::Own(id) => match daemon.load(id) {
                None => {
                    return Response::Error {
                        message: format!("there is no job {id}"),
                    };
                }
                Some(job) if job.owner != Some(uid) => {
                    return Response::Error {
                        message: format!(
                            "Job {id} belongs to another user; {}",
                            crate::users::refusal(uid)
                        ),
                    };
                }
                Some(_) => {}
            },
            crate::users::Allowed::Refused => {
                return Response::Error {
                    message: crate::users::refusal(uid),
                };
            }
        }
    }
    if reads_only(&request) {
        let _ = daemon.catch_up_ordering();
    } else {
        let _ = daemon.checkpoint_ordering();
    }
    let _ = daemon.reconcile_resource_updates(!matches!(
        request,
        Request::ResourceUpdateStatus { abandon: true, .. }
    ));
    if daemon.update_pending()
        && !matches!(
            request,
            Request::Status { .. }
                | Request::Wait { .. }
                | Request::Done { .. }
                | Request::Queue
                | Request::Host
                | Request::Ping
                | Request::Cancel { .. }
                | Request::CancelSelection { .. }
                | Request::Signal { .. }
                | Request::Freeze { .. }
                | Request::Attach { .. }
                | Request::Attempts { .. }
                | Request::History { .. }
                | Request::ResourceUpdate { .. }
                | Request::ResourceUpdateStatus { .. }
                | Request::Explain { .. }
                | Request::Pressure { .. }
                | Request::PressureControl
        )
        && !crate::cli2::read_only(&request)
        && !crate::idset::unhindered(&request)
    {
        return Response::Error {
            message: crate::resource_update::message("resource update is pending"),
        };
    }
    if let Err(error) = daemon.reconcile_removal()
        && !matches!(
            request,
            Request::Status { .. }
                | Request::Wait { .. }
                | Request::Done { .. }
                | Request::Queue
                | Request::Host
                | Request::Ping
                | Request::Cancel { .. }
                | Request::CancelSelection { .. }
                | Request::Signal { .. }
                | Request::Freeze { .. }
                | Request::Explain { .. }
                | Request::Pressure { .. }
                | Request::PressureControl
        )
        && !crate::cli2::read_only(&request)
        && !crate::idset::unhindered(&request)
    {
        let message = format!(
            "{}: {error}",
            crate::removal::message("removal committed; cleanup is pending")
        );
        if let Request::Remove {
            expected: Some(expected),
            ..
        } = &request
            && let Ok(receipt) = crate::removal::pending_receipt(&daemon.store)
            && &receipt.selection == expected
        {
            return Response::RemovalInProgress { receipt, message };
        }
        return Response::Error { message };
    }
    match request {
        Request::Versioned { .. } => unreachable!(),
        Request::Extended {
            call: crate::cli2::Call::Set { call },
        } => idset_service::respond(shared, daemon, call),
        Request::Extended {
            call: crate::cli2::Call::List { query },
        } if let Some(measure) = crate::cli2::listing::measure(&query) => {
            cli2_service::ordered(daemon, &query, measure, listing_owner)
        }
        Request::Extended {
            call: crate::cli2::Call::Integration { call },
        } => {
            let response = daemon.integration(call);
            drop(daemon);
            integrations_connection::settle(shared);
            shared.changed.notify_all();
            response
        }
        Request::Extended {
            call: crate::cli2::Call::Metrics,
        } => {
            drop(daemon);
            crate::metrics::answer(shared)
        }
        Request::Extended {
            call: crate::cli2::Call::History { call },
        } => {
            drop(daemon);
            match management_domains::history_call(shared, &call) {
                Some(response) => response,
                None => {
                    let mut daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
                    let response =
                        daemon.extended(crate::cli2::Call::History { call }, listing_owner);
                    drop(daemon);
                    shared.changed.notify_all();
                    response
                }
            }
        }
        Request::Extended { call } => {
            let response = daemon.extended(call, listing_owner);
            shared.changed.notify_all();
            response
        }
        Request::PressureControl => Response::PressureControl {
            ledger: daemon.pressure_control.ledger.clone(),
            error: daemon.pressure_control.error.clone(),
            sampling_interval_ms: crate::pressure::control::SAMPLE_MS,
            notifications: daemon.pressure_control.monitors.report(),
        },
        Request::Pressure { id } => {
            let job = id.and_then(|id| daemon.load(id));
            if id.is_some() && job.is_none() {
                Response::Error {
                    message: crate::pressure::message("no such Job"),
                }
            } else {
                Response::Pressure {
                    snapshot: crate::pressure::snapshot(job.as_ref()),
                }
            }
        }
        Request::Explain { id } => match daemon.load(id) {
            Some(job) => Response::Explanation {
                explanation: daemon.explain(&job),
            },
            None => Response::Error {
                message: crate::admission::message("no such Job"),
            },
        },
        Request::Reprioritize {
            id,
            attempt,
            priority,
        } => {
            let response = match daemon.reprioritize(id, attempt, priority) {
                Ok(job) => Response::Submitted { job },
                Err(error) => Response::Error {
                    message: error.to_string(),
                },
            };
            shared.changed.notify_all();
            response
        }
        Request::ResourceUpdateStatus { operation, abandon } => {
            if abandon && let Some(mut next) = daemon.resource_updates.get(&operation).cloned() {
                if daemon.resource_worker.is_some() {
                    return Response::Error {
                        message: crate::resource_update::message("resource update is pending"),
                    };
                }
                if let Err(error) = crate::resource_update::abandon(&daemon.store, &mut next) {
                    return Response::Error {
                        message: error.to_string(),
                    };
                }
                daemon.resource_updates.insert(operation.clone(), next);
            }
            match daemon.resource_updates.get(&operation) {
                Some(operation) => Response::ResourceUpdate {
                    operation: Box::new(operation.clone()),
                },
                None => Response::Error {
                    message: crate::resource_update::message("no such resource update"),
                },
            }
        }
        Request::ResourceUpdate {
            target,
            patch,
            allow_oom,
            expected,
        } => {
            let result = (|| -> io::Result<Response> {
                if let Some(expected) = &expected
                    && let Some(op) = daemon.resource_updates.get(&expected.operation)
                {
                    if op.plan != **expected
                        || target != op.plan.target
                        || patch != op.plan.patch
                        || allow_oom != op.plan.allow_oom
                    {
                        return Err(io::Error::other(crate::resource_update::message(
                            "resource update target changed",
                        )));
                    }
                    return Ok(Response::ResourceUpdate {
                        operation: Box::new(op.clone()),
                    });
                }
                if daemon.update_pending() {
                    return Err(io::Error::other(crate::resource_update::message(
                        "resource update is pending",
                    )));
                }
                let token = match &expected {
                    Some(plan) => plan.operation.clone(),
                    None => crate::resource_update::token()?,
                };
                let plan = crate::resource_update::preview(
                    &daemon.store,
                    &daemon.objects,
                    daemon.tree.as_ref(),
                    target,
                    patch,
                    allow_oom,
                    token,
                )?;
                let Some(expected) = expected else {
                    return Ok(Response::ResourceUpdatePreview {
                        plan: Box::new(plan),
                    });
                };
                if plan != *expected {
                    return Err(io::Error::other(crate::resource_update::message(
                        "resource update target changed",
                    )));
                }
                let operation = crate::resource_update::Operation::new(plan);
                daemon
                    .resource_updates
                    .insert(operation.plan.operation.clone(), operation.clone());
                crate::resource_update::save(&daemon.store, &operation)?;
                let _ = daemon.reconcile_resource_updates(true);
                Ok(Response::ResourceUpdate {
                    operation: Box::new(operation),
                })
            })();
            shared.changed.notify_all();
            result.unwrap_or_else(|e| Response::Error {
                message: e.to_string(),
            })
        }
        Request::CancelSelection {
            target,
            recursive,
            expected,
        } => {
            let result = (|| -> io::Result<Response> {
                let Some(selection) = expected else {
                    let selection = crate::cancellation::select(
                        &daemon.store,
                        &daemon.objects,
                        &target,
                        recursive,
                    )?;
                    return Ok(Response::CancellationPreview {
                        schema_version: 1,
                        selection,
                    });
                };
                if !daemon.cancellations.contains_key(&selection.operation_id()) {
                    crate::cancellation::validate_selection(
                        &daemon.store,
                        &daemon.objects,
                        &target,
                        recursive,
                        &selection,
                    )?;
                }
                let operation = daemon.commit_cancellation(selection, now_ms())?;
                daemon.admit(now_ms());
                Ok(Response::Cancellation { operation })
            })();
            shared.changed.notify_all();
            result.unwrap_or_else(|error| Response::Error {
                message: error.to_string(),
            })
        }
        Request::Remove {
            target,
            recursive,
            allow_lost,
            expected,
        } => {
            let result = (|| -> io::Result<Response> {
                if let Some(expected) = &expected
                    && let Some(receipt) = crate::removal::receipts(&daemon.store)?
                        .into_iter()
                        .find(|receipt| &receipt.selection == expected)
                {
                    return Ok(Response::Removed { receipt });
                }
                let prepared = crate::removal::prepare(
                    &daemon.store,
                    &daemon.objects,
                    &target,
                    recursive,
                    allow_lost,
                )?;
                if let Some(expected) = expected {
                    if expected != prepared.preview.selection {
                        return Err(io::Error::other(crate::removal::message(
                            "removal selection changed",
                        )));
                    }
                    if prepared.preview.ready {
                        let receipt = crate::removal::commit(&daemon.store, prepared)?;
                        daemon.reload_removed_state()?;
                        return Ok(Response::Removed { receipt });
                    }
                }
                Ok(Response::RemovalPreview {
                    preview: prepared.preview,
                })
            })();
            shared.changed.notify_all();
            result.unwrap_or_else(|error| {
                if let Ok(receipt) = crate::removal::pending_receipt(&daemon.store) {
                    return Response::RemovalInProgress {
                        receipt,
                        message: format!(
                            "{}: {error}",
                            crate::removal::message("removal committed; cleanup is pending")
                        ),
                    };
                }
                Response::Error {
                    message: error.to_string(),
                }
            })
        }
        Request::Freeze {
            target,
            recursive,
            frozen,
            timeout_ms,
        } => {
            let ids = match target {
                crate::freezer::Target::Job { id } => vec![id],
                crate::freezer::Target::Object { kind, path } => {
                    if !recursive {
                        return Response::Error {
                            message: crate::freezer::message(
                                "collection suspension requires --recursive",
                            ),
                        };
                    }
                    let Ok(parent) = daemon.objects.resolve(&path) else {
                        return Response::Error {
                            message: crate::freezer::message("no such control target"),
                        };
                    };
                    if daemon.objects.nodes[&parent].kind != kind {
                        return Response::Error {
                            message: crate::freezer::message("no such control target"),
                        };
                    }
                    daemon
                        .jobs
                        .values()
                        .filter(|job| {
                            job.state.active()
                                && job
                                    .queue_id
                                    .is_some_and(|id| daemon.objects.within(id, parent))
                        })
                        .map(|job| job.id)
                        .collect()
                }
            };
            Response::Controlled {
                schema_version: 1,
                results: controlled(shared, daemon, ids, frozen, timeout_ms),
            }
        }
        Request::Retry {
            id,
            expected_attempt,
            held,
            env,
            queue,
            allow_lost,
        } => {
            let response = daemon.retry(id, expected_attempt, held, env, queue, allow_lost);
            shared.changed.notify_all();
            response
        }
        Request::History { id, attempt } => {
            let store = daemon.store.clone();
            drop(daemon);
            crate::process_record::answer(&store, id, attempt)
        }
        Request::Attempts { id } => match crate::attempts::list(&daemon.store, id) {
            Ok(attempts) => Response::Attempts {
                schema_version: 1,
                attempts,
            },
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        },
        Request::Create {
            spec,
            env,
            idempotency_key,
        } => daemon.submit(*spec, env, true, idempotency_key),
        Request::Edit { id, spec, env } => {
            let held = daemon
                .jobs
                .get(&id)
                .is_some_and(|job| job.state == State::Held);
            match crate::durability::idempotency::edited(daemon.jobs.get(&id), &spec, held) {
                Ok(key) => daemon.put_job(*spec, env, Some(id), held, false, key),
                Err(message) => Response::Error { message },
            }
        }
        Request::Release { id } => match daemon.release_job(id) {
            Ok(job) => {
                daemon.admit_briefly(now_ms());
                shared.changed.notify_all();
                Response::Submitted {
                    job: daemon.load(id).unwrap_or(job),
                }
            }
            Err(message) => Response::Error { message },
        },
        Request::Signal { id, signal } => {
            if !(0..=libc::SIGRTMAX()).contains(&signal) {
                return Response::Error {
                    message: crate::process::message("invalid signal", &[]),
                };
            }
            match daemon.signal_processes(id, signal) {
                Ok(delivered) => Response::Signalled { delivered },
                Err(message) => Response::Error { message },
            }
        }
        Request::Config { reload } => {
            if reload {
                if !daemon.jobs.is_empty() {
                    return Response::Error {
                        message: crate::config::message(
                            "configuration reload requires draining active and waiting Jobs",
                            &[],
                        ),
                    };
                }
                match crate::config::Config::load() {
                    Ok((config, _))
                        if crate::service::restart_needed(&daemon.config, &config).is_some() =>
                    {
                        return Response::Error {
                            message: crate::service::restart_needed(&daemon.config, &config)
                                .unwrap_or_default(),
                        };
                    }
                    Ok((config, source)) if config.profile == daemon.config.profile => {
                        if let Err(message) = config.presets.validate_graph(&daemon.objects) {
                            return Response::Error { message };
                        }
                        if let Err(message) = config.network.validate_graph(&daemon.objects) {
                            return Response::Error { message };
                        }
                        if let Err(error) =
                            crate::presets::Registry::enroll(&daemon.store, &config.presets)
                        {
                            return Response::Error {
                                message: error.to_string(),
                            };
                        }
                        crate::durability::audit::configure(&config.audit);
                        crate::management::require(&config.management);
                        crate::slots::configure(&config.system);
                        crate::operations::journal::configure(&config.events);
                        daemon.config = config;
                        daemon.config_source = source;
                        crate::streams::budget::reverify();
                        daemon.pressure_control.invalidate();
                    }
                    Ok(_) => {
                        return Response::Error {
                            message: crate::config::message(
                                "changing service profile requires a daemon restart after draining",
                                &[],
                            ),
                        };
                    }
                    Err(e) => {
                        return Response::Error {
                            message: e.to_string(),
                        };
                    }
                }
            }
            Response::Configuration {
                effective: daemon.config.effective(daemon.config_source.clone()),
            }
        }
        Request::Object { kind, operation } => {
            let response = daemon.object_operation(kind, operation);
            shared.changed.notify_all();
            response
        }
        Request::Attach { id } => match daemon.load(id) {
            Some(job) if job.spec.declared.terminal.is_none() => Response::Error {
                message: crate::terminal::message(
                    "job {id} has no terminal; start it with --pty",
                    &[("id", id.to_string())],
                ),
            },
            Some(job)
                if job.state.active()
                    && crate::operations::access::listening_terminal(&daemon.store, id)
                        .is_some() =>
            {
                Response::Attached {
                    path: crate::operations::access::listening_terminal(&daemon.store, id)
                        .unwrap_or_default(),
                    terminal_protocol: crate::terminal::PROTOCOL,
                    history: true,
                }
            }
            Some(job) => finished_or_running(job),
            None => Response::Error {
                message: format!("there is no job {id}"),
            },
        },
        Request::KeyList => {
            let actor = crate::service::access::actor_uid();
            let own = crate::users::describe(actor);
            let everyone = !matches!(crate::users::role(actor), crate::users::Role::User(_));
            let lines: Vec<String> = crate::elevate::list(&daemon.store)
                .into_iter()
                .filter(|(user, _)| everyone || *user == own)
                .map(|(user, key)| {
                    format!(
                        "{user}\tenrolled {} ago",
                        crate::units::format_duration_ms(
                            crate::shim::now_ms().saturating_sub(key.enrolled_ms)
                        )
                    )
                })
                .collect();
            Response::Done {
                line: if lines.is_empty() {
                    "no key is enrolled".to_owned()
                } else {
                    lines.join("\n")
                },
            }
        }
        Request::SystemSlot { words } => {
            let actor = crate::service::access::actor_uid();
            if matches!(crate::users::role(actor), crate::users::Role::User(_)) {
                return Response::Error {
                    message: "only root and the members of wheel manage the system's partitions and images"
                        .to_owned(),
                };
            }
            if !(crate::broker::active() || job_sys::ids::euid() == 0) {
                return Response::Error {
                    message: "the system's partitions and images are managed by the system service"
                        .to_owned(),
                };
            }
            if let Err(message) = slot_words(&words) {
                return Response::Error { message };
            }
            let Some(program) = crate::slots::program() else {
                return Response::Error {
                    message: "no program manages the system's partitions and images here; `program` under [system] in the configuration names it"
                        .to_owned(),
                };
            };
            let mut argv = vec![program.display().to_string()];
            argv.extend(words.iter().cloned());
            let mut labels = BTreeMap::new();
            labels.insert("system-slot".to_owned(), words.join(" "));
            let spec = Spec {
                argv,
                cwd: PathBuf::from("/"),
                session: "system-slot".to_owned(),
                declared: crate::model::Declared {
                    labels,
                    ..crate::model::Declared::default()
                },
                queue: Some(crate::services::QUEUE.to_owned()),
            };
            let env = Env {
                vars: vec![("PATH".to_owned(), "/usr/local/bin:/usr/bin".to_owned())],
            };
            daemon.submitting_service = true;
            let response = daemon.submit(spec, env, false, None);
            daemon.submitting_service = false;
            match response {
                Response::Submitted { job } => Response::Done {
                    line: job.id.to_string(),
                },
                other => other,
            }
        }
        Request::Image { words }
            if words.first().is_some_and(|word| word == "commit")
                && (crate::broker::active() || job_sys::ids::euid() == 0) =>
        {
            let actor = crate::service::access::actor_uid();
            if matches!(crate::users::role(actor), crate::users::Role::User(_)) {
                return Response::Error {
                    message:
                        "only root and the members of wheel commit images of the system service"
                            .to_owned(),
                };
            }
            let (id, name) = match words.as_slice() {
                [_, id] => (id.clone(), None),
                [_, id, flag, name] if flag == "--name" => (id.clone(), Some(name.clone())),
                _ => {
                    return Response::Error {
                        message: "usage: job image commit JOB [--name NAME]".to_owned(),
                    };
                }
            };
            let program = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|bin| bin.join("job")))
                .unwrap_or_else(|| PathBuf::from("/usr/bin/job"));
            let mut argv = vec![
                program.display().to_string(),
                "image".to_owned(),
                "commit-in".to_owned(),
                daemon.store.root.display().to_string(),
                id.clone(),
            ];
            argv.extend(name);
            let mut labels = BTreeMap::new();
            labels.insert("image-commit".to_owned(), id.clone());
            let spec = Spec {
                argv,
                cwd: PathBuf::from("/"),
                session: format!("image-commit:{id}"),
                declared: crate::model::Declared {
                    labels,
                    ..crate::model::Declared::default()
                },
                queue: Some(crate::services::QUEUE.to_owned()),
            };
            let env = Env {
                vars: vec![("PATH".to_owned(), "/usr/local/bin:/usr/bin".to_owned())],
            };
            daemon.submitting_service = true;
            let response = daemon.submit(spec, env, false, None);
            daemon.submitting_service = false;
            match response {
                Response::Submitted { job } => Response::Done {
                    line: format!(
                        "Job {} makes the image as root; `job --system log {}` shows its digest when it has ended",
                        job.id, job.id
                    ),
                },
                other => other,
            }
        }
        Request::Image { words } => {
            let actor = crate::service::access::actor_uid();
            let admin = !matches!(crate::users::role(actor), crate::users::Role::User(_));
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            match crate::images::Images::open(&daemon.store.root)
                .map_err(|error| error.to_string())
                .and_then(|images| crate::images::answer(&images, &words, admin))
            {
                Ok(line) => Response::Done { line },
                Err(message) => Response::Error { message },
            }
        }
        Request::ConfigConfirm => {
            let actor = crate::service::access::actor_uid();
            if matches!(crate::users::role(actor), crate::users::Role::User(_)) {
                return Response::Error {
                    message: "only root and the members of wheel confirm the configuration"
                        .to_owned(),
                };
            }
            match crate::manifest::integrity(Path::new("/"), None) {
                crate::manifest::Integrity::Signed(manifest) => {
                    match crate::auth::tpm_high_water(manifest.sequence) {
                        Ok(high) => Response::Done {
                            line: format!(
                                "the TPM keeps sequence {high}; an older configuration manifest is refused from now on"
                            ),
                        },
                        Err(message) => Response::Error { message },
                    }
                }
                crate::manifest::Integrity::Unsigned => Response::Error {
                    message: "this machine has no manifest key; there is nothing to confirm"
                        .to_owned(),
                },
                crate::manifest::Integrity::Broken(message) => Response::Error { message },
            }
        }
        Request::KeyRemove { user } => match crate::elevate::remove(&daemon.store, &user) {
            Ok(true) => {
                crate::durability::audit::authentication(
                    crate::durability::peer::current(),
                    &user,
                    "ok",
                    "key removed",
                );
                Response::Done {
                    line: format!("the key of {user} is removed"),
                }
            }
            Ok(false) => Response::Error {
                message: format!("{user} has no key"),
            },
            Err(message) => Response::Error { message },
        },
        Request::KeyEnroll | Request::Elevate { .. } => Response::Error {
            message: "a key or an elevation is handled on a connection of its own".to_owned(),
        },
        Request::Authenticate { .. }
        | Request::Session { .. }
        | Request::SshSession { .. }
        | Request::Passwd { .. } => Response::Error {
            message: "a password is verified on a connection of its own".to_owned(),
        },
        Request::Ping => Response::Pong {
            backend: daemon.backend,
            pool: daemon.pool,
        },
        Request::Services { verb, name } => {
            let response = daemon.services_request(&verb, name.as_deref());
            shared.changed.notify_all();
            response
        }
        Request::Submit {
            spec,
            env,
            idempotency_key,
        } => {
            let response = daemon.submit(*spec, env, false, idempotency_key);
            shared.changed.notify_all();
            response
        }
        Request::Status { id } => match daemon.load(id) {
            Some(mut job) => {
                job.restart_at_ms = daemon.restarts.waits(id);
                finished_or_running(job)
            }
            None => Response::Error {
                message: format!("there is no job {id}"),
            },
        },
        Request::Done { id } => {
            if let Some(job) = daemon.jobs.get(&id).filter(|j| j.state.active())
                && let Some(result) = crate::durability::exit::result(&daemon.store, job)
            {
                daemon.finalize(id, result, now_ms());
                daemon.admit_later(now_ms());
            }
            shared.changed.notify_all();
            Response::Pong {
                backend: daemon.backend,
                pool: daemon.pool,
            }
        }
        Request::Queue => Response::Queue {
            view: daemon.queue_view(),
        },
        Request::QueueAdd { name, change } => {
            let response = daemon.queue_add(name, change);
            shared.changed.notify_all();
            response
        }
        Request::QueueSet { name, change } => {
            let response = daemon.queue_set(name, change);
            shared.changed.notify_all();
            response
        }
        Request::QueueRemove { name, drain } => daemon.queue_remove(name, drain),
        Request::Host => Response::Host {
            info: Box::new(daemon.host_info()),
        },
        Request::Output { .. } | Request::LogQuery { .. } => Response::Error {
            message: crate::streams::invalid().to_string(),
        },
        Request::QueueClear { name } => {
            let response = daemon.queue_clear(name);
            shared.changed.notify_all();
            response
        }
        Request::Cancel { id, session } => {
            let response = daemon.cancel(id, &session, now_ms());
            shared.changed.notify_all();
            response
        }
        Request::Wait { id, timeout_ms } => {
            let deadline = now_ms() + timeout_ms;
            loop {
                if let Some(job) = daemon.jobs.get(&id).filter(|j| j.state.active())
                    && let Some(result) = crate::durability::exit::result(&daemon.store, job)
                {
                    daemon.finalize(id, result, now_ms());
                    daemon.admit_later(now_ms());
                    shared.changed.notify_all();
                }
                let Some(job) = daemon.load(id) else {
                    return Response::Error {
                        message: format!("there is no job {id}"),
                    };
                };
                let now = now_ms();
                if job.state.terminal() || now >= deadline || crate::service::stop::stopping() {
                    return finished_or_running(job);
                }
                let wait = Duration::from_millis((deadline - now).min(RESULT_POLL_MS));
                daemon = shared
                    .changed
                    .wait_timeout(daemon, wait)
                    .map(|(g, _)| g)
                    .unwrap_or_else(|p| p.into_inner().0);
            }
        }
    }
}

fn controlled(
    shared: &Shared,
    mut daemon: std::sync::MutexGuard<'_, Daemon>,
    ids: Vec<u64>,
    frozen: bool,
    timeout_ms: u64,
) -> Vec<crate::freezer::Outcome> {
    let mut results = Vec::new();
    for id in ids {
        let error = daemon.request_freezer(id, frozen).err();
        let job = daemon.load(id);
        results.push(crate::freezer::Outcome {
            id,
            attempt: job.as_ref().map_or(0, |j| j.attempt),
            generation: job.as_ref().map_or(0, |j| j.suspension.generation),
            state: job.map_or(State::Lost, |j| j.state),
            accepted: error.is_none(),
            confirmed: false,
            error,
        });
    }
    shared.changed.notify_all();
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms.min(60_000));
    loop {
        for result in results
            .iter_mut()
            .filter(|result| result.accepted && !result.confirmed && result.error.is_none())
        {
            daemon.reconcile_freezer(result.id, now_ms());
            match daemon.load(result.id) {
                Some(job)
                    if job.attempt == result.attempt
                        && job.suspension.generation == result.generation
                        && job.suspension.requested == frozen =>
                {
                    result.error = job.suspension.error.clone();
                    result.confirmed = !job.suspension.pending
                        && matches!(job.state, State::Running | State::Suspended)
                        && (job.state == State::Suspended) == frozen;
                    if !matches!(job.state, State::Running | State::Suspended) {
                        result.error = Some(crate::freezer::message(
                            "execution ended before confirmation",
                        ));
                    }
                    result.state = job.state;
                }
                _ => {
                    result.error = Some(crate::freezer::message(
                        "previous control request was superseded",
                    ))
                }
            }
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero()
            || results
                .iter()
                .all(|result| result.confirmed || result.error.is_some())
        {
            return results;
        }
        daemon = shared
            .changed
            .wait_timeout(daemon, remaining.min(TICK))
            .map(|(g, _)| g)
            .unwrap_or_else(|p| p.into_inner().0);
    }
}

fn finished_or_running(job: Job) -> Response {
    if job.state.terminal() {
        Response::Finished { job }
    } else {
        Response::StillRunning { job }
    }
}

pub(crate) fn lock_exclusively(path: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if job_sys::fs::lock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB).is_err() {
        return Err(io::Error::other(format!(
            "another daemon holds {}",
            path.display()
        )));
    }
    Ok(file)
}

pub fn serve(
    store: Store,
    inherited: Option<crate::service::activation::Inherited>,
    signals: std::os::fd::OwnedFd,
    start: crate::service::Start,
) -> io::Result<()> {
    use crate::service::level::Level;
    use crate::service::status::{Status, tagged};
    use crate::service::unfinished::{Reason, Selection};
    use crate::service::{record, startlock};
    let level = start.level;
    // SAFETY: umask takes a number and touches no memory.
    unsafe { libc::umask(0o077) };
    match job_sys::process::raise_open_files() {
        Ok((before, after)) if after > before => crate::service::log::info(&format!(
            "job daemon: the service may hold {after} open files instead of {before}; the commands of Jobs start with {before}"
        )),
        Ok(_) => {}
        Err(error) => crate::service::log::warning(&format!(
            "job daemon: the limit of open files could not be raised: {error}"
        )),
    }
    store.make_private()?;
    let start_lock = match start.lock {
        Some(lock) => lock,
        None => crate::service::idle::waited_for_start(&store.root, &signals)?,
    };
    let held = lock_exclusively(&store.lock()).map_err(|error| {
        tagged(
            Status::Failed,
            io::Error::other(crate::service::message(
                "another service holds the state directory {state} ({error}); it may be a service started on demand, which ends when it is idle, so a later start can succeed",
                &[
                    ("state", store.root.display().to_string()),
                    ("error", error.to_string()),
                ],
            )),
        )
    })?;
    crate::service::idle::hold_store(held);
    crate::statelog::service::claim();
    crate::statelog::service::keep_space(&store.root);
    crate::durability::failpoint::check().map_err(io::Error::other)?;
    let loaded = crate::config::Config::load()?;
    let config = loaded.0.clone();
    if level == Level::OnDemand
        && let Some(refusal) = crate::service::level::refusals(&config).into_iter().next()
    {
        return Err(tagged(Status::Unusable, io::Error::other(refusal)));
    }
    let found = crate::service::find_cgroup_in(&config)?;
    let tree = found.tree.clone();
    if let Some(tree) = &tree {
        tree.leave_root()?;
        tree.prepare()?;
    }
    let endpoint = crate::service::Endpoint::plan(&store, inherited.as_ref())?;
    let listener = endpoint.listen(&config.socket, inherited)?;
    let unbind = endpoint.unbound_on_failure();
    let idle = level.ends_when_idle().then(|| config.service.idle());
    record::write(
        &store.root,
        &record::Record::own(
            endpoint.runtime.socket.clone(),
            endpoint.source(),
            level,
            idle.map(|idle| idle.as_millis() as u64),
        ),
    )
    .or_else(|error| {
        if !crate::statelog::disk::full(&error) {
            return Err(error);
        }
        crate::service::log::warning(&format!("cannot write {}: {error}", record::FILE));
        Ok(())
    })?;
    crate::durability::failpoint("after-service-record");
    crate::durability::failpoint::hold("recovery-hold", &store.root);
    crate::migration::ensure_schema(&store)?;
    let mut selection = crate::service::unfinished::take(&store)?;
    if !selection.whole() && loaded.1.is_none() {
        selection = Selection::All(Reason::Unconfigured);
    }
    crate::durability::sweep_transactions(&store)?;
    crate::durability::swept(crate::durability::idempotency::sweep(&store));
    crate::service::ready::status(&crate::service::recovery_status(&selection));
    let mut daemon = Daemon::configured(store, tree, &selection, loaded)?;
    daemon.level = level;
    crate::durability::audit::open(&daemon.store, &daemon.config.audit)?;
    crate::management::require(&daemon.config.management);
    crate::slots::configure(&daemon.config.system);
    crate::operations::opened(
        &daemon.store,
        &daemon.config,
        &daemon.objects,
        &daemon.pressure_control.ledger,
        &selection,
    )?;
    daemon.recover(&selection)?;
    if let Some(ids) = selection.named() {
        crate::service::unfinished::defer(ids.clone());
    }
    daemon.reconcile_cancellations(now_ms(), None);
    crate::operations::health::recovered(
        daemon.supervisors.len(),
        crate::operations::journal::transitions(),
    );
    daemon.reestimate();
    daemon.admit_within(now_ms(), 0, false);
    let metrics = crate::metrics::bind(&daemon.config.metrics)?;
    crate::service::log::info(&format!(
        "job daemon: {}",
        crate::service::announce(&endpoint, &found, &daemon.config.socket, level, idle)
    ));
    if level == Level::OnDemand {
        crate::service::log::info(&format!(
            "job daemon: {}",
            crate::service::message(
                "started on demand in the cgroup {cgroup}, which it shares with the process that started it unless [cgroup] root names one prepared for it",
                &[(
                    "cgroup",
                    crate::cgroup::Tree::own()
                        .map(|own| own.display().to_string())
                        .unwrap_or_default(),
                )],
            )
        ));
    }
    let mode = crate::operations::mode::startup(daemon.backend, daemon.config.cgroup.required);
    crate::service::log::info(&format!("job daemon: {mode}"));
    crate::service::log::info(&format!(
        "job daemon: {}, pool {} cores, {} memory, {} processes",
        daemon.backend.describe(),
        daemon.pool.cores_milli / MILLI,
        format_bytes(daemon.pool.memory),
        daemon.pool.pids
    ));
    crate::service::log::info(&format!(
        "job daemon: {}",
        crate::service::recovered(&selection, daemon.jobs.len())
    ));
    let shared = Arc::new(Shared {
        daemon: Mutex::new(daemon),
        changed: Condvar::new(),
        claimed: Mutex::new(std::collections::BTreeSet::new()),
    });
    crate::metrics::serve(Arc::clone(&shared), metrics)?;
    integrations_connection::prepare(&shared, &endpoint.runtime.socket);
    let ticker = Arc::clone(&shared);
    std::thread::Builder::new()
        .name("ticker".to_owned())
        .spawn(move || {
            crate::service::access::enter_service();
            let mut next_tick = std::time::Instant::now() + TICK;
            loop {
                let sources = ticker
                    .daemon
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .pressure_control
                    .monitors
                    .sources();
                let notices = crate::pressure::notify::wait(
                    sources,
                    next_tick.saturating_duration_since(std::time::Instant::now()),
                );
                let mut daemon = ticker.daemon.lock().unwrap_or_else(|p| p.into_inner());
                let early_sample = daemon.pressure_control.notifications(notices);
                let tick = early_sample || std::time::Instant::now() >= next_tick;
                if tick {
                    let roots = daemon.census_roots();
                    drop(daemon);
                    let census = procs::Census::read(&roots);
                    daemon = ticker.daemon.lock().unwrap_or_else(|p| p.into_inner());
                    crate::durability::failpoint::panics("ticker-panic");
                    daemon.tick(&census);
                    crate::service::ready::watchdog(now_ms());
                    next_tick = std::time::Instant::now() + TICK;
                }
                drop(daemon);
                if tick {
                    crate::durability::audit::heartbeat(now_ms());
                    ticker.changed.notify_all();
                    crate::operations::journal::flush();
                }
            }
        })?;
    let domains = Arc::clone(&shared);
    std::thread::Builder::new()
        .name("domains".to_owned())
        .spawn(move || {
            crate::service::access::enter_service();
            loop {
                std::thread::sleep(TICK);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    management_domains::drain(&domains)
                }));
            }
        })?;
    let starter = Arc::clone(&shared);
    std::thread::Builder::new()
        .name("starter".to_owned())
        .spawn(move || {
            crate::service::access::enter_service();
            loop {
                let pass = crate::service::status::recovering(|| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if !crate::pacing::TURNS.pass_requested(TICK) {
                            return;
                        }
                        loop {
                            crate::pacing::TURNS.give_way();
                            let mut daemon =
                                starter.daemon.lock().unwrap_or_else(|p| p.into_inner());
                            if daemon.reconcile_removal().is_err() {
                                drop(daemon);
                                std::thread::sleep(TICK);
                                break;
                            }
                            crate::durability::failpoint::panics("starter-panic");
                            daemon.admit_within(now_ms(), crate::pacing::STARTS_PER_PASS, true);
                            drop(daemon);
                            starter.changed.notify_all();
                            if !crate::pacing::TURNS.pass_requested(Duration::ZERO) {
                                break;
                            }
                        }
                    }))
                });
                if let Err(panic) = pass {
                    let what = panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
                        .unwrap_or_default();
                    crate::pacing::starter_failed(&what);
                    std::thread::sleep(TICK);
                    crate::pacing::TURNS.request_pass();
                }
            }
        })?;
    crate::service::idle::await_first_launch();
    unbind.disarm();
    crate::service::ready::ready(&mode);
    crate::statelog::reserve::serve();
    shared
        .daemon
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .load_services(&endpoint.runtime.directory);
    let recorder = Arc::clone(&shared);
    std::thread::Builder::new()
        .name("processes".to_owned())
        .spawn(move || {
            crate::service::access::enter_service();
            loop {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::process_record::run(&recorder)
                }));
                std::thread::sleep(TICK);
            }
        })?;
    let reader = Arc::clone(&shared);
    std::thread::Builder::new()
        .name("ended".to_owned())
        .spawn(move || {
            crate::service::access::enter_service();
            caught_up(&reader);
            let keeper = Arc::clone(&reader);
            let started = std::thread::Builder::new()
                .name("retention".to_owned())
                .spawn(move || {
                    crate::service::access::enter_service();
                    remove_ended(&keeper);
                });
            if let Err(error) = started {
                crate::service::log::warning(&format!("no ended Job is removed: {error}"));
            }
            keep_budget(&reader);
        })?;
    if let Some(signal) = crate::service::stop::received(&signals)
        .into_iter()
        .find(|signal| *signal != libc::SIGHUP)
    {
        stop(&shared, signal, listener, &endpoint, Some(start_lock));
    }
    crate::service::idle::listening();
    startlock::unlock(&start_lock);
    drop(start_lock);
    let mut listener = listener;
    let mut quiet = crate::service::idle::Quiet::default();
    let mut out_of_files = Warned::default();
    loop {
        let timeout = idle.map(|_| crate::service::idle::LOOK);
        let (connection, signalled) =
            crate::service::stop::wait_within(&listener, &signals, timeout);
        if signalled {
            for signal in crate::service::stop::received(&signals) {
                if signal == libc::SIGHUP {
                    reload_on_signal(&shared);
                    continue;
                }
                stop(&shared, signal, listener, &endpoint, None);
            }
        }
        if connection {
            match listener.accept() {
                Ok((stream, _)) => accepted(&shared, stream, false),
                Err(error) if matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                    out_of_files.note(&error);
                    std::thread::sleep(ACCEPT_PAUSE);
                }
                Err(_) => {}
            }
        }
        if idle.is_some() {
            crate::service::idle::rotate_log(&root_of(&shared));
            let now_idle = crate::service::idle::open() == 0
                && shared
                    .daemon
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .idle_now();
            let period = shared
                .daemon
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .config
                .service
                .idle();
            if quiet.due(now_idle, period) {
                listener = idle_exit(&shared, listener, &endpoint, period);
                quiet = crate::service::idle::Quiet::default();
            }
        }
    }
}

/// The pause after accept found no free descriptor: the socket stays
/// readable, so without it the loop would spin. Chosen short against the
/// wait of a client and long against a loop on the CPU.
const ACCEPT_PAUSE: Duration = Duration::from_millis(20);

#[derive(Default)]
struct Warned(Option<Instant>);

impl Warned {
    fn note(&mut self, error: &io::Error) {
        if self
            .0
            .is_none_or(|said| said.elapsed() >= Duration::from_secs(60))
        {
            crate::service::log::warning(&format!(
                "job daemon: a client could not connect, the service has no free file descriptor: {error}"
            ));
            self.0 = Some(Instant::now());
        }
    }
}

fn root_of(shared: &Arc<Shared>) -> PathBuf {
    shared
        .daemon
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .store
        .root
        .clone()
}

fn accepted(shared: &Arc<Shared>, stream: UnixStream, drained: bool) {
    let open = crate::service::idle::Open::new();
    if drained {
        let _ = stream.set_read_timeout(Some(crate::service::level::DRAIN));
    }
    let shared = Arc::clone(shared);
    let _ = std::thread::Builder::new()
        .stack_size(CONNECTION_STACK)
        .spawn(move || {
            let _ = handle(&shared, stream);
            drop(open);
        });
}

const CONNECTION_STACK: usize = 8 << 20;

fn idle_exit(
    shared: &Arc<Shared>,
    listener: std::os::unix::net::UnixListener,
    endpoint: &crate::service::Endpoint,
    period: Duration,
) -> std::os::unix::net::UnixListener {
    use crate::service::{log, message, startlock};
    let root = shared
        .daemon
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .store
        .root
        .clone();
    let Ok(mut lock) = startlock::open(&root) else {
        return listener;
    };
    if !startlock::try_lock(&lock).unwrap_or(false) {
        return listener;
    }
    startlock::note(
        &mut lock,
        &format!("jobd (pid {}) ending when idle", std::process::id()),
    );
    crate::durability::failpoint::hold("idle-before-unlink", &root);
    endpoint.release();
    startlock::note(
        &mut lock,
        &format!(
            "jobd (pid {}) ending when idle: socket removed",
            std::process::id()
        ),
    );
    crate::durability::failpoint::hold("idle-after-unlink", &root);
    let mut arrived = 0;
    if endpoint.owns_socket() && listener.set_nonblocking(true).is_ok() {
        while let Ok((stream, _)) = listener.accept() {
            let _ = stream.set_nonblocking(false);
            accepted(shared, stream, true);
            arrived += 1;
        }
    }
    startlock::note(
        &mut lock,
        &format!(
            "jobd (pid {}) ending when idle: backlog drained",
            std::process::id()
        ),
    );
    crate::durability::failpoint::hold("idle-after-drain", &root);
    let busy = arrived > 0
        || crate::service::idle::open() > 0
        || !shared
            .daemon
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .idle_now();
    if busy {
        let config = shared
            .daemon
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .config
            .socket
            .clone();
        let kept = if endpoint.owns_socket() {
            match endpoint.rebind(&config) {
                Ok(fresh) => {
                    drop(listener);
                    fresh
                }
                Err(error) => {
                    log::error(&format!(
                        "job daemon: {}: {error}",
                        message("cannot listen again after the drain", &[])
                    ));
                    std::process::exit(i32::from(crate::service::status::Status::Failed.code()));
                }
            }
        } else {
            listener
        };
        let _ = kept.set_nonblocking(false);
        startlock::unlock(&lock);
        return kept;
    }
    drop(listener);
    log::info(&format!(
        "job daemon: {}",
        message(
            "idle for {period}: nothing waits, runs or is connected; the service started on demand ends, and the next client starts it again",
            &[(
                "period",
                crate::units::format_duration_ms(period.as_millis() as u64)
            )],
        )
    ));
    {
        let mut daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let names: Vec<String> = daemon.links.keys().cloned().collect();
        for name in names {
            daemon.drop_link(&name);
        }
    }
    finish(
        shared,
        std::time::Instant::now() + crate::service::stop::DRAIN,
        lock,
        &root,
    )
}

fn reload_on_signal(shared: &Arc<Shared>) {
    let request = crate::durability::negotiation::envelope(&Request::Config { reload: true });
    let line = match serde_json::to_vec(&request) {
        Ok(line) => line,
        Err(_) => return,
    };
    crate::durability::peer::enter(None);
    let response = crate::durability::exchange(&line, |request| respond(shared, request));
    crate::durability::audit::flush();
    crate::operations::journal::flush();
    match response {
        Response::Error { message } => crate::service::log::warning(&format!(
            "job daemon: {}: {message}",
            crate::service::message("SIGHUP: the configuration was not reloaded", &[])
        )),
        _ => crate::service::log::info(&format!(
            "job daemon: {}",
            crate::service::message("SIGHUP: the configuration was reloaded", &[])
        )),
    }
}

fn stop(
    shared: &Arc<Shared>,
    signal: libc::c_int,
    listener: std::os::unix::net::UnixListener,
    endpoint: &crate::service::Endpoint,
    held: Option<fs::File>,
) -> ! {
    use crate::service::{log, message, startlock, stop};
    log::info(&format!(
        "job daemon: {}",
        message(
            "{signal}: the service stops accepting, answers what it has read and leaves every Job running",
            &[("signal", stop::name(signal).to_owned())],
        )
    ));
    crate::service::ready::stopping();
    stop::begin();
    let ending = system_ending(&endpoint.runtime.directory).filter(|_| signal == libc::SIGTERM);
    channels_ended(ending.as_deref());
    if let Some(ending) = ending {
        end_jobs_for_shutdown(shared, &ending);
    }
    let root = shared
        .daemon
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .store
        .root
        .clone();
    let lock = held.or_else(|| {
        let mut file = startlock::open(&root).ok()?;
        startlock::lock(&file).ok()?;
        startlock::note(
            &mut file,
            &format!("jobd (pid {}) stopping", std::process::id()),
        );
        Some(file)
    });
    drop(listener);
    endpoint.release();
    shared.changed.notify_all();
    let deadline = std::time::Instant::now() + stop::DRAIN;
    let left = stop::drain(deadline);
    crate::durability::failpoint::pause("stop-after-drain");
    if left > 0 {
        log::warning(&format!(
            "job daemon: {}",
            message(
                "{count} requests were still being answered after {seconds} s; they end without an answer",
                &[
                    ("count", left.to_string()),
                    ("seconds", stop::DRAIN.as_secs().to_string()),
                ],
            )
        ));
    }
    finish(shared, deadline, lock, &root)
}

pub(crate) const SHUTDOWN_FILE: &str = "shutdown";
const SHUTDOWN_WAIT: Duration = Duration::from_millis(GRACE_MS + 2_000);

fn system_ending(runtime: &Path) -> Option<String> {
    let text = fs::read_to_string(runtime.join(SHUTDOWN_FILE)).ok()?;
    let ending = text.trim();
    matches!(ending, "reboot" | "poweroff" | "halt").then(|| ending.to_owned())
}

fn channels_ended(ending: Option<&str>) {
    let ended = match ending {
        Some(ending) => serde_json::json!({
            "event": "ended",
            "reason": "shutdown",
            "message": format!("the system is going down for {ending}, so this login ends"),
        }),
        None => serde_json::json!({
            "event": "ended",
            "reason": "restart",
            "message": "the service is stopping, so this login ends; log in again once it is back",
        }),
    };
    crate::management::channels::push_all(&ended);
    crate::management::channels::drained_within(CHANNELS_DRAIN);
}

const CHANNELS_DRAIN: Duration = Duration::from_secs(1);

fn end_jobs_for_shutdown(shared: &Arc<Shared>, ending: &str) {
    use crate::service::log;
    let now = now_ms();
    let line = format!(
        "ended by the system {ending}: SIGTERM, then SIGKILL after {} s",
        GRACE_MS / 1000
    );
    let ids: Vec<u64> = {
        let mut daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        daemon.machine_ending = true;
        let ids: Vec<u64> = daemon
            .jobs
            .values()
            .filter(|job| job.state.active())
            .map(|job| job.id)
            .collect();
        for id in &ids {
            daemon.stop(*id, StopKind::Shutdown, line.clone(), true, now);
        }
        ids
    };
    shared.changed.notify_all();
    log::info(&format!(
        "job daemon: system {ending}: {} running Jobs get SIGTERM and {} s before SIGKILL",
        ids.len(),
        GRACE_MS / 1000
    ));
    let deadline = std::time::Instant::now() + SHUTDOWN_WAIT;
    loop {
        let left = {
            let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
            ids.iter()
                .filter(|id| daemon.jobs.get(id).is_some_and(|job| job.state.active()))
                .count()
        };
        if left == 0 {
            log::info(&format!("job daemon: system {ending}: every Job has ended"));
            break;
        }
        if std::time::Instant::now() >= deadline {
            log::warning(&format!(
                "job daemon: system {ending}: {left} Jobs were still running after {} s; job-init stops them",
                SHUTDOWN_WAIT.as_secs()
            ));
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    clean_up_services_for_shutdown(shared, ending);
}

fn clean_up_services_for_shutdown(shared: &Arc<Shared>, ending: &str) {
    use crate::service::log;
    let ids = {
        let mut daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        daemon.services.end_all();
        daemon.submit_service_cleanups(now_ms())
    };
    if ids.is_empty() {
        return;
    }
    shared.changed.notify_all();
    log::info(&format!(
        "job daemon: system {ending}: {} services clean up",
        ids.len()
    ));
    let deadline = std::time::Instant::now() + SHUTDOWN_WAIT;
    loop {
        let left = {
            let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
            ids.iter()
                .filter(|id| daemon.jobs.get(id).is_some_and(|job| !job.state.terminal()))
                .count()
        };
        if left == 0 {
            log::info(&format!(
                "job daemon: system {ending}: every cleanup has ended"
            ));
            return;
        }
        if std::time::Instant::now() >= deadline {
            log::warning(&format!(
                "job daemon: system {ending}: {left} cleanups had not ended after {} s; job-init stops them",
                SHUTDOWN_WAIT.as_secs()
            ));
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn finish<L>(shared: &Arc<Shared>, deadline: std::time::Instant, lock: L, root: &Path) -> ! {
    use crate::service::{log, message, stop};
    crate::statelog::reserve::leave();
    let locked = loop {
        match shared.daemon.try_lock() {
            Ok(daemon) => break Some(daemon),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline + stop::DRAIN {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    crate::durability::audit::flush();
    crate::operations::journal::flush();
    let Some(daemon) = locked else {
        log::warning(&format!(
            "job daemon: {}",
            message(
                "the service ends without its index of unfinished Jobs; the next start reads every Job record",
                &[],
            )
        ));
        crate::service::record::remove_own(root);
        crate::service::idle::release_store();
        drop(lock);
        std::process::exit(0);
    };
    let unfinished: Vec<u64> = daemon
        .jobs
        .iter()
        .filter(|(_, job)| !job.state.terminal())
        .map(|(id, _)| *id)
        .chain(crate::store::unsaved_ids())
        .collect::<std::collections::BTreeSet<u64>>()
        .into_iter()
        .collect();
    if crate::statelog::reserve::refusal().is_none()
        && let Err(error) = daemon.store.compact_history(HISTORY_WINDOW)
    {
        log::warning(&format!(
            "job daemon: {}: {error}",
            message("cannot shorten the estimate history", &[])
        ));
    }
    match crate::service::unfinished::write(&daemon.store, unfinished.iter().copied()) {
        Ok(()) => log::info(&format!(
            "job daemon: {}",
            message(
                "stopped; {count} unfinished Jobs are recorded for the next start, and running Jobs go on",
                &[("count", unfinished.len().to_string())],
            )
        )),
        Err(error) => log::warning(&format!(
            "job daemon: {}: {error}",
            message(
                "stopped without its index of unfinished Jobs; the next start reads every Job record",
                &[],
            )
        )),
    }
    crate::service::record::remove_own(root);
    crate::service::idle::release_store();
    drop(lock);
    std::process::exit(0);
}

/// Learns the ended Jobs. The records of the newest are read, newest first; of the others the
/// archive's index tells all that is kept of them.
///
fn caught_up(shared: &Shared) {
    let loaded = crate::statelog::service::warm();
    let Some(read_at_start) = crate::service::unfinished::claim() else {
        return;
    };
    if !loaded {
        crate::service::unfinished::complete();
        return;
    }
    let store = shared
        .daemon
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .store
        .clone();
    let ids: Vec<u64> = store
        .job_ids()
        .into_iter()
        .filter(|id| !read_at_start.contains(id))
        .collect();
    let (counted, ids) = divided(
        ids,
        crate::statelog::service::ended().unwrap_or_default(),
        crate::clientif::index::bound(),
        now_ms().saturating_sub(crate::operations::journal::WAIT_WINDOW_MS),
    );
    for chunk in counted.chunks(COUNTED_PER_LOCK) {
        let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let present: Vec<_> = chunk
            .iter()
            .filter(|ended| !daemon.jobs.contains_key(&ended.id) && store.holds(ended.id))
            .collect();
        crate::operations::journal::note(
            present
                .iter()
                .map(|ended| (ended.id, ended.attempt, &ended.state)),
        );
        crate::clientif::index::count(present.iter().map(|ended| (ended.id, &ended.state)));
        drop(daemon);
        crate::pacing::TURNS.give_way();
    }
    let mut starts = Vec::new();
    let mut adopted = false;
    for chunk in ids.chunks(ENDED_PER_LOCK) {
        let read: Vec<Option<(Job, serde_json::Value)>> = chunk
            .iter()
            .map(|&id| {
                let job = store.read_job(id)?;
                let confirmation = crate::clientif::index::confirmation(&store, &job);
                Some((job, confirmation))
            })
            .collect();
        let mut daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        for (&id, job) in chunk.iter().zip(read) {
            adopted |= daemon.learn_ended(id, job, &mut starts);
        }
        drop(daemon);
        crate::pacing::TURNS.give_way();
    }
    crate::operations::journal::learned(starts);
    crate::service::unfinished::complete();
    if adopted {
        shared
            .daemon
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .admit_later(now_ms());
        shared.changed.notify_all();
    }
}

/// Splits the Jobs a start has not read into the ended ones that only count and the IDs whose
/// records are read: every Job the archive's index does not describe, then, newest first, the
/// `rows` newest ended ones, or more if they finished since `recent_ms` and their starts are kept.
fn divided(
    ids: Vec<u64>,
    mut ended: Vec<Ended>,
    rows: usize,
    recent_ms: u64,
) -> (Vec<Ended>, Vec<u64>) {
    let wanted: std::collections::HashSet<u64> = ids.iter().copied().collect();
    ended.retain(|ended| wanted.contains(&ended.id));
    ended.sort_unstable_by_key(|ended| std::cmp::Reverse((ended.finished_ms, ended.id)));
    let newest = ended
        .partition_point(|ended| ended.finished_ms >= recent_ms)
        .min(crate::operations::journal::WAIT_SAMPLES)
        .max(rows.min(ended.len()));
    let counted = ended.split_off(newest);
    let described: std::collections::HashSet<u64> =
        ended.iter().chain(&counted).map(|ended| ended.id).collect();
    let read = ids
        .into_iter()
        .filter(|id| !described.contains(id))
        .chain(ended.iter().map(|ended| ended.id))
        .collect();
    (counted, read)
}

/// Removes the ended Jobs whose time is over.
///
fn remove_ended(shared: &Shared) {
    let mut keeper = Keeper::default();
    loop {
        let mut removed = 0;
        let pass = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            keeper.pass(shared, now_ms(), &mut removed)
        }));
        if removed > 0 {
            crate::service::log::info(&format!(
                "job daemon: removed {removed} ended Jobs whose time was over"
            ));
        }
        let failure = match pass {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(_) => Some("the pass ended in a panic".to_owned()),
        };
        if let Some(error) = &failure
            && keeper.failure != failure
        {
            crate::service::log::warning(&format!(
                "job daemon: ended Jobs whose time is over cannot be removed: {error}"
            ));
        }
        keeper.failure = failure;
        std::thread::sleep(RETENTION_EVERY);
    }
}

/// What the removal of ended Jobs has said already, so that the log names each cause once.
#[derive(Default)]
struct Keeper {
    failure: Option<String>,
    stuck: std::collections::BTreeSet<u64>,
    undeleted: std::collections::BTreeSet<PathBuf>,
}

impl Keeper {
    fn pass(&mut self, shared: &Shared, now: u64, removed: &mut usize) -> io::Result<()> {
        let locked = || shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        let (limits, store, discarded) = {
            let mut daemon = locked();
            daemon.reconcile_removal()?;
            let limits = daemon.config.retention.limits().map_err(io::Error::other)?;
            let store = daemon.store.clone();
            let discarded = crate::removal::discarded(&store)?;
            (limits, store, discarded)
        };
        self.delete(discarded);
        let ended = crate::statelog::service::aging().unwrap_or_default();
        let over = crate::retention::over(ended, limits, now);
        if !over.is_empty() {
            let mut receipt = crate::removal::last_expired(&store)?;
            for chosen in over.chunks(REMOVED_PER_LOCK) {
                crate::pacing::TURNS.give_way();
                if crate::service::stop::stopping() {
                    return Ok(());
                }
                let mut daemon = locked();
                let began = Instant::now();
                if daemon.config.retention.limits() != Ok(limits) {
                    return Ok(());
                }
                daemon.reconcile_removal()?;
                let gone = self.remove(&daemon, chosen, (limits, now), &mut receipt)?;
                drop(daemon);
                let held = began.elapsed();
                if gone > 0 {
                    *removed += gone;
                    shared.changed.notify_all();
                    let trash = {
                        let _daemon = locked();
                        crate::removal::discarded(&store)?
                    };
                    self.delete(trash);
                }
                std::thread::sleep(held);
            }
        }
        while !crate::service::stop::stopping() {
            let began = Instant::now();
            if !crate::statelog::service::compacted()? {
                break;
            }
            std::thread::sleep(began.elapsed());
        }
        Ok(())
    }

    /// Removes the chosen Jobs that are still what they were when they were chosen.
    fn remove(
        &mut self,
        daemon: &Daemon,
        chosen: &[crate::retention::Aging],
        (limits, now): (crate::retention::Limits, u64),
        receipt: &mut Option<crate::removal::Receipt>,
    ) -> io::Result<usize> {
        let store = &daemon.store;
        let needed = daemon.needed_ended();
        let mut jobs = Vec::with_capacity(chosen.len());
        for aging in chosen {
            if needed.contains(&aging.id) || daemon.jobs.contains_key(&aging.id) {
                continue;
            }
            match store.read_job(aging.id) {
                Some(job)
                    if job.state.terminal()
                        && job.attempt == aging.attempt
                        && (aging.succeeded
                            || !job.succeeded()
                            || limits.succeeded_ms.is_some_and(|kept| {
                                now.saturating_sub(aging.ended_ms) >= kept
                            })) =>
                {
                    jobs.push(job);
                }
                Some(_) => {}
                None => self.stays(aging.id, "its record cannot be read"),
            }
        }
        let (prepared, issues) = crate::removal::prepare_set(store, jobs, true)?;
        for issue in issues {
            if let Some(id) = issue.job_id.filter(|_| !issue.pending) {
                self.stays(id, &issue.message);
            }
        }
        let Some(mut prepared) = prepared else {
            return Ok(0);
        };
        let kept = crate::removal::expired(&mut prepared, receipt.clone());
        let done = crate::removal::commit(store, prepared)?;
        *receipt = Some(kept);
        Ok(done.selection.jobs.len())
    }

    /// What cannot be deleted is tried again with the next pass and holds nothing up.
    fn delete(&mut self, directories: Vec<PathBuf>) {
        for directory in directories {
            if let Err(error) = std::fs::remove_dir_all(&directory)
                && error.kind() != io::ErrorKind::NotFound
                && self.undeleted.insert(directory.clone())
            {
                crate::service::log::warning(&format!(
                    "job daemon: {} is left of removed Jobs and cannot be deleted: {error}",
                    directory.display()
                ));
            }
        }
    }

    fn stays(&mut self, id: u64, why: &str) {
        if self.stuck.insert(id) {
            crate::service::log::warning(&format!(
                "job {id}: its time is over, but it cannot be removed: {why}"
            ));
        }
    }
}

fn keep_budget(shared: &Shared) {
    crate::streams::budget::begin();
    verify_budget(shared, true);
    loop {
        crate::streams::budget::await_verification();
        verify_budget(shared, false);
    }
}

fn verify_budget(shared: &Shared, whole: bool) {
    let (store, live) = {
        let daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
        (
            daemon.store.clone(),
            daemon
                .jobs
                .keys()
                .copied()
                .collect::<std::collections::BTreeSet<u64>>(),
        )
    };
    let measured = crate::streams::budget::measure(&store, &live, whole);
    let mut daemon = shared.daemon.lock().unwrap_or_else(|p| p.into_inner());
    crate::streams::budget::merge(measured);
    if crate::streams::budget::pending() {
        daemon.decide_budget(now_ms());
    }
}

impl Daemon {
    fn object_operation(
        &mut self,
        kind: crate::objects::Kind,
        mut operation: crate::objects::Operation,
    ) -> Response {
        use crate::objects::Operation;
        if let Operation::Create { config, .. } | Operation::Set { config, .. } = &mut operation
            && let Err(message) = crate::netsecret::settle_config(config, &self.store.root)
        {
            return Response::Error { message };
        }
        let mut graph = self.objects.clone();
        let subject = match &operation {
            Operation::Rename { path, .. }
            | Operation::Move { path, .. }
            | Operation::Remove { path } => graph.resolve(path).ok(),
            _ => None,
        };
        if let Some(id) = subject {
            let running = self
                .jobs
                .values()
                .any(|j| j.state.active() && j.queue_id.is_some_and(|q| graph.within(q, id)));
            if running {
                return Response::Error {
                    message: "cannot move, rename or remove a container with running Jobs"
                        .to_owned(),
                };
            }
            if matches!(&operation, Operation::Remove { .. })
                && self.integrations.scopes().contains(&id)
            {
                return Response::Error {
                    message: crate::integrations::message(
                        "an integration is bound to this object; unbind it first",
                    ),
                };
            }
            if matches!(&operation, Operation::Remove { .. })
                && self
                    .store
                    .job_ids()
                    .iter()
                    .filter_map(|&id| self.store.load_job(id))
                    .any(|j| j.queue_id.is_some_and(|q| graph.within(q, id)))
            {
                return Response::Error {
                    message: "object contains Job records; remove those records explicitly first"
                        .to_owned(),
                };
            }
        }
        let selected = match graph.change(kind, &operation) {
            Ok(id) => id,
            Err(message) => return Response::Error { message },
        };
        if let Err(message) = self.config.presets.validate_graph(&graph) {
            return Response::Error { message };
        }
        if let Err(message) = self.config.network.validate_graph(&graph) {
            return Response::Error { message };
        }
        if !matches!(&operation, Operation::List | Operation::Show { .. }) {
            let changes = crate::admission::fair::scope_changes(&self.objects, &graph);
            if self.jobs.values().any(|job| {
                job.state.active()
                    && job.queue_id.is_some_and(|queue| {
                        changes
                            .iter()
                            .any(|scope| self.objects.within(queue, *scope))
                    })
            }) {
                return Response::Error {
                    message: crate::admission::message(
                        "fair-share basis changes require an inactive subtree",
                    ),
                };
            }
            for node in graph.nodes.values() {
                let domains = crate::aggregate::chain(&graph, node.id);
                if let Err(message) =
                    crate::aggregate::available(self.tree.as_ref(), &domains, false)
                {
                    return Response::Error { message };
                }
            }
            for node in self.objects.nodes.values() {
                let before = crate::aggregate::chain(&self.objects, node.id);
                let after = if graph.nodes.contains_key(&node.id) {
                    crate::aggregate::chain(&graph, node.id)
                } else {
                    Vec::new()
                };
                if before == after {
                    continue;
                }
                let running = self
                    .jobs
                    .values()
                    .any(|job| job.state.active() && job.queue_id == Some(node.id));
                let populated = before
                    .last()
                    .is_some_and(|domain| domain.object_id == node.id)
                    && self.tree.as_ref().is_some_and(|tree| {
                        crate::aggregate::paths(tree, &before)
                            .last()
                            .is_some_and(|path| Tree::is_populated(path))
                    });
                let retained = node.kind == crate::objects::Kind::Queue
                    && self
                        .store
                        .job_ids()
                        .into_iter()
                        .filter_map(|id| self.store.load_job(id))
                        .any(|job| {
                            job.queue_id == Some(node.id)
                                && job
                                    .workload_cgroup
                                    .as_ref()
                                    .is_some_and(|path| Tree::is_populated(path))
                        });
                if running || populated || retained {
                    return Response::Error {
                        message: crate::resource_policy::message(
                            "aggregate policy changes require an inactive subtree",
                        ),
                    };
                }
            }
            if let Err(e) = graph.save(&self.store) {
                return Response::Error {
                    message: format!("cannot record object change: {e}"),
                };
            }
            self.objects = graph;
            self.queues = self.objects.queues();
            self.sweep_net_secrets();
            for job in self.jobs.values_mut() {
                if let Some(queue_id) = job.queue_id {
                    job.spec.queue = Some(self.objects.path(queue_id));
                }
            }
            self.admit(now_ms());
        }
        let objects = if matches!(&operation, Operation::List) {
            self.objects
                .nodes
                .values()
                .filter(|n| n.kind == kind)
                .map(|n| self.objects.view(n.id))
                .collect()
        } else {
            selected
                .map(|id| {
                    let mut view = self.objects.view(id);
                    let restricted =
                        crate::users::restricted(crate::service::access::actor_uid()).is_some();
                    if matches!(&operation, Operation::Show { .. }) && !restricted {
                        view.depth = Some(crate::operations::depth::measure(
                            &self.objects,
                            &self.jobs,
                            id,
                            now_ms(),
                        ));
                    }
                    view
                })
                .into_iter()
                .collect()
        };
        Response::Objects {
            schema_version: 1,
            objects,
        }
    }
}

fn slot_words(words: &[String]) -> Result<(), String> {
    if words.is_empty() || words.len() > 12 {
        return Err(
            "name what to do with the system: show, image NAME …, or partition a|b use".to_owned(),
        );
    }
    match words.iter().find(|word| {
        word.is_empty()
            || word.len() > 64
            || !word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-' | '@'))
            || word.starts_with('-')
    }) {
        Some(word) => Err(format!(
            "`{}` cannot stand in a line for the system: a word is letters, digits, . _ + - and @, and does not begin with -",
            word.chars().take(64).collect::<String>()
        )),
        None => Ok(()),
    }
}

fn owner_of_attempt(retry: bool, previous: Option<u32>, actor: u32) -> Option<u32> {
    match previous {
        Some(owner) if retry => Some(owner),
        _ => Some(actor),
    }
}

fn identity_account(
    retry: bool,
    previous: Option<u32>,
    actor: u32,
    role: impl Fn(u32) -> crate::users::Role,
) -> Option<u32> {
    let owner = owner_of_attempt(retry, previous, actor).unwrap_or(actor);
    (role(owner) != crate::users::Role::System).then_some(owner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(id: u64, finished_ms: u64) -> Ended {
        Ended {
            id,
            attempt: 1,
            finished_ms,
            state: State::Succeeded,
        }
    }

    #[test]
    fn a_start_reads_the_newest_rows_and_what_ended_within_the_window() {
        let all = || {
            vec![
                ended(1, 999),
                ended(2, 1000),
                ended(3, 1001),
                ended(4, 1002),
            ]
        };
        let (counted, read) = divided(vec![1, 2, 3, 4, 9], all(), 2, 1000);
        assert_eq!(counted, [ended(1, 999)]);
        assert_eq!(read, [9, 4, 3, 2]);
        let (counted, read) = divided(vec![1, 2, 3, 4], all(), 2, 5000);
        assert_eq!(counted, [ended(2, 1000), ended(1, 999)]);
        assert_eq!(read, [4, 3]);
        let (counted, read) = divided(vec![2, 4], all(), 9, 0);
        assert_eq!((counted.len(), read), (0, vec![4, 2]));
    }

    #[test]
    fn a_clock_set_back_does_not_make_a_start_read_every_record() {
        let many = crate::operations::journal::WAIT_SAMPLES as u64 + 10;
        let (counted, read) = divided(
            (1..=many).collect(),
            (1..=many).map(|id| ended(id, id)).collect(),
            2,
            0,
        );
        assert_eq!(counted.len(), 10);
        assert_eq!(read.len(), crate::operations::journal::WAIT_SAMPLES);
    }

    fn roles(uid: u32) -> crate::users::Role {
        match uid {
            0 | 973 => crate::users::Role::System,
            1001 => crate::users::Role::Admin,
            other => crate::users::Role::User(other),
        }
    }

    #[test]
    fn a_new_attempt_runs_as_its_owner_whoever_makes_it() {
        let service = 973;
        assert_eq!(
            identity_account(true, Some(1000), service, roles),
            Some(1000)
        );
        assert_eq!(identity_account(true, Some(0), 1001, roles), None);
        assert_eq!(identity_account(true, None, 1000, roles), Some(1000));
        assert_eq!(identity_account(false, None, 1000, roles), Some(1000));
        assert_eq!(identity_account(false, None, service, roles), None);
    }

    fn waiting_job(daemon: &Daemon, id: u64, owner: u32, state: State) -> Job {
        let root = daemon.store.root.clone();
        let queue_id = daemon.objects.resolve("default").unwrap();
        let spec = Spec {
            argv: vec!["true".to_string()],
            cwd: root.to_path_buf(),
            session: "test".to_string(),
            declared: crate::model::Declared::default(),
            queue: None,
        };
        let reservation = daemon.reserve(&spec, &Env { vars: Vec::new() });
        Job {
            preempted_for: None,
            preempted_attempts: 0,
            owner: Some(owner),
            dynamic: None,
            durability: Default::default(),
            preset_snapshot: None,
            guard: Vec::new(),
            marks: Vec::new(),
            output_mode: None,
            workload_cgroup: None,
            admission_snapshot: None,
            priority_source: None,
            priority_changes: Vec::new(),
            aggregate_domains: Vec::new(),
            applied_resources: Default::default(),
            resource_sources: Default::default(),
            suspension: Default::default(),
            timing: Default::default(),
            attempt: 1,
            attempt_submitted_ms: None,
            submitted_spec: None,
            requested_spec: None,
            effective_spec: None,
            released_ms: None,
            policy: crate::config::Profile::Ordinary,
            queue_id: Some(queue_id),
            id,
            log: root.join("log"),
            key: estimate::history_key(&spec),
            spec,
            reservation,
            backend: Backend::Watch,
            state,
            submitted_ms: 0,
            started_ms: None,
            finished_ms: None,
            shim_pid: None,
            shim_start_ticks: None,
            supervisor_boot_id: None,
            termination_deadline_ms: None,
            waited_for: None,
            restart_at_ms: None,
            stop: None,
            result: None,
            usage: Default::default(),
            link: None,
            network: None,
        }
    }

    #[test]
    fn a_new_attempt_counts_against_the_waiting_limit_of_its_owner() {
        let root = std::env::temp_dir().join(format!("job-waiting-owner-{}", std::process::id()));
        let store = Store::open(root.clone()).unwrap();
        let mut daemon = Daemon::new(store, None, &ALL).unwrap();
        let queue_id = daemon.objects.resolve("default").unwrap();
        daemon
            .objects
            .nodes
            .get_mut(&queue_id)
            .unwrap()
            .config
            .insert("max_waiting_per_user".to_string(), serde_json::json!(1));
        let ended = waiting_job(&daemon, 2, 1000, State::Failed);
        let service = 973;
        let free = daemon.waiting_full_for_attempt(queue_id, true, Some(&ended), service);
        let waiting = waiting_job(&daemon, 1, 1000, State::Queued);
        daemon.jobs.insert(1, waiting);
        let full = daemon.waiting_full_for_attempt(queue_id, true, Some(&ended), service);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(free, None);
        assert!(full.is_some_and(|message| message.contains("max-waiting-per-user is 1")));
    }

    #[test]
    fn a_new_attempt_keeps_the_owner_of_the_job_whoever_makes_it() {
        let service = 973;
        assert_eq!(owner_of_attempt(true, Some(1000), service), Some(1000));
        assert_eq!(owner_of_attempt(true, Some(1000), 0), Some(1000));
        assert_eq!(owner_of_attempt(true, None, service), Some(service));
        assert_eq!(owner_of_attempt(false, Some(1000), 0), Some(0));
    }

    #[test]
    fn a_line_for_the_system_takes_only_plain_words() {
        let words = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert!(slot_words(&words("image next configure add package nano")).is_ok());
        assert!(slot_words(&words("image next configure add package --root=/")).is_err());
        assert!(slot_words(&words("image next configure add package a;b")).is_err());
        assert!(slot_words(&[]).is_err());
        assert!(slot_words(&vec!["show".to_owned(); 13]).is_err());
    }

    #[test]
    fn a_directory_the_service_cannot_enter_is_not_taken_as_gone() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("job-unseen-{}", std::process::id()));
        let inner = base.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o000)).unwrap();
        let seen_by_root = job_sys::ids::euid() == 0;
        let unseen = directory_gone(&inner);
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!unseen || seen_by_root);
        assert!(!directory_gone(&inner));
        std::fs::remove_dir(&inner).unwrap();
        assert!(directory_gone(&inner));
        std::fs::remove_dir(&base).unwrap();
    }
    const ALL: crate::service::unfinished::Selection =
        crate::service::unfinished::Selection::All(crate::service::unfinished::Reason::Absent);

    #[test]
    fn a_request_longer_than_its_limit_is_refused_before_it_is_parsed() {
        let mut long = std::io::Cursor::new(vec![b'x'; 5000]);
        assert_eq!(read_request(&mut long, 4096).ok(), Some(Err(4097)));
        let mut short = std::io::Cursor::new(b"{\"Ping\":null}\nrest".to_vec());
        assert_eq!(
            read_request(&mut short, 4096).ok(),
            Some(Ok(b"{\"Ping\":null}\n".to_vec()))
        );
    }

    #[test]
    fn a_queue_name_is_lowercase_short_and_not_a_word_of_the_command() {
        assert!(check_queue_name("gpu-left_2").is_ok());
        assert!(check_queue_name(&"a".repeat(QUEUE_NAME_LIMIT)).is_ok());
        assert!(check_queue_name(&"a".repeat(QUEUE_NAME_LIMIT + 1)).is_err());
        assert!(check_queue_name("Downloads").is_err());
        assert!(check_queue_name("2fast").is_err());
        assert!(check_queue_name("rm").is_err());
    }

    #[test]
    fn a_restart_never_raises_what_a_running_job_reserves() {
        let root = std::env::temp_dir().join(format!("job-reestimate-{}", std::process::id()));
        let store = Store::open(root.clone()).unwrap();
        let mut daemon = Daemon::new(store, None, &ALL).unwrap();
        let spec = Spec {
            argv: vec!["cargo".to_string(), "test".to_string()],
            cwd: root.clone(),
            session: "test".to_string(),
            declared: crate::model::Declared::default(),
            queue: None,
        };
        let mut reservation = daemon.reserve(&spec, &Env { vars: Vec::new() });
        reservation.vector.cores_milli = 4 * MILLI;
        reservation.vector.memory = daemon.pool.memory / 8;
        let job = Job {
            preempted_for: None,
            preempted_attempts: 0,
            owner: None,
            dynamic: None,
            durability: Default::default(),
            preset_snapshot: None,
            guard: Vec::new(),
            marks: Vec::new(),
            output_mode: None,
            workload_cgroup: None,
            admission_snapshot: None,
            priority_source: None,
            priority_changes: Vec::new(),
            aggregate_domains: Vec::new(),
            applied_resources: Default::default(),
            resource_sources: Default::default(),
            suspension: Default::default(),
            timing: Default::default(),
            attempt: 1,
            attempt_submitted_ms: None,
            submitted_spec: None,
            requested_spec: None,
            effective_spec: None,
            released_ms: None,
            policy: crate::config::Profile::Ordinary,
            queue_id: None,
            id: 1,
            log: root.join("log"),
            key: estimate::history_key(&spec),
            spec,
            reservation: reservation.clone(),
            backend: Backend::Watch,
            state: State::Running,
            submitted_ms: 0,
            started_ms: Some(0),
            finished_ms: None,
            shim_pid: None,
            shim_start_ticks: None,
            supervisor_boot_id: None,
            termination_deadline_ms: None,
            waited_for: None,
            restart_at_ms: None,
            stop: None,
            result: None,
            usage: Default::default(),
            link: None,
            network: None,
        };
        daemon.jobs.insert(1, job);
        daemon.reestimate();
        let kept = daemon.jobs[&1].reservation.vector.memory;
        let _ = fs::remove_dir_all(&root);
        assert!(kept <= reservation.vector.memory, "{kept}");
    }

    #[test]
    fn a_held_host_writes_its_cores_as_a_quota_and_a_free_host_writes_max() {
        assert_eq!(cpu_max(Some(4 * MILLI)), "400000 100000");
        assert_eq!(cpu_max(Some(MILLI / 2)), "50000 100000");
        assert_eq!(cpu_max(Some(0)), "1000 100000");
        assert_eq!(cpu_max(None), "max 100000");
    }

    #[test]
    fn the_host_is_held_only_while_a_holding_queue_runs_a_job_and_the_smallest_hold_wins() {
        let root = std::env::temp_dir().join(format!("job-host-cores-{}", std::process::id()));
        let store = Store::open(root.clone()).unwrap();
        let mut daemon = Daemon::new(store, None, &ALL).unwrap();
        for (name, milli) in [
            ("gpu", Some(4 * MILLI)),
            ("wide", Some(8 * MILLI)),
            ("free", None),
        ] {
            let settings = Settings {
                host_cores_milli: milli,
                ..Settings::default()
            };
            daemon.queues.insert(
                name.to_string(),
                Queue {
                    name: name.to_string(),
                    parallel: Some(1),
                    paused: false,
                    draining: false,
                    created_ms: 0,
                    settings,
                },
            );
        }
        let running_in = |daemon: &mut Daemon, id: u64, queue: &str| {
            let spec = Spec {
                argv: vec!["true".to_string()],
                cwd: root.clone(),
                session: "test".to_string(),
                declared: crate::model::Declared::default(),
                queue: Some(queue.to_string()),
            };
            let reservation = daemon.reserve(&spec, &Env { vars: Vec::new() });
            daemon.jobs.insert(
                id,
                Job {
                    preempted_for: None,
                    preempted_attempts: 0,
                    owner: None,
                    dynamic: None,
                    durability: Default::default(),
                    preset_snapshot: None,
                    guard: Vec::new(),
                    marks: Vec::new(),
                    output_mode: None,
                    workload_cgroup: None,
                    admission_snapshot: None,
                    priority_source: None,
                    priority_changes: Vec::new(),
                    aggregate_domains: Vec::new(),
                    applied_resources: Default::default(),
                    resource_sources: Default::default(),
                    suspension: Default::default(),
                    timing: Default::default(),
                    attempt: 1,
                    attempt_submitted_ms: None,
                    submitted_spec: None,
                    requested_spec: None,
                    effective_spec: None,
                    released_ms: None,
                    policy: crate::config::Profile::Ordinary,
                    queue_id: None,
                    id,
                    log: root.join("log"),
                    key: estimate::history_key(&spec),
                    spec,
                    reservation,
                    backend: Backend::Watch,
                    state: State::Running,
                    submitted_ms: 0,
                    started_ms: Some(0),
                    finished_ms: None,
                    shim_pid: None,
                    shim_start_ticks: None,
                    supervisor_boot_id: None,
                    termination_deadline_ms: None,
                    waited_for: None,
                    restart_at_ms: None,
                    stop: None,
                    result: None,
                    usage: Default::default(),
                    link: None,
                    network: None,
                },
            );
        };
        assert_eq!(daemon.host_cores_held(), None);
        running_in(&mut daemon, 1, "free");
        assert_eq!(daemon.host_cores_held(), None);
        running_in(&mut daemon, 2, "wide");
        assert_eq!(
            daemon.host_cores_held(),
            Some((8 * MILLI, "wide".to_string()))
        );
        running_in(&mut daemon, 3, "gpu");
        assert_eq!(
            daemon.host_cores_held(),
            Some((4 * MILLI, "gpu".to_string()))
        );
        daemon.jobs.get_mut(&3).unwrap().state = State::Finished;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            daemon.host_cores_held(),
            Some((8 * MILLI, "wide".to_string()))
        );
    }
}
