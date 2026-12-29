//! Credential-free model and family controls for the management UI.
use crate::merged_catalog::{
    build_catalog_with_origins, family_identity, pool, strip_context_prefix, usable_context,
};
use emp_state::official_registry::RegistrySource;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub fn aggregate_views(config: &Value, source: &Value) -> Value {
    let mut models = array(source, "models")
        .iter()
        .filter(|model| model["_emp_aggregate"] != true)
        .cloned()
        .collect::<Vec<_>>();
    let family_names = array(config, "catalog_families")
        .iter()
        .map(|family| {
            (
                text(family, "id").to_owned(),
                text(family, "display_name").to_owned(),
            )
        })
        .collect();
    crate::merged_catalog::append_aggregates(config, &mut models, &family_names);
    let catalog = json!({"models":models});
    let mut controls = array(config, "catalog_models")
        .iter()
        .filter(|model| model["source_type"] != "aggregate")
        .cloned()
        .collect::<Vec<_>>();
    controls.extend(
        catalog_models(config, source, &catalog, &catalog)
            .into_iter()
            .filter(|model| model["source_type"] == "aggregate"),
    );
    json!({"catalog_families":catalog_families(config,&controls),"catalog_models":controls})
}

/// Project only UI fields from one already resolved set of catalog sources.
pub fn model_views(
    config: &Value,
    native: &Value,
    account_catalogs: &BTreeMap<String, Value>,
    duplicates: &BTreeMap<String, String>,
    native_is_local_key: bool,
    registry: RegistrySource,
    bundled: Option<&Value>,
) -> Value {
    let build = |config| {
        build_catalog_with_origins(
            config,
            native,
            account_catalogs,
            duplicates,
            registry,
            bundled,
            None,
        )
    };
    let mut catalog = build(config);
    if native_is_local_key {
        crate::merged_catalog::hide_native_models(&mut catalog, native);
    }
    let mut baseline_config = config.clone();
    baseline_config["catalog_presentations"] = json!({});
    baseline_config["catalog_family_presentations"] = json!({});
    baseline_config["ultra_reasoning_efforts"] = json!({});
    let baseline = build(&baseline_config);
    let models = catalog_models(config, native, &catalog, &baseline);
    let families = catalog_families(config, &models);
    let profiles = pool::references(config, native, account_catalogs, bundled)
        .into_iter()
        .map(|(id, model)| (id, pool::options(model)))
        .collect::<BTreeMap<_, _>>();
    json!({
        "codex_pool_models":profiles,
        "subscription_models":subscription_model_options(native, false),
        "catalog_models":models, "catalog_families":families,
    })
}

/// API2 management keeps listing provider and account rows Team made
/// unavailable (runtime access checks deny them). `full` is rendered from every
/// configured source in `config`; rows, routes and families already in
/// `public` keep the visible render, and only families gaining a restored row
/// are rebuilt from their final members. Visible family records keep their
/// order; a family ID may carry several (Aero appends its own). A rebuilt
/// family replaces its first record, takes each route from any of them, and
/// families with no visible record follow in `full` order.
pub fn keep_listed_sources(config: &Value, full: &Value, public: &mut Value) {
    let source = |row: &Value| matches!(text(row, "source_type"), "provider" | "account");
    let shown = array(public, "catalog_models");
    let restored: BTreeSet<String> = array(full, "catalog_models")
        .iter()
        .filter(|row| source(row) && !shown.iter().any(|view| view["id"] == row["id"]))
        .map(|row| family_id(row).to_owned())
        .collect();
    let models = merge_rows(array(full, "catalog_models"), shown, source);
    let shown_families = array(public, "catalog_families");
    let rebuild = |id: &str, fallback: &Value| {
        let members: Vec<Value> = models
            .iter()
            .filter(|row| family_id(row) == id)
            .cloned()
            .collect();
        let mut rebuilt = catalog_families(config, &members)
            .into_iter()
            .next()
            .unwrap_or_else(|| fallback.clone());
        for route in rebuilt["routes"].as_array_mut().into_iter().flatten() {
            let shown = shown_families
                .iter()
                .filter(|record| text(record, "id") == id)
                .flat_map(|record| array(record, "routes"))
                .find(|old| old["id"] == route["id"] && old["source_type"] == route["source_type"]);
            if let Some(shown) = shown {
                *route = shown.clone();
            }
        }
        rebuilt
    };
    let mut families = Vec::new();
    let mut rebuilt = BTreeSet::new();
    for record in shown_families {
        let id = text(record, "id");
        if !restored.contains(id) {
            families.push(record.clone());
        } else if rebuilt.insert(id) {
            families.push(rebuild(id, record));
        }
    }
    for family in array(full, "catalog_families") {
        let id = text(family, "id");
        if restored.contains(id) && rebuilt.insert(id) {
            families.push(rebuild(id, family));
        }
    }
    public["catalog_models"] = json!(models);
    public["catalog_families"] = json!(families);
}

