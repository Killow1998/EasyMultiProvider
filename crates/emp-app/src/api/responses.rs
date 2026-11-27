use crate::api::history_response::{PreparationOutput, prepare_http_error};
use crate::api::streaming::serve_external_stream;
use crate::api::streaming::serve_generated_response;
use crate::api::streaming::serve_native_stream;
use crate::api::streaming::{ModelSse, ObservedSse};
use crate::app::ServerState;
use crate::http::request::Request;
use crate::modules::CallHooks;
use crate::proxy::workflow::{self, ContextPreparation};
use crate::server::http::stream::BodyOutput;
use crate::server::http::{
    error::HttpReply,
    inference::{InferenceOutcome, ModelOutcome},
};
use crate::services::compaction::external_compaction_response;
use crate::services::compaction::has_trailing_compaction_trigger;
use crate::services::observation::request::{Phase, RequestObservation};
use crate::services::providers::save_learned_protocol;
use crate::services::request_preparation::{PreparedRequest, RequestOperation};
use crate::services::{disconnect::UpstreamCancel, native};
use crate::util::projection_ids;
use emp_domain::{ResolvedRoute, json_truthy};
use emp_router::ProjectionIds;
use emp_state::{config::LearnedProtocol, observed_at_now};
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) fn recursive_callback() -> InferenceOutcome {
    HttpReply::error(
        403,
        "An Aero role must use an EMP model source.",
        Some("aero_recursive_route"),
    )
    .into()
}

pub(super) fn unsupported_callback_backend() -> InferenceOutcome {
    HttpReply::error(
        403,
        "Private callbacks do not support the Claude CLI backend.",
        Some("callback_backend_unsupported"),
    )
    .into()
}

pub(crate) fn execute<'a>(
    downstream: &mut BodyOutput<'a>,
    request: Request<'_>,
    body: serde_json::Value,
    state: &'a ServerState,
    observation: &mut RequestObservation,
) -> InferenceOutcome {
    observation.body(
        body.get("reasoning"),
        body.get("input"),
        body.get("client_metadata"),
        body.get("stream"),
    );
    let incoming = request.incoming();
    let incoming = observation.headers(incoming);
    observation.phase(Phase::ResolveRoute);
    if let Some(aero) = crate::modules::aero_callback(state).route(&body) {
        if downstream.callback_cancel().is_some() {
            return recursive_callback();
        }
        return match aero {
            Ok(route) => route.relay(downstream, &body, (request, &incoming), observation, false),
            Err(unavailable) => unavailable.reply(&body, (request, &incoming), observation),
        };
    }
    let deadline =
        (!body.get("stream").is_some_and(json_truthy)).then(|| native::buffered_deadline(state));
    let PreparedRequest {
        config,
        route,
        body,
        hooks,
    } = match workflow::resolve(
        state,
        body,
        RequestOperation::Responses,
        (&incoming, downstream.buffered_cancel().as_mut()),
        deadline,
        observation,
    ) {
        Ok(prepared) => prepared,
        Err(error) => {
            return prepare_http_error(state, error, observation, PreparationOutput::Responses);
        }
    };
    let claude_cli = crate::services::claude_cli::selected(&route);
    if claude_cli && downstream.callback_cancel().is_some() {
        return unsupported_callback_backend();
    }
    state
        .backend
        .claude_turns
        .selected(&route, &body, &incoming);
    observation.phase(Phase::ValidateInput);
    if claude_cli && let Err(error) = crate::services::claude_cli::preflight_input(&body) {
        return crate::api::claude_response::http_response_for_route(&error, &route).into();
    }
    let ids = match projection_ids() {
        Ok(ids) => ids,
        Err(_) => {
            return InferenceOutcome::Buffered(HttpReply::error(
                500,
                "internal server error",
                None,
            ));
        }
    };
    let stream_requested = body.get("stream").is_some_and(json_truthy);
    let body = match ContextPreparation::begin(state, &route, &incoming, observation).prepare(
        body,
        observation,
        || downstream.upstream_cancel(),
    ) {
        Ok(body) => body,
        Err(error) => {
            let output = if stream_requested {
                PreparationOutput::Sse(downstream, &incoming)
            } else {
                PreparationOutput::Responses
            };
            return prepare_http_error(state, error, observation, output);
        }
    };
    observation.phase(Phase::Execute);
    if route.dialect != emp_domain::Dialect::CodexNative && has_trailing_compaction_trigger(&body) {
        let downstream = ObservedSse::new(downstream, observation, &incoming);
        return execute_compaction(downstream, state, &route, &body, (&incoming, &hooks), &ids)
            .into();
    }
    if claude_cli {
        let downstream = ObservedSse::new(downstream, observation, &incoming);
        return execute_claude(
            downstream,
            state,
            &route,
            &body,
            (&incoming, &hooks),
            &ids,
            stream_requested,
        )
        .into();
    }
    let native = route.dialect == emp_domain::Dialect::CodexNative;
    let streaming = body.get("stream").is_some_and(json_truthy);
    if streaming {
        let downstream = ObservedSse::new(downstream, observation, &incoming);
        return if native {
            serve_native_stream(
                downstream,
                state,
                &route,
                &config,
                &body,
                (&incoming, &hooks),
                &ids,
            )
        } else {
            serve_external_stream(downstream, state, &route, &body, (&incoming, &hooks), &ids)
        }
        .into();
    }
    if native {
        let mut monitor = downstream.buffered_cancel();
        return native::buffered(
            state,
            &route,
            &config,
            &body,
            (&incoming, &hooks),
            false,
            (
                deadline.expect("buffered Responses deadline"),
                monitor.as_mut(),
            ),
        )
        .map_or(InferenceOutcome::Closed, |result| {
            crate::api::native_response::complete_response(result).into()
        });
    }
    let cancel = downstream.callback_cancel();
    let result = match crate::services::external::complete(
        state,
        &route,
        &body,
        (&incoming, &hooks),
        &ids,
        cancel,
    ) {
        Ok(result) => result,
        Err(error) => {
            return crate::api::failure_response::external_complete_error(error).into();
        }
    };
    let body = match serde_json::to_vec(&result.body) {
        Ok(body) => body,
        Err(_) => {
            return InferenceOutcome::Buffered(HttpReply::error(
                500,
                "internal server error",
                None,
            ));
        }
    };
    HttpReply::new(result.status, body)
        .with_content_type(result.content_type)
        .into()
}

