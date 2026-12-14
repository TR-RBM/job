use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{FailureRule, GuardSettings, messages::with};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pending,
    Allowed,
    Refused,
    Held,
    Degraded,
    Unavailable,
    Withdrawn,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Override {
    pub uid: u32,
    pub ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub integration: u64,
    pub binding: u64,
    pub name: String,
    pub request: String,
    pub created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_ms: Option<u64>,
    pub boot: String,
    pub deadline_monotonic_ms: u64,
    pub timeout_ms: u64,
    pub on_failure: FailureRule,
    pub outcome: Outcome,
    #[serde(default)]
    pub overdue: bool,
    #[serde(default)]
    pub journalled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<Finding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overridden: Option<Override>,
}

impl Entry {
    pub fn active(&self) -> bool {
        self.outcome != Outcome::Withdrawn
    }

    pub fn asked(&self) -> bool {
        self.asked_ms.is_some()
    }

    pub fn deadline_ms(&self) -> Option<u64> {
        self.asked_ms.map(|asked| asked + self.timeout_ms)
    }

    pub fn unanswered(&self) -> bool {
        matches!(self.outcome, Outcome::Pending | Outcome::Degraded) && self.overridden.is_none()
    }

    pub fn decided(&self) -> bool {
        matches!(
            self.outcome,
            Outcome::Allowed
                | Outcome::Refused
                | Outcome::Held
                | Outcome::Degraded
                | Outcome::Unavailable
        ) || self.overdue
            || self.overridden.is_some()
    }

    pub fn unjournalled(&self) -> bool {
        self.active() && self.decided() && !self.journalled
    }

    pub fn label(&self) -> &'static str {
        if self.overridden.is_some() {
            return "overridden";
        }
        match self.outcome {
            Outcome::Allowed => "allowed",
            Outcome::Refused => "refused",
            Outcome::Held => "held",
            Outcome::Degraded => "degraded",
            Outcome::Unavailable => "unavailable",
            Outcome::Pending if self.overdue => "overdue",
            Outcome::Pending => "pending",
            Outcome::Withdrawn => "withdrawn",
        }
    }

    pub fn open(&self) -> bool {
        matches!(
            self.outcome,
            Outcome::Pending | Outcome::Held | Outcome::Degraded
        ) && self.overridden.is_none()
    }
}

pub struct Requirement {
    pub integration: u64,
    pub binding: u64,
    pub name: String,
    pub settings: GuardSettings,
}

pub fn request_id(
    job: u64,
    attempt: u64,
    spec_digest: &str,
    integration: u64,
    binding: u64,
) -> String {
    let text = format!(
        "job {job}\nattempt {attempt}\nspec {spec_digest}\nbinding {integration}/{binding}\n"
    );
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn monotonic_ms() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    (now.tv_sec as u64).saturating_mul(1000) + (now.tv_nsec as u64) / 1_000_000
}

pub struct Clock<'a> {
    pub wall_ms: u64,
    pub monotonic_ms: u64,
    pub boot: &'a str,
}

pub fn reconcile(
    entries: &mut Vec<Entry>,
    requirements: &[Requirement],
    request: impl Fn(&Requirement) -> String,
    clock: &Clock<'_>,
) -> bool {
    let mut changed = false;
    for entry in entries.iter_mut().filter(|entry| entry.active()) {
        let wanted = requirements.iter().find(|requirement| {
            requirement.integration == entry.integration && requirement.binding == entry.binding
        });
        let current = wanted.is_some_and(|requirement| request(requirement) == entry.request);
        if !current {
            entry.outcome = Outcome::Withdrawn;
            entry.reason = Some(
                if wanted.is_some() {
                    "edited"
                } else {
                    "no_longer_covered"
                }
                .to_owned(),
            );
            changed = true;
        }
    }
    for requirement in requirements {
        let id = request(requirement);
        if entries
            .iter()
            .any(|entry| entry.active() && entry.request == id)
        {
            continue;
        }
        entries.push(Entry {
            integration: requirement.integration,
            binding: requirement.binding,
            name: requirement.name.clone(),
            request: id,
            created_ms: clock.wall_ms,
            asked_ms: None,
            boot: clock.boot.to_owned(),
            deadline_monotonic_ms: 0,
            timeout_ms: requirement.settings.timeout_ms,
            on_failure: requirement.settings.on_failure,
            outcome: Outcome::Pending,
            overdue: false,
            journalled: false,
            decided_ms: None,
            finding: None,
            reason: None,
            overridden: None,
        });
        changed = true;
    }
    changed
}

