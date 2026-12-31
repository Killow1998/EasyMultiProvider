use super::{array, text};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub fn find<'a>(catalog: &'a Value, slug: &str) -> Option<&'a Value> {
    array(catalog.get("models"))
        .iter()
        .find(|model| model["slug"] == slug && model["supported_in_api"] != false)
}

pub(crate) fn references<'a>(
    config: &Value,
    native: &'a Value,
    accounts: &'a BTreeMap<String, Value>,
    bundled: Option<&'a Value>,
) -> BTreeMap<&'a str, &'a Value> {
    let mut models = BTreeMap::new();
    if array(config.get("providers"))
        .iter()
        .any(|p| p["cpa"] == "codex")
    {
        let others = array(config.get("accounts"))
            .iter()
            .filter_map(|account| accounts.get(text(account, "id")));
        for source in std::iter::once(native).chain(others).chain(bundled) {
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

pub fn supports_fast(declared: Option<&Value>, reference: Option<&Value>) -> bool {
    declared.and_then(Value::as_bool).unwrap_or_else(|| {
        array(reference.and_then(|model| model.get("service_tiers")))
            .iter()
            .any(|tier| tier["id"] == "priority")
    })
}

pub(crate) fn options(model: &Value) -> Value {
    json!({
        "context_window": model.get("context_window"),
        "max_context_window": model.get("max_context_window"),
        "effective_context_window_percent": model.get("effective_context_window_percent"),
        "auto_compact_token_limit": model.get("auto_compact_token_limit"),
        "reasoning_levels": efforts(model),
        "fast": supports_fast(None, Some(model))
    })
}

pub fn resolve(model: &mut Map<String, Value>, reference: Option<&Value>) {
    let reference = reference.unwrap_or(&Value::Null);
    let reported_maximum = model
        .get("codex_max_context_window")
        .and_then(Value::as_u64)
        .filter(|number| *number > 0);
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
    let disabled = model.get("supports_reasoning") == Some(&Value::Bool(false))
        && (explicit("supports_reasoning") || evidence["supports_reasoning"]["source"] == "manual");
    let custom_levels =
        explicit("reasoning_levels") && !array(model.get("reasoning_levels")).is_empty();
    let custom_context = model.get("codex_context_window").and_then(Value::as_u64);
    if let Some(window) = reference["context_window"].as_u64().filter(|n| *n > 0) {
        let maximum = reference["max_context_window"]
            .as_u64()
            .filter(|n| *n > 0)
            .unwrap_or(window);
        let reported_limit = reported_maximum.or(reported_window);
        let maximum = reported_limit.map_or(maximum, |limit| maximum.min(limit));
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
        } else if reported_limit == Some(context) {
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
    } else if let Some(maximum) = reported_maximum {
        let context = custom_context
            .or_else(|| model.get("context_window").and_then(Value::as_u64))
            .filter(|number| *number > 0)
            .unwrap_or(maximum);
        model.insert("context_window".into(), context.min(maximum).into());
        model.insert("max_context_window".into(), maximum.into());
    }
    if disabled {
        model.insert("reasoning_levels".into(), json!([]));
    } else if !custom_levels && !array(reference.get("supported_reasoning_levels")).is_empty() {
        model.insert("reasoning_levels".into(), efforts(reference));
        model.insert("supports_reasoning".into(), true.into());
    }
}

pub(super) fn apply(entry: &mut Value, model: &Value, reference: &Value) {
    if model["max_context_window"].is_number() {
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

pub(super) fn apply_service_tiers(entry: &mut Value, model: &Value, reference: Option<&Value>) {
    let fast = supports_fast(model.get("codex_priority"), reference);
    let reference = reference.unwrap_or(&Value::Null);
    let mut tiers = array(reference.get("service_tiers")).to_vec();
    if fast && !tiers.iter().any(|tier| tier["id"] == "priority") {
        tiers.push(json!({"id":"priority","name":"Fast","description":"Faster responses"}));
    } else if !fast {
        tiers.retain(|tier| tier["id"] != "priority");
    }
    let mut speeds = array(reference.get("additional_speed_tiers")).to_vec();
    speeds.retain(|tier| tier != "fast");
    if fast {
        speeds.push(json!("fast"));
    }
    entry["service_tiers"] = json!(tiers);
    entry["additional_speed_tiers"] = json!(speeds);
}
