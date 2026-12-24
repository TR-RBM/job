use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::message;
use crate::cgroup::{Limits, Tree, changed_control};
use crate::model::{Env, HistoryEntry, Job, ShimResult, State};
use crate::objects::{DEFAULT_QUEUE, Graph, Kind};
use crate::resource_update::Operation;
use crate::service::log::warning;
use crate::service::unfinished::Selection;
use crate::statelog::blobs::unread;
use crate::statelog::disk::transient;
use crate::store::{Store, write_atomic, write_json, write_unsynced};

const DIRECTORY: &str = "damaged";
const LONGEST: usize = 220;
const CHANGED: &str = "the Queue or Group it changes has other settings now";

fn told(text: &str, values: &[(&str, String)]) -> String {
    values.iter().fold(message(text), |text, (name, value)| {
        text.replace(&format!("{{{name}}}"), value)
    })
}

fn shown(path: &Path) -> String {
    path.display().to_string()
}

/// Whether there is a file under the path. An error that is about this moment is passed on.
fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) if transient(&error) => Err(error),
        Err(_) => Ok(true),
    }
}

/// Moves a file under the state directory to `damaged/` without replacing anything there.
///
pub fn moved(store: &Store, path: &Path) -> io::Result<PathBuf> {
    let directory = store.root.join(DIRECTORY);
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => crate::pacing::directory(&store.root)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let below = path.strip_prefix(&store.root).unwrap_or(path);
    let mut name = below
        .to_string_lossy()
        .trim_start_matches('/')
        .replace('/', "-");
    while name.len() > LONGEST {
        name.pop();
    }
    let from = CString::new(path.as_os_str().as_bytes())?;
    let mut at = crate::shim::now_ms();
    let aside = loop {
        let aside = directory.join(format!("{name}.{at}"));
        let to = CString::new(aside.as_os_str().as_bytes())?;
        match crate::rename::renameat2(&from, &to, libc::RENAME_NOREPLACE) {
            Ok(()) => break aside,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => at += 1,
            Err(error) => return Err(error),
        }
    };
    if let Some(parent) = path.parent() {
        crate::pacing::directory(parent)?;
    }
    crate::pacing::directory(&directory)?;
    warning(&told(
        "{path} was moved to {aside}; nothing in it was changed",
        &[("path", shown(path)), ("aside", shown(&aside))],
    ));
    Ok(aside)
}

fn set_aside(store: &Store, path: &Path, error: &io::Error, meaning: &str) -> io::Result<()> {
    warning(&told(
        "{path} is damaged or cannot be read: {error}. {meaning}",
        &[
            ("path", shown(path)),
            ("error", error.to_string()),
            ("meaning", message(meaning)),
        ],
    ));
    moved(store, path).map(drop)
}

fn copy_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".good");
    PathBuf::from(name)
}

fn copied(path: &Path, bytes: &[u8]) {
    let copy = copy_of(path);
    if let Err(error) = write_unsynced(&copy, bytes) {
        let _ = fs::remove_file(&copy);
        warning(&told(
            "the copy {copy} could not be written: {error}; {path} itself is saved",
            &[
                ("copy", shown(&copy)),
                ("error", error.to_string()),
                ("path", shown(path)),
            ],
        ));
    }
}

/// Writes the file like `write_json` and then a copy beside it, whose failure fails nothing.
///
pub fn save_with_copy<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    write_atomic(path, &bytes)?;
    copied(path, &bytes);
    Ok(())
}

