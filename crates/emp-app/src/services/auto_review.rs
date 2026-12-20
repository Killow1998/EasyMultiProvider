use crate::app::ServerState;
use emp_domain::{
    Protocol, ResolvedRoute, RouteResolutionError, RouteSource, resolved_route_from_parts,
};
use serde_json::Value;
use std::collections::BTreeMap;

const AUTO_REVIEW_MODEL_ID: &str = "codex-auto-review";
pub(super) const CLASSIFIER_MODEL_ID: &str = "gpt-5.6-luna";

pub(crate) fn is_auto_review_model(model: &str) -> bool {
    model == AUTO_REVIEW_MODEL_ID || model.ends_with("/codex-auto-review")
}

pub(crate) fn is_guardian_request(incoming: &BTreeMap<String, String>) -> bool {
    incoming
        .get("x-openai-subagent")
        .is_some_and(|kind| kind == "guardian")
}

pub(super) fn is_classifier(incoming: &BTreeMap<String, String>) -> bool {
    incoming
        .get("x-codex-guardian")
        .is_some_and(|kind| kind == "classifier")
}

pub(crate) fn with_guardian_metadata(
    mut incoming: BTreeMap<String, String>,
    body: &Value,
) -> BTreeMap<String, String> {
    let metadata = &body["client_metadata"];
    let turn = super::request_facts::turn_metadata(
        body,
        incoming.get("x-codex-turn-metadata").map(String::as_str),
    );
    let source = turn["guardian_classifier_source_thread_id"]
        .as_str()
        .filter(|id| !id.is_empty());
    let role = metadata["x-codex-guardian"].as_str().or_else(|| {
        if turn["thread_source"] == "guardian_review" || turn["turn_trigger"] == "guardian_review" {
            Some("reviewer")
        } else if source.is_some()
            || turn["thread_source"] == "guardian_classifier"
            || turn["turn_trigger"] == "guardian_classifier"
        {
            Some("classifier")
        } else {
            incoming.get("x-codex-guardian").map(String::as_str)
        }
    });
    match role {
        Some(role @ ("classifier" | "reviewer")) => {
            incoming.insert("x-codex-guardian".into(), role.into());
        }
        _ if metadata["x-openai-subagent"] != "guardian" && !is_guardian_request(&incoming) => {
            return incoming;
        }
        _ => {}
    }
    if let Some(id) = turn["parent_turn_id"]
        .as_str()
        .or_else(|| metadata["x-codex-parent-turn-id"].as_str())
        .or_else(|| metadata["parent_turn_id"].as_str())
        .filter(|id| !id.is_empty())
    {
        incoming.insert("x-codex-parent-turn-id".into(), id.into());
    }
    incoming.insert("x-openai-subagent".into(), "guardian".into());
    if let Some(parent) = source.or_else(|| metadata["x-codex-parent-thread-id"].as_str()) {
        incoming.insert("x-codex-parent-thread-id".into(), parent.into());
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
        .filter(|parent| !parent.is_empty())
        .ok_or_else(unavailable)?;
    let caller = incoming
        .get("x-emp-caller-id")
        .map_or("local", String::as_str);
    let parent_turn = incoming.get("x-codex-parent-turn-id").map(String::as_str);
    state
        .backend
        .usage
        .ledger
        .latest_conversation_call_for(parent, Some(caller), parent_turn)
        .map_err(|_| unavailable())?
        .filter(|prior| prior["route_model"].is_string())
        .ok_or_else(unavailable)
}

pub(super) fn dedicated_route(
    route: ResolvedRoute,
    native_api_key: bool,
    classifier: bool,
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
    let upstream = if classifier {
        CLASSIFIER_MODEL_ID
    } else {
        AUTO_REVIEW_MODEL_ID
    };
    model.insert("upstream_id".into(), upstream.into());
    resolved_route_from_parts(
        &route.requested_model,
        provider.clone(),
        model,
        route.source,
    )
}
