use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "snake_case")]
pub enum Call {
    Create {
        name: String,
        uid: u32,
        credential_sha256: String,
    },
    List,
    Show {
        name: String,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Remove {
        name: String,
    },
    Rotate {
        name: String,
        credential_sha256: String,
    },
    Bind {
        name: String,
        scope: String,
        #[serde(default)]
        read: Vec<String>,
        #[serde(default)]
        act: Vec<String>,
        #[serde(default)]
        preset: Option<String>,
        #[serde(default)]
        guard: bool,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        on_failure: Option<String>,
        #[serde(default)]
        outstanding: Option<u32>,
    },
    Unbind {
        name: String,
        binding: String,
    },
    Override {
        guard: String,
        job: u64,
    },
}

impl Call {
    pub fn read_only(&self) -> bool {
        matches!(self, Call::List | Call::Show { .. })
    }

    pub fn audited(&self) -> Option<(&'static str, String)> {
        match self {
            Call::Create { name, .. } => Some(("integration-create", name.clone())),
            Call::Enable { name } => Some(("integration-enable", name.clone())),
            Call::Disable { name } => Some(("integration-disable", name.clone())),
            Call::Remove { name } => Some(("integration-remove", name.clone())),
            Call::Rotate { name, .. } => Some(("integration-credential", name.clone())),
            Call::Bind { name, scope, .. } => Some(("integration-bind", format!("{name} {scope}"))),
            Call::Unbind { name, binding } => {
                Some(("integration-unbind", format!("{name} {binding}")))
            }
            Call::Override { guard, job } => Some(("guard-override", format!("{job} {guard}"))),
            Call::List | Call::Show { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingView {
    pub id: String,
    pub scope_id: u64,
    pub scope_kind: String,
    pub scope_path: String,
    pub rights: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard: Option<crate::integrations::GuardSettings>,
    pub created_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    pub id: u64,
    pub name: String,
    pub kind: String,
    pub uid: u32,
    pub user: Option<String>,
    pub enabled: bool,
    pub bounded_by_identity: bool,
    pub created_ms: u64,
    pub credential_sha256_prefix: String,
    pub credential_set_ms: u64,
    pub connected: bool,
    pub bindings: Vec<BindingView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Report {
    Listed { integrations: Vec<View> },
    Shown { integration: View },
    Created { integration: View },
    Rotated { integration: View },
    Changed { integration: View, changed: bool },
    Removed { name: String },
    Bound { binding: String, integration: View },
    Unbound { binding: String, integration: View },
    Overridden { job: u64, binding: String },
}
