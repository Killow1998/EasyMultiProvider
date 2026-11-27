use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const MATERIALIZE: &str = "/context/materialize";

#[derive(Serialize)]
pub struct BackendRequest<'a> {
    pub body: &'a Value,
    pub headers: &'a BTreeMap<String, String>,
    pub request_id: Option<&'a str>,
    pub caller_id: &'a str,
    pub thread_id: Option<String>,
    pub route_id: &'a str,
    pub settings: Option<&'a Value>,
}

#[derive(Deserialize, Serialize)]
pub struct MaterializedHistory {
    pub input: Value,
}
