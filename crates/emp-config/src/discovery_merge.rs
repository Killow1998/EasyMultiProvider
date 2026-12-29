use crate::{
    ConfigError,
    config::normalize_configuration_with_registry,
    official_registry::{self, RegistrySource},
};
use emp_domain::{
    input_modalities_metadata_source, json_truthy, normalize_input_modalities,
    normalize_output_modalities, normalize_supported_protocols, output_modalities_metadata_source,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

const SCALAR_FIELDS: [&str; 7] = [
    "supports_reasoning",
    "supports_reasoning_summaries",
    "reasoning_control",
    "context_window",
    "max_input_tokens",
    "output_limit",
    "supports_image_detail_original",
];
const LIST_FIELDS: [&str; 4] = [
    "reasoning_levels",
    "input_modalities",
    "output_modalities",
    "supported_protocols",
];
const CODEX_POOL_FIELDS: [&str; 2] = ["codex_max_context_window", "codex_priority"];
const NESTED_FIELDS: [&str; 6] = [
    "streaming",
    "structured_tools",
    "parallel_tools",
    "structured_output",
    "web_search",
    "websocket",
];
const SOURCES: [(&str, f64); 8] = [
    ("unknown", 0.0),
    ("inherited", 0.6),
    ("inferred", 0.35),
    ("catalog", 0.7),
    ("official", 0.95),
    ("advertised", 0.75),
    ("observed", 1.0),
    ("manual", 1.0),
];

#[derive(Debug)]
pub struct DiscoveryMerge {
    pub config: Value,
    pub available: usize,
    pub added: usize,
    pub hidden: usize,
}

pub fn merge_selected_models(
    config: &Value,
    provider_id: &str,
    discovered: &[Value],
    selected: &Value,
    observed_at: &str,
) -> Result<DiscoveryMerge, ConfigError> {
    merge_model_selection(
        config,
        provider_id,
        discovered,
        Some(&SelectedModels::parse(selected)?),
        observed_at,
        official_registry::snapshot,
    )
}

pub struct SelectedModels(BTreeSet<String>);

impl SelectedModels {
    pub fn parse(selected: &Value) -> Result<Self, ConfigError> {
        selected
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .map(Self)
            .ok_or_else(|| ConfigError::new("selected models must be a list of model IDs"))
    }
}

pub fn merge_model_selection(
    config: &Value,
    provider_id: &str,
    discovered: &[Value],
    selected: Option<&SelectedModels>,
    observed_at: &str,
    registry: RegistrySource,
) -> Result<DiscoveryMerge, ConfigError> {
    let Some(SelectedModels(selected)) = selected else {
        return refresh_configured_models(config, provider_id, discovered, observed_at, registry);
    };
    let available = discovered
        .iter()
        .filter_map(|item| item.get("upstream_id").and_then(Value::as_str))
        .collect::<BTreeSet<_>>();
    if !selected.iter().all(|id| available.contains(id.as_str())) {
        return Err(ConfigError::new(
            "selected model is not in the discovered list",
        ));
    }
    let mut models = config
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut hidden = 0;
    for model in &mut models {
        let upstream = model
            .get("upstream_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if model.get("provider").and_then(Value::as_str) == Some(provider_id)
            && available.contains(upstream)
            && !selected.contains(upstream)
            && model.get("enabled").is_none_or(json_truthy)
        {
            model["enabled"] = false.into();
            hidden += 1;
        }
    }
    let mut added = 0;
    for item in discovered {
        let upstream = item
            .get("upstream_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !selected.contains(upstream) {
            continue;
        }
        let model_id = format!("{provider_id}/{upstream}");
        if let Some(existing) = models
            .iter_mut()
            .rev()
            .find(|model| model.get("id").and_then(Value::as_str) == Some(&model_id))
        {
            merge_existing(existing, item, observed_at);
        } else if !upstream.is_empty() {
            models.push(build_new_model(item, provider_id, observed_at));
            added += 1;
        }
    }
    let mut updated = config.clone();
    updated["models"] = Value::Array(models);
    Ok(DiscoveryMerge {
        config: normalize_configuration_with_registry(Some(&updated), registry)?,
        available: discovered.len(),
        added,
        hidden,
    })
}

fn refresh_configured_models(
    config: &Value,
    provider: &str,
    discovered: &[Value],
    observed_at: &str,
    registry: RegistrySource,
) -> Result<DiscoveryMerge, ConfigError> {
    let by_id: BTreeMap<_, _> = discovered
        .iter()
        .filter_map(|item| item["upstream_id"].as_str().map(|id| (id, item)))
        .collect();
    let mut updated = config.clone();
    for model in updated["models"].as_array_mut().expect("normalized models") {
        if model["provider"] == provider
            && let Some(item) = model["upstream_id"].as_str().and_then(|id| by_id.get(id))
        {
            merge_existing(model, item, observed_at);
        }
    }
    Ok(DiscoveryMerge {
        config: normalize_configuration_with_registry(Some(&updated), registry)?,
        available: discovered.len(),
        added: 0,
        hidden: 0,
    })
}

fn merge_existing(existing: &mut Value, item: &Value, observed_at: &str) {
    let model = existing.as_object_mut().expect("configured model");
    for field in CODEX_POOL_FIELDS {
        if let Some(value) = item.get(field) {
            model.insert(field.into(), value.clone());
        } else {
            model.remove(field);
        }
    }
    if existing["image_input"]["source"] != "observed"
        && let Some(image_input) = advertised_image_input(item)
    {
        existing["image_input"] = image_input;
    }
    for field in SCALAR_FIELDS.into_iter().chain(LIST_FIELDS) {
        let Some(value) = meaningful_field(item, field) else {
            continue;
        };
        let incoming = incoming_source(item, field);
        if source_rank(incoming) < source_rank(field_source(existing, field)) {
            continue;
        }
        existing[field] = match field {
            "input_modalities" => json!(normalize_input_modalities(Some(value))),
            "output_modalities" => json!(normalize_output_modalities(Some(value))),
            "supported_protocols" => json!(normalize_supported_protocols(Some(value))),
            _ => value.clone(),
        };
        set_source(
            existing,
            field,
            discovery_provenance(item, field, incoming, observed_at),
        );
    }
    for field in NESTED_FIELDS {
        let Some(value) = item
            .get("capabilities")
            .and_then(|caps| caps.get(field))
            .filter(|value| value.is_boolean())
        else {
            continue;
        };
        let incoming = if has_source(item, field) {
            field_source(item, field)
        } else {
            "advertised"
        };
        if source_rank(incoming) < source_rank(field_source(existing, field)) {
            continue;
        }
        if !existing.get("capabilities").is_some_and(Value::is_object) {
            existing["capabilities"] = json!({});
        }
        existing["capabilities"][field] = value.clone();
        set_source(
            existing,
            field,
            discovery_provenance(item, field, incoming, observed_at),
        );
    }
    if let Some(efforts) = item.get("catalog_efforts") {
        existing["catalog_efforts"] = efforts.clone();
    }
    for field in ["created_at", "family_id"] {
        if let Some(value) = item.get(field).filter(|value| json_truthy(value))
            && !existing.get(field).is_some_and(json_truthy)
        {
            existing[field] = value.clone();
        }
    }
}

pub fn build_new_model(item: &Value, provider: &str, observed_at: &str) -> Value {
    let upstream = item
        .get("upstream_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut capabilities = Map::new();
    let mut sources = Map::new();
    for field in NESTED_FIELDS {
        if let Some(value) = item
            .get("capabilities")
            .and_then(|caps| caps.get(field))
            .filter(|value| value.is_boolean())
        {
            capabilities.insert(field.to_owned(), value.clone());
            let source = if has_source(item, field) {
                field_source(item, field)
            } else {
                "advertised"
            };
            sources.insert(
                field.to_owned(),
                discovery_provenance(item, field, source, observed_at),
            );
        }
    }
    for field in SCALAR_FIELDS.into_iter().chain(LIST_FIELDS) {
        if meaningful_field(item, field).is_some() {
            sources.insert(
                field.to_owned(),
                discovery_provenance(item, field, incoming_source(item, field), observed_at),
            );
        }
    }
    let mut model = json!({
        "id": format!("{provider}/{upstream}"), "provider": provider, "upstream_id": upstream,
        "family_id": item.get("family_id").cloned().unwrap_or(json!("")),
        "display_name": item.get("display_name").filter(|value| json_truthy(value)).cloned().unwrap_or(json!(upstream)),
        "description": item.get("description").cloned().unwrap_or(json!("")),
        "supports_reasoning": item.get("supports_reasoning").and_then(Value::as_bool),
        "supports_reasoning_summaries": item.get("supports_reasoning_summaries").and_then(Value::as_bool),
        "reasoning_levels": item.get("reasoning_levels").filter(|value| json_truthy(value)).cloned().unwrap_or(json!([])),
        "reasoning_control": item.get("reasoning_control").cloned().unwrap_or(json!("")),
        "context_window": integer(item.get("context_window")),
        "max_input_tokens": integer(item.get("max_input_tokens")),
        "output_limit": integer(item.get("output_limit").or_else(|| item.get("output_token_limit"))),
        "created_at": integer(item.get("created_at")), "enabled": true, "visibility": "list",
        "input_modalities": normalize_input_modalities(item.get("input_modalities")),
        "output_modalities": normalize_output_modalities(item.get("output_modalities")),
        "supported_protocols": normalize_supported_protocols(item.get("supported_protocols")),
        "supports_image_detail_original": item.get("supports_image_detail_original").and_then(Value::as_bool).unwrap_or(false),
        "capability_sources": sources,
    });
    if let Some(efforts) = item.get("catalog_efforts") {
        model["catalog_efforts"] = efforts.clone();
    }
    for field in CODEX_POOL_FIELDS {
        if let Some(value) = item.get(field) {
            model[field] = value.clone();
        }
    }
    if let Some(image_input) = advertised_image_input(item) {
        model["image_input"] = image_input;
    }
    if !capabilities.is_empty() {
        model["capabilities"] = Value::Object(capabilities);
    }
    model
}

fn advertised_image_input(item: &Value) -> Option<Value> {
    if field_source(item, "input_modalities") != "advertised" {
        return None;
    }
    let inputs = item["input_modalities"].as_array()?;
    Some(json!({
        "supported": inputs.iter().any(|value| value == "image"),
        "source": "advertised",
    }))
}

fn integer(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(value)) => value
            .as_i64()
            .unwrap_or_else(|| value.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(value)) => value.trim().parse().unwrap_or(0),
        Some(Value::Bool(value)) => i64::from(*value),
        _ => 0,
    }
}

fn meaningful_field<'a>(item: &'a Value, field: &str) -> Option<&'a Value> {
    let value = item.get(field).filter(|value| !value.is_null())?;
    if value.as_str().is_some_and(str::is_empty)
        || (value.as_array().is_some_and(Vec::is_empty) && !has_source(item, field))
    {
        return None;
    }
    Some(value)
}

