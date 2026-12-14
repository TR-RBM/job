use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

use crate::store::Store;

const FILE: &str = "mandates.json";

pub const ALL: &str = "all";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mandate {
    pub id: u64,
    pub session: u64,
    pub person: String,
    pub person_uid: u32,
    pub scope: Vec<String>,
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirm: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
    pub created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_ms: Option<u64>,
}

impl Mandate {
    pub fn current(&self, now_ms: u64, session_active: bool) -> bool {
        self.revoked_ms.is_none()
            && self.until_ms.is_none_or(|until| now_ms < until)
            && session_active
    }

    pub fn covers(&self, area: &str, action: &str) -> bool {
        let named =
            |list: &[String], word: &str| list.iter().any(|entry| entry == ALL || entry == word);
        named(&self.scope, area) && named(&self.actions, action)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mandates {
    pub next_id: u64,
    pub mandates: Vec<Mandate>,
}

fn path(store: &Store) -> PathBuf {
    store.root.join(FILE)
}

pub fn load(store: &Store) -> Mandates {
    std::fs::read(path(store))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save(store: &Store, mandates: &Mandates) -> Result<(), String> {
    let path = path(store);
    let next = path.with_extension("json.next");
    let bytes = serde_json::to_vec_pretty(mandates).map_err(|error| error.to_string())?;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&next)
        .and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&next, &path))
        .map_err(|error| format!("{}: {error}", path.display()))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Call {
    Create {
        session: u64,
        scope: Vec<String>,
        actions: Vec<String>,
        confirm: Vec<String>,
        until_ms: Option<u64>,
    },
    List,
    Show {
        id: u64,
    },
    Delete {
        id: u64,
    },
}

impl Call {
    pub fn read_only(&self) -> bool {
        matches!(self, Call::List | Call::Show { .. })
    }

    pub fn audited(&self) -> Option<(&'static str, String)> {
        match self {
            Call::Create { session, .. } => Some(("mandate-create", session.to_string())),
            Call::Delete { id } => Some(("mandate-delete", id.to_string())),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub mandate: Mandate,
    pub current: bool,
}

pub fn words(list: &str) -> Vec<String> {
    list.split(',')
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn rendered(shown: &Shown) -> String {
    let mandate = &shown.mandate;
    let state = match (mandate.revoked_ms, shown.current) {
        (Some(_), _) => "revoked",
        (None, true) => "current",
        (None, false) => "ended",
    };
    let mut line = format!(
        "mandate {}  {state}  session Job {}  by {}  scope {}  actions {}",
        mandate.id,
        mandate.session,
        mandate.person,
        mandate.scope.join(","),
        mandate.actions.join(","),
    );
    if !mandate.confirm.is_empty() {
        line.push_str(&format!("  confirm {}", mandate.confirm.join(",")));
    }
    if let Some(until) = mandate.until_ms {
        let left = until.saturating_sub(crate::shim::now_ms()) / 60_000;
        line.push_str(&format!("  ends in {left} min"));
    }
    line
}

fn ask(call: Call) -> Result<(Vec<Shown>, Option<String>), String> {
    match crate::cli2::ask(crate::cli2::Call::Mandate { call })? {
        crate::cli2::Answer::Mandates { shown, line } => Ok((shown, line)),
        other => Err(format!("unexpected answer {other:?}")),
    }
}

pub fn command(rest: &[String]) -> Result<ExitCode, String> {
    crate::commands::check(&["mandate"], rest)?;
    let verb = rest.first().map(String::as_str).unwrap_or("list");
    let args = rest.get(1..).unwrap_or_default();
    let mut values: Vec<(&str, &str)> = Vec::new();
    let mut operands: Vec<&str> = Vec::new();
    let mut json = false;
    let mut index = 0;
    while let Some(word) = args.get(index) {
        index += 1;
        match word.as_str() {
            "--json" => json = true,
            "--session" | "--scope" | "--actions" | "--until" | "--confirm" => {
                let value = args
                    .get(index)
                    .ok_or_else(|| format!("{word} needs a value"))?;
                values.push((word.as_str(), value.as_str()));
                index += 1;
            }
            other => operands.push(other),
        }
    }
    let value = |name: &str| values.iter().find(|(key, _)| *key == name).map(|(_, v)| *v);
    let id = || -> Result<u64, String> {
        operands
            .first()
            .and_then(|word| word.parse().ok())
            .ok_or_else(|| format!("mandate {verb} needs the number of a mandate"))
    };
    let call = match verb {
        "list" | "ls" => Call::List,
        "show" => Call::Show { id: id()? },
        "delete" | "rm" => Call::Delete { id: id()? },
        "create" => Call::Create {
            session: value("--session")
                .and_then(|text| text.parse().ok())
                .ok_or("mandate create needs --session ID, the session Job of the agent")?,
            scope: words(value("--scope").ok_or("mandate create needs --scope all or AREAS")?),
            actions: value("--actions").map(words).unwrap_or_default(),
            confirm: value("--confirm").map(words).unwrap_or_default(),
            until_ms: value("--until")
                .map(crate::units::parse_duration_ms)
                .transpose()?,
        },
        other => {
            return Err(format!(
                "mandate has no action {other}; it takes list, show, create and delete"
            ));
        }
    };
    let (shown, line) = ask(call)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({"mandates": shown, "line": line}))
                .map_err(|error| error.to_string())?
        );
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(line) = line {
        println!("{line}");
    }
    if shown.is_empty() {
        println!("no mandates");
    }
    for one in &shown {
        println!("{}", rendered(one));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mandate(scope: &[&str], actions: &[&str]) -> Mandate {
        Mandate {
            id: 1,
            session: 7,
            person: "admin".to_owned(),
            person_uid: 1003,
            scope: scope.iter().map(|word| (*word).to_owned()).collect(),
            actions: actions.iter().map(|word| (*word).to_owned()).collect(),
            confirm: Vec::new(),
            until_ms: Some(2_000),
            created_ms: 1_000,
            revoked_ms: None,
        }
    }

    #[test]
    fn a_mandate_covers_its_areas_and_actions_while_it_is_current() {
        let all = mandate(&[ALL], &[ALL]);
        assert!(all.covers("user", "delete"));
        let queues = mandate(&["queue"], &["create", "show"]);
        assert!(queues.covers("queue", "create"));
        assert!(!queues.covers("queue", "delete"));
        assert!(!queues.covers("service", "show"));
        assert!(all.current(1_500, true));
        assert!(!all.current(2_000, true));
        assert!(!all.current(1_500, false));
        let revoked = Mandate {
            revoked_ms: Some(1_200),
            ..all
        };
        assert!(!revoked.current(1_500, true));
        assert_eq!(words("queue, service,,user"), ["queue", "service", "user"]);
    }
}