/// Rows in `full` order: the shown row when present, else `full`'s when kept;
/// shown rows absent from `full` follow.
fn merge_rows(full: &[Value], shown: &[Value], keep: impl Fn(&Value) -> bool) -> Vec<Value> {
    let find = |rows: &[Value], id: &Value| rows.iter().find(|row| row["id"] == *id).cloned();
    let mut rows: Vec<Value> = full
        .iter()
        .filter_map(|row| find(shown, &row["id"]).or_else(|| keep(row).then(|| row.clone())))
        .collect();
    rows.extend(
        shown
            .iter()
            .filter(|row| find(full, &row["id"]).is_none())
            .cloned(),
    );
    rows
}

/// Subscription edit controls use the owner's catalog limits without EMP overrides or visibility.
pub fn subscription_model_options(catalog: &Value, include_retained: bool) -> Vec<Value> {
    array(catalog, "models").iter().filter(|model| {
        api_visible(model) && !text(model, "slug").trim().is_empty()
            && (include_retained || model["_emp_catalog_retained"] != true)
    }).map(|model| {
        let percentage = model.get("effective_context_window_percent")
            .filter(|value| truthy(value)).cloned().unwrap_or(json!(95));
        let mut effective = model.clone();
        effective["effective_context_window_percent"] = percentage.clone();
        let maximum = model.get("max_context_window").filter(|value| !value.is_null())
            .or_else(|| model.get("context_window")).and_then(crate::context_limit).unwrap_or(0);
        json!({
            "id":text(model,"slug"), "display_name":nonempty(model,"display_name").unwrap_or(text(model,"slug")),
            "description":text(model,"description"), "context_window":usable_context(&effective),
            "default_context_window":model.get("context_window").cloned().unwrap_or(json!(0)),
            "max_context_window":maximum, "effective_context_window_percent":percentage,
            "auto_compact_token_limit":model.get("auto_compact_token_limit"),
            "reasoning_levels":reasoning_levels(model),
            "supports_reasoning_summaries":model.get("supports_reasoning_summary_parameter")==Some(&Value::Bool(true))
                || model.get("supports_reasoning_summaries")==Some(&Value::Bool(true)),
        })
    }).collect()
}