fn incoming_source<'a>(item: &'a Value, field: &str) -> &'a str {
    if has_source(item, field) {
        return field_source(item, field);
    }
    match field {
        "context_window"
        | "max_input_tokens"
        | "output_limit"
        | "reasoning_levels"
        | "supported_protocols" => {
            if item.get(field).is_some_and(json_truthy) {
                "advertised"
            } else {
                "unknown"
            }
        }
        "input_modalities" => input_modalities_metadata_source(item.get(field)),
        "output_modalities" => output_modalities_metadata_source(item.get(field)),
        _ => "unknown",
    }
}
fn has_source(item: &Value, field: &str) -> bool {
    item.get("capability_sources")
        .and_then(Value::as_object)
        .is_some_and(|sources| sources.contains_key(field))
}
fn field_source<'a>(item: &'a Value, field: &str) -> &'a str {
    let source = item
        .get("capability_sources")
        .and_then(|sources| sources.get(field))
        .and_then(|entry| {
            entry
                .as_str()
                .or_else(|| entry.get("source").and_then(Value::as_str))
        })
        .unwrap_or("unknown");
    if SOURCES.iter().any(|(known, _)| *known == source) {
        source
    } else {
        "unknown"
    }
}
fn source_rank(source: &str) -> usize {
    SOURCES
        .iter()
        .position(|(known, _)| *known == source)
        .unwrap_or(0)
}
fn discovery_provenance(item: &Value, field: &str, source: &str, observed_at: &str) -> Value {
    let evidence = &item["capability_sources"][field];
    let mut provenance = json!({
        "source": source, "confidence": SOURCES[source_rank(source)].1,
        "observed_at": evidence["observed_at"].as_str().unwrap_or(observed_at),
    });
    if field == "context_window" && evidence["input_only"] == true {
        provenance["input_only"] = true.into();
    }
    if source == "official" && evidence["reference_url"].is_string() {
        provenance["reference_url"] = evidence["reference_url"].clone();
    }
    provenance
}
fn set_source(model: &mut Value, field: &str, provenance: Value) {
    if !model
        .get("capability_sources")
        .is_some_and(Value::is_object)
    {
        model["capability_sources"] = json!({});
    }
    model["capability_sources"][field] = provenance;
}
