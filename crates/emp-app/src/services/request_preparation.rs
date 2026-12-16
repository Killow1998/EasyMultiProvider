//! Freeze request, configuration and route before history replay or upstream I/O.

use crate::app::ServerState;
use crate::services::auto_review::{self, resolve_auto_review_route};
use crate::services::providers::hydrate_provider_keys;
use emp_domain::{
    Dialect, OpaqueJson, Protocol, ResolvedRoute, RouteResolutionError, resolve_route,
};
use serde_json::{Map, Value};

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
    TeamAccess(crate::modules::TeamRequestDenied),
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
    pub(crate) hooks: crate::modules::CallHooks,
}

pub(crate) fn prepare_request(
    state: &ServerState,
    body: Value,
    operation: RequestOperation,
    context: crate::modules::AccessContext<'_, '_>,
) -> Result<PreparedRequest, RequestPreparationError> {
    let config = state
        .backend
        .configuration
        .snapshot()
        .map_err(|_| RequestPreparationError::ConfigurationUnavailable)?;
    prepare_with_config(state, config, body, operation, context)
}

/// A policy that already selected an account must retain that configuration snapshot.
pub(crate) fn prepare_with_config(
    state: &ServerState,
    mut config: Value,
    mut body: Value,
    operation: RequestOperation,
    mut context: crate::modules::AccessContext<'_, '_>,
) -> Result<PreparedRequest, RequestPreparationError> {
    let request = body
        .as_object_mut()
        .ok_or(RequestPreparationError::ModelRequired)?;
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(RequestPreparationError::ModelRequired)?;
    let guardian = matches!(operation, RequestOperation::Responses)
        && context
            .incoming
            .is_some_and(auto_review::is_guardian_request);
    let prior = if guardian && auto_review::is_auto_review_model(model) {
        let prior =
            auto_review::conversation_route(state, context.incoming.expect("guardian headers"))
                .map_err(RequestPreparationError::Route)?;
        request.insert("model".into(), prior["route_model"].clone());
        Some(prior)
    } else {
        if let Some(canonical) = emp_state::config::resolve_client_model(&config, model) {
            request.insert("model".to_owned(), canonical.into());
        }
        None
    };
    let model = request["model"].as_str().expect("validated model");
    let modules = crate::modules::legacy_policy(state);
    let mut hooks = context.captured_hooks(state);
    let catalog = model
        .starts_with("auto/")
        .then(|| state.catalog.backend_routes())
        .flatten()
        .filter(|index| {
            index.generation == hooks.catalog_generation
                && *index.config == config
                && index.is_current(state)
        });
    let mut context = context.reborrow().with_hooks(&hooks);
    modules.project_credentials(&mut config, &context);
    hydrate_provider_keys(&mut config, &state.backend.configuration.vault);
    if let Some(config) = config.as_object_mut() {
        if emp_codex::configuration::local_auth::mode(&state.backend.codex.auth_path) == "api_key" {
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
            Value::String(state.backend.codex.auth_path.to_string_lossy().into_owned()),
        );
    }
    let budget_owner = context.budget_owner(state);
    let legacy_review_model = !guardian
        && matches!(operation, RequestOperation::Responses)
        && auto_review::is_auto_review_model(model);
    let resolve = |config: &Value| {
        if legacy_review_model && let Some(result) = resolve_auto_review_route(state, config, model)
        {
            return result;
        }
        resolve_route(config, model, |config, slug, account| {
            crate::services::catalog::subscription_model(state, config, slug, account)
        })
    };
    let selected = modules.select_source(
        &config,
        request,
        context.reborrow(),
        catalog.as_ref().map(|index| &index.catalog),
        prior.as_ref(),
    );
    if budget_owner.deadline_elapsed() {
        return Err(RequestPreparationError::TeamAccess(
            crate::modules::TeamRequestDenied::Deadline,
        ));
    }
    let legacy_review = legacy_review_model && selected.is_none();
    let mut route = match selected {
        Some(result) => result?,
        None => resolve(&config).map_err(|error| {
            if matches!(operation, RequestOperation::Responses)
                && let Some(denial) = modules.projected_route_denial(&config, &error, resolve)
            {
                return RequestPreparationError::TeamAccess(denial);
            }
            RequestPreparationError::Route(error)
        })?,
    };
    if let Some(prior) = prior
        && (prior["provider_id"] != route.provider_id
            || prior["upstream_model"] != route.upstream_model
            || prior.get("aggregate_source") != route.model.value().get("_emp_aggregate_source"))
    {
        return Err(RequestPreparationError::Route(RouteResolutionError::ProviderUnavailable(
            "The conversation's original Auto Review source is unavailable. 自动审查无法使用当前对话原来的服务。".into(),
        )));
    }
    let tier = request.get("service_tier").and_then(Value::as_str);
    let access = modules.check_route(
        &route,
        tier,
        !matches!(operation, RequestOperation::Images),
        &budget_owner,
    );
    let personal = || {
        auto_review::review_route(state, &config, model, |candidate| {
            matches!(
                modules.route_needs_budget(candidate, &budget_owner),
                Ok(false)
            ) && modules
                .check_route(candidate, tier, false, &budget_owner)
                .is_ok()
        })
        .and_then(Result::ok)
    };
    hooks.native_usage = match access {
        Err(denial) if legacy_review => {
            route = personal().ok_or(RequestPreparationError::TeamAccess(denial))?;
            None
        }
        Err(denial) => return Err(RequestPreparationError::TeamAccess(denial)),
        Ok(attachment) => {
            if legacy_review
                && context.team_owns_budget(state)
                && matches!(modules.route_needs_budget(&route, &budget_owner), Ok(true))
                && let Some(personal) = personal()
                && !modules.review_budget_available(&route, tier, context)
            {
                route = personal;
            }
            attachment
        }
    };
    let pool_model = if route.provider.value().get("cpa").and_then(Value::as_str) == Some("codex") {
        crate::services::catalog::pool_reference(state, &config, &route.upstream_model)
    } else {
        None
    };
    prepare_external_request(&config, &mut route, request, pool_model.as_ref())?;
    Ok(PreparedRequest {
        config,
        route,
        body,
        hooks,
    })
}

fn prepare_external_request(
    config: &Value,
    route: &mut ResolvedRoute,
    body: &mut Map<String, Value>,
    pool_model: Option<&Value>,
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
    if let Some(reference) = pool_model {
        emp_codex::merged_catalog::pool::resolve(&mut request_model, reference);
    }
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