/// Removes the copy before a change after which it would grant more than the file.
///
pub fn without_copy(path: &Path) -> io::Result<()> {
    match fs::remove_file(copy_of(path)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

enum Found<T> {
    Good(T),
    Absent,
    Damaged(io::Error),
}

fn found<T>(path: &Path, read: impl Fn(&Path) -> io::Result<T>) -> io::Result<Found<T>> {
    if !present(path)? {
        return Ok(Found::Absent);
    }
    match read(path) {
        Ok(value) => Ok(Found::Good(value)),
        Err(error) if transient(&error) => Err(error),
        Err(error) => Ok(Found::Damaged(error)),
    }
}

struct Lost {
    path: PathBuf,
    damage: Option<io::Error>,
    copy_damage: Option<io::Error>,
}

enum Kept<T> {
    Good(T),
    Never,
    Lost(Lost, Option<T>),
}

fn kept<T>(
    store: &Store,
    name: &str,
    read: impl Fn(&Path) -> io::Result<T>,
) -> io::Result<Kept<T>> {
    let path = store.root.join(name);
    let copy = copy_of(&path);
    let damage = match found(&path, &read)? {
        Found::Good(value) => {
            let bytes = fs::read(&path)?;
            if !fs::read(&copy).is_ok_and(|kept| kept == bytes) {
                copied(&path, &bytes);
            }
            return Ok(Kept::Good(value));
        }
        Found::Absent => None,
        Found::Damaged(error) => Some(error),
    };
    let lost = |copy_damage| Lost {
        path,
        damage,
        copy_damage,
    };
    Ok(match found(&copy, read)? {
        Found::Good(value) => Kept::Lost(lost(None), Some(value)),
        Found::Damaged(error) => Kept::Lost(lost(Some(error)), None),
        Found::Absent => match lost(None) {
            Lost { damage: None, .. } => Kept::Never,
            lost => Kept::Lost(lost, None),
        },
    })
}

impl Lost {
    /// The new content is durable beside the damaged file before that one is moved.
    fn replaced<T: Serialize>(self, store: &Store, value: &T, from_copy: bool) -> io::Result<()> {
        let copy = copy_of(&self.path);
        if let Some(error) = &self.copy_damage {
            set_aside(
                store,
                &copy,
                error,
                "It was the copy of the file beside it.",
            )?;
        }
        write_json(&copy, value)?;
        let values = [("path", shown(&self.path)), ("copy", shown(&copy))];
        match &self.damage {
            Some(error) if from_copy => set_aside(
                store,
                &self.path,
                error,
                "It is written again from the copy beside it, which may lack the last change.",
            )?,
            Some(error) => set_aside(
                store,
                &self.path,
                error,
                "It is written anew without a copy; what only it held is gone from the service.",
            )?,
            None if from_copy => warning(&told(
                "{path} is missing and is written again from {copy}",
                &values,
            )),
            None => warning(&told(
                "{path} is missing and is written anew without a copy",
                &values,
            )),
        }
        write_json(&self.path, value)
    }
}

struct Unusable {
    path: PathBuf,
    error: io::Error,
}

fn records<T>(
    store: &Store,
    directory: &str,
    read: impl Fn(&fs::DirEntry) -> io::Result<Option<T>>,
) -> io::Result<(Vec<T>, Vec<Unusable>)> {
    let (mut good, mut unusable) = (Vec::new(), Vec::new());
    let entries = match fs::read_dir(store.root.join(directory)) {
        Ok(entries) => entries,
        Err(error) if transient(&error) => return Err(error),
        Err(_) => return Ok((good, unusable)),
    };
    for entry in entries {
        let entry = entry?;
        match read(&entry) {
            Ok(value) => good.extend(value),
            Err(error) if transient(&error) => return Err(error),
            Err(error) => unusable.push(Unusable {
                path: entry.path(),
                error,
            }),
        }
    }
    unusable.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((good, unusable))
}

fn says(path: &Path, over: impl Fn(&serde_json::Value) -> bool) -> bool {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .is_some_and(|value| over(&value))
}

fn record_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "json")
}

fn ledgers(store: &Store) -> io::Result<()> {
    let ordering = crate::admission::Ledger::load(store).map(drop);
    let pressure = crate::pressure::control::Ledger::load(store).map(drop);
    for (name, read, meaning) in [
        (
            crate::admission::FILE,
            ordering,
            "The waiting times and shares of the scheduling begin anew.",
        ),
        (
            crate::pressure::control::FILE,
            pressure,
            "The pressure rules begin anew without a hold.",
        ),
    ] {
        match read {
            Err(error) if transient(&error) => return Err(error),
            Err(error) => set_aside(store, &store.root.join(name), &error, meaning)?,
            Ok(()) => {}
        }
    }
    Ok(())
}

