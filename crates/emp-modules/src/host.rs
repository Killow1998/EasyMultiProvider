use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const ACCOUNTS_SNAPSHOT_PATH: &str = "/api/module-callback/accounts";
pub const UPSTREAM_CALL_PATH: &str = "/v1/module-callback/upstream";
pub const DECISION_CONTEXT_HEADERS: [&str; 2] = [
    "TypeSafe-Danger-Zone-Long-Context",
    "TypeSafe-Danger-Zone-Images",
];

#[derive(Serialize, Deserialize)]
pub struct AccountSnapshot {
    pub accounts: Vec<Account>,
}

#[derive(Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub reference: String,
    pub enabled: bool,
    pub auth_mode: String,
    pub execution_backend: Option<String>,
    pub base_url: String,
    pub decision_api: Option<DecisionApi>,
}

#[derive(Serialize, Deserialize)]
pub struct DecisionApi {
    pub protocol: String,
    pub model: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamCall {
    pub account: String,
    pub method: UpstreamMethod,
    pub target: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Value>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum UpstreamMethod {
    Get,
    Post,
}

pub struct UpstreamReply {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}
