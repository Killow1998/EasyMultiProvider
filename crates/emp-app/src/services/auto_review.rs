use crate::app::ServerState;
use emp_domain::{
    Protocol, ResolvedRoute, RouteResolutionError, RouteSource, resolved_route_from_parts,
};
use serde_json::Value;
use std::collections::BTreeMap;

const AUTO_REVIEW_MODEL_ID: &str = "codex-auto-review";

pub(crate) fn is_auto_review_model(model: &str) -> bool {
    model == AUTO_REVIEW_MODEL_ID || model.ends_with("/codex-auto-review")
}

pub(crate) fn is_guardian_request(incoming: &BTreeMap<String, String>) -> bool {
    incoming
        .get("x-openai-subagent")
        .is_some_and(|kind| kind == "guardian")
}

pub(crate) fn with_guardian_metadata(
    mut incoming: BTreeMap<String, String>,
    body: &Value,
) -> BTreeMap<String, String> {
    let metadata = &body["client_metadata"];
    if metadata["x-openai-subagent"] == "guardian" || is_guardian_request(&incoming) {
        for name in ["x-openai-subagent", "x-codex-parent-thread-id"] {
            if let Some(value) = metadata[name].as_str() {
                incoming.entry(name.into()).or_insert_with(|| value.into());
            }
        }
    }
    incoming
}

pub(crate) fn conversation_route(
    state: &ServerState,
    incoming: &BTreeMap<String, String>,
) -> Result<Value, RouteResolutionError> {
    let unavailable = || {
        RouteResolutionError::ProviderUnavailable(
            "Auto Review could not confirm the conversation's source. Retry the approval or switch to manual approval. 自动审查无法确认当前对话的来源，请重试或切换到手动审批。".into(),
        )
    };
    let parent = incoming
        .get("x-codex-parent-thread-id")
        .ok_or_else(unavailable)?;
    let caller = incoming
        .get("x-emp-caller-id")
        .map_or("local", String::as_str);
    state
        .backend
        .usage
        .ledger
        .latest_conversation_call_for(parent, Some(caller))
        .map_err(|_| unavailable())?
        .filter(|prior| prior["route_model"].is_string())
        .ok_or_else(unavailable)
}

pub(super) fn dedicated_route(
    route: ResolvedRoute,
    native_api_key: bool,
) -> Result<ResolvedRoute, RouteResolutionError> {
    let provider = route.provider.value();
    let native = route.source == RouteSource::SubscriptionAccount
        || (route.source == RouteSource::ImplicitNative && !native_api_key);
    let pool = route.protocol == Protocol::Responses
        && provider.get("cpa").and_then(Value::as_str) == Some("codex");
    if !native && !pool {
        return Err(RouteResolutionError::AutoReviewUnavailable);
    }
    let mut model = route.model.value().clone();
    model.insert("upstream_id".into(), AUTO_REVIEW_MODEL_ID.into());
    resolved_route_from_parts(
        &route.requested_model,
        provider.clone(),
        model,
        route.source,
    )
}