fn receipts(store: &Store) -> io::Result<()> {
    for Unusable { path, error } in records(store, "cancellations", crate::cancellation::record)?.1
    {
        let over = !record_file(&path) || says(&path, |value| value["complete"] == true);
        let meaning = if over {
            "Nothing was open in it."
        } else {
            "The cancellation it records may not have been finished; look at the Jobs it was meant for and cancel them again where needed."
        };
        set_aside(store, &path, &error, meaning)?;
    }
    for Unusable { path, error } in records(store, "removals", crate::removal::record)?.1 {
        let meaning = "It is the receipt of a finished removal; what was removed stays removed.";
        set_aside(store, &path, &error, meaning)?;
    }
    for Unusable { path, error } in records(store, "links", crate::link::record)?.1 {
        let meaning = "The network link it records may still be open and its helper processes may still run; a Job that needs the link makes a new one.";
        set_aside(store, &path, &error, meaning)?;
    }
    Ok(())
}

struct Updates {
    good: Vec<Operation>,
    unusable: Vec<(Unusable, bool)>,
}

impl Updates {
    fn read(store: &Store) -> io::Result<Updates> {
        let (good, unusable) = records(store, "resource-updates", crate::resource_update::record)?;
        let mut updates = Updates {
            good,
            unusable: unusable
                .into_iter()
                .map(|unusable| {
                    let over = !record_file(&unusable.path)
                        || says(&unusable.path, |value| {
                            value["phase"] == "Applied" || value["phase"] == "Ended"
                        });
                    (unusable, !over)
                })
                .collect(),
        };
        if updates
            .good
            .iter()
            .filter(|update| update.pending())
            .count()
            > 1
        {
            updates.give_up(
                store,
                |_| true,
                "several resource updates are unfinished, and only one can be",
            );
        }
        Ok(updates)
    }

    fn give_up(&mut self, store: &Store, given: impl Fn(&Operation) -> bool, reason: &str) {
        let (given, good) = std::mem::take(&mut self.good)
            .into_iter()
            .partition(|update| update.pending() && given(update));
        self.good = good;
        let given: Vec<Operation> = given;
        for update in given {
            let path = store
                .root
                .join("resource-updates")
                .join(format!("{}.json", update.plan.operation));
            let error = io::Error::other(message(reason));
            self.unusable.push((Unusable { path, error }, true));
        }
    }

    fn open(&self) -> bool {
        self.unusable.iter().any(|(_, open)| *open)
    }

    fn set_aside(self, store: &Store) -> io::Result<()> {
        for (Unusable { path, error }, open) in self.unusable {
            let meaning = if open {
                "The resource update it records may not have been finished; the limits in force stay as they are. Look at them and update them again where needed."
            } else {
                "Nothing was open in it."
            };
            set_aside(store, &path, &error, meaning)?;
        }
        Ok(())
    }
}

fn every(store: &Store, mut seen: impl FnMut(&Job, bool)) {
    for id in store.job_ids() {
        let Some(job) = store.load_job(id) else {
            continue;
        };
        for earlier in (1..job.attempt).filter_map(|attempt| store.read_attempt(id, attempt)) {
            seen(&earlier, false);
        }
        seen(&job, !job.state.terminal());
    }
}

struct Named {
    waited_for: bool,
    queued: bool,
    created_ms: u64,
    path: Option<String>,
}

#[derive(Default)]
struct Survey {
    queues: BTreeMap<u64, Named>,
    highest: u64,
}

impl Survey {
    fn see(&mut self, job: &Job, waited_for: bool) {
        for domain in &job.aggregate_domains {
            self.highest = self.highest.max(domain.object_id);
        }
        let Some(id) = job.queue_id else {
            return;
        };
        let named = self.queues.entry(id).or_insert_with(|| Named {
            waited_for,
            queued: false,
            created_ms: job.submitted_ms,
            path: None,
        });
        named.waited_for |= waited_for;
        named.queued |= waited_for && job.state == State::Queued;
        named.created_ms = named.created_ms.min(job.submitted_ms);
        if job.spec.queue.is_some() {
            named.path.clone_from(&job.spec.queue);
        }
    }

