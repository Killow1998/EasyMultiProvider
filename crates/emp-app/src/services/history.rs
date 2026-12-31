use crate::app::ServerState;
use crate::services::compaction::compaction_summary_body;
use crate::services::compaction::has_trailing_compaction_trigger;
use crate::services::compaction::summary_output;
use crate::util::projection_ids;
use emp_domain::ResolvedRoute;
use emp_router::RouterError;
use emp_router::protocol_candidates;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::BTreeMap;

mod checkpoints;
mod usage;
pub(crate) use usage::{Prefix, UsageWindows};

#[derive(Default, Clone, Copy)]
pub(crate) struct WindowBudget {
    pub answer_pending: bool,
    pub prior_estimate: Option<u64>,
    pub websocket_collaboration: Option<bool>,
}

pub(crate) use checkpoints::Checkpoints;

pub(crate) enum DestinationPrepareError {
    Collaboration {
        status: u16,
        code: &'static str,
        message: &'static str,
    },
    Router(RouterError),
    WebSocket(emp_router::native_http::NativeHttpError),
    ClaudeCli(crate::services::claude_cli::ClaudeCliError),
    Disconnected,
    History(&'static str),
    Context(Box<emp_context::context::ContextAssessment>),
}

#[cfg(test)]
mod claude_context_tests;

fn context_guard_body(body: &Value) -> Cow<'_, Value> {
    if has_trailing_compaction_trigger(body) {
        Cow::Owned(compaction_summary_body(body))
    } else {
        Cow::Borrowed(body)
    }
}

fn assess_destination_context(
    candidate: &ResolvedRoute,
    body: &Value,
    budget: WindowBudget,
    project: impl FnOnce(&ResolvedRoute, &Value) -> Result<Value, RouterError>,
) -> Result<emp_context::context::ContextAssessment, DestinationPrepareError> {
    if crate::services::claude_cli::selected(candidate) {
        return crate::services::claude_cli::assess_context(candidate, body)
            .map_err(DestinationPrepareError::ClaudeCli);
    }
    let payload = if let Some(plaintext) = budget.websocket_collaboration {
        emp_router::native_http::websocket_payload(
            candidate,
            body.as_object().expect("websocket request"),
            plaintext,
        )
        .map_err(DestinationPrepareError::WebSocket)?
    } else {
        project(candidate, body).map_err(DestinationPrepareError::Router)?
    };
    if budget.prior_estimate.is_some() {
        return Ok(emp_context::context::assess_with_input_estimate(
            candidate.provider.value(),
            candidate.model.value(),
            candidate.protocol.as_config_str(),
            &payload,
            budget.prior_estimate,
        ));
    }
    Ok(emp_context::context::assess(
        candidate.provider.value(),
        candidate.model.value(),
        candidate.protocol.as_config_str(),
        &payload,
    ))
}

