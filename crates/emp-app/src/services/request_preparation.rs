//! Freeze request, configuration and route before history replay or upstream I/O.

use crate::app::ServerState;
use crate::services::auto_review::{
    is_auto_review_model, is_guardian_request, personal_review_route, resolve_auto_review_route,
};
use crate::services::providers::hydrate_provider_keys;
use emp_core::{Dialect, OpaqueJson, Protocol, ResolvedRoute, RouteResolutionError, resolve_route};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SummaryPolicy {
    Auto,
    Show,
    Hide,
}

#[derive(Debug)]
pub(crate) enum RequestPreparationError {
    ModelRequired,
    ConfigurationUnavailable,
    Route(RouteResolutionError),
    ModelSnapshotTooLarge,
    MemoryUnavailable(&'static str),
    TeamAccess(super::team::RequestDenied),
}

#[derive(Clone, Copy)]
pub(crate) enum RequestOperation {
    Responses,
    Compact,
    Images,
}

pub(crate) struct PreparedRequest {
    pub(crate) config: Value,
    pub(crate) route: ResolvedRoute,
    pub(crate) body: Value,
}

pub(crate) fn prepare_request(
    state: &ServerState,
    body: Value,
    operation: RequestOperation,
    incoming: &BTreeMap<String, String>,
) -> Result<PreparedRequest, RequestPreparationError> {
    let config = state
        .backend
        .configuration
        .snapshot()
        .map_err(|_| RequestPreparationError::ConfigurationUnavailable)?;
    prepare_with_config(state, config, body, operation, incoming)
}

/// A policy that already selected an account must retain that configuration snapshot.
pub(super) fn prepare_with_config(
    state: &ServerState,
    mut config: Value,
    mut body: Value,
    operation: RequestOperation,
    incoming: &BTreeMap<String, String>,
) -> Result<PreparedRequest, RequestPreparationError> {
    let request = body
        .as_object_mut()
        .ok_or(RequestPreparationError::ModelRequired)?;
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(RequestPreparationError::ModelRequired)?;
    let guardian =
        matches!(operation, RequestOperation::Responses) && is_guardian_request(incoming);
    let prior = if guardian && is_auto_review_model(model) {
        let unavailable = || {
            RequestPreparationError::Route(RouteResolutionError::ProviderUnavailable(
            "Auto Review could not confirm the conversation's source. Refresh the Codex model list and retry the approval. 自动审查无法确认当前对话的来源，请刷新 Codex 模型列表后重试审批。".into(),
        ))
        };
        let parent = incoming
            .get("x-codex-parent-thread-id")
            .ok_or_else(unavailable)?;
        let caller = incoming
            .get("x-emp-caller-id")
            .map_or("local", String::as_str);
        let prior = state
            .backend
            .usage
            .ledger
            .latest_conversation_call_for(parent, Some(caller))
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        let conversation_model = prior["aggregate_source"]
            .as_str()
            .or_else(|| prior["route_model"].as_str())
            .ok_or_else(unavailable)?;
        request.insert("model".into(), conversation_model.into());
        Some(prior)
    } else {
        None
    };
    let model = request["model"].as_str().expect("validated model");
    if let Some(canonical) = emp_state::config::resolve_client_model(&config, model) {
        request.insert("model".to_owned(), canonical.into());
    }
    let model = request["model"].as_str().expect("validated model");
    state
        .backend
        .team
        .project_subscription_credentials(state, &mut config);
    hydrate_provider_keys(&mut config, &state.backend.configuration.vault);
    if let Some(config) = config.as_object_mut() {
        if emp_integration::local_auth::mode(&state.backend.accounts.native_auth_path) == "api_key"
        {
            let endpoint = config
                .get("codex_base_url")
                .and_then(Value::as_str)
                .filter(|url| url.trim_end_matches('/') != "https://chatgpt.com/backend-api/codex")
                .unwrap_or("https://api.openai.com/v1")
                .to_owned();
            config.insert("_native_base_url".to_owned(), Value::String(endpoint));
        }
        config.insert(
            "_native_auth_path".to_owned(),
            Value::String(
                state
                    .backend
                    .accounts
                    .native_auth_path
                    .to_string_lossy()
                    .into_owned(),
            ),
        );
    }
    let aggregate = super::aggregate_routing::resolve(state, &config, request, incoming);
    let review =
        (!guardian && aggregate.is_none() && matches!(operation, RequestOperation::Responses))
            .then(|| resolve_auto_review_route(state, &mut config, model))
            .flatten();
    let automatic_review = review.is_some();
    let automatic = aggregate.or(review);
    let mut route = automatic
        .unwrap_or_else(|| {
            resolve_route(&config, model, |config, slug, account| {
                crate::services::catalog::subscription_model(state, config, slug, account)
            })
        })
        .map_err(RequestPreparationError::Route)?;
    if let Some(prior) = prior
        && (prior["provider_id"] != route.provider_id
            || prior["upstream_model"] != route.upstream_model)
    {
        return Err(RequestPreparationError::Route(RouteResolutionError::ProviderUnavailable(
            "The conversation's original Auto Review source is unavailable. 自动审查无法使用当前对话原来的服务。".into(),
        )));
    }
    let tier = request.get("service_tier").and_then(Value::as_str);
    let team = &state.backend.team;
    let access = team.check_model_route(state, &route, tier).and_then(|()| {
        if !matches!(operation, RequestOperation::Images) {
            team.check_route_budget(state, &route)?;
        }
        Ok(())
    });
    if let Err(denied) = access {
        route = automatic_review
            .then(|| personal_review_route(state, &config, model, tier))
            .flatten()
            .ok_or(RequestPreparationError::TeamAccess(denied))?;
    }
    prepare_external_request(&config, &mut route, request)?;
    Ok(PreparedRequest {
        config,
        route,
        body,
    })
}

fn prepare_external_request(
    config: &Value,
    route: &mut ResolvedRoute,
    body: &mut Map<String, Value>,
) -> Result<(), RequestPreparationError> {
    if route.dialect == Dialect::CodexNative {
        return Ok(());
    }

    let model = route.model.value();
    let configured_limit = model
        .get("output_limit")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let requested = body.get("max_output_tokens");
    let implicit = requested.is_none_or(Value::is_null);
    let source = model
        .get("capability_sources")
        .and_then(|sources| sources["output_limit"]["source"].as_str());
    let user_limit = !matches!(
        source,
        Some("catalog" | "official" | "advertised" | "observed")
    );
    if let Some(limit) = configured_limit
        && ((implicit && user_limit)
            || requested.and_then(Value::as_u64).is_some_and(|n| n > limit))
    {
        body.insert("max_output_tokens".into(), limit.into());
    }
    let policy = summary_policy(config, route, model);
    let supported = model
        .get("supports_reasoning_summaries")
        .and_then(Value::as_bool)
        == Some(true);
    let responses_capable = route.protocol == Protocol::Responses
        || (route.protocol == Protocol::Auto
            && emp_router::observed_protocol(route) == Some(Protocol::Responses));
    let preserve_summary = supported && responses_capable && policy != SummaryPolicy::Hide;

    let mut request_model = model.clone();
    request_model.insert("_emp_flexible_output_limit".into(), Value::Bool(true));
    request_model.insert(
        "_emp_reasoning_summary_policy".to_owned(),
        Value::String(
            match policy {
                SummaryPolicy::Auto => "auto",
                SummaryPolicy::Show => "show",
                SummaryPolicy::Hide => "hide",
            }
            .to_owned(),
        ),
    );
    request_model.insert(
        "_emp_preserve_reasoning_summary".to_owned(),
        Value::Bool(preserve_summary),
    );
    request_model.insert(
        "_emp_preserve_reasoning_state".to_owned(),
        Value::Bool(false),
    );
    route.model = OpaqueJson::new(request_model)
        .map_err(|_| RequestPreparationError::ModelSnapshotTooLarge)?;

    let mut reasoning = match body.remove("reasoning") {
        Some(Value::Object(reasoning)) => reasoning,
        _ => Map::new(),
    };
    if let Some(input) = body.get_mut("input")
        && let Some(effort) = take_effort_updates(input)
    {
        reasoning.insert("effort".into(), effort);
    }
    if !responses_capable || !supported || policy == SummaryPolicy::Hide {
        reasoning.remove("summary");
    } else if policy == SummaryPolicy::Show {
        reasoning.insert("summary".to_owned(), Value::String("auto".to_owned()));
    }
    if !reasoning.is_empty() {
        body.insert("reasoning".to_owned(), Value::Object(reasoning));
    }
    Ok(())
}

fn take_effort_updates(input: &mut Value) -> Option<Value> {
    let mut latest = None;
    let mut keep = |item: &mut Value| {
        if item["type"] == "configuration_update"
            && let Some(effort) = item.pointer_mut("/reasoning/effort")
            && (effort.is_string() || effort.is_number())
        {
            latest = Some(effort.take());
            return false;
        }
        true
    };
    if let Some(items) = input.as_array_mut() {
        items.retain_mut(keep);
    } else if input.is_object() && !keep(input) {
        *input = Value::Array(Vec::new());
    }
    latest
}

fn summary_policy(
    config: &Value,
    route: &ResolvedRoute,
    model: &Map<String, Value>,
) -> SummaryPolicy {
    let explicit_family = ["family_id", "upstream_id"].iter().any(|field| {
        model
            .get(*field)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    });
    let family = model
        .get("_emp_family")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| nonempty_model_field(model, "family_id"))
        .or_else(|| nonempty_model_field(model, "upstream_id"))
        .unwrap_or(&route.requested_model);

    let family_presentation = explicit_family
        .then(|| {
            config
                .get("catalog_family_presentations")
                .and_then(Value::as_object)
                .and_then(|presentations| presentations.get(family))
                .and_then(Value::as_object)
        })
        .flatten();
    let presentation = family_presentation.or_else(|| {
        config
            .get("catalog_presentations")
            .and_then(Value::as_object)
            .and_then(|presentations| presentations.get(&route.requested_model))
            .and_then(Value::as_object)
    });
    match presentation
        .and_then(|value| value.get("reasoning_summary"))
        .and_then(Value::as_str)
    {
        Some("show") => SummaryPolicy::Show,
        Some("hide") => SummaryPolicy::Hide,
        _ => SummaryPolicy::Auto,
    }
}

fn nonempty_model_field<'a>(model: &'a Map<String, Value>, field: &str) -> Option<&'a str> {
    model
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests;