    /// Every other place that may still name an object the graph lost.
    fn elsewhere(&mut self, store: &Store, updates: &Updates) -> io::Result<()> {
        let removals = records(store, "removals", crate::removal::record)?.0;
        let cancellations = records(store, "cancellations", crate::cancellation::record)?.0;
        let pressure = crate::pressure::control::Ledger::load(store)?;
        let ordering = crate::admission::Ledger::load(store)?;
        let integrations = match crate::integrations::Registry::load(store) {
            Err(error) if transient(&error) => return Err(error),
            read => read.unwrap_or_default(),
        };
        self.highest = removals
            .iter()
            .flat_map(|receipt| receipt.selection.objects.iter().map(|object| object.id))
            .chain(
                cancellations
                    .iter()
                    .filter_map(|kept| kept.selection.scope_id),
            )
            .chain(
                updates
                    .good
                    .iter()
                    .filter_map(|update| update.plan.object_id),
            )
            .chain(pressure.views.values().filter_map(|view| view.scope_id))
            .chain(ordering.fair.scopes.values().map(|scope| scope.object_id))
            .chain(integrations.scopes())
            .fold(self.highest, u64::max);
        Ok(())
    }

    fn complete(&self, graph: &mut Graph) -> bool {
        let mut added = false;
        for (id, named) in &self.queues {
            let known = graph.nodes.get(id).map(|node| node.kind).or_else(|| {
                graph
                    .retired
                    .get(id)
                    .filter(|_| !named.waited_for)
                    .map(|view| view.object.kind)
            });
            if known == Some(Kind::Queue) {
                continue;
            }
            graph.recover_queue(*id, named.waited_for, named.created_ms);
            added = true;
            if !named.waited_for {
                continue;
            }
            warning(&told(
                "the settings of Queue {id}, last named {before}, are lost; it is back as {now}, paused and closed. Set it up again, then use job queue resume and job queue open",
                &[
                    ("id", id.to_string()),
                    (
                        "before",
                        named.path.clone().unwrap_or_else(|| "-".to_owned()),
                    ),
                    ("now", graph.path(*id)),
                ],
            ));
        }
        graph.next_id = graph.next_id.max(self.highest.saturating_add(1));
        added
    }

    /// Keeps the Jobs that wait in the default Queue from starting without its lost settings.
    fn hold_default(&self, graph: &mut Graph) {
        let queued = self
            .queues
            .get(&DEFAULT_QUEUE)
            .is_some_and(|named| named.queued);
        if let Some(node) = graph.nodes.get_mut(&DEFAULT_QUEUE).filter(|_| queued) {
            node.paused = true;
        }
        warning(&message(if queued {
            "the settings and limits of the default Queue and of the root Group are lost. Jobs wait in the default Queue, so it is paused: set both up again, then use job queue resume default"
        } else {
            "the settings and limits of the default Queue and of the root Group are lost; set them up again where there were any"
        }));
    }
}

fn unmatched(graph: &Graph, update: &Operation) -> bool {
    let Some(id) = update.plan.object_id else {
        return false;
    };
    let config = graph.nodes.get(&id).map(|node| &node.config);
    config.is_none()
        || (config != update.plan.config_before.as_ref()
            && config != update.plan.config_after.as_ref())
}

fn definitions(store: &Store) -> io::Result<()> {
    use crate::presets::{FILE, Registry};
    if let Kept::Lost(lost, copy) = kept(store, FILE, Registry::read)? {
        let from_copy = copy.is_some();
        let mut registry = copy.unwrap_or_default();
        every(store, |job, _| {
            if let Some(snapshot) = &job.preset_snapshot {
                registry.learn(snapshot);
            }
        });
        lost.replaced(store, &registry, from_copy)?;
    }
    Ok(())
}