pub fn ask(
    jobs: &mut [(u64, Vec<Entry>)],
    outstanding: impl Fn(u64, u64) -> Option<usize>,
    clock: &Clock<'_>,
) -> bool {
    let mut counts: BTreeMap<(u64, u64), usize> = BTreeMap::new();
    let mut waiting = Vec::new();
    for (place, (job, entries)) in jobs.iter().enumerate() {
        for (index, entry) in entries.iter().enumerate() {
            if !entry.active() || !entry.unanswered() {
                continue;
            }
            if entry.asked() {
                *counts
                    .entry((entry.integration, entry.binding))
                    .or_default() += 1;
            } else if entry.outcome == Outcome::Pending {
                waiting.push((entry.created_ms, *job, place, index));
            }
        }
    }
    waiting.sort_unstable();
    let mut changed = false;
    for (_, _, place, index) in waiting {
        let entry = &mut jobs[place].1[index];
        let key = (entry.integration, entry.binding);
        let Some(most) = outstanding(key.0, key.1) else {
            continue;
        };
        let count = counts.entry(key).or_default();
        if *count >= most {
            continue;
        }
        *count += 1;
        entry.asked_ms = Some(clock.wall_ms);
        entry.boot = clock.boot.to_owned();
        entry.deadline_monotonic_ms = clock.monotonic_ms + entry.timeout_ms;
        changed = true;
    }
    changed
}

pub enum Expiry {
    Nothing,
    Changed,
    Refuse,
}

pub fn expire(entries: &mut [Entry], clock: &Clock<'_>) -> Expiry {
    let mut result = Expiry::Nothing;
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.outcome == Outcome::Pending && entry.asked())
    {
        if entry.boot != clock.boot {
            entry.boot = clock.boot.to_owned();
            entry.asked_ms = Some(clock.wall_ms);
            entry.deadline_monotonic_ms = clock.monotonic_ms + entry.timeout_ms;
            entry.overdue = false;
            result = Expiry::Changed;
            continue;
        }
        if entry.overdue || clock.monotonic_ms < entry.deadline_monotonic_ms {
            continue;
        }
        let why = with(
            "no answer from guard {name} within {timeout}",
            &[
                ("name", entry.name.clone()),
                (
                    "timeout",
                    crate::units::format_duration_ms(entry.timeout_ms),
                ),
            ],
        );
        match entry.on_failure {
            FailureRule::Hold => {
                entry.overdue = true;
                entry.journalled = false;
                entry.reason = Some(why);
                if matches!(result, Expiry::Nothing) {
                    result = Expiry::Changed;
                }
            }
            FailureRule::AllowDegraded => {
                entry.outcome = Outcome::Degraded;
                entry.journalled = false;
                entry.decided_ms = Some(clock.wall_ms);
                entry.reason = Some(why);
                if matches!(result, Expiry::Nothing) {
                    result = Expiry::Changed;
                }
            }
            FailureRule::Refuse => {
                entry.outcome = Outcome::Unavailable;
                entry.journalled = false;
                entry.decided_ms = Some(clock.wall_ms);
                entry.reason = Some(why);
                result = Expiry::Refuse;
            }
        }
    }
    result
}

pub fn ending(entries: &[Entry]) -> Option<(bool, String)> {
    entries
        .iter()
        .filter(|entry| entry.active() && entry.journalled && entry.overridden.is_none())
        .find_map(|entry| match entry.outcome {
            Outcome::Refused => Some((
                true,
                match &entry.finding {
                    Some(finding) => with(
                        "refused by guard {name}: {summary}",
                        &[
                            ("name", entry.name.clone()),
                            ("summary", finding.summary.clone()),
                        ],
                    ),
                    None => with("refused by guard {name}", &[("name", entry.name.clone())]),
                },
            )),
            Outcome::Unavailable => Some((false, entry.reason.clone().unwrap_or_default())),
            _ => None,
        })
}