pub(crate) fn prepare_destination_context(
    state: &ServerState,
    route: &ResolvedRoute,
    body: Value,
    incoming: &BTreeMap<String, String>,
    mut budget: WindowBudget,
    mut monitor: Option<&mut crate::services::disconnect::UpstreamCancel<'_>>,
) -> Result<Value, DestinationPrepareError> {
    if route.dialect == emp_domain::Dialect::CodexNative {
        return Ok(body);
    }
    crate::services::collaboration::validate(state, &body, incoming)?;
    let protocol =
        protocol_candidates(route)
            .into_iter()
            .next()
            .ok_or(DestinationPrepareError::History(
                "destination_protocol_missing",
            ))?;
    let candidate = route
        .with_protocol(protocol)
        .map_err(|_| DestinationPrepareError::History("destination_protocol_invalid"))?;
    let input = &body["input"];
    let has_scoped_state = emp_protocol::is_deepseek_reasoning_state(input)
        || input
            .as_array()
            .is_some_and(|items| items.iter().any(emp_protocol::is_deepseek_reasoning_state));
    let assess = |body: &Value, budget| {
        assess_destination_context(
            &candidate,
            context_guard_body(body).as_ref(),
            budget,
            |route, body| super::external::project_context_payload(state, route, body, incoming),
        )
    };
    let assessment = assess(&body, budget)?;
    let reused_usage = budget.prior_estimate.take().is_some();
    if let Some(bytes) = assessment
        .input_estimate
        .and_then(|tokens| tokens.checked_mul(4))
        .and_then(|bytes| usize::try_from(bytes).ok())
    {
        crate::util::release_large_temporary_pages(bytes);
    }
    let fit_output = |mut request: Value, assessment: &emp_context::context::ContextAssessment| {
        if candidate.model.value().get("_emp_flexible_output_limit") == Some(&Value::Bool(true))
            && let Some(cap) = assessment.output_reserve
            && (request["max_output_tokens"]
                .as_u64()
                .is_some_and(|n| n > cap)
                || (request["max_output_tokens"].is_null()
                    && candidate.protocol == emp_domain::Protocol::AnthropicMessages))
        {
            request["max_output_tokens"] = cap.into();
        }
        request
    };
    if !assessment.blocked() {
        return Ok(fit_output(body, &assessment));
    }
    let Some(safe_budget) = assessment.safe_input_limit else {
        return Err(DestinationPrepareError::Context(assessment.into()));
    };
    let answer_pending = budget.answer_pending
        && !has_trailing_compaction_trigger(&body)
        && super::request_facts::memory_kind(&body, incoming).is_none();
    let mut summary_failure = None;
    let mut summary_activity = None;
    let thread_id = body
        .as_object()
        .and_then(|root| emp_context::request_history_anchor(root, incoming).ok())
        .and_then(|anchor| anchor.thread_id);
    let vault = &state.backend.configuration.vault;
    let provider = candidate.provider.value();
    let mut identity = Sha256::new();
    for field in ["auth_mode", "api_key", "vertex"] {
        serde_json::to_writer(&mut identity, &provider.get(field))
            .expect("serialize service identity");
    }
    let identity = format!("{:x}", identity.finalize());
    let scope = thread_id.as_deref().map(|thread| {
        [
            thread,
            candidate.provider_id.as_str(),
            candidate.endpoint_fingerprint.as_str(),
            candidate.deployment_identity.as_str(),
            identity.as_str(),
            candidate.upstream_model.as_str(),
            candidate.protocol.as_config_str(),
        ]
    });
    let mut stats = emp_context::context::SummaryStats::default();
    let compacted = emp_context::context::compact_with_cache(
        &body,
        candidate.model.value(),
        safe_budget,
        scope.as_ref().map(|scope| {
            (
                state.backend.history_summaries.load(vault),
                scope.as_slice(),
            )
        }),
        &mut stats,
        has_scoped_state.then_some(emp_context::context::ScopedState {
            matches: emp_protocol::is_deepseek_reasoning_state,
            keep_in_tail: emp_router::preserves_deepseek_reasoning(&candidate),
        }),
        |request, summary_reserve| {
            assess(request, budget).is_ok_and(|assessment| {
                !assessment.blocked()
                    && (summary_reserve == 0
                        || assessment
                            .input_estimate
                            .zip(assessment.safe_input_limit)
                            .is_some_and(|(input, limit)| {
                                input.saturating_add(summary_reserve) <= limit
                            }))
            })
        },
        |summary_body| {
            let (ids, request_id) = match (projection_ids(), crate::util::random_hex(8)) {
                (Ok(ids), Ok(request_id)) => (ids, request_id),
                _ => {
                    summary_failure = Some(DestinationPrepareError::History(
                        "summary_request_id_failed",
                    ));
                    return Err(());
                }
            };
            let mut summary_headers = incoming.clone();
            summary_headers.retain(|name, _| !name.eq_ignore_ascii_case("x-emp-request-id"));
            summary_headers.insert("x-emp-request-id".into(), request_id);
            let mut usage = crate::services::request_outcome::RequestGuard::deferred(
                state,
                &candidate,
                summary_body,
                &summary_headers,
                None,
                "history_summary",
            );
            usage.track_history_route(&mut summary_activity);
            match crate::services::compaction::execute_summary_request(
                state,
                &candidate,
                summary_body,
                &summary_headers,
                &ids,
                monitor.as_deref_mut(),
                &mut usage,
            ) {
                Ok((result, _)) => {
                    usage.http_status(result.status);
                    usage.upstream_observation(&result.observation);
                    let summary = summary_output(&result.body).map_err(|reason| {
                        usage.summary_blocked_answer(answer_pending);
                        summary_failure = Some(DestinationPrepareError::History(reason));
                    });
                    usage.observe(&result.body);
                    summary
                }
                Err(error) => {
                    use crate::services::compaction::SummaryExecutionError;
                    usage.summary_blocked_answer(answer_pending);
                    summary_failure = Some(match error {
                        SummaryExecutionError::Router(error) => {
                            usage.router_error(&error);
                            DestinationPrepareError::Router(error)
                        }
                        SummaryExecutionError::ClaudeCli(error) => {
                            DestinationPrepareError::ClaudeCli(error)
                        }
                        SummaryExecutionError::Disconnected => {
                            usage.disconnected();
                            DestinationPrepareError::Disconnected
                        }
                    });
                    Err(())
                }
            }
        },
    );
    let completed_calls =
        stats.map_calls + stats.merge_calls > usize::from(stats.failed_stage.is_some());
    let resumed_batches = compacted.is_ok() && stats.batch_hits > 0;
    let saved = (scope.is_some() && (completed_calls || resumed_batches))
        .then(|| state.backend.history_summaries.save(vault));
    state.backend.diagnostics.journal.event(
        "info",
        "history_compaction",
        &serde_json::json!({
            "request_id": crate::services::observation::request::request_id(incoming),
            "summary": stats, "checkpoint_saved": saved, "reason": compacted.as_ref().err(),
            "reused_usage":reused_usage, "input_estimate": assessment.input_estimate, "safe_input_limit": safe_budget,
        }),
    );
    let compacted = compacted.map_err(|reason| {
        if reason == "compaction_unit_too_large" {
            return DestinationPrepareError::Context(Box::new(assessment.clone()));
        }
        summary_failure
            .take()
            .unwrap_or(DestinationPrepareError::History(reason))
    })?;
    let final_assessment = assess(&compacted, budget)?;
    if final_assessment.blocked() {
        return Err(DestinationPrepareError::Context(final_assessment.into()));
    }
    Ok(fit_output(compacted, &final_assessment))
}

