pub mod aggregate_plan;
pub mod decision_plan;
pub mod gateway_plan;
pub mod handshake;
pub mod legacy_v2;
pub mod manifest;
pub mod peer;
mod strict_json;
pub mod team_hooks;
pub mod team_host;
pub mod workspace;

pub use legacy_v2::{Command, GatewayIdentity, Module, aggregate, decision, gateway, team, worker};

pub fn reply_object(
    value: serde_json::Value,
) -> serde_json::Result<serde_json::Map<String, serde_json::Value>> {
    match value {
        serde_json::Value::Object(fields) => Ok(fields),
        _ => Err(serde::de::Error::custom(
            "module reply must be a JSON object",
        )),
    }
}
