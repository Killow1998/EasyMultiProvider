use super::{Turn, TurnResult};
use crate::api::failure_response::{
    stream_failure_value_for_route, websocket_router_error_for_route,
};
use crate::app::ServerState;
use crate::services::compaction::{
    CompactionError, SummaryExecutionError, external_compaction_response,
};
use crate::services::disconnect::{DisconnectRace, UpstreamCancel};
use crate::services::events::{stream_event_activity, terminal_stream_event};
use crate::services::providers::save_learned_protocol;
use crate::services::request_outcome::RequestGuard;
use crate::util::random_hex;
use emp_state::{config::LearnedProtocol, observed_at_now};
use serde_json::Value;
use tokio::task::block_in_place;

pub(super) async fn serve_compaction(
    state: &ServerState,
    turn: &Turn,
    websocket: &mut super::ObservedWebSocket<'_>,
    monitor: &mut crate::services::disconnect::DisconnectMonitor,
) -> TurnResult {
    let started = websocket.observation.execution_started();
    let result = block_in_place(|| {
        let mut usage = RequestGuard::deferred_with_hooks(
            state,
            &turn.route,
            &turn.body,
            &turn.headers,
            None,
            "compact",
            Some(&turn.hooks),
        )
        .started_at(started)
        .transport("websocket");
        let (response, candidate) = external_compaction_response(
            state,
            &turn.route,
            &turn.body,
            &turn.headers,
            &turn.ids,
            Some(&mut UpstreamCancel::WebSocketPeer(monitor)),
            &mut usage,
        )?;
        usage.observe(&response);
        usage.finish();
        save_learned_protocol(
            state,
            LearnedProtocol::from_route(&turn.route, candidate.protocol, observed_at_now()),
        );
        Ok(response)
    });
    send_compaction(result, turn, websocket, monitor.is_interrupted()).await
}

pub(super) async fn send_compaction(
    result: Result<Value, CompactionError>,
    turn: &Turn,
    websocket: &mut super::ObservedWebSocket<'_>,
    interrupted: bool,
) -> TurnResult {
    let response = match result {
        Ok(response) => response,
        Err(error) => {
            let event = match error {
                CompactionError::Execution(SummaryExecutionError::Disconnected) => {
                    return if interrupted {
                        TurnResult::Finished
                    } else {
                        TurnResult::Closed
                    };
                }
                CompactionError::InvalidSummary(reason) => {
                    let mut event = crate::api::failure_response::emp_websocket_error(
                        502,
                        "external_compaction_failed",
                        &format!("external_compaction_failed: reason={reason}"),
                    );
                    event["error"]["failure_reason"] = reason.into();
                    event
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
            return if websocket.send_json(&event).await.is_ok() {
                TurnResult::Finished
            } else {
                TurnResult::Closed
            };
        }
    };
    match emp_router::response_json_stream_events(response, &turn.ids, false) {
        Ok(events) => {
            for mut event in events {
                if websocket
                    .send_stateless_json(&mut event, false)
                    .await
                    .is_err()
                {
                    return TurnResult::Closed;
                }
            }
        }
        Err(error) => {
            let event = websocket_router_error_for_route(&error, &turn.route);
            if websocket.send_json(&event).await.is_err() {
                return TurnResult::Closed;
            }
        }
    }
    TurnResult::Finished
}

pub(super) async fn serve_external(
    state: &ServerState,
    turn: &Turn,
    websocket: &mut super::ObservedWebSocket<'_>,
    monitor: &mut crate::services::disconnect::DisconnectMonitor,
    usage: &mut RequestGuard<'_>,
) -> TurnResult {
    let Turn {
        route,
        body: request_body,
        headers: request_headers,
        ids,
        ..
    } = turn;
    let mut sent_output = false;
    let (mut upstream, candidate) = match crate::services::external::open_stream(
        state,
        route,
        request_body,
        request_headers,
        ids,
        Some(&mut UpstreamCancel::WebSocketPeer(monitor)),
        usage,
    )
    .await
    {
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
            usage.finish();
            let _ = websocket.send_json(&event).await;
            return TurnResult::Finished;
        }
    };
    usage.websocket(websocket.observation.execution_started());
    loop {
        let polled = monitor.race(upstream.next_event()).await;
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
                let learned = if event.body["type"] == "response.completed" {
                    LearnedProtocol::from_route(route, candidate.protocol, observed_at_now())
                } else {
                    None
                };
                state
                    .backend
                    .native_websocket_connections
                    .cpa
                    .observe_error(&candidate, request_body, request_headers, &event.body);
                usage.observe(&event.body);
                block_in_place(|| {
                    crate::services::context::record_event(
                        state,
                        &candidate,
                        request_body,
                        request_headers,
                        &event.body,
                    )
                });
                sent_output |= stream_event_activity(&event.body).0;
                if websocket
                    .send_stateless_json(&mut event.body, true)
                    .await
                    .is_err()
                {
                    return TurnResult::Closed;
                }
                if terminal_stream_event(&event.body) {
                    if learned.is_some() {
                        block_in_place(|| save_learned_protocol(state, learned));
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
                    let _ = websocket.send_json(&failure).await;
                } else {
                    let _ = websocket
                        .send_json(&websocket_router_error_for_route(&error, &candidate))
                        .await;
                }
                break;
            }
        }
    }
    TurnResult::Finished
}