fn execute_compaction<'a>(
    downstream: ObservedSse<'_, 'a>,
    state: &'a ServerState,
    route: &ResolvedRoute,
    body: &Value,
    (incoming, hooks): (&BTreeMap<String, String>, &CallHooks),
    ids: &ProjectionIds,
) -> ModelOutcome {
    let started = std::time::Instant::now();
    let mut usage = crate::services::request_outcome::RequestGuard::deferred_with_hooks(
        state,
        route,
        body,
        incoming,
        None,
        "responses",
        Some(hooks),
    )
    .started_at(started);
    let (compacted, candidate) = if crate::services::claude_cli::selected(route) {
        let summary_body = crate::services::compaction::compaction_summary_body(body);
        let mut monitor = downstream.upstream_cancel();
        usage.track_route();
        match crate::services::claude_cli::execute_complete(
            state,
            route,
            &summary_body,
            incoming,
            monitor.as_mut().and_then(UpstreamCancel::peer),
            &mut usage,
            |_, _, _| Ok(()),
        ) {
            Ok(completion) => {
                let Some(summary) =
                    crate::services::compaction::response_output_text(&completion.response.body)
                else {
                    return ModelOutcome::Buffered(HttpReply::error(
                        502,
                        "external compaction failed",
                        Some("external_compaction_failed"),
                    ));
                };
                usage.http_status(completion.response.status);
                let compacted = match crate::services::compaction::external_compaction_from_summary(
                    body, &summary,
                ) {
                    Ok(compacted) => compacted,
                    Err(error) => {
                        return crate::api::history_response::compaction_error_response(error)
                            .into();
                    }
                };
                (compacted, completion.route)
            }
            Err(crate::services::claude_cli::ClaudeCliError::Disconnected) => {
                usage.disconnected();
                return ModelOutcome::Finished;
            }
            Err(error) => {
                if let crate::services::claude_cli::ClaudeCliError::Router(router_error) = &error {
                    usage.router_error(router_error);
                } else if matches!(
                    &error,
                    crate::services::claude_cli::ClaudeCliError::ShuttingDown
                ) {
                    usage.http_status(503);
                }
                return crate::api::claude_response::http_response_for_route(&error, route).into();
            }
        }
    } else {
        let mut monitor = downstream.upstream_cancel();
        match external_compaction_response(
            state,
            route,
            body,
            incoming,
            ids,
            monitor.as_mut(),
            &mut usage,
        ) {
            Ok(result) => result,
            Err(error) => {
                return crate::api::history_response::compaction_error_response(error).into();
            }
        }
    };
    let learned = LearnedProtocol::from_route(route, candidate.protocol, observed_at_now());
    usage.observe(&compacted);
    usage.finish();
    save_learned_protocol(state, learned);
    if body.get("stream").is_some_and(json_truthy) {
        return serve_generated_response(downstream.with_request(usage), compacted, ids);
    }
    let compacted = match serde_json::to_vec(&compacted) {
        Ok(body) => body,
        Err(_) => {
            return ModelOutcome::Buffered(HttpReply::error(500, "internal server error", None));
        }
    };
    HttpReply::new(200, compacted).into()
}