pub fn gate(entries: &[Entry]) -> Result<(), String> {
    if let Some(entry) = entries.iter().find(|entry| entry.unjournalled()) {
        return Err(with(
            "waiting for guard {name}: its decision is not yet in the audit journal",
            &[("name", entry.name.clone())],
        ));
    }
    for entry in entries.iter().filter(|entry| entry.active()) {
        match entry.outcome {
            Outcome::Pending if entry.overdue => {
                return Err(with(
                    "guard {name} overdue: {reason} (on failure: hold)",
                    &[
                        ("name", entry.name.clone()),
                        ("reason", entry.reason.clone().unwrap_or_default()),
                    ],
                ));
            }
            Outcome::Pending if entry.asked() => {
                return Err(with(
                    "waiting for guard {name}",
                    &[("name", entry.name.clone())],
                ));
            }
            Outcome::Pending => {
                return Err(with(
                    "waiting for guard {name}, not yet asked: its binding has as many requests outstanding as it allows",
                    &[("name", entry.name.clone())],
                ));
            }
            Outcome::Held if entry.overridden.is_none() => {
                return Err(with(
                    "held by guard {name}",
                    &[("name", entry.name.clone())],
                ));
            }
            Outcome::Refused | Outcome::Unavailable => {
                return Err(with(
                    "refused by guard {name}",
                    &[("name", entry.name.clone())],
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(outstanding: u32) -> GuardSettings {
        GuardSettings {
            timeout_ms: 5000,
            on_failure: FailureRule::Refuse,
            outstanding,
        }
    }

    fn clock(wall_ms: u64, monotonic_ms: u64, boot: &str) -> Clock<'_> {
        Clock {
            wall_ms,
            monotonic_ms,
            boot,
        }
    }

    fn requested(job: u64, outstanding: u32, at: &Clock<'_>) -> (u64, Vec<Entry>) {
        let mut entries = Vec::new();
        let requirement = Requirement {
            integration: 1,
            binding: 1,
            name: "scan/1".to_owned(),
            settings: settings(outstanding),
        };
        reconcile(
            &mut entries,
            std::slice::from_ref(&requirement),
            |_| format!("request-{job}"),
            at,
        );
        (job, entries)
    }

    #[test]
    fn requests_beyond_the_bound_stay_unasked_without_a_deadline() {
        let at = clock(1000, 50, "boot");
        let mut jobs = [requested(1, 1, &at), requested(2, 1, &at)];
        ask(&mut jobs, |_, _| Some(1), &at);
        assert_eq!(jobs[0].1[0].asked_ms, Some(1000));
        assert_eq!(jobs[0].1[0].deadline_monotonic_ms, 5050);
        assert_eq!(jobs[1].1[0].asked_ms, None);
        let later = clock(9000, 8050, "boot");
        assert!(matches!(expire(&mut jobs[1].1, &later), Expiry::Nothing));
        assert!(matches!(expire(&mut jobs[0].1, &later), Expiry::Refuse));
    }

    #[test]
    fn an_answered_request_frees_its_place_for_the_next() {
        let at = clock(1000, 50, "boot");
        let mut jobs = [requested(1, 1, &at), requested(2, 1, &at)];
        ask(&mut jobs, |_, _| Some(1), &at);
        jobs[0].1[0].outcome = Outcome::Held;
        let later = clock(2000, 1050, "boot");
        ask(&mut jobs, |_, _| Some(1), &later);
        assert_eq!(jobs[1].1[0].asked_ms, Some(2000));
        assert_eq!(jobs[1].1[0].deadline_monotonic_ms, 6050);
    }

    #[test]
    fn a_reboot_asks_again_with_a_whole_timeout() {
        let at = clock(1000, 50, "first");
        let mut jobs = [requested(1, 16, &at)];
        ask(&mut jobs, |_, _| Some(16), &at);
        let after = clock(90_000, 10, "second");
        assert!(matches!(expire(&mut jobs[0].1, &after), Expiry::Changed));
        let entry = &jobs[0].1[0];
        assert_eq!(entry.asked_ms, Some(90_000));
        assert_eq!(entry.deadline_monotonic_ms, 5010);
        assert_eq!(entry.deadline_ms(), Some(95_000));
    }

    #[test]
    fn a_decision_counts_only_once_it_is_journalled() {
        let at = clock(1000, 50, "boot");
        let mut jobs = [requested(1, 16, &at)];
        ask(&mut jobs, |_, _| Some(16), &at);
        let entries = &mut jobs[0].1;
        entries[0].outcome = Outcome::Allowed;
        assert!(gate(entries).unwrap_err().contains("audit journal"));
        entries[0].journalled = true;
        assert!(gate(entries).is_ok());
    }

    #[test]
    fn a_refusal_ends_the_attempt_only_when_journalled() {
        let at = clock(1000, 50, "boot");
        let mut jobs = [requested(1, 16, &at)];
        let entries = &mut jobs[0].1;
        entries[0].outcome = Outcome::Unavailable;
        entries[0].reason = Some("silent".to_owned());
        assert!(ending(entries).is_none());
        entries[0].journalled = true;
        assert_eq!(ending(entries), Some((false, "silent".to_owned())));
    }
}
