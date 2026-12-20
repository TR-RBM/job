use super::Daemon;
use crate::cli2::Answer;
use crate::management::mandate::{ALL, Call, Mandate, Shown, load, save};
use crate::model::Response;
use crate::shim::now_ms;

fn answered(shown: Vec<Shown>, line: Option<String>) -> Response {
    Response::Extended {
        answer: Box::new(Answer::Mandates { shown, line }),
    }
}

fn refused(message: String) -> Response {
    Response::Error { message }
}

impl Daemon {
    fn shown(&self, mandate: &Mandate, now: u64) -> Shown {
        let active = self
            .jobs
            .get(&mandate.session)
            .is_some_and(|job| job.state.active());
        Shown {
            mandate: mandate.clone(),
            current: mandate.current(now, active),
        }
    }

    pub(super) fn mandate(&mut self, call: Call) -> Response {
        let mut mandates = load(&self.store);
        let now = now_ms();
        match call {
            Call::List => {
                let shown = mandates
                    .mandates
                    .iter()
                    .rev()
                    .map(|mandate| self.shown(mandate, now))
                    .collect();
                answered(shown, None)
            }
            Call::Show { id } => match mandates.mandates.iter().find(|m| m.id == id) {
                Some(mandate) => answered(vec![self.shown(mandate, now)], None),
                None => refused(format!("there is no mandate {id}")),
            },
            Call::Delete { id } => {
                let Some(mandate) = mandates.mandates.iter_mut().find(|m| m.id == id) else {
                    return refused(format!("there is no mandate {id}"));
                };
                if mandate.revoked_ms.is_none() {
                    mandate.revoked_ms = Some(now);
                }
                let mandate = mandate.clone();
                if let Err(message) = save(&self.store, &mandates) {
                    return refused(message);
                }
                answered(
                    vec![self.shown(&mandate, now)],
                    Some(format!(
                        "mandate {id} is revoked; its agent session can no longer administer"
                    )),
                )
            }
            Call::Create {
                session,
                scope,
                actions,
                confirm,
                until_ms,
            } => {
                if !self
                    .jobs
                    .get(&session)
                    .is_some_and(|job| job.state.active())
                {
                    return refused(format!(
                        "Job {session} is not running; a mandate names the running session Job of an agent"
                    ));
                }
                let mut areas = crate::grammar::area_names();
                areas.extend(self.domain_areas());
                if let Some(unknown) = scope
                    .iter()
                    .find(|word| *word != ALL && !areas.contains(word))
                {
                    return refused(format!(
                        "{unknown} is not an area; scope takes all or areas such as {}",
                        areas.join(", ")
                    ));
                }
                if scope.is_empty() {
                    return refused(
                        "a mandate needs a scope: all or the areas it covers".to_owned(),
                    );
                }
                let actor = crate::service::access::actor_uid();
                let id = mandates.next_id.max(1);
                mandates.next_id = id + 1;
                let mandate = Mandate {
                    id,
                    session,
                    person: crate::users::describe(actor),
                    person_uid: actor,
                    scope,
                    actions: if actions.is_empty() {
                        vec![ALL.to_owned()]
                    } else {
                        actions
                    },
                    confirm,
                    until_ms: until_ms.map(|until| now.saturating_add(until)),
                    created_ms: now,
                    revoked_ms: None,
                };
                mandates.mandates.push(mandate.clone());
                if let Err(message) = save(&self.store, &mandates) {
                    return refused(message);
                }
                answered(
                    vec![self.shown(&mandate, now)],
                    Some(format!(
                        "mandate {id} lets the agent session of Job {session} administer as {} until it is revoked or the session ends",
                        mandate.person
                    )),
                )
            }
        }
    }
}

use crate::management::history::{self, Change, Staged};

const FIRST_RETRY_MS: u64 = 1_000;
const LAST_RETRY_MS: u64 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rollback {
    pub id: u64,
    pub reason: String,
    pub tries: u32,
    pub stale_seen: bool,
    pub due_ms: u64,
    pub said: String,
}