fn execute_claude<'a>(
    downstream: ObservedSse<'_, 'a>,
    state: &'a ServerState,
    route: &ResolvedRoute,
    body: &Value,
    (incoming, hooks): (&BTreeMap<String, String>, &CallHooks),
    ids: &ProjectionIds,
    stream_requested: bool,
) -> ModelOutcome {
    let started = std::time::Instant::now();
    let mut monitor = downstream.upstream_cancel();
    let usage = crate::services::request_outcome::RequestGuard::prepared(
        state,
        route,
        body,
        incoming,
        "responses",
        hooks,
    )
    .started_at(started);
    let mut downstream = downstream.with_request(usage);
    let send = |downstream: &mut ModelSse<'_, '_>, event: &Value| {
        if event["type"] == "response.created" {
            downstream.open(std::iter::empty())?;
        }
        let frame =
            crate::services::events::sse_frame(event["type"].as_str().expect("event type"), event)
                .map_err(std::io::Error::other)?;
        downstream.event(event, &[frame])
    };
    let mut live = crate::api::claude_stream::LiveText::new(ids, false);
    let completion = match crate::services::claude_cli::execute_complete(
        state,
        route,
        body,
        incoming,
        monitor.as_mut().and_then(UpstreamCancel::peer),
        &mut downstream,
        |downstream, id, text| {
            if stream_requested {
                live.push(id, text, |event| send(downstream, event))
            } else {
                Ok(())
            }
        },
    ) {
        Ok(completion) => completion,
        Err(error) => {
            let disconnected = matches!(
                error,
                crate::services::claude_cli::ClaudeCliError::Disconnected
            );
            if live.started() {
                if !disconnected {
                    let _ = send(
                        &mut downstream,
                        &crate::api::claude_response::websocket_value_for_route(&error, route),
                    );
                }
                return downstream.finish(Ok(()));
            }
            if disconnected {
                return ModelOutcome::Finished;
            }
            return crate::api::claude_response::http_response_for_route(&error, route).into();
        }
    };
    let learned = LearnedProtocol::from_route(route, completion.route.protocol, observed_at_now());
    let route = &completion.route;
    let mut response_value = completion.response.body;
    if stream_requested {
        response_value["id"] = serde_json::json!(ids.response_id());
    }
    let usage = downstream.as_mut();
    usage.candidate(route);
    usage.http_status(completion.response.status);
    usage.upstream_observation(&completion.response.observation);
    usage.observe(&response_value);
    usage.finish();
    if response_value["status"] == "completed" {
        crate::services::context::record(state, route, body, true);
    }
    save_learned_protocol(state, learned);
    if stream_requested {
        let _ = live.finish(response_value, |event| send(&mut downstream, event));
        return downstream.finish(Ok(()));
    }
    let body = serde_json::to_vec(&response_value).expect("validated Claude response");
    ModelOutcome::Buffered(
        HttpReply::new(completion.response.status, body)
            .with_content_type(completion.response.content_type),
    )
}
