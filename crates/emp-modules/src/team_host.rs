use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const NATIVE_SHARE: &str = "subscription:@native";
pub const STATE_READ: &str = "host.state.read";
pub const STATE_SAVE: &str = "host.state.save";
pub const CREDENTIALS_APPLY: &str = "host.shared_credentials.apply";
pub const CREDENTIALS_EXPORT: &str = "host.shared_credentials.export";
pub const USAGE_PENDING: &str = "host.usage.pending";
pub const USAGE_ACK: &str = "host.usage.ack";
pub const USAGE_READY: &str = "host.usage.ready";

#[derive(Serialize, Deserialize)]
pub struct VersionedProfile {
    pub revision: String,
    pub config_revision: String,
    pub profile: Value,
    pub device: String,
    pub recovery_required: bool,
    pub scope_ref: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveState {
    pub expected_revision: String,
    pub profile: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedCredentialsChange {
    pub expected_config: String,
    pub expected_profile: String,
    pub changes: Vec<SharedCredentialChange>,
    pub profile_update: ProfileUpdate,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileUpdate {
    pub session: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case", deny_unknown_fields)]
pub enum SharedCredentialChange {
    Upsert {
        share_ref: String,
        version: i64,
        #[serde(default)]
        owner: Option<String>,
        payload: SharePayload,
    },
    Revoke {
        share_ref: String,
    },
}

#[derive(Serialize, Deserialize)]
pub struct CommitReceipt {
    pub config_revision: String,
    pub profile_revision: String,
    pub catalog_published: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportRequest {
    pub authorized_operation: String,
    pub selection: ExportSelection,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExportSelection {
    Describe,
    Select { account_ref: Option<String> },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ExportResult {
    Description { details: Value },
    Selected { payload: SharePayload },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingUsage {
    pub scope_ref: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AckUsage {
    pub scope_ref: String,
    pub event_ids: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct PendingBatch {
    pub events: Vec<Value>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SharePayload {
    pub provider: Value,
    pub models: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<SubscriptionSnapshot>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SubscriptionSnapshot {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    pub account_id: String,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

impl SubscriptionSnapshot {
    pub fn auth_document(&self) -> Value {
        serde_json::json!({"auth_mode":"chatgptAuthTokens","tokens":{
            "access_token":self.access_token,"account_id":self.account_id,
            "id_token":self.id_token.as_deref().unwrap_or(&self.access_token),"refresh_token":""
        }})
    }
}

impl SharePayload {
    pub fn valid(&self) -> bool {
        self.subscription.as_ref().is_some_and(|auth| {
            self.provider["auth_mode"] == "codex_subscription"
                && self.provider["id"] == NATIVE_SHARE
                && self.provider["name"] == "Native"
                && self
                    .provider
                    .as_object()
                    .is_some_and(|fields| fields.len() == 3)
                && self.models.is_empty()
                && !auth.access_token.is_empty()
                && auth.access_token.len() <= 32_768
                && auth
                    .access_token
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
                && auth
                    .id_token
                    .as_ref()
                    .is_none_or(|token| token.len() <= 32_768)
                && !auth.account_id.is_empty()
                && auth.account_id.len() <= 128
                && auth.expires_at > 0
                && auth.plan.as_deref().is_none_or(|plan| {
                    matches!(
                        plan,
                        "free" | "go" | "plus" | "pro" | "prolite" | "promax" | "business"
                    )
                })
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct SharedService {
    pub id: String,
    pub version: i64,
    pub payload: SharePayload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}
