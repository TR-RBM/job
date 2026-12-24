//! How long the records and outputs of ended Jobs are kept.

use serde::{Deserialize, Serialize};

mod messages;
use messages::message;

/// A person looks at a Job shortly after it ended, and a day covers "what ran this morning".
const SUCCEEDED_MS: u64 = 24 * 3_600_000;

/// What went wrong is looked at later, also after a weekend.
const OTHERS_MS: u64 = 7 * 24 * 3_600_000;

const MOST: usize = 10_000;

/// The limit on the number spares a Job this long, so that whoever started it can still ask for it.
///
pub const SPARED_MS: u64 = 600_000;

const NEVER: &str = "never";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub succeeded: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub others: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub most: Option<usize>,
}

/// None keeps without a limit.
///
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub succeeded_ms: Option<u64>,
    pub others_ms: Option<u64>,
    pub most: Option<usize>,
}

fn time(name: &str, text: Option<&str>, default: u64) -> Result<Option<u64>, String> {
    match text {
        None => Ok(Some(default)),
        Some(NEVER) => Ok(None),
        Some(text) => crate::units::parse_duration_ms(text)
            .map(Some)
            .map_err(|error| {
                message(
                    "[retention] {name} must be a duration such as 24h, or never: {error}",
                    &[("name", name.to_owned()), ("error", error)],
                )
            }),
    }
}

impl Settings {
    pub fn unset(&self) -> bool {
        *self == Self::default()
    }

    pub fn limits(&self) -> Result<Limits, String> {
        Ok(Limits {
            succeeded_ms: time("succeeded", self.succeeded.as_deref(), SUCCEEDED_MS)?,
            others_ms: time("others", self.others.as_deref(), OTHERS_MS)?,
            most: Some(self.most.unwrap_or(MOST)).filter(|most| *most > 0),
        })
    }
}

/// An ended Job as far as its age matters.
///
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aging {
    pub id: u64,
    pub attempt: u64,
    pub ended_ms: u64,
    pub succeeded: bool,
}

/// The Jobs whose time is over, the longest ended first. The number counts only Jobs that have a time
/// at all.
///
pub fn over(mut ended: Vec<Aging>, limits: Limits, now: u64) -> Vec<Aging> {
    let kept_ms = |job: &Aging| match job.succeeded {
        true => limits.succeeded_ms,
        false => limits.others_ms,
    };
    ended.retain(|job| kept_ms(job).is_some());
    ended.sort_unstable_by_key(|job| (job.ended_ms, job.id));
    let too_many = limits
        .most
        .map_or(0, |most| ended.len().saturating_sub(most));
    let mut place = 0;
    ended.retain(|job| {
        place += 1;
        let age = now.saturating_sub(job.ended_ms);
        kept_ms(job).is_some_and(|kept| age >= kept) || place <= too_many && age >= SPARED_MS
    });
    ended
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 100 * OTHERS_MS;

    fn ended(id: u64, succeeded: bool, age_ms: u64) -> Aging {
        Aging {
            id,
            attempt: 1,
            ended_ms: NOW - age_ms,
            succeeded,
        }
    }

    fn limits(text: &str) -> Limits {
        toml::from_str::<Settings>(text).unwrap().limits().unwrap()
    }

    fn ids(jobs: Vec<Aging>, text: &str) -> Vec<u64> {
        let over = over(jobs, limits(text), NOW);
        over.into_iter().map(|job| job.id).collect()
    }

    #[test]
    fn a_success_goes_after_a_day_and_everything_else_after_a_week() {
        let jobs = vec![
            ended(1, true, SUCCEEDED_MS),
            ended(2, true, SUCCEEDED_MS - 1),
            ended(3, false, OTHERS_MS),
            ended(4, false, OTHERS_MS - 1),
            ended(5, false, SUCCEEDED_MS),
            ended(6, false, OTHERS_MS + 1),
        ];
        assert_eq!(ids(jobs, ""), [6, 3, 1]);
    }

    #[test]
    fn beyond_the_number_the_oldest_go_unless_they_just_ended() {
        let jobs = |age| (1..=5).map(move |id| ended(id, false, age - id)).collect();
        assert_eq!(ids(jobs(SPARED_MS + 5), "most = 2"), [1, 2, 3]);
        assert!(ids(jobs(SPARED_MS), "most = 2").is_empty());
    }

    #[test]
    fn never_keeps_beyond_the_number_and_does_not_count_for_it() {
        let jobs = vec![
            ended(1, false, 3 * SPARED_MS),
            ended(2, true, 2 * SPARED_MS),
            ended(3, true, SPARED_MS),
        ];
        assert_eq!(ids(jobs, "others = 'never'\nmost = 1"), [2]);
    }

    #[test]
    fn without_a_number_only_the_time_counts() {
        let jobs = vec![ended(1, true, SUCCEEDED_MS - 1), ended(2, false, 0)];
        assert!(ids(jobs, "most = 0").is_empty());
    }

    #[test]
    fn a_job_that_ends_in_the_future_has_no_age() {
        let mut job = ended(1, true, 0);
        job.ended_ms = NOW + 5;
        assert!(ids(vec![job], "").is_empty());
    }

    #[test]
    fn what_is_no_duration_is_refused() {
        for text in ["succeeded = 'soon'", "others = '1w'"] {
            assert!(toml::from_str::<Settings>(text).unwrap().limits().is_err());
        }
        assert!(toml::from_str::<Settings>("sometimes = 1").is_err());
    }
}
