use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const MATERIALIZE: &str = "/context/materialize";

#[derive(Serialize)]
pub struct BackendRequest<'a> {
    #[serde(flatten)]
    pub input: &'a BackendInput,
    pub request_id: Option<&'a str>,
    pub caller_id: &'a str,
    pub thread_id: Option<String>,
    pub route_id: &'a str,
    pub settings: Option<&'a Value>,
}

#[derive(Serialize)]
pub struct BackendInput {
    pub body: Value,
    pub headers: BTreeMap<String, String>,
}

impl BackendInput {
    pub fn capture(body: &Value, incoming: &BTreeMap<String, String>) -> Self {
        let headers = [
            "thread-id",
            "session-id",
            "session_id",
            "x-session-id",
            "x-codex-window-id",
            "x-codex-turn-metadata",
            "x-codex-thread-id",
            "x-codex-parent-thread-id",
            "originator",
            "version",
        ]
        .into_iter()
        .filter_map(|name| Some((name.to_owned(), incoming.get(name)?.clone())))
        .collect();
        Self {
            body: body.clone(),
            headers,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub struct MaterializedHistory {
    pub input: Value,
}