fn catalog_models(config: &Value, native: &Value, catalog: &Value, baseline: &Value) -> Vec<Value> {
    array(catalog,"models").iter().filter(|model| {
        api_visible(model)
            && !text(model,"slug").is_empty()
    }).map(|model| {
        let route = text(model,"slug");
        let external = array(config,"models").iter().find(|model| text(model,"id")==route);
        let aggregate = array(config,"model_groups").iter().find(|group| text(group,"id") == route);
        let (kind, source_id, source, fallback, verified) = if let Some(group) = aggregate {
            ("aggregate", text(group,"id"), model, group["sources"][0].as_str().unwrap_or(route).rsplit('/').next().unwrap_or(route), true)
        } else if let Some(external) = external {
            ("provider", text(external,"provider"), external, route,
                ["family_id", "upstream_id"].iter().any(|field|!text(external,field).trim().is_empty()))
        } else if let Some((account, suffix)) = array(config,"accounts").iter().filter(|account| {
            !text(account,"id").is_empty() && !text(account,"prefix").is_empty()
        }).find_map(|account| route.strip_prefix(&format!("{}/",text(account,"prefix"))).map(|suffix|(account,suffix))) {
            ("account", text(account,"id"), native_model(native,suffix), suffix, true)
        } else {
            ("native", "", native_model(native,route), route, true)
        };
        let original = array(baseline,"models").iter().find(|entry|text(entry,"slug")==route).unwrap_or(&Value::Null);
        let subscription = matches!(kind, "native" | "account")
            || (kind == "provider" && array(config, "providers").iter()
                .any(|provider| text(provider,"id")==source_id && provider["cpa"]=="codex"));
        let default_name = nonempty(original,"display_name").unwrap_or(route);
        json!({
            "id":route, "display_name":nonempty(model,"display_name").unwrap_or(route),
            "default_display_name":strip_context_prefix(default_name), "context_window":usable_context(model),
            "source_type":kind, "source_id":source_id, "family_id":family_identity(source,fallback),
            "family_verified":verified,
            "reasoning_levels":reasoning_levels(model),
            "ultra_reasoning_levels":if !subscription { Vec::new() } else { crate::merged_catalog::ultra_reasoning_levels(model) },
            "ultra_default_effort":if !subscription { None } else { ultra_default_effort(original) },
            "supports_reasoning_summaries":model.get("supports_reasoning_summary_parameter")==Some(&Value::Bool(true)),
        })
    }).collect()
}

pub fn project_catalog(
    config: &Value,
    views: &mut Value,
    catalog: &Value,
    hidden: &BTreeSet<String>,
    added: &[(String, Value)],
) {
    let visible_ids: BTreeSet<_> = array(catalog, "models")
        .iter()
        .filter(|model| api_visible(model))
        .map(|model| text(model, "slug"))
        .collect();
    let models = views["catalog_models"].as_array_mut().expect("model views");
    let mut affected = BTreeSet::new();
    models.retain(|model| {
        let id = text(model, "id");
        let keep = visible_ids.contains(id) && !hidden.contains(id);
        if !keep {
            affected.insert(family_id(model).to_owned());
        }
        keep
    });
    let additions = json!({"models":added.iter().map(|(_, model)| model).collect::<Vec<_>>()});
    models.extend(
        catalog_models(&Value::Null, &additions, &additions, &additions)
            .into_iter()
            .zip(added)
            .map(|(mut model, (owner, _))| {
                model["source_type"] = json!("module");
                model["source_id"] = json!(owner);
                affected.insert(family_id(&model).to_owned());
                model
            }),
    );
    if affected.is_empty() {
        return;
    }
    let changed = models
        .iter()
        .filter(|model| affected.contains(family_id(model)))
        .cloned()
        .collect::<Vec<_>>();
    let mut rebuilt = catalog_families(config, &changed);
    let families = views["catalog_families"]
        .as_array_mut()
        .expect("family views");
    families.retain_mut(|family| {
        let id = text(family, "id");
        if !affected.contains(id) {
            return true;
        }
        let Some(index) = rebuilt.iter().position(|new| new["id"] == id) else {
            return false;
        };
        let mut replacement = rebuilt.remove(index);
        for route in replacement["routes"].as_array_mut().expect("routes") {
            if let Some(sources) = array(family, "routes")
                .iter()
                .find(|original| original["id"] == route["id"])
                .and_then(|original| original.get("sources"))
            {
                route["sources"] = sources.clone();
            }
        }
        *family = replacement;
        true
    });
    families.extend(rebuilt);
}

fn reasoning_levels(model: &Value) -> Vec<&str> {
    array(model, "supported_reasoning_levels")
        .iter()
        .filter_map(|level| level["effort"].as_str())
        .filter(|effort| emp_state::model_values::is_concrete_reasoning_effort(effort))
        .collect()
}

