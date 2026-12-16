pub use crate::manifest::catalog::{
    CatalogAddition, CatalogEntry, CatalogProjection, CatalogSnapshot, CatalogSource,
};
pub use emp_domain::RouteSource;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Serialize, Deserialize)]
pub struct HookInput<T> {
    pub operation_id: Option<String>,
    pub caller_id: Option<String>,
    pub host_lease: Option<String>,
    pub input: T,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AccountsSnapshot {
    pub accounts: BTreeMap<String, AccountFacts>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AccountFacts {
    pub shared: bool,
    pub enabled: bool,
    pub invalid: bool,
    pub identity: Option<String>,
    pub expires_at: Option<i64>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountProjection {
    pub credentials: BTreeMap<String, String>,
    pub permissions: BTreeMap<String, AccountPermissions>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountPermissions {
    pub available: bool,
    pub reset_allowed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessOperation {
    Responses,
    Compact,
    Websocket,
    Images,
    Search,
    Realtime,
    Candidate,
    Refresh,
    Reset,
    Migration,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CredentialSource {
    pub id: String,
    pub shared: bool,
    pub projected: bool,
    pub identity: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AccessFacts {
    pub caller: Option<String>,
    pub operation: AccessOperation,
    pub route_source: RouteSource,
    pub selected_account: String,
    pub credential_source: CredentialSource,
    pub model: String,
    pub forwarded_tier: Option<String>,
    pub english: bool,
}

impl AccessFacts {
    pub fn is_model_use(&self) -> bool {
        use AccessOperation::*;
        matches!(
            self.operation,
            Responses | Compact | Websocket | Images | Search | Realtime
        ) && (matches!(
            self.route_source,
            RouteSource::ImplicitNative | RouteSource::SubscriptionAccount
        ) || self.credential_source.shared)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
pub enum AccessDecision {
    Allow {
        usage_attachment: Option<UsageAttachment>,
    },
    Deny {
        error: PublicError,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageAttachment {
    pub scope: String,
    pub share: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

#[derive(Serialize, Deserialize)]
pub struct CallFinished {
    pub operation_id: Option<String>,
    pub outcome: CallOutcome,
    pub recorded: bool,
}

#[derive(Serialize, Deserialize)]
pub struct CallOutcome {
    pub state: String,
    pub route: String,
    pub provider_id: String,
    pub upstream_model: String,
    pub status: Option<u16>,
}
