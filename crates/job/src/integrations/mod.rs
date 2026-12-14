pub mod accounts;
pub mod actions;
pub mod call;
pub mod cli;
pub mod guard;
pub(crate) mod messages;

pub use messages::message;

use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;

pub const SCHEMA: u32 = 1;
pub const FILE: &str = "integrations.json";
const MOST_INTEGRATIONS: usize = 256;
const MOST_BINDINGS: usize = 64;
const CREDENTIAL_BYTES: usize = 32;
pub const TIMEOUT_MIN_MS: u64 = 1_000;
pub const TIMEOUT_MAX_MS: u64 = 3_600_000;
pub const OUTSTANDING_DEFAULT: u32 = 16;
pub const OUTSTANDING_MAX: u32 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureRule {
    Hold,
    AllowDegraded,
    Refuse,
}

impl FailureRule {
    pub fn name(self) -> &'static str {
        match self {
            FailureRule::Hold => "hold",
            FailureRule::AllowDegraded => "allow-degraded",
            FailureRule::Refuse => "refuse",
        }
    }

    pub fn parse(word: &str) -> Result<Self, String> {
        match word {
            "hold" => Ok(FailureRule::Hold),
            "allow-degraded" => Ok(FailureRule::AllowDegraded),
            "refuse" => Ok(FailureRule::Refuse),
            other => Err(messages::with(
                "the failure rule is hold, allow-degraded or refuse, not `{rule}`",
                &[("rule", other.to_owned())],
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardSettings {
    pub timeout_ms: u64,
    pub on_failure: FailureRule,
    pub outstanding: u32,
}

pub fn guard_settings(
    rights: &[Right],
    timeout_ms: Option<u64>,
    on_failure: Option<&str>,
    outstanding: Option<u32>,
) -> Result<Option<GuardSettings>, String> {
    if !rights.contains(&Right::GuardPreStart) {
        if timeout_ms.is_some() || on_failure.is_some() || outstanding.is_some() {
            return Err(message(
                "--timeout, --on-failure and --outstanding belong to a binding with the right guard:pre-start",
            ));
        }
        return Ok(None);
    }
    let (Some(timeout_ms), Some(on_failure)) = (timeout_ms, on_failure) else {
        return Err(message(
            "a guard binding names its timeout and its failure rule: --timeout DURATION --on-failure hold|allow-degraded|refuse; there is no default",
        ));
    };
    if !(TIMEOUT_MIN_MS..=TIMEOUT_MAX_MS).contains(&timeout_ms) {
        return Err(message(
            "the timeout of a guard lies between 1 second and 1 hour",
        ));
    }
    let outstanding = outstanding.unwrap_or(OUTSTANDING_DEFAULT);
    if !(1..=OUTSTANDING_MAX).contains(&outstanding) {
        return Err(message("--outstanding lies between 1 and 256"));
    }
    Ok(Some(GuardSettings {
        timeout_ms,
        on_failure: FailureRule::parse(on_failure)?,
        outstanding,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Right {
    ReadLifecycle,
    ReadSpec,
    ReadMetrics,
    ReadOutput,
    ReadEnvironment,
    ReadProcesses,
    ReadFiles,
    GuardPreStart,
    ActHold,
    ActCancel,
    ActSuspend,
    ActNetworkOff,
    ActBlockOutput,
    ActMoveFile,
    ActReport,
}

const RIGHTS: &[(Right, &str)] = &[
    (Right::ReadLifecycle, "read:lifecycle"),
    (Right::ReadSpec, "read:spec"),
    (Right::ReadMetrics, "read:metrics"),
    (Right::ReadOutput, "read:output"),
    (Right::ReadEnvironment, "read:environment"),
    (Right::ReadProcesses, "read:processes"),
    (Right::ReadFiles, "read:files"),
    (Right::GuardPreStart, "guard:pre-start"),
    (Right::ActHold, "act:hold"),
    (Right::ActCancel, "act:cancel"),
    (Right::ActSuspend, "act:suspend"),
    (Right::ActNetworkOff, "act:network-off"),
    (Right::ActBlockOutput, "act:block-output"),
    (Right::ActMoveFile, "act:move-file"),
    (Right::ActReport, "act:report"),
];

impl Right {
    pub fn name(self) -> &'static str {
        RIGHTS
            .iter()
            .find(|(right, _)| *right == self)
            .map_or("", |(_, name)| name)
    }

    pub fn parse(name: &str) -> Result<Self, String> {
        RIGHTS
            .iter()
            .find(|(_, known)| *known == name)
            .map(|(right, _)| *right)
            .ok_or_else(|| {
                messages::with("there is no right `{right}`", &[("right", name.to_owned())])
            })
    }

    pub fn available(self) -> bool {
        matches!(
            self,
            Right::ReadLifecycle
                | Right::ReadSpec
                | Right::ReadMetrics
                | Right::ReadProcesses
                | Right::ReadEnvironment
                | Right::ReadFiles
                | Right::GuardPreStart
                | Right::ActHold
                | Right::ActCancel
                | Right::ActSuspend
                | Right::ActReport
        )
    }
}

impl Serialize for Right {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl<'de> Deserialize<'de> for Right {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Right::parse(&name).map_err(serde::de::Error::custom)
    }
}

pub fn expand(
    read: &[String],
    act: &[String],
    preset: Option<&str>,
    guard: bool,
) -> Result<Vec<Right>, String> {
    let mut rights = BTreeSet::new();
    if guard {
        rights.insert(Right::GuardPreStart);
    }
    match preset {
        None => {}
        Some("observer") => {
            rights.insert(Right::ReadLifecycle);
            rights.insert(Right::ReadMetrics);
        }
        Some("guard") => {
            rights.extend([
                Right::ReadLifecycle,
                Right::ReadSpec,
                Right::GuardPreStart,
                Right::ActReport,
            ]);
        }
        Some("controller") => {
            rights.insert(Right::ReadLifecycle);
            rights.insert(Right::ReadMetrics);
        }
        Some(other) => {
            return Err(messages::with(
                "there is no preset `{preset}`; the presets are observer, guard and controller",
                &[("preset", other.to_owned())],
            ));
        }
    }
    for word in read {
        rights.insert(Right::parse(&format!("read:{word}"))?);
    }
    for word in act {
        rights.insert(Right::parse(&format!("act:{word}"))?);
    }
    if rights.is_empty() {
        return Err(message(
            "a binding needs at least one right: --read, --act or --preset",
        ));
    }
    if let Some(missing) = rights.iter().find(|right| !right.available()) {
        return Err(messages::with(
            "the right `{right}` is not available in this version of job",
            &[("right", missing.name().to_owned())],
        ));
    }
    Ok(rights.into_iter().collect())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Kind {
    External { uid: u32, credential_sha256: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub number: u64,
    pub scope: u64,
    pub rights: Vec<Right>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard: Option<GuardSettings>,
    pub created_uid: u32,
    pub created_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Integration {
    pub id: u64,
    pub name: String,
    #[serde(flatten)]
    pub kind: Kind,
    pub enabled: bool,
    pub created_uid: u32,
    pub created_ms: u64,
    pub credential_set_ms: u64,
    pub next_binding: u64,
    pub bindings: BTreeMap<u64, Binding>,
}

impl Integration {
    pub fn binding_name(&self, number: u64) -> String {
        format!("{}/{number}", self.name)
    }

    pub fn uid(&self) -> u32 {
        match &self.kind {
            Kind::External { uid, .. } => *uid,
        }
    }

    pub fn admits(&self, credential: &str) -> bool {
        match &self.kind {
            Kind::External {
                credential_sha256, ..
            } => {
                equal_in_constant_time(credential_sha256.as_bytes(), digest(credential).as_bytes())
            }
        }
    }

    pub fn credential_prefix(&self) -> &str {
        match &self.kind {
            Kind::External {
                credential_sha256, ..
            } => credential_sha256.get(..8).unwrap_or(""),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    pub schema_version: u32,
    pub next_id: u64,
    pub integrations: BTreeMap<u64, Integration>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA,
            next_id: 1,
            integrations: BTreeMap::new(),
        }
    }
}

impl Registry {
    pub fn load(store: &Store) -> io::Result<Self> {
        let path = store.root.join(FILE);
        let registry: Self = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        registry.validate().map_err(io::Error::other)?;
        Ok(registry)
    }

    pub fn save(&self, store: &Store) -> io::Result<()> {
        self.validate().map_err(io::Error::other)?;
        crate::store::write_json(&store.root.join(FILE), self)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != SCHEMA {
            return Err(message(
                "the integration registry has a schema this job does not know",
            ));
        }
        let mut names = BTreeSet::new();
        for (id, integration) in &self.integrations {
            if *id != integration.id || *id >= self.next_id || !names.insert(&integration.name) {
                return Err(message("the integration registry is damaged"));
            }
            check_name(&integration.name)?;
            for (number, binding) in &integration.bindings {
                if *number != binding.number
                    || *number >= integration.next_binding
                    || binding.rights.is_empty()
                {
                    return Err(message("the integration registry is damaged"));
                }
            }
        }
        Ok(())
    }

    pub fn find(&self, name: &str) -> Result<&Integration, String> {
        self.integrations
            .values()
            .find(|integration| integration.name == name)
            .ok_or_else(|| {
                messages::with(
                    "there is no integration `{name}`",
                    &[("name", name.to_owned())],
                )
            })
    }

    fn find_mut(&mut self, name: &str) -> Result<&mut Integration, String> {
        let id = self.find(name)?.id;
        self.integrations
            .get_mut(&id)
            .ok_or_else(|| message("the integration registry is damaged"))
    }

    pub fn has_external(&self) -> bool {
        self.integrations
            .values()
            .any(|integration| matches!(integration.kind, Kind::External { .. }))
    }

    pub fn create_external(
        &mut self,
        name: &str,
        uid: u32,
        credential_sha256: &str,
        actor: u32,
        now_ms: u64,
    ) -> Result<u64, String> {
        check_name(name)?;
        check_digest(credential_sha256)?;
        if self.find(name).is_ok() {
            return Err(messages::with(
                "an integration named `{name}` exists already",
                &[("name", name.to_owned())],
            ));
        }
        if self.integrations.len() >= MOST_INTEGRATIONS {
            return Err(message("the integration registry is full"));
        }
        let id = self.next_id;
        self.next_id += 1;
        self.integrations.insert(
            id,
            Integration {
                id,
                name: name.to_owned(),
                kind: Kind::External {
                    uid,
                    credential_sha256: credential_sha256.to_owned(),
                },
                enabled: true,
                created_uid: actor,
                created_ms: now_ms,
                credential_set_ms: now_ms,
                next_binding: 1,
                bindings: BTreeMap::new(),
            },
        );
        Ok(id)
    }

    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> Result<bool, String> {
        let integration = self.find_mut(name)?;
        let changed = integration.enabled != enabled;
        integration.enabled = enabled;
        Ok(changed)
    }

    pub fn rotate(&mut self, name: &str, digest: &str, now_ms: u64) -> Result<(), String> {
        check_digest(digest)?;
        let integration = self.find_mut(name)?;
        match &mut integration.kind {
            Kind::External {
                credential_sha256, ..
            } => *credential_sha256 = digest.to_owned(),
        }
        integration.credential_set_ms = now_ms;
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Result<u64, String> {
        let integration = self.find(name)?;
        if !integration.bindings.is_empty() {
            return Err(messages::with(
                "the integration `{name}` still has bindings; unbind them first",
                &[("name", name.to_owned())],
            ));
        }
        let id = integration.id;
        self.integrations.remove(&id);
        Ok(id)
    }

    pub fn bind(
        &mut self,
        name: &str,
        scope: u64,
        rights: Vec<Right>,
        guard: Option<GuardSettings>,
        actor: u32,
        now_ms: u64,
    ) -> Result<String, String> {
        let integration = self.find_mut(name)?;
        if integration.bindings.len() >= MOST_BINDINGS {
            return Err(messages::with(
                "the integration `{name}` has the most bindings it may have",
                &[("name", name.to_owned())],
            ));
        }
        let number = integration.next_binding;
        integration.next_binding += 1;
        integration.bindings.insert(
            number,
            Binding {
                number,
                scope,
                rights,
                guard,
                created_uid: actor,
                created_ms: now_ms,
            },
        );
        Ok(integration.binding_name(number))
    }

    pub fn unbind(&mut self, name: &str, binding: &str) -> Result<String, String> {
        let integration = self.find_mut(name)?;
        let number = binding
            .strip_prefix(&format!("{name}/"))
            .unwrap_or(binding)
            .parse::<u64>()
            .ok()
            .filter(|number| integration.bindings.contains_key(number))
            .ok_or_else(|| {
                messages::with(
                    "the integration `{name}` has no binding `{binding}`",
                    &[("name", name.to_owned()), ("binding", binding.to_owned())],
                )
            })?;
        integration.bindings.remove(&number);
        Ok(integration.binding_name(number))
    }

    pub fn scopes(&self) -> BTreeSet<u64> {
        self.integrations
            .values()
            .flat_map(|integration| integration.bindings.values().map(|binding| binding.scope))
            .collect()
    }
}

pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 64
        || !name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        Err(messages::with(
            "`{name}` is not an integration name: a lowercase letter, then lowercase letters, digits and hyphens, at most 64",
            &[("name", name.to_owned())],
        ))
    } else {
        Ok(())
    }
}

fn check_digest(digest: &str) -> Result<(), String> {
    if digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(message(
            "a credential digest is 64 lowercase hexadecimal digits",
        ))
    }
}

pub fn fresh_credential() -> io::Result<String> {
    let mut bytes = [0u8; CREDENTIAL_BYTES];
    let mut filled = 0;
    while filled < bytes.len() {
        let rest = &mut bytes[filled..];
        let n = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        if n < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        filled += n as usize;
    }
    Ok(hex(&bytes))
}

pub fn digest(credential: &str) -> String {
    use sha2::{Digest, Sha256};
    hex(&Sha256::digest(credential.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn equal_in_constant_time(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