fn ultra_default_effort(model: &Value) -> Option<&str> {
    let levels = array(model, "supported_reasoning_levels");
    if !levels.iter().any(|level| text(level, "effort") == "ultra") {
        return None;
    }
    nonempty(model, "multi_agent_reasoning_effort")
        .filter(|effort| {
            *effort != "ultra" && levels.iter().any(|level| text(level, "effort") == *effort)
        })
        .or_else(|| {
            levels
                .iter()
                .find(|level| text(level, "effort") == "max")
                .map(|_| "max")
        })
        .or_else(|| {
            levels
                .iter()
                .rev()
                .map(|level| text(level, "effort"))
                .find(|effort| !effort.is_empty() && *effort != "ultra")
        })
        .or(Some("medium"))
}

/// Keep native/account/provider preference and first-seen family ordering.
pub fn catalog_families(config: &Value, models: &[Value]) -> Vec<Value> {
    let mut groups = Vec::<Value>::new();
    for model in models {
        let aggregate = text(model, "source_type") == "aggregate";
        let family = family_id(model);
        let sources = match text(model, "source_type") {
            "provider" => array(config, "providers"),
            "account" => array(config, "accounts"),
            _ => &[],
        };
        let source = sources
            .iter()
            .find(|item| text(item, "id") == text(model, "source_id"));
        let source_name =
            source.and_then(|item| nonempty(item, "name").or_else(|| nonempty(item, "prefix")));
        let default = if aggregate {
            strip_context_prefix(text(model, "display_name"))
        } else {
            text(model, "default_display_name")
        };
        let default = source_name
            .and_then(|name| default.strip_prefix(&format!("{name} · ")))
            .unwrap_or(default);
        let position = groups.iter().position(|group|text(group,"id")==family).unwrap_or_else(|| {
            groups.push(json!({
                "id":family, "default_display_name":default,
                "context_window":model["context_window"], "supports_reasoning_summaries":true,"routes":[],
            }));
            groups.len()-1
        });
        let group = &mut groups[position];
        let preferred = array(group, "routes")
            .iter()
            .map(|route| rank(text(route, "source_type")))
            .min()
            .unwrap_or(9);
        if rank(text(model, "source_type")) < preferred {
            group["default_display_name"] = json!(default);
            group["context_window"] = model["context_window"].clone();
        }
        group["supports_reasoning_summaries"] = json!(
            group["supports_reasoning_summaries"] == true
                && model["supports_reasoning_summaries"] == true
        );
        group["routes"].as_array_mut().expect("routes").push(json!({
            "id":model["id"],"source_type":model["source_type"],"source_id":model["source_id"],
        }));
    }
    for group in &mut groups {
        let presentation = config
            .get("catalog_family_presentations")
            .and_then(|value| value.get(text(group, "id")))
            .filter(|value| truthy(value))
            .or_else(|| {
                config
                    .get("catalog_presentations")
                    .and_then(|value| value.get(text(&group["routes"][0], "id")))
            })
            .filter(|value| value.is_object())
            .unwrap_or(&Value::Null);
        let alias = text(presentation, "catalog_alias");
        group["presentation"] = json!({
            "catalog_alias":alias, "show_context":presentation.get("show_context")!=Some(&Value::Bool(false)),
            "reasoning_summary":nonempty(presentation,"reasoning_summary").unwrap_or("auto"),
        });
        group["display_name"] = if alias.is_empty() {
            group["default_display_name"].clone()
        } else {
            json!(alias)
        };
    }
    groups
}
fn family_id(model: &Value) -> &str {
    let id = text(model, "id");
    if model["source_type"] == "aggregate" {
        id
    } else {
        nonempty(model, "family_id").unwrap_or(id)
    }
}
fn rank(source: &str) -> usize {
    match source {
        "native" => 0,
        "account" => 1,
        "provider" => 2,
        _ => 9,
    }
}
pub fn api_visible(model: &Value) -> bool {
    model.is_object()
        && model.get("visibility").is_none_or(|value| value == "list")
        && model["supported_in_api"] != false
}
fn native_model<'a>(native: &'a Value, route: &str) -> &'a Value {
    array(native, "models")
        .iter()
        .find(|model| text(model, "slug") == route)
        .unwrap_or(&Value::Null)
}
fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or_default()
}
fn nonempty<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}
fn array<'a>(value: &'a Value, field: &str) -> &'a [Value] {
    value
        .get(field)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
        Value::Number(value) => value.as_f64() != Some(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_sources_keep_every_visible_record_of_unrestored_families_in_order() {
        let config = json!({"providers":[],"accounts":[]});
        let models = [
            json!({"id":"spare/x","source_type":"provider","source_id":"spare","family_id":"x",
            "context_window":1000,"default_display_name":"x"}),
        ];
        let normal = catalog_families(&config, &models);
        let full = json!({"catalog_models":models, "catalog_families":normal});
        let aero =
            json!({"id":"x","routes":[{"id":"aero/x","source_type":"aero","sources":["spare/x"]}]});
        let other = json!({"id":"y","routes":[{"id":"spare/y","source_type":"provider"}]});
        let shown = [normal[0].clone(), other.clone(), aero.clone()];
        let mut public = json!({"catalog_models":models, "catalog_families":shown});
        keep_listed_sources(&config, &full, &mut public);
        assert_eq!(public["catalog_families"], json!(shown));
    }

    #[test]
    fn listed_sources_rebuild_only_their_families_from_final_members() {
        let row = |id: &str, kind: &str, family: &str, window: u64| {
            json!({"id":id,"source_type":kind,"source_id":kind,"family_id":family,"context_window":window,
                "default_display_name":id,"supports_reasoning_summaries":true})
        };
        let config = json!({"providers":[],"accounts":[]});
        let shared = row("shared/demo", "account", "demo", 128000);
        let spare = row("spare/demo", "provider", "demo", 32000);
        let private = row("local/demo", "account", "private", 64000);
        let group = row("auto/demo", "aggregate", "auto/demo", 32000);
        let full_models = [
            shared.clone(),
            spare.clone(),
            row("local/demo", "provider", "demo", 1),
            group,
        ];
        let full = json!({
            "catalog_models":full_models,
            "catalog_families":catalog_families(&config, &full_models),
        });
        let shown_models = [
            spare.clone(),
            private.clone(),
            row("aero/pair", "aero", "aero/pair", 8000),
            row("aero/demo", "aero", "demo", 8000),
        ];
        let aero = |family: &str, id: &str, sources: Value| json!({"id":family,"routes":[{"id":id,"source_id":family,"source_type":"aero","sources":sources}]});
        let mut shown_families = catalog_families(&config, &shown_models[..2]);
        shown_families.push(aero("aero/pair", "aero/pair", json!(["spare/demo"])));
        shown_families.push(aero("demo", "aero/demo", json!(["shared/demo"])));
        let mut public = json!({"catalog_models":shown_models, "catalog_families":shown_families});
        keep_listed_sources(&config, &full, &mut public);
        let ids = |rows: &Value| {
            rows.as_array()
                .unwrap()
                .iter()
                .map(|row| row["id"].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&public["catalog_models"]),
            [
                json!("shared/demo"),
                json!("spare/demo"),
                json!("local/demo"),
                json!("aero/pair"),
                json!("aero/demo")
            ]
        );
        assert_eq!(public["catalog_models"][2]["source_type"], "account");
        assert_eq!(
            ids(&public["catalog_families"]),
            [json!("demo"), json!("private"), json!("aero/pair")]
        );
        let demo = &public["catalog_families"][0];
        assert_eq!(
            ids(&demo["routes"]),
            [
                json!("shared/demo"),
                json!("spare/demo"),
                json!("aero/demo")
            ]
        );
        assert_eq!(demo["routes"][2]["sources"], json!(["shared/demo"]));
        assert_eq!(demo["context_window"], 128000);
        assert_eq!(
            public["catalog_families"][2]["routes"][0]["sources"],
            json!(["spare/demo"])
        );
    }
}
