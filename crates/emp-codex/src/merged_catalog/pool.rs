use super::{array, text};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub fn find(catalog: &mut Value, slug: &str) -> Option<Value> {
    catalog
        .get_mut("models")?
        .as_array_mut()?
        .iter_mut()
        .find(|model| model["slug"] == slug && model["supported_in_api"] != false)
        .map(Value::take)
}

pub(crate) fn references<'a>(
    config: &Value,
    native: &'a Value,
    accounts: &'a BTreeMap<String, Value>,
) -> BTreeMap<&'a str, &'a Value> {
    let mut models = BTreeMap::new();
    if array(config.get("providers"))
        .iter()
        .any(|p| p["cpa"] == "codex")
    {
        let others = array(config.get("accounts"))
            .iter()
            .filter_map(|account| accounts.get(text(account, "id")));
        for source in std::iter::once(native).chain(others) {
            for model in array(source.get("models")) {
                let slug = text(model, "slug");
                if !slug.is_empty() && model["supported_in_api"] != false {
                    models.entry(slug).or_insert(model);
                }
            }
        }
    }
    models
}

fn efforts(model: &Value) -> Value {
    let levels = array(model.get("supported_reasoning_levels"))
        .iter()
        .filter_map(|level| level["effort"].as_str())
        .collect::<Vec<_>>();
    json!(levels)
}

pub(crate) fn options(model: &Value) -> Value {
    json!({
        "context_window": model.get("context_window"),
        "max_context_window": model.get("max_context_window"),
        "effective_context_window_percent": model.get("effective_context_window_percent"),
        "auto_compact_token_limit": model.get("auto_compact_token_limit"),
        "reasoning_levels": efforts(model),
        "fast": array(model.get("additional_speed_tiers")).iter().any(|tier| tier == "fast")
            || array(model.get("service_tiers")).iter().any(|tier| tier["id"] == "priority")
    })
}

pub fn resolve(model: &mut Map<String, Value>, reference: &Value) {
    let evidence = model.get("capability_sources").unwrap_or(&Value::Null);
    let explicit = |field: &str| {
        matches!(
            evidence[field]["source"].as_str(),
            Some("observed" | "advertised")
        )
    };
    let reported_window = model
        .get("context_window")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0 && explicit("context_window"));
    let disabled = explicit("supports_reasoning")
        && model.get("supports_reasoning") == Some(&Value::Bool(false));
    let custom_levels =
        explicit("reasoning_levels") && !array(model.get("reasoning_levels")).is_empty();
    if let Some(window) = reference["context_window"].as_u64().filter(|n| *n > 0) {
        let maximum = reference["max_context_window"]
            .as_u64()
            .filter(|n| *n > 0)
            .unwrap_or(window);
        let maximum = reported_window.map_or(maximum, |limit| limit.min(maximum));
        let custom_context = model.get("codex_context_window").and_then(Value::as_u64);
        let context = if let Some(requested) = custom_context {
            requested.min(maximum)
        } else {
            window.min(maximum)
        };
        let sources = model
            .entry("capability_sources")
            .or_insert_with(|| json!({}));
        sources["context_window"] = if custom_context.is_some() {
            json!({"source":"manual"})
        } else if reported_window == Some(context) {
            json!({"source":"advertised"})
        } else {
            json!({"source":"official"})
        };
        model.insert("context_window".into(), context.into());
        model.insert("max_context_window".into(), maximum.into());
        model.insert(
            "effective_context_window_percent".into(),
            reference["effective_context_window_percent"]
                .as_u64()
                .unwrap_or(95)
                .into(),
        );
        if context == window && reference["auto_compact_token_limit"].is_number() {
            model.insert(
                "auto_compact_token_limit".into(),
                reference["auto_compact_token_limit"].clone(),
            );
        }
    }
    if disabled {
        model.insert("reasoning_levels".into(), json!([]));
    } else if !custom_levels && !array(reference.get("supported_reasoning_levels")).is_empty() {
        model.insert("reasoning_levels".into(), efforts(reference));
        model.insert("supports_reasoning".into(), true.into());
    }
}

pub(super) fn apply(entry: &mut Value, model: &Value, reference: &Value) {
    for key in ["service_tiers", "additional_speed_tiers"] {
        if reference[key].is_array() {
            entry[key] = reference[key].clone();
        }
    }
    if model["max_context_window"].is_number() {
        entry["max_context_window"] = model["max_context_window"].clone();
        if model["auto_compact_token_limit"].is_number() {
            entry["auto_compact_token_limit"] = model["auto_compact_token_limit"].clone();
        } else {
            entry
                .as_object_mut()
                .expect("catalog entry")
                .remove("auto_compact_token_limit");
        }
    }
    if model["reasoning_levels"] == efforts(reference)
        && reference["supported_reasoning_levels"].is_array()
    {
        entry["supported_reasoning_levels"] = reference["supported_reasoning_levels"].clone();
    }
    let levels = array(entry.get("supported_reasoning_levels"));
    let supports = |effort: &Value| levels.iter().any(|level| level["effort"] == *effort);
    let ultra = supports(&json!("ultra"));
    let has_default = supports(&reference["default_reasoning_level"]);
    if ultra {
        if supports(&reference["multi_agent_reasoning_effort"]) {
            entry["multi_agent_reasoning_effort"] =
                reference["multi_agent_reasoning_effort"].clone();
        }
        entry["multi_agent_version"] = reference["multi_agent_version"].clone();
    }
    if has_default {
        entry["default_reasoning_level"] = reference["default_reasoning_level"].clone();
    }
    for key in [
        "supports_reasoning_effort_updates",
        "defer_skill_tools",
        "short_skill_tool_descriptions",
        "defer_environment_context",
    ] {
        if let Some(value) = reference.get(key) {
            entry[key] = value.clone();
        }
    }
}
