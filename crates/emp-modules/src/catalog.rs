use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CatalogSnapshot {
    pub entries: Vec<CatalogEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub source: CatalogSource,
    pub owner: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    Native,
    Account(String),
    Provider(String),
    Aggregate,
    Aero,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogProjection {
    pub hide: Vec<String>,
    #[serde(deserialize_with = "decode_additions")]
    pub add: Vec<CatalogAddition>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogAddition {
    pub id: String,
    pub owner: String,
    #[serde(default)]
    pub model: Option<Map<String, Value>>,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub family_id: Option<String>,
    #[serde(default)]
    pub source_ids: Vec<String>,
    pub backend_route_id: Option<String>,
    pub management: Option<ManagedRoute>,
}

fn decode_additions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<CatalogAddition>, D::Error> {
    let entries = Vec::<CatalogAddition>::deserialize(deserializer)?;
    let valid = entries.iter().all(|entry| {
        let valid_shape = match entry.backend_route_id.as_deref() {
            Some(route) => {
                !route.is_empty()
                    && entry
                        .family_id
                        .as_deref()
                        .is_some_and(|family| !family.is_empty())
                    && !entry.source_ids.is_empty()
            }
            None => {
                entry.model.is_some()
                    && entry.family_id.is_none()
                    && entry.management.is_none()
                    && entry.aliases.is_empty()
                    && entry.source_ids.is_empty()
            }
        };
        valid_shape
            && !entry.id.trim().is_empty()
            && entry.aliases.iter().all(|alias| !alias.trim().is_empty())
    });
    if !valid {
        return Err(serde::de::Error::custom("invalid catalog addition"));
    }
    Ok(entries)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedRoute {
    pub display_name: String,
    pub context_window: u64,
}

#[derive(Serialize, Deserialize)]
pub struct CatalogInput {
    #[serde(flatten)]
    pub snapshot: CatalogSnapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_settings: Option<Value>,
}
