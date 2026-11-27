use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const NORMALIZE: &str = "module.settings.normalize";

#[derive(Serialize, Deserialize)]
pub struct NormalizeSettings {
    pub before: Value,
    pub proposed: Value,
}

#[derive(Serialize, Deserialize)]
pub struct NormalizedSettings {
    pub value: Value,
}