fn registrations(store: &Store) -> io::Result<()> {
    use crate::integrations::{FILE, Registry};
    if let Kept::Lost(lost, copy) = kept(store, FILE, Registry::read)? {
        let from_copy = copy.is_some();
        lost.replaced(store, &copy.unwrap_or_default(), from_copy)?;
        if from_copy {
            warning(&message(
                "the integrations come from the copy: one that was removed, a right that was taken away or a credential that was replaced since may be in force again. Look at them with job integration list and job integration show",
            ));
        }
    }
    Ok(())
}

fn objects(store: &Store) -> io::Result<()> {
    let mut updates = Updates::read(store)?;
    let surveyed = |updates: &Updates| -> io::Result<Survey> {
        let mut survey = Survey::default();
        every(store, |job, waited_for| survey.see(job, waited_for));
        survey.elsewhere(store, updates)?;
        Ok(survey)
    };
    let now = Some(crate::shim::now_ms());
    match kept(store, crate::objects::FILE, Graph::read)? {
        Kept::Good(mut graph) => {
            if updates.open() {
                graph.recovered_ms = now;
                save_with_copy(&store.root.join(crate::objects::FILE), &graph)?;
            }
        }
        Kept::Never => {
            let survey = surveyed(&updates)?;
            let mut graph = Graph::load(store)?;
            let next = graph.next_id;
            let mut replaced = survey.complete(&mut graph) || updates.open();
            if !survey.queues.is_empty() && store.load_queues()?.is_empty() {
                survey.hold_default(&mut graph);
                replaced = true;
            }
            if replaced {
                graph.recovered_ms = now;
                updates.give_up(store, |update| unmatched(&graph, update), CHANGED);
            }
            if replaced || graph.next_id != next {
                save_with_copy(&store.root.join(crate::objects::FILE), &graph)?;
            }
        }
        Kept::Lost(lost, copy) => {
            let from_copy = copy.is_some();
            let mut graph = copy.unwrap_or_else(Graph::fresh);
            let survey = surveyed(&updates)?;
            survey.complete(&mut graph);
            if !from_copy {
                survey.hold_default(&mut graph);
            }
            graph.recovered_ms = now;
            graph.validate().map_err(io::Error::other)?;
            updates.give_up(store, |update| unmatched(&graph, update), CHANGED);
            updates.set_aside(store)?;
            return lost.replaced(store, &graph, from_copy);
        }
    }
    updates.set_aside(store)
}

fn results(store: &Store, selection: &Selection) -> io::Result<()> {
    let read =
        |path: &Path| -> io::Result<ShimResult> { Ok(serde_json::from_slice(&fs::read(path)?)?) };
    for id in selection.ids(store) {
        let mut paths = vec![store.result_file(id)];
        match fs::read_dir(store.job_dir(id).join("attempts")) {
            Ok(entries) => {
                for entry in entries {
                    paths.push(entry?.path().join("result.json"));
                }
            }
            Err(error) if transient(&error) => return Err(error),
            Err(_) => {}
        }
        for path in paths {
            if let Found::Damaged(error) = found(&path, read)? {
                let meaning = "How the Job ended is taken from its record, its supervisor or its exit record.";
                set_aside(store, &path, &error, meaning)?;
            }
        }
    }
    Ok(())
}

fn foreign(store: &Store) -> io::Result<()> {
    for path in crate::durability::audit::foreign(store)?
        .into_iter()
        .chain(crate::operations::journal::foreign(store)?)
    {
        warning(&told(
            "{path} does not belong to the journal beside it; the service leaves it where it is and does not read it",
            &[("path", shown(&path))],
        ));
    }
    Ok(())
}

fn renamed(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)?;
    to.parent().map_or(Ok(()), crate::pacing::directory)
}

