//! HTTP/SSE fallback and external streams delivered through the downstream WebSocket.
use super::{Turn, TurnResult};
use crate::api::failure_response::{
    stream_failure_value, stream_failure_value_for_route, websocket_router_error,
    websocket_router_error_for_route,
};
use crate::app::ServerState;
use crate::services::compaction::{
    CompactionError, SummaryExecutionError, external_compaction_response,
};
use crate::services::disconnect::DisconnectRace;
use crate::services::events::{stream_event_activity, terminal_stream_event};
use crate::services::{activity::ActivityGuard, native};
use crate::util::random_hex;
use serde_json::Value;

pub(super) fn serve_compaction(
    state: &ServerState,
    turn: &Turn,
    websocket: &mut super::ObservedWebSocket<'_, '_>,
    monitor: &mut crate::services::disconnect::DisconnectMonitor,
) -> TurnResult {
    let mut usage = crate::services::request_outcome::RequestOutcome::new(
        state,
        &turn.route,
        &turn.body,
        &turn.headers,
        None,
        "compact",
    )
    .started_at(websocket.observation.execution_started())
    .transport("websocket");
    let (response, candidate) = match external_compaction_response(
        state,
        &turn.route,
        &turn.body,
        &turn.headers,
        &turn.ids,
        Some(monitor),
        &mut usage,
    ) {
        Ok(result) => result,
        Err(error) => {
            let event = match error {
                CompactionError::Execution(SummaryExecutionError::Disconnected) => {
                    return if websocket.interrupted() {
                        TurnResult::Finished
                    } else {
                        TurnResult::Closed
                    };
                }
                CompactionError::InvalidSummary(reason) => {
                    crate::api::failure_response::emp_websocket_error(
                        502,
                        "external_compaction_failed",
                        &format!("external_compaction_failed: reason={reason}"),
                    )
                }
                CompactionError::Route(error) => crate::api::failure_response::emp_websocket_error(
                    error.status(),
                    "router_error",
                    &error.to_string(),
                ),
                CompactionError::Execution(SummaryExecutionError::Router(error)) => {
                    websocket_router_error_for_route(&error, &turn.route)
                }
                CompactionError::Execution(SummaryExecutionError::ClaudeCli(error)) => {
                    crate::api::claude_response::websocket_value_for_route(&error, &turn.route)
                }
            };
            let _ = websocket.send_json(&event);
            return TurnResult::Finished;
        }
    };
    usage.observe(&response);
    usage.finish();
    crate::services::providers::persist_protocol_observation(state, &candidate);
    let events = match emp_router::response_json_stream_events(response, &turn.ids, false) {
        Ok(events) => events,
        Err(error) => {
            let _ = websocket.send_json(&websocket_router_error_for_route(&error, &turn.route));
            return TurnResult::Finished;
        }
    };
    for event in events {
        if websocket.send_json(&event).is_err() {
            return TurnResult::Closed;
        }
    }
    TurnResult::Finished
}