#[cfg(test)]
mod context_guard_body_tests {
    use super::context_guard_body;
    use crate::services::compaction::COMPACTION_PROMPT;
    use serde_json::json;
    use std::borrow::Cow;

    #[test]
    fn ordinary_context_guard_borrows_the_original_body() {
        let body = json!({
            "model":"demo/model",
            "input":[{"type":"message","role":"user","content":"history"}]
        });

        assert!(matches!(
            context_guard_body(&body),
            Cow::Borrowed(guard) if std::ptr::eq(guard, &body)
        ));
    }

    #[test]
    fn compaction_context_guard_owns_the_summary_projection() {
        let body = json!({
            "model":"demo/model",
            "input":[
                {"type":"message","role":"user","content":"history"},
                {"type":"compaction_trigger"}
            ]
        });

        let Cow::Owned(guard) = context_guard_body(&body) else {
            panic!("compaction trigger must own its summary projection");
        };
        assert_eq!(guard["stream"], false);
        assert_eq!(guard["input"].as_array().unwrap().len(), 2);
        assert_eq!(guard["input"][1]["content"][0]["text"], COMPACTION_PROMPT);
        assert!(!guard.to_string().contains("compaction_trigger"));
        assert_eq!(body["input"][1]["type"], "compaction_trigger");
    }
}