fn history(store: &Store) -> io::Result<()> {
    let path = store.history_file();
    let rewritten = copy_of(&path);
    if !present(&path)? {
        return if present(&rewritten)? {
            renamed(&rewritten, &path)
        } else {
            Ok(())
        };
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if transient(&error) => return Err(error),
        Err(error) => {
            return set_aside(store, &path, &error, "The estimates begin anew.");
        }
    };
    let (mut good, mut first) = (Vec::with_capacity(bytes.len()), None);
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice::<HistoryEntry>(line) {
            Ok(_) => {
                good.extend_from_slice(line);
                good.push(b'\n');
            }
            Err(error) => first = first.or(Some(error)),
        }
    }
    let Some(error) = first else {
        let _ = without_copy(&path);
        return Ok(());
    };
    write_atomic(&rewritten, &good)?;
    set_aside(
        store,
        &path,
        &io::Error::from(error),
        "Its readable lines are written again in their order.",
    )?;
    renamed(&rewritten, &path)
}

/// Makes every side file of the state readable or absent, before the strict loaders read them.
///
pub fn settle(store: &Store, selection: &Selection) -> io::Result<()> {
    match super::schema(store) {
        Ok(Some(schema)) if schema.schema_version == super::SCHEMA => {}
        Err(error) if transient(&error) => return Err(error),
        _ => return Ok(()),
    }
    if crate::removal::pending(store) {
        match crate::removal::pending_receipt(store) {
            Err(error) if transient(&error) => return Err(error),
            Err(_) => return Ok(()),
            Ok(_) => {}
        }
    }
    ledgers(store)?;
    receipts(store)?;
    definitions(store)?;
    registrations(store)?;
    objects(store)?;
    results(store, selection)?;
    foreign(store)?;
    history(store)
}

/// The files with a proxy's user and password from before the graph was replaced. Settings that
/// were lost may name them.
///
pub fn net_secrets(store: &Store, graph: &Graph) -> Vec<PathBuf> {
    let Some(at) = graph.recovered_ms else {
        return Vec::new();
    };
    let before = |entry: &fs::DirEntry| {
        entry
            .metadata()
            .and_then(|status| status.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .is_none_or(|time| time.as_millis() <= u128::from(at))
    };
    fs::read_dir(store.root.join("net-secrets"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(before)
        .map(|entry| entry.path())
        .collect()
}

/// The environment of a Job, nothing when it is damaged or missing, and an error when it could not
/// be read now.
///
pub fn environment(store: &Store, id: u64) -> io::Result<Option<Env>> {
    drop(unread());
    match store.load_env(id) {
        Some(env) => Ok(Some(env)),
        None => unread().map_or(Ok(None), Err),
    }
}

/// Whether the Job was started before the graph or an open resource update was replaced.
///
pub fn excused(graph: &Graph, job: &Job) -> bool {
    graph
        .recovered_ms
        .is_some_and(|at| job.started_ms.is_none_or(|started| started <= at))
}

fn in_force(path: &Path, file: &str, expected: &str) -> Option<String> {
    changed_control(path, file, expected)?;
    let actual = fs::read_to_string(path.join(file)).ok()?.trim().to_owned();
    changed_control(path, file, &actual)
        .is_none()
        .then_some(actual)
}

/// Takes the limits in force over into the Job's record. True when that changed it.
///
pub fn adopt(tree: &Tree, job: &mut Job) -> io::Result<bool> {
    let mut changed = false;
    let paths = crate::aggregate::paths(tree, &job.aggregate_domains);
    for (domain, path) in job.aggregate_domains.iter_mut().zip(paths) {
        for (file, expected) in &mut domain.limits {
            if let Some(actual) = in_force(&path, file, expected) {
                *expected = actual;
                changed = true;
            }
        }
    }
    let leaf = crate::aggregate::leaf(tree, &job.aggregate_domains, job.id);
    if !Tree::is_populated(&leaf) {
        return Ok(changed);
    }
    let limits = Limits::for_job(job).with_recorded(&job.applied_resources)?;
    let recorded: BTreeMap<String, String> = limits
        .files()
        .into_iter()
        .map(|(file, value)| (file.to_owned(), value.to_owned()))
        .collect();
    let mut applied = recorded.clone();
    for (file, expected) in &mut applied {
        if let Some(actual) = in_force(&leaf, file, expected) {
            *expected = actual;
        }
    }
    if applied != recorded {
        job.applied_resources = applied;
        changed = true;
    }
    Ok(changed)
}