pub(super) fn serve_native(
    state: &ServerState,
    turn: &Turn,
    websocket: &mut super::ObservedWebSocket<'_, '_>,
    monitor: &mut crate::services::disconnect::DisconnectMonitor,
    mut native_turn_activity: Option<ActivityGuard<'_>>,
    previous_usage: Option<crate::services::request_outcome::RequestOutcome<'_>>,
) -> TurnResult {
    let Turn {
        route,
        config,
        body: request_body,
        headers: request_headers,
        ids,
        ..
    } = turn;
    let mut sent_output = false;
    let _activity_guard = native_turn_activity.take().unwrap_or_else(|| {
        state
            .backend
            .activity
            .begin(crate::services::activity::ActivityIdentity::from_route(
                route,
            ))
    });
    let (mut upstream, usage) = match native::open_stream_result(
        state,
        route,
        config,
        request_body,
        request_headers,
        ids,
        previous_usage,
    ) {
        Ok(stream) => stream,
        Err(error) => {
            let _=websocket.send_json(&serde_json::json!({"type":"error","status":error.status,"error":error.body["error"]}));
            return TurnResult::Finished;
        }
    };
    let state_headers = upstream
        .headers
        .iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("x-models-etag"))
        .map(|(name, value)| (name.clone(), Value::String(value.clone())))
        .collect::<serde_json::Map<_, _>>();
    if !state_headers.is_empty()
        && websocket
            .send_json(&serde_json::json!({"type":"response.metadata","headers":state_headers}))
            .is_err()
    {
        return TurnResult::Closed;
    }
    let mut usage = usage
        .started_at(websocket.observation.execution_started())
        .transport("websocket");
    loop {
        let polled = crate::services::disconnect::raced(
            &state.backend.transport.runtime,
            Some(monitor),
            upstream.next_event(),
        );
        match polled {
            DisconnectRace::Disconnected => {
                if websocket.interrupted() {
                    usage.interrupted();
                    return TurnResult::Finished;
                }
                usage.disconnected();
                return TurnResult::Closed;
            }
            DisconnectRace::Ready(Ok(Some(mut event))) => {
                usage.upstream_observation(&upstream.observation);
                usage.observe(&event.body);
                crate::services::context::record_event(state, route, request_body, &event.body);
                sent_output |= stream_event_activity(&event.body).0;
                if websocket
                    .send_stateless_json(&mut event.body, true)
                    .is_err()
                {
                    return TurnResult::Closed;
                }
                if terminal_stream_event(&event.body) {
                    break;
                }
            }
            DisconnectRace::Ready(Ok(None)) => break,
            DisconnectRace::Ready(Err(error)) => {
                usage.router_error(&error);
                if sent_output {
                    let id = format!("resp_{}", random_hex(16).unwrap_or_else(|_| "0".repeat(32)));
                    let failure = stream_failure_value(&error, &id);
                    let _ = websocket.send_json(&failure);
                } else {
                    let _ = websocket.send_json(&websocket_router_error(&error));
                }
                break;
            }
        }
    }
    TurnResult::Finished
}

pub(super) fn serve_external(
    state: &ServerState,
    turn: &Turn,
    websocket: &mut super::ObservedWebSocket<'_, '_>,
    monitor: &mut crate::services::disconnect::DisconnectMonitor,
) -> TurnResult {
    let Turn {
        route,
        body: request_body,
        headers: request_headers,
        ids,
        ..
    } = turn;
    let mut sent_output = false;
    let _activity_guard =
        state
            .backend
            .activity
            .begin(crate::services::activity::ActivityIdentity::from_route(
                route,
            ));
    let (mut upstream, candidate, usage) = match crate::services::external::open_stream(
        state,
        route,
        request_body,
        request_headers,
        ids,
        Some(monitor),
    ) {
        Ok(result) => result,
        Err(error) => {
            if matches!(
                error,
                crate::services::external::ExternalRequestError::Disconnected
            ) {
                return if websocket.interrupted() {
                    TurnResult::Finished
                } else {
                    TurnResult::Closed
                };
            }
            let event = crate::api::failure_response::external_websocket_error(error);
            let _ = websocket.send_json(&event);
            return TurnResult::Finished;
        }
    };
    let mut usage = usage
        .started_at(websocket.observation.execution_started())
        .transport("websocket");
    loop {
        let polled = crate::services::disconnect::raced(
            &state.backend.transport.runtime,
            Some(monitor),
            upstream.next_event(),
        );
        usage.upstream_observation(&upstream.observation);
        match polled {
            DisconnectRace::Disconnected => {
                if websocket.interrupted() {
                    usage.interrupted();
                    return TurnResult::Finished;
                }
                usage.disconnected();
                return TurnResult::Closed;
            }
            DisconnectRace::Ready(Ok(Some(mut event))) => {
                usage.observe(&event.body);
                crate::services::context::record_event(
                    state,
                    &candidate,
                    request_body,
                    &event.body,
                );
                sent_output |= stream_event_activity(&event.body).0;
                if websocket
                    .send_stateless_json(&mut event.body, true)
                    .is_err()
                {
                    return TurnResult::Closed;
                }
                if terminal_stream_event(&event.body) {
                    if event.body["type"] == "response.completed" {
                        crate::services::providers::persist_protocol_observation(state, &candidate);
                    }
                    break;
                }
            }
            DisconnectRace::Ready(Ok(None)) => break,
            DisconnectRace::Ready(Err(error)) => {
                usage.router_error(&error);
                if sent_output {
                    let id = format!("resp_{}", random_hex(16).unwrap_or_else(|_| "0".repeat(32)));
                    let failure = stream_failure_value_for_route(&error, &id, &candidate, true);
                    let _ = websocket.send_json(&failure);
                } else {
                    let _ =
                        websocket.send_json(&websocket_router_error_for_route(&error, &candidate));
                }
                break;
            }
        }
    }
    TurnResult::Finished
}
