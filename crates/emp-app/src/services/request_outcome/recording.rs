use super::RequestOutcome;
use crate::{
    app::ServerState,
    modules::{hooks::HookOperation, module_policy},
    services::memory_routing,
};
use serde_json::json;
use std::sync::Arc;

pub(super) fn finish_request(
    state: &ServerState,
    outcome: RequestOutcome,
    completion: Option<Arc<HookOperation>>,
) {
    let event = &outcome.event;
    if event["error_origin"] == "upstream"
        && (event["error_code"] == "model_not_found"
            || event["failure_reason"] == "model_not_found")
        && let Some(id) = outcome
            .identity
            .as_ref()
            .and_then(|route| route.account_id.as_deref())
    {
        state.catalog.recheck_subscription(id);
    }
    let recorded = if event["route"] == "prewarm" {
        state.backend.diagnostics.journal.event(
            "info",
            "model_prewarm_finished",
            &json!({"request_id":event["request_id"],"model_id":event["model_id"],
                    "duration_ms":event["duration_ms"],"success":event["success"],
                    "error_class":event["error_class"],"generate":false}),
        );
        if let Some(cancellation) = outcome.prewarm_cancellation {
            state.backend.activity.finish_request(
                &cancellation.event(&event["request_id"]),
                outcome.identity.as_ref(),
            );
        }
        Some(false)
    } else {
        record_issue(state, &outcome);
        record_route_feedback(state, &outcome);
        let recorded = record_billing(state, &outcome);
        state
            .backend
            .activity
            .finish_request(event, outcome.identity.as_ref());
        recorded.then_some(true)
    };
    if let (Some(operation), Some(recorded)) = (completion, recorded) {
        module_policy(state).call_finished(&operation, event, recorded);
    }
}

fn record_billing(state: &ServerState, outcome: &RequestOutcome) -> bool {
    let event = &outcome.event;
    let now = crate::util::system_now();
    let started = now - outcome.started.elapsed().as_secs_f64();
    let finished = started + event["duration_ms"].as_u64().unwrap_or(0) as f64 / 1000.0;
    state.backend.diagnostics.record(event);
    match state
        .backend
        .usage
        .record_completion(event, now, started, finished)
    {
        Ok(()) => {
            module_policy(state).completion_recorded(event);
            true
        }
        Err(_) => {
            state.backend.diagnostics.journal.event(
                "error",
                "call_record_save_failed",
                &json!({"request_id":event["request_id"]}),
            );
            false
        }
    }
}

fn record_route_feedback(state: &ServerState, outcome: &RequestOutcome) {
    let event = &outcome.event;
    module_policy(state).source_finished(outcome.aggregate_owner.as_deref(), event);
    memory_routing::observe(
        &state.backend.memory_status,
        &state.backend.management_events,
        event,
    );
}

fn record_issue(state: &ServerState, outcome: &RequestOutcome) {
    let Some(epoch) = outcome.feedback_epoch else {
        return;
    };
    let diagnostics = &state.backend.diagnostics;
    if !diagnostics.feedback.is_current(epoch) {
        return;
    }
    let event = &outcome.event;
    let group = outcome.identity.as_ref().and_then(|route| {
        let object = route.account_id.as_ref().or(route.provider_id.as_ref())?;
        let session = event["thread_id"]
            .as_str()
            .or_else(|| event["session_id"].as_str())?;
        let key = json!([
            route.account_id.is_some(),
            object,
            &route.model_id,
            session,
            event["caller_id"].as_str(),
            event["turn_id"].as_str(),
        ]);
        Some(diagnostics.journal.pseudonym(&key.to_string()))
    });
    diagnostics
        .feedback
        .observe_call(epoch, event, group.as_deref());
}