impl Rollback {
    pub(crate) fn fresh(id: u64, reason: &str) -> Self {
        Self {
            id,
            reason: reason.to_owned(),
            tries: 0,
            stale_seen: false,
            due_ms: 0,
            said: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Passing(String),
    Stale(String),
    Lasting(String),
    Settled(String),
}

impl Failure {
    pub(crate) fn text(self) -> String {
        match self {
            Self::Passing(text) | Self::Stale(text) | Self::Lasting(text) | Self::Settled(text) => {
                text
            }
        }
    }
}

pub(crate) fn settled(change: &Change) -> Option<String> {
    let id = change.id;
    if let Some(by) = change.undone_by {
        Some(format!("change {id} was undone by change {by}"))
    } else if change.not_rolled_back.is_some() {
        Some(format!("change {id} was marked as not rolled back"))
    } else if change.confirm_until_ms.is_none() {
        Some(format!("change {id} no longer waits for confirm"))
    } else {
        None
    }
}

pub(crate) fn retry_after_ms(tries: u32) -> u64 {
    (FIRST_RETRY_MS << tries.saturating_sub(1).min(16)).min(LAST_RETRY_MS)
}

impl Daemon {
    pub(super) fn stage(&mut self, label: &str, staged: Staged) -> Result<usize, String> {
        let mut graph = self.objects.clone();
        if !self.candidate_base.contains_key(label) {
            self.candidate_base
                .insert(label.to_owned(), self.objects.clone());
        }
        let candidate = self.candidates.entry(label.to_owned()).or_default();
        for earlier in candidate.iter().chain(std::iter::once(&staged)) {
            graph
                .change(earlier.kind, &earlier.operation)
                .map_err(|message| format!("{}: {message}", earlier.line))?;
        }
        candidate.push(staged);
        Ok(candidate.len())
    }

    pub(super) fn candidate_diff(&self, label: &str) -> Result<Vec<String>, String> {
        let mut graph = self.objects.clone();
        for staged in self.candidates.get(label).into_iter().flatten() {
            graph
                .change(staged.kind, &staged.operation)
                .map_err(|message| format!("{}: {message}", staged.line))?;
        }
        Ok(history::diff_lines(&history::touched(
            &self.objects,
            &graph,
        )))
    }

    pub(super) fn candidate_lines(&self, label: &str) -> Vec<String> {
        self.candidates
            .get(label)
            .into_iter()
            .flatten()
            .map(|staged| staged.line.clone())
            .chain(
                self.domain_candidates
                    .get(label)
                    .into_iter()
                    .flatten()
                    .map(|staged| format!("{}: {}", staged.domain, staged.line)),
            )
            .collect()
    }

    pub(super) fn discard(&mut self, label: &str) -> usize {
        self.candidate_base.remove(label);
        let domains = self
            .domain_candidates
            .remove(label)
            .map_or(0, |candidate| candidate.len());
        self.candidates
            .remove(label)
            .map_or(0, |candidate| candidate.len())
            + domains
    }

    pub(crate) fn domain_staged(&self, label: &str) -> Vec<history::DomainStaged> {
        self.domain_candidates
            .get(label)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn stage_domain(&mut self, label: &str, staged: history::DomainStaged) -> usize {
        self.domain_candidates
            .entry(label.to_owned())
            .or_default()
            .push(staged);
        self.candidate_count(label)
    }

    pub(crate) fn take_candidate(
        &mut self,
        label: &str,
    ) -> (Vec<Staged>, Vec<history::DomainStaged>) {
        self.candidate_base.remove(label);
        (
            self.candidates.remove(label).unwrap_or_default(),
            self.domain_candidates.remove(label).unwrap_or_default(),
        )
    }

    pub(crate) fn restore_candidate(
        &mut self,
        label: &str,
        staged: Vec<Staged>,
        domains: Vec<history::DomainStaged>,
    ) {
        if !staged.is_empty() {
            self.candidates.insert(label.to_owned(), staged);
            self.candidate_base
                .insert(label.to_owned(), self.objects.clone());
        }
        if !domains.is_empty() {
            self.domain_candidates.insert(label.to_owned(), domains);
        }
    }

    pub(crate) fn take_domain_rollbacks(&mut self, now: u64) -> Vec<Rollback> {
        if self.domain_rollbacks.is_empty() {
            return Vec::new();
        }
        let changes = history::load(&self.store).changes;
        let names = |id: u64| -> Vec<&str> {
            changes
                .iter()
                .find(|change| change.id == id)
                .map(|change| {
                    change
                        .domains
                        .iter()
                        .map(|part| part.domain.as_str())
                        .collect()
                })
                .unwrap_or_default()
        };
        let waiting: Vec<(u64, Vec<&str>)> = self
            .domain_rollbacks
            .iter()
            .filter(|rollback| rollback.due_ms > now)
            .map(|rollback| (rollback.id, names(rollback.id)))
            .collect();
        let (mut due, later): (Vec<Rollback>, Vec<Rollback>) =
            std::mem::take(&mut self.domain_rollbacks)
                .into_iter()
                .partition(|rollback| {
                    rollback.due_ms <= now
                        && !waiting.iter().any(|(newer, shared)| {
                            *newer > rollback.id
                                && names(rollback.id).iter().any(|name| shared.contains(name))
                        })
                });
        self.domain_rollbacks = later;
        due.sort_by_key(|one| std::cmp::Reverse(one.id));
        due
    }

    pub(crate) fn put_back(&mut self, rollback: Rollback) {
        if !self
            .domain_rollbacks
            .iter()
            .any(|queued| queued.id == rollback.id)
        {
            self.domain_rollbacks.push(rollback);
        }
    }

    pub(crate) fn queue_domain_rollback(&mut self, id: u64, reason: &str) {
        if !self
            .domain_rollbacks
            .iter()
            .any(|rollback| rollback.id == id)
        {
            self.domain_rollbacks.push(Rollback::fresh(id, reason));
        }
    }

    pub(crate) fn rollback_failed(&mut self, mut rollback: Rollback, failure: Failure, now: u64) {
        let id = rollback.id;
        let error = match failure {
            Failure::Stale(error) if !rollback.stale_seen => {
                rollback.stale_seen = true;
                rollback.due_ms = now;
                error
            }
            Failure::Passing(error) => {
                rollback.tries = rollback.tries.saturating_add(1);
                rollback.due_ms = now.saturating_add(retry_after_ms(rollback.tries));
                error
            }
            Failure::Stale(error) | Failure::Lasting(error) => {
                crate::service::log::warning(&self.not_rolled_back(id, &error));
                return;
            }
            Failure::Settled(_) => return,
        };
        if error != rollback.said {
            crate::service::log::info(&format!(
                "change {id} could not be rolled back yet and is tried again: {error}"
            ));
            rollback.said = error;
        }
        self.put_back(rollback);
    }

    pub(crate) fn rollback_sending(&mut self, id: u64, sending: bool) -> Result<(), String> {
        let mut history = history::load(&self.store);
        if let Some(change) = history.changes.iter_mut().find(|change| change.id == id) {
            change.rollback_sent_ms = sending.then(now_ms);
        }
        history::save(&self.store, &history)
    }

    pub(crate) fn not_rolled_back(&mut self, id: u64, reason: &str) -> String {
        let line = format!(
            "change {id} could not be rolled back: {reason}; it stays in effect and no longer waits for confirm"
        );
        let mut history = history::load(&self.store);
        let Some(change) = history
            .changes
            .iter_mut()
            .find(|change| change.id == id && change.undone_by.is_none())
        else {
            return line;
        };
        change.not_rolled_back = Some(reason.to_owned());
        change.confirm_until_ms = None;
        change.rollback_sent_ms = None;
        self.domain_rollbacks.retain(|rollback| rollback.id != id);
        if let Err(error) = history::save(&self.store, &history) {
            crate::service::log::warning(&format!(
                "change {id} could not be marked as not rolled back: {error}"
            ));
        }
        crate::management::channels::push_all(&serde_json::json!({
            "event": "notice",
            "text": line,
        }));
        line
    }

    pub(crate) fn has_domains(&self, id: u64) -> bool {
        history::load(&self.store)
            .changes
            .iter()
            .any(|change| change.id == id && !change.domains.is_empty())
    }

    pub(super) fn committable(&self, label: &str, staged: &[Staged]) -> Result<(), String> {
        let mut checked = self.objects.clone();
        for one in staged {
            checked
                .change(one.kind, &one.operation)
                .map_err(|message| format!("{}: {message}; nothing was applied", one.line))?;
        }
        let Some(base) = self.candidate_base.get(label) else {
            return Ok(());
        };
        let mut intended = base.clone();
        for one in staged {
            let _ = intended.change(one.kind, &one.operation);
        }
        let ours: Vec<u64> = history::touched(base, &intended)
            .iter()
            .map(|one| one.id)
            .collect();
        if let Some(theirs) = history::touched(base, &self.objects)
            .into_iter()
            .find(|one| ours.contains(&one.id))
        {
            let path = theirs
                .after
                .or(theirs.before)
                .map_or_else(String::new, |placed| placed.path);
            return Err(format!(
                "{path} was changed by another commit since it was staged; configuration discard, then stage again"
            ));
        }
        Ok(())
    }

    fn pending(&self, label: &str) -> Vec<u64> {
        history::load(&self.store)
            .changes
            .iter()
            .filter(|change| change.session == label && change.undone_by.is_none())
            .filter(|change| change.confirm_until_ms.is_some())
            .map(|change| change.id)
            .collect()
    }

    pub(super) fn cancel_pending(&mut self, label: &str, reason: &str) -> Vec<String> {
        let mut lines = Vec::new();
        for id in self.pending(label).into_iter().rev() {
            if self.has_domains(id) {
                self.queue_domain_rollback(id, reason);
                lines.push(format!(
                    "change {id} rolls back through its domains, which the service tells now"
                ));
                continue;
            }
            match self.undo_change(id, "service", label, reason, None, Vec::new()) {
                Ok(change) => {
                    lines.push(format!("change {id} rolled back as change {}", change.id))
                }
                Err(message) => lines.push(self.not_rolled_back(id, &message)),
            }
        }
        lines
    }

    pub(super) fn retimed(&mut self, label: &str, until: u64) -> Result<usize, String> {
        let mut history = history::load(&self.store);
        let now = now_ms();
        let mut count = 0;
        for change in &mut history.changes {
            if change.session == label
                && change.undone_by.is_none()
                && change.confirm_until_ms.is_some_and(|due| due > now)
            {
                change.confirm_until_ms = Some(until);
                count += 1;
            }
        }
        history::save(&self.store, &history)?;
        self.confirm_due = Some(self.confirm_due.map_or(until, |due| due.min(until)));
        Ok(count)
    }

    pub(super) fn session_ended(&mut self, label: &str) -> Vec<String> {
        self.discard(label);
        self.cancel_pending(label, "its session ended before configuration confirm")
    }

    fn roll_back_to(&mut self, before: &crate::objects::Graph) {
        let touched = history::touched(before, &self.objects);
        for one in touched.iter().rev() {
            for (kind, operation) in history::inverse(one) {
                let _ = self.object_operation(kind, operation);
            }
        }
    }

    fn recorded(&mut self, mut change: Change) -> Result<Change, String> {
        let mut history = history::load(&self.store);
        change.id = history.next_id.max(1);
        history.next_id = change.id + 1;
        let mut undone_in = None;
        if let Some(undone) = change.undoes
            && let Some(original) = history.changes.iter_mut().find(|found| found.id == undone)
        {
            original.undone_by = Some(change.id);
            original.confirm_until_ms = None;
            original.rollback_sent_ms = None;
            undone_in = Some(original.session.clone());
            in_effect_again(&mut history.changes, undone);
        }
        history.changes.push(change.clone());
        history::save(&self.store, &history)?;
        announced(&change, undone_in.as_deref());
        Ok(change)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate input of the call; no existing type groups them"
    )]
    pub(super) fn apply_change(
        &mut self,
        staged: &[Staged],
        person: &str,
        session: &str,
        mandate: Option<u64>,
        comment: &str,
        confirm_ms: Option<u64>,
        domains: Vec<history::DomainPart>,
        domain_lines: Vec<String>,
    ) -> Result<Change, String> {
        if staged.is_empty() && domains.is_empty() {
            return Err("the candidate holds no change".to_owned());
        }
        let before = self.objects.clone();
        for one in staged {
            if let Response::Error { message } =
                self.object_operation(one.kind, one.operation.clone())
            {
                self.roll_back_to(&before);
                return Err(format!(
                    "{}: {message}; nothing of this change was applied",
                    one.line
                ));
            }
        }
        let now = now_ms();
        if let Some(ms) = confirm_ms {
            let until = now.saturating_add(ms);
            self.confirm_due = Some(self.confirm_due.map_or(until, |due| due.min(until)));
        }
        self.recorded(Change {
            id: 0,
            at_ms: now,
            person: person.to_owned(),
            session: session.to_owned(),
            mandate,
            comment: comment.to_owned(),
            lines: staged
                .iter()
                .map(|one| one.line.clone())
                .chain(domain_lines)
                .collect(),
            touched: history::touched(&before, &self.objects),
            confirm_until_ms: confirm_ms.map(|ms| now.saturating_add(ms)),
            undoes: None,
            undone_by: None,
            domains,
            not_rolled_back: None,
            rollback_sent_ms: None,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate input of the call; no existing type groups them"
    )]
    pub(crate) fn commit_parts(
        &mut self,
        label: &str,
        staged: &[Staged],
        person: &str,
        mandate: Option<u64>,
        comment: &str,
        confirm_minutes: Option<u64>,
        domains: Vec<history::DomainPart>,
        domain_lines: Vec<String>,
    ) -> Result<Vec<String>, String> {
        let waiting = self.pending(label);
        let result = self.apply_change(
            staged,
            person,
            label,
            mandate,
            comment,
            confirm_minutes.map(|minutes| minutes.saturating_mul(60_000)),
            domains,
            domain_lines,
        );
        if result.is_ok() && !waiting.is_empty() {
            match confirm_minutes {
                None => {
                    let _ = self.confirm_changes(label);
                }
                Some(minutes) => {
                    let _ = self.retimed(
                        label,
                        now_ms().saturating_add(minutes.saturating_mul(60_000)),
                    );
                }
            }
        }
        result.map(|change| {
            let mut lines = vec![match confirm_minutes {
                Some(minutes) => format!(
                    "committed as change {}; it rolls back in {minutes} min unless configuration confirm follows",
                    change.id
                ),
                None => format!("committed as change {}", change.id),
            }];
            lines.extend(history::diff_lines(&change.touched));
            lines.extend(history::domain_lines(&change.domains));
            lines
        })
    }

    pub(crate) fn next_change_id(&self) -> u64 {
        history::load(&self.store).next_id.max(1)
    }

    pub(crate) fn change_of(&self, id: u64) -> Option<Change> {
        history::load(&self.store)
            .changes
            .into_iter()
            .find(|change| change.id == id)
    }

    pub(crate) fn pending_of(&self, label: &str) -> Vec<u64> {
        self.pending(label)
    }

    pub(crate) fn caller(&self) -> (String, Option<String>, Option<u64>) {
        let person = crate::users::describe(crate::service::access::actor_uid());
        match self.caller_session() {
            Some((label, mandate)) => (person, Some(label), mandate),
            None => (person, None, None),
        }
    }

    pub(crate) fn sessions(&self) -> Vec<job_domain::Session> {
        self.jobs
            .values()
            .filter(|job| job.state.active())
            .filter_map(|job| {
                session_of(
                    job.id,
                    &job.spec.session,
                    &job.spec.declared.labels,
                    job.spec.declared.console.is_some(),
                )
                .map(|session| job_domain::Session {
                    uid: job.owner,
                    ..session
                })
            })
            .collect()
    }

    pub(super) fn undo_change(
        &mut self,
        id: u64,
        person: &str,
        session: &str,
        comment: &str,
        confirm_ms: Option<u64>,
        domains: Vec<history::DomainPart>,
    ) -> Result<Change, String> {
        let history = history::load(&self.store);
        let change = history
            .changes
            .iter()
            .find(|found| found.id == id)
            .cloned()
            .ok_or_else(|| format!("there is no change {id}"))?;
        if let Some(by) = change.undone_by {
            return Err(format!("change {id} was undone by change {by}"));
        }
        if confirm_ms.is_some()
            && let Some(refusal) = confirmed_undo_refused(&change, session)
        {
            return Err(refusal);
        }
        if let Some(later) = change
            .touched
            .iter()
            .find(|one| !history::current(&self.objects, one))
        {
            let path = later
                .after
                .as_ref()
                .or(later.before.as_ref())
                .map_or_else(String::new, |placed| placed.path.clone());
            return Err(format!(
                "a later change touched {path}; undo that one first"
            ));
        }
        let before = self.objects.clone();
        for one in change.touched.iter().rev() {
            for (kind, operation) in history::inverse(one) {
                if let Response::Error { message } = self.object_operation(kind, operation) {
                    self.roll_back_to(&before);
                    return Err(format!("change {id} cannot be undone: {message}"));
                }
            }
        }
        let now = now_ms();
        let until = confirm_ms.map(|ms| now.saturating_add(ms));
        if let Some(until) = until {
            self.confirm_due = Some(self.confirm_due.map_or(until, |due| due.min(until)));
        }
        self.recorded(Change {
            id: 0,
            at_ms: now,
            person: person.to_owned(),
            session: session.to_owned(),
            mandate: None,
            comment: comment.to_owned(),
            lines: vec![format!("change {id} undo")],
            touched: history::touched(&before, &self.objects),
            confirm_until_ms: until,
            undoes: Some(id),
            undone_by: None,
            domains,
            not_rolled_back: None,
            rollback_sent_ms: None,
        })
    }

    pub(crate) fn undo_asked(
        &mut self,
        id: u64,
        person: &str,
        session: &str,
        confirm_minutes: Option<u64>,
        domains: Vec<history::DomainPart>,
    ) -> Result<Vec<String>, String> {
        let waiting = if session.is_empty() {
            Vec::new()
        } else {
            self.pending(session)
        };
        let change = self.undo_change(
            id,
            person,
            session,
            "",
            confirm_minutes.map(|minutes| minutes.saturating_mul(60_000)),
            domains,
        )?;
        if !waiting.is_empty() {
            match confirm_minutes {
                None => {
                    let _ = self.confirm_changes(session);
                }
                Some(minutes) => {
                    let _ = self.retimed(
                        session,
                        now_ms().saturating_add(minutes.saturating_mul(60_000)),
                    );
                }
            }
        }
        let mut lines = vec![match confirm_minutes {
            Some(minutes) => format!(
                "change {id} undone as change {}; it rolls back in {minutes} min unless configuration confirm follows",
                change.id
            ),
            None => format!("change {id} undone as change {}", change.id),
        }];
        lines.extend(history::diff_lines(&change.touched));
        lines.extend(history::domain_lines(&change.domains));
        Ok(lines)
    }

    pub(super) fn confirm_changes(&mut self, session: &str) -> Result<usize, String> {
        let mut history = history::load(&self.store);
        let now = now_ms();
        let mut count = 0;
        for change in &mut history.changes {
            if change.session == session && change.confirm_until_ms.is_some_and(|until| until > now)
            {
                change.confirm_until_ms = None;
                count += 1;
            }
        }
        history::save(&self.store, &history)?;
        Ok(count)
    }

    pub(super) fn confirm_left_ms(&self, session: &str) -> Option<u64> {
        let now = now_ms();
        history::load(&self.store)
            .changes
            .iter()
            .filter(|change| change.session == session && change.undone_by.is_none())
            .filter_map(|change| change.confirm_until_ms)
            .min()
            .map(|until| until.saturating_sub(now))
    }

    pub(super) fn step_confirmations(&mut self, now: u64) {
        if !self.confirm_started {
            self.confirm_started = true;
            let unconfirmed: Vec<(u64, bool)> = history::load(&self.store)
                .changes
                .iter()
                .filter(|change| change.undone_by.is_none() && change.confirm_until_ms.is_some())
                .map(|change| (change.id, change.rollback_sent_ms.is_some()))
                .collect();
            for (id, sent) in unconfirmed.into_iter().rev() {
                if sent {
                    crate::service::log::warning(&self.not_rolled_back(
                        id,
                        "the service stopped while this rollback was being sent to its domains; whether they applied it is not known, so it is not sent again",
                    ));
                } else {
                    self.roll_back(id, "the service restarted before configuration confirm");
                }
            }
        }
        if self.confirm_due.is_none_or(|due| now < due) {
            return;
        }
        let history = history::load(&self.store);
        let waiting = || {
            history
                .changes
                .iter()
                .filter(|change| change.undone_by.is_none())
                .filter_map(|change| change.confirm_until_ms.map(|until| (change.id, until)))
        };
        let due: Vec<u64> = waiting()
            .filter(|(_, until)| *until <= now)
            .map(|(id, _)| id)
            .collect();
        let next = waiting()
            .map(|(_, until)| until)
            .filter(|until| *until > now)
            .min();
        for id in due.into_iter().rev() {
            self.roll_back(id, "not confirmed in time");
        }
        self.confirm_due = next;
    }

    fn roll_back(&mut self, id: u64, reason: &str) {
        if self.has_domains(id) {
            self.queue_domain_rollback(id, reason);
        } else if let Err(error) = self.undo_change(id, "service", "", reason, None, Vec::new()) {
            crate::service::log::warning(&self.not_rolled_back(id, &error));
        }
    }

    pub(super) fn candidate_count(&self, label: &str) -> usize {
        self.candidates.get(label).map_or(0, Vec::len)
            + self.domain_candidates.get(label).map_or(0, Vec::len)
    }
}

pub(crate) fn confirmed_undo_refused(change: &Change, session: &str) -> Option<String> {
    let id = change.id;
    if session.is_empty() {
        Some(format!(
            "change {id} is undone with confirmed MINUTES only inside a session that can confirm it"
        ))
    } else if change.confirm_until_ms.is_some() {
        Some(format!(
            "change {id} waits for configuration confirm itself; confirm it or roll it back with configuration cancel, then undo it"
        ))
    } else {
        None
    }
}

fn in_effect_again(changes: &mut [Change], undone: u64) {
    let mut effective = true;
    let mut at = undone;
    while let Some(earlier) = changes
        .iter()
        .find(|found| found.id == at)
        .and_then(|found| found.undoes)
    {
        let by = at;
        if let Some(found) = changes.iter_mut().find(|found| found.id == earlier) {
            found.undone_by = if effective { None } else { Some(by) };
        }
        effective = !effective;
        at = earlier;
    }
}

fn session_of(
    id: u64,
    session: &str,
    labels: &std::collections::BTreeMap<String, String>,
    console: bool,
) -> Option<job_domain::Session> {
    let login = labels.contains_key(crate::management::SESSION_LABEL);
    let peer = if login && session.starts_with("ssh:") {
        match labels.get(crate::management::PEER_LABEL) {
            Some(peer) if peer.parse::<std::net::IpAddr>().is_ok() => {
                job_domain::Peer::Address(peer.clone())
            }
            _ => job_domain::Peer::Unknown,
        }
    } else if console {
        job_domain::Peer::Console
    } else {
        return None;
    };
    Some(job_domain::Session {
        session: id,
        peer,
        local: labels.get(crate::management::LOCAL_LABEL).cloned(),
        uid: None,
    })
}

fn announced(change: &Change, undone_in: Option<&str>) {
    use crate::management::channels;
    let changed = serde_json::json!({
        "event": "notice",
        "text": format!("the configuration changed: {}", history::summary(change)),
    });
    match (change.session.as_str(), change.undoes, undone_in) {
        ("", Some(undone), Some(session)) if !session.is_empty() => {
            channels::push_others(session, &changed);
            channels::push(
                session,
                &serde_json::json!({
                    "event": "notice",
                    "text": format!("change {undone} was rolled back as change {}: {}", change.id, change.comment),
                }),
            );
        }
        (session, _, _) => channels::push_others(session, &changed),
    }
}

fn told(lines: Vec<String>) -> Response {
    Response::Extended {
        answer: Box::new(Answer::History { lines }),
    }
}

impl Daemon {
    fn caller_session(&self) -> Option<(String, Option<u64>)> {
        let peer = crate::durability::peer::current()?;
        let cgroup = std::fs::read_to_string(format!("/proc/{}/cgroup", peer.pid)).ok()?;
        let id = crate::management::job_of(&cgroup)?;
        let label = self
            .jobs
            .get(&id)?
            .spec
            .declared
            .labels
            .get(crate::management::MANAGEMENT_LABEL)?
            .clone();
        let mandate = label
            .strip_prefix("mandate:")
            .and_then(|id| id.parse::<u64>().ok());
        Some((label, mandate))
    }

    pub(super) fn history_call(&mut self, call: history::Call) -> Response {
        use history::Call;
        let person = crate::users::describe(crate::service::access::actor_uid());
        let session = self.caller_session();
        let needs = || {
            "the candidate belongs to a management session: the management portal at an admin login"
                .to_owned()
        };
        let label = session.as_ref().map(|(label, _)| label.clone());
        let result: Result<Vec<String>, String> = match call {
            Call::Candidate => label.ok_or_else(needs).map(|label| {
                let lines = self.candidate_lines(&label);
                if lines.is_empty() {
                    vec!["the candidate holds no change".to_owned()]
                } else {
                    lines
                }
            }),
            Call::Diff => label.ok_or_else(needs).and_then(|label| {
                let lines = self.candidate_diff(&label)?;
                Ok(if lines.is_empty() {
                    vec!["the candidate changes nothing".to_owned()]
                } else {
                    lines
                })
            }),
            Call::Discard => label.ok_or_else(needs).map(|label| {
                vec![format!("{} staged changes discarded", self.discard(&label))]
            }),
            Call::Cancel => label.ok_or_else(needs).map(|label| {
                let lines = self.cancel_pending(&label, "configuration cancel");
                if lines.is_empty() {
                    vec!["no change of this session waits for confirm".to_owned()]
                } else {
                    lines
                }
            }),
            Call::Confirm => label.ok_or_else(needs).and_then(|label| {
                let waiting = self.pending(&label).len();
                self.confirm_changes(&label).map(|count| {
                    let late = waiting.saturating_sub(count);
                    let mut lines = vec![format!("{count} changes confirmed")];
                    if late > 0 {
                        lines.push(format!(
                            "{late} changes passed their deadline before this confirm and still roll back"
                        ));
                    }
                    lines
                })
            }),
            Call::Commit {
                comment,
                confirm_minutes,
                ..
            } => label.ok_or_else(needs).and_then(|label| {
                let staged = self.candidates.get(&label).cloned().unwrap_or_default();
                let waiting = self.pending(&label);
                if staged.is_empty() && !waiting.is_empty() {
                    return match confirm_minutes {
                        None => self
                            .confirm_changes(&label)
                            .map(|count| vec![format!("{count} changes confirmed by this commit")]),
                        Some(minutes) => self
                            .retimed(&label, now_ms().saturating_add(minutes.saturating_mul(60_000)))
                            .map(|count| {
                                vec![format!(
                                    "{count} changes wait for configuration confirm again, now {minutes} min"
                                )]
                            }),
                    };
                }
                self.committable(&label, &staged)?;
                self.candidates.remove(&label);
                self.candidate_base.remove(&label);
                let mandate = session.as_ref().and_then(|(_, mandate)| *mandate);
                let result = self.commit_parts(
                    &label,
                    &staged,
                    &person,
                    mandate,
                    &comment,
                    confirm_minutes,
                    Vec::new(),
                    Vec::new(),
                );
                if result.is_err() && !staged.is_empty() {
                    self.candidates.insert(label.clone(), staged);
                    self.candidate_base.insert(label, self.objects.clone());
                }
                result
            }),
            Call::List => {
                let changes = history::load(&self.store).changes;
                Ok(if changes.is_empty() {
                    vec!["no changes".to_owned()]
                } else {
                    changes.iter().rev().map(history::summary).collect()
                })
            }
            Call::Show { id } => history::load(&self.store)
                .changes
                .iter()
                .find(|change| change.id == id)
                .map(|change| {
                    let mut lines = vec![history::summary(change)];
                    lines.push(format!("session {}", change.session));
                    lines.extend(change.lines.iter().map(|line| format!("line: {line}")));
                    lines.extend(history::diff_lines(&change.touched));
                    lines.extend(history::domain_lines(&change.domains));
                    lines
                })
                .ok_or_else(|| format!("there is no change {id}")),
            Call::Undo {
                id,
                confirm_minutes,
                ..
            } => {
                let session = label.unwrap_or_default();
                self.undo_asked(id, &person, &session, confirm_minutes, Vec::new())
            }
        };
        match result {
            Ok(lines) => told(lines),
            Err(message) => refused(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn change(id: u64, undoes: Option<u64>, undone_by: Option<u64>) -> Change {
        Change {
            id,
            at_ms: id,
            person: "root".to_owned(),
            session: "ssh:root:7".to_owned(),
            mandate: None,
            comment: String::new(),
            lines: Vec::new(),
            touched: Vec::new(),
            confirm_until_ms: None,
            undoes,
            undone_by,
            domains: Vec::new(),
            not_rolled_back: None,
            rollback_sent_ms: None,
        }
    }

    const ALL: crate::service::unfinished::Selection =
        crate::service::unfinished::Selection::All(crate::service::unfinished::Reason::Absent);

    fn daemon_with(name: &str, changes: Vec<Change>) -> Daemon {
        let root = std::env::temp_dir().join(format!("job-{name}-{}", std::process::id()));
        let store = crate::store::Store::open(root).unwrap();
        let next_id = changes.iter().map(|change| change.id).max().unwrap_or(0) + 1;
        history::save(&store, &history::History { next_id, changes }).unwrap();
        let mut daemon = Daemon::new(store, None, &ALL).unwrap();
        daemon.confirm_started = true;
        daemon.confirm_due = None;
        daemon
    }

    fn waiting(id: u64, session: &str, until: u64, domain: bool) -> Change {
        let version = job_domain::Version {
            counter: 1,
            digest: String::new(),
        };
        let mut change = change(id, None, None);
        change.session = session.to_owned();
        change.confirm_until_ms = Some(until);
        if domain {
            change.domains = vec![history::DomainPart {
                domain: "identity".to_owned(),
                before: version.clone(),
                after: version,
                patch: Vec::new(),
                inverse: Vec::new(),
                diff: Vec::new(),
            }];
        }
        change
    }

    fn stored(daemon: &Daemon, id: u64) -> Change {
        history::load(&daemon.store)
            .changes
            .into_iter()
            .find(|change| change.id == id)
            .unwrap()
    }

    fn queued(daemon: &Daemon) -> Vec<u64> {
        daemon
            .domain_rollbacks
            .iter()
            .map(|rollback| rollback.id)
            .collect()
    }

    #[test]
    fn a_retry_waits_twice_as_long_each_time_up_to_a_minute() {
        let waits: Vec<u64> = (0..=8).map(retry_after_ms).collect();
        assert_eq!(
            waits,
            [
                1_000, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000
            ]
        );
        assert_eq!(retry_after_ms(u32::MAX), 60_000);
    }

    #[test]
    fn a_rollback_the_domain_refuses_ends_its_retries_and_no_longer_waits() {
        let session = "ssh:root:71";
        let mut daemon = daemon_with(
            "unrolled",
            vec![waiting(4, session, now_ms() + 600_000, true)],
        );
        crate::management::channels::open("ssh:root:t1173-watch");
        assert_eq!(daemon.session_ended(session).len(), 1);
        let due = daemon.take_domain_rollbacks(now_ms());
        assert_eq!(due.len(), 1);
        let reason =
            "identity: the join did not complete: the join code's secret is no longer held";
        daemon.rollback_failed(
            due[0].clone(),
            Failure::Lasting(reason.to_owned()),
            now_ms(),
        );
        assert!(queued(&daemon).is_empty());
        let change = stored(&daemon, 4);
        assert_eq!(change.not_rolled_back.as_deref(), Some(reason));
        assert_eq!(change.confirm_until_ms, None);
        assert!(history::summary(&change).contains("could not be rolled back: identity: the join"));
        assert!(!history::summary(&change).contains("waits for confirm"));
        assert_eq!(daemon.confirm_left_ms(session), None);
        let told = crate::management::channels::take("ssh:root:t1173-watch");
        crate::management::channels::close("ssh:root:t1173-watch");
        assert!(
            told.iter()
                .any(|line| line.contains("change 4 could not be rolled back"))
        );
        daemon.step_confirmations(now_ms() + 3_600_000);
        assert!(queued(&daemon).is_empty());
    }

    #[test]
    fn an_unreachable_domain_is_tried_again_later_and_a_stale_one_once_at_once() {
        let mut daemon = daemon_with(
            "passing",
            vec![waiting(4, "ssh:root:72", now_ms() + 600_000, true)],
        );
        daemon.queue_domain_rollback(4, "not confirmed in time");
        let now = now_ms();
        let due = daemon.take_domain_rollbacks(now);
        let unreachable = "the domain identity does not answer".to_owned();
        daemon.rollback_failed(due[0].clone(), Failure::Passing(unreachable.clone()), now);
        assert!(daemon.take_domain_rollbacks(now + 999).is_empty());
        let again = daemon.take_domain_rollbacks(now + 1_000);
        assert_eq!(
            (again[0].tries, again[0].said.as_str()),
            (1, unreachable.as_str())
        );
        daemon.rollback_failed(again[0].clone(), Failure::Passing(unreachable), now + 1_000);
        assert!(daemon.take_domain_rollbacks(now + 2_999).is_empty());
        let third = daemon.take_domain_rollbacks(now + 3_000);
        assert_eq!(third[0].tries, 2);
        assert!(stored(&daemon, 4).confirm_until_ms.is_some());
        let stale = || Failure::Stale("identity changed while the rollback was applied".to_owned());
        daemon.rollback_failed(third[0].clone(), stale(), now + 3_000);
        let fresh = daemon.take_domain_rollbacks(now + 3_000);
        assert!(fresh[0].stale_seen);
        assert!(stored(&daemon, 4).not_rolled_back.is_none());
        daemon.rollback_failed(fresh[0].clone(), stale(), now + 3_000);
        assert!(queued(&daemon).is_empty());
        assert!(stored(&daemon, 4).not_rolled_back.is_some());
    }

    #[test]
    fn an_older_rollback_of_the_same_domain_waits_for_the_newer_one() {
        let until = now_ms() + 600_000;
        let mut other = waiting(6, "ssh:root:75", until, true);
        other.domains[0].domain = "network".to_owned();
        let mut daemon = daemon_with(
            "order",
            vec![
                waiting(4, "ssh:root:75", until, true),
                waiting(5, "ssh:root:75", until, true),
                other,
            ],
        );
        for id in [4, 6, 5] {
            daemon.queue_domain_rollback(id, "not confirmed in time");
        }
        let now = now_ms();
        let due = daemon.take_domain_rollbacks(now);
        assert_eq!(
            due.iter().map(|rollback| rollback.id).collect::<Vec<_>>(),
            [6, 5, 4]
        );
        let newer = due[1].clone();
        daemon.put_back(due[2].clone());
        daemon.rollback_failed(
            newer,
            Failure::Passing("identity does not answer".to_owned()),
            now,
        );
        assert!(daemon.take_domain_rollbacks(now).is_empty());
        let after = daemon.take_domain_rollbacks(now + 1_000);
        assert_eq!(
            after.iter().map(|rollback| rollback.id).collect::<Vec<_>>(),
            [5, 4]
        );
    }

    #[test]
    fn the_deadline_and_a_restart_queue_a_domain_rollback_also_after_the_session_ended() {
        let session = "ssh:root:73";
        let mut daemon = daemon_with("deadline", Vec::new());
        assert!(daemon.session_ended(session).is_empty());
        let until = now_ms() + 600_000;
        let mut history = history::load(&daemon.store);
        history.changes.push(waiting(4, session, until, true));
        history.next_id = 5;
        history::save(&daemon.store, &history).unwrap();
        daemon.confirm_due = Some(until);
        daemon.step_confirmations(until - 1);
        assert!(queued(&daemon).is_empty());
        daemon.step_confirmations(until);
        assert_eq!(queued(&daemon), [4]);
        daemon.domain_rollbacks.clear();
        daemon.confirm_started = false;
        daemon.step_confirmations(now_ms());
        assert_eq!(queued(&daemon), [4]);
    }

    #[test]
    fn a_rollback_in_flight_when_the_service_stopped_is_not_sent_again() {
        let mut sent = waiting(4, "ssh:root:76", now_ms() + 600_000, true);
        sent.rollback_sent_ms = Some(now_ms());
        let mut daemon = daemon_with("in-flight", vec![sent]);
        daemon.confirm_started = false;
        daemon.step_confirmations(now_ms());
        assert!(queued(&daemon).is_empty());
        let change = stored(&daemon, 4);
        assert!(
            change
                .not_rolled_back
                .is_some_and(|reason| reason.contains("is not known"))
        );
        assert_eq!(
            (change.confirm_until_ms, change.rollback_sent_ms),
            (None, None)
        );
        daemon.rollback_sending(4, true).unwrap();
        assert!(stored(&daemon, 4).rollback_sent_ms.is_some());
        daemon.rollback_sending(4, false).unwrap();
        assert_eq!(stored(&daemon, 4).rollback_sent_ms, None);
    }

    #[test]
    fn a_second_entry_made_while_a_rollback_is_in_flight_ends_with_its_mark() {
        let now = now_ms();
        let mut daemon = daemon_with(
            "second-entry",
            vec![
                waiting(4, "ssh:root:77", now - 2_000, true),
                waiting(5, "ssh:root:77", now - 1_000, true),
            ],
        );
        daemon.queue_domain_rollback(4, "not confirmed in time");
        let in_flight = daemon.take_domain_rollbacks(now);
        daemon.confirm_due = Some(now - 1_000);
        daemon.step_confirmations(now);
        let mut ids = queued(&daemon);
        ids.sort_unstable();
        assert_eq!(ids, [4, 5]);
        assert_eq!(settled(&stored(&daemon, 4)), None);
        daemon.rollback_failed(
            in_flight[0].clone(),
            Failure::Lasting("the domain identity did not answer within 60 s".to_owned()),
            now,
        );
        assert_eq!(queued(&daemon), [5]);
        assert!(settled(&stored(&daemon, 4)).is_some_and(|why| why.contains("not rolled back")));
        let undone = change(6, None, Some(7));
        assert!(settled(&undone).is_some_and(|why| why.contains("undone by change 7")));
        let fifth = daemon.take_domain_rollbacks(now)[0].clone();
        daemon.rollback_failed(
            fifth,
            Failure::Settled("change 5 no longer waits for confirm".to_owned()),
            now,
        );
        assert!(queued(&daemon).is_empty());
        assert!(stored(&daemon, 5).not_rolled_back.is_none());
    }

    #[test]
    fn a_stale_answer_during_cancel_is_tried_fresh_once_and_then_lasting() {
        let mut daemon = daemon_with(
            "cancel-stale",
            vec![waiting(4, "ssh:root:79", now_ms() + 600_000, true)],
        );
        let now = now_ms();
        let stale = || Failure::Stale("identity changed while the rollback was applied".to_owned());
        daemon.rollback_failed(Rollback::fresh(4, "configuration cancel"), stale(), now);
        let fresh = daemon.take_domain_rollbacks(now);
        assert_eq!(fresh.len(), 1);
        assert!(fresh[0].stale_seen);
        assert!(stored(&daemon, 4).not_rolled_back.is_none());
        daemon.rollback_failed(fresh[0].clone(), stale(), now);
        assert!(queued(&daemon).is_empty());
        assert!(stored(&daemon, 4).not_rolled_back.is_some());
        daemon.rollback_failed(
            Rollback::fresh(4, "configuration cancel"),
            Failure::Passing("the domain identity does not answer".to_owned()),
            now,
        );
        assert!(daemon.take_domain_rollbacks(now + 999).is_empty());
    }

    #[test]
    fn a_confirm_after_the_deadline_does_not_keep_the_change() {
        let session = "ssh:root:78";
        let now = now_ms();
        let mut daemon = daemon_with(
            "late-confirm",
            vec![
                waiting(4, session, now - 1, true),
                waiting(5, session, now + 600_000, false),
            ],
        );
        assert_eq!(daemon.confirm_changes(session), Ok(1));
        assert_eq!(stored(&daemon, 4).confirm_until_ms, Some(now - 1));
        assert_eq!(stored(&daemon, 5).confirm_until_ms, None);
        assert_eq!(daemon.retimed(session, now + 60_000), Ok(0));
        assert_eq!(stored(&daemon, 4).confirm_until_ms, Some(now - 1));
    }

    #[test]
    fn an_xd_rollback_that_cannot_be_undone_is_marked_at_once() {
        let session = "ssh:root:74";
        let mut gone = waiting(4, session, now_ms() + 600_000, false);
        gone.touched = vec![history::Touched {
            id: 999_999,
            kind: crate::objects::Kind::Queue,
            before: None,
            after: Some(history::Placed {
                path: "/t1173".to_owned(),
                node: crate::objects::Node {
                    id: 999_999,
                    parent: None,
                    name: "t1173".to_owned(),
                    kind: crate::objects::Kind::Queue,
                    owner_uid: 0,
                    created_ms: 0,
                    paused: false,
                    closed: false,
                    draining: false,
                    config: std::collections::BTreeMap::new(),
                },
            }),
        }];
        let mut daemon = daemon_with("service-only", vec![gone]);
        let lines = daemon.session_ended(session);
        assert!(
            lines[0].contains("a later change touched /t1173"),
            "{lines:?}"
        );
        assert!(lines[0].contains("no longer waits for confirm"));
        assert!(queued(&daemon).is_empty());
        let change = stored(&daemon, 4);
        assert_eq!(change.confirm_until_ms, None);
        assert!(change.not_rolled_back.is_some());
    }

    #[test]
    fn only_the_ssh_logins_own_job_is_a_session_and_a_carried_job_is_none() {
        let hold = labels(&[("session", "root"), ("peer", "192.0.2.20")]);
        let found = session_of(68, "ssh:root:4242", &hold, false);
        assert_eq!(
            found.map(|session| (session.session, session.peer)),
            Some((68, job_domain::Peer::Address("192.0.2.20".to_owned())))
        );
        let unread = labels(&[("session", "root"), ("peer", "not an address")]);
        assert_eq!(
            session_of(70, "ssh:root:4243", &unread, false).map(|session| session.peer),
            Some(job_domain::Peer::Unknown)
        );
        let without = labels(&[("session", "root")]);
        assert_eq!(
            session_of(71, "ssh:root:4244", &without, false).map(|session| session.peer),
            Some(job_domain::Peer::Unknown)
        );
        let carried = labels(&[("carried", "route"), ("management", "68")]);
        assert_eq!(session_of(69, "ssh:root:4242", &carried, false), None);
        assert_eq!(session_of(72, "ssh:root:4242", &labels(&[]), false), None);
        let console = labels(&[("session", "root")]);
        assert_eq!(
            session_of(73, "login:root:/dev/tty1", &console, true).map(|session| session.peer),
            Some(job_domain::Peer::Console)
        );
    }

    #[test]
    fn rolling_back_an_undo_puts_the_undone_change_in_effect_again() {
        let mut changes = vec![
            change(1, None, Some(2)),
            change(2, Some(1), Some(3)),
            change(3, Some(2), None),
        ];
        in_effect_again(&mut changes, 2);
        assert_eq!(changes[0].undone_by, None);
        assert_eq!(changes[1].undone_by, Some(3));
        changes[2].undone_by = Some(4);
        changes.push(change(4, Some(3), None));
        in_effect_again(&mut changes, 3);
        assert_eq!(changes[1].undone_by, None);
        assert_eq!(changes[0].undone_by, Some(2));
    }

    #[test]
    fn a_confirmed_undo_needs_a_session_and_a_change_not_waiting_itself() {
        let mut waiting = change(5, None, None);
        assert!(
            confirmed_undo_refused(&waiting, "")
                .is_some_and(|refusal| refusal.contains("inside a session"))
        );
        assert_eq!(confirmed_undo_refused(&waiting, "ssh:root:7"), None);
        waiting.confirm_until_ms = Some(60_000);
        assert!(
            confirmed_undo_refused(&waiting, "ssh:root:7")
                .is_some_and(|refusal| refusal.contains("waits for configuration confirm itself"))
        );
    }
}
