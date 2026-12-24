use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::message;

pub const IDLE: Duration = Duration::from_secs(30);

pub const DRAIN: Duration = Duration::from_secs(2);

pub const START_LOCK_WAIT: Duration = Duration::from_secs(15);

pub const READY_WAIT: Duration = Duration::from_secs(60);

pub const IN_JOB_WAIT: Duration = Duration::from_secs(15);

pub const RETURN_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Choice {
    OnDemand,
    User,
    System,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<Choice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<String>,
}

impl Settings {
    pub fn unset(&self) -> bool {
        self.level.is_none() && self.idle.is_none()
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(text) = &self.idle {
            crate::units::parse_duration_ms(text).map_err(|error| {
                message(
                    "[service] idle must be a duration such as 30s: {error}",
                    &[("error", error)],
                )
            })?;
        }
        Ok(())
    }

    pub fn idle(&self) -> Duration {
        self.idle
            .as_deref()
            .and_then(|text| crate::units::parse_duration_ms(text).ok())
            .map_or(IDLE, Duration::from_millis)
    }

    pub fn on_demand(&self) -> bool {
        self.level == Some(Choice::OnDemand)
    }

    pub fn starts_on_demand(&self, source: Option<&std::path::Path>) -> bool {
        match self.level {
            Some(Choice::OnDemand) => true,
            None => source.is_none(),
            Some(_) => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    OnDemand,
    User,
    System,
    #[default]
    Direct,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::OnDemand => "on-demand",
            Level::User => "user",
            Level::System => "system",
            Level::Direct => "direct",
        }
    }

    pub fn ends_when_idle(self) -> bool {
        self == Level::OnDemand
    }

    pub fn describe(self) -> String {
        match self {
            Level::OnDemand => message("level 1 (on demand)", &[]),
            Level::User => message("level 2 (user service)", &[]),
            Level::System => message("level 3 (system service)", &[]),
            Level::Direct => message("started directly, without --level", &[]),
        }
    }

    pub fn summary(self) -> String {
        match self {
            Level::OnDemand => message("level 1, ends when idle and unsubscribed", &[]),
            other => other.describe(),
        }
    }

    pub fn refused(self) -> Vec<String> {
        if self != Level::OnDemand {
            return Vec::new();
        }
        REFUSED
            .iter()
            .map(|feature| message(feature, &[]))
            .collect()
    }
}

pub const REFUSED: [&str; 4] = [
    "time schedules",
    "integrations",
    "the metrics listener",
    "a shared socket",
];

pub fn metrics_refusal() -> String {
    message(
        "[metrics] listen needs a service that keeps running; at level 1 a scraper would find no endpoint between Jobs and could not tell that from an outage. Remove listen, or run the service at level 2 or 3.",
        &[],
    )
}

pub fn socket_group_refusal() -> String {
    message(
        "a shared socket needs a service that runs under one account for everyone; at level 1 the service runs as whoever started it. Run a system service (level 3).",
        &[],
    )
}

pub fn refusals(config: &crate::config::Config) -> Vec<String> {
    let mut found = Vec::new();
    if config.metrics.listen.is_some() {
        found.push(metrics_refusal());
    }
    if config.socket.group.is_some() {
        found.push(socket_group_refusal());
    }
    found
}
