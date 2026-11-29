use crate::manifest::{HostApi, ModuleManifest};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, json};
use std::{collections::BTreeMap, num::NonZeroU16, path::PathBuf};

pub const INITIALIZE: &str = "module.initialize";
pub const ACTIVATE_STATE: &str = "module.activate_state";
pub const AERO_ID: &str = "aero";
pub const AERO_DRAIN: &str = "aero.drain";
pub const AERO_ACTIVATE: &str = "aero.activate";
pub const ROUTE_ID_HEADER: &str = "x-emp-route-id";
pub const OPERATION_HEADER: &str = "x-emp-operation";
pub const LIFECYCLE: &str = "lifecycle";
pub const TEAM_OPERATIONS: &str = "team_operations";
pub const TEAM_NOTICE: &str = "team_notice";
pub const DIAGNOSTICS: &str = "diagnostics";
pub const STATE_CHECK: &str = "state_check";

fn required_capabilities(id: &str) -> &'static [(&'static str, u16)] {
    match id {
        "team" => &[(LIFECYCLE, 1), (TEAM_OPERATIONS, 2), (TEAM_NOTICE, 1)],
        "gateway" | "decision" | "aggregate" | AERO_ID => &[(LIFECYCLE, 1)],
        _ => &[],
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Initialize {
    pub host_api: HostApi,
    pub state_dir: PathBuf,
    pub callback_port: Option<NonZeroU16>,
    pub module_bearer: String,
    pub core_bearer: String,
}

#[derive(Serialize)]
pub struct Initialized {
    pub manifest: ModuleManifest,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_port: Option<NonZeroU16>,
}

pub struct RuntimeCapabilities {
    pub diagnostics: bool,
    pub state_check: bool,
}

impl Initialized {
    #[must_use]
    pub fn with_capabilities(self, capabilities: &[(&str, u16)]) -> Value {
        let mut initialized = json!(self);
        initialized["manifest"]["capabilities"] =
            json!(capabilities.iter().copied().collect::<BTreeMap<_, _>>());
        initialized
    }

    pub fn from_runtime_probe(
        value: Value,
    ) -> Result<(Self, RuntimeCapabilities), serde_json::Error> {
        Self::decode(value, true)
    }

    fn decode<'de, D: Deserializer<'de>>(
        deserializer: D,
        runtime_probe: bool,
    ) -> Result<(Self, RuntimeCapabilities), D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            manifest: Value,
            data_port: Option<NonZeroU16>,
        }

        let fields = crate::reply_object(crate::strict_json::deserialize(deserializer)?)
            .map_err(de::Error::custom)?;
        let Fields {
            mut manifest,
            data_port,
        } = Fields::deserialize(Value::Object(fields)).map_err(de::Error::custom)?;
        let capabilities: BTreeMap<String, u16> = manifest
            .as_object_mut()
            .and_then(|manifest| manifest.remove("capabilities"))
            .map(serde_json::from_value)
            .transpose()
            .map_err(de::Error::custom)?
            .unwrap_or_default();
        let manifest = ModuleManifest::from_value(manifest).map_err(de::Error::custom)?;
        let required = if runtime_probe || manifest.id == "team" {
            required_capabilities(&manifest.id)
        } else {
            &[]
        };
        for &(name, version) in required {
            if capabilities.get(name) != Some(&version) {
                return Err(de::Error::custom(format!(
                    "module {} requires {name}={version}",
                    manifest.id
                )));
            }
        }
        Ok((
            Self {
                manifest,
                data_port,
            },
            RuntimeCapabilities {
                diagnostics: capabilities.get(DIAGNOSTICS) == Some(&1),
                state_check: capabilities.get(STATE_CHECK) == Some(&1),
            },
        ))
    }
}

impl<'de> Deserialize<'de> for Initialized {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::decode(deserializer, false).map(|(initialized, _)| initialized)
    }
}
