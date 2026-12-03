use super::Turn;
use super::duplex::{Duplex, Message};
use crate::app::ServerState;
use crate::services::events::stream_event_activity;
use crate::services::events::terminal_stream_event;
use crate::services::native_connections::RouteKey;
use crate::services::observation::continuation::ContinuationReason;
use crate::services::{activity::ActivityGuard, native};
use crate::util::random_hex;
use emp_transport::FailureClass;
use serde_json::Value;
use std::collections::BTreeSet;
mod connection;
mod errors;
mod prefill;
use connection::{LastResponse, NativeUpstreamConnection};
use errors::native_stream_error_value_for_route;
pub(super) use errors::{native_stream_error_value, previous_response_error};

#[derive(Default)]
pub(super) struct NativeSession {
    upstream: Option<NativeUpstreamConnection>,
    http_only_routes: BTreeSet<RouteKey>,
    missing_connection: Option<(ContinuationReason, Option<u16>)>,
}

pub(super) enum NativeTurnResult<'a> {
    Finished,
    Closed,
    HttpFallback(
        Option<ActivityGuard<'a>>,
        Option<Box<crate::services::request_outcome::RequestOutcome<'a>>>,
    ),
}

impl NativeSession {
    pub(super) fn service_idle_upstream(&mut self) {
        let Some(upstream) = self.upstream.as_mut() else {
            return;
        };
        if !matches!(upstream.client.service_idle_control(), Ok(true)) {
            self.missing_connection = Some((
                ContinuationReason::UpstreamDisconnected,
                upstream.client.peer_close_code(),
            ));
            self.upstream = None;
        }
    }

    pub(super) fn serve<'a>(
        &mut self,
        state: &'a ServerState,
        turn: &Turn,
        websocket: &mut super::ObservedWebSocket<'_, '_>,
        downstream: Option<&std::net::TcpStream>,
        pending_request: &mut Option<String>,
    ) -> NativeTurnResult<'a> {
        let native_connections = &state.backend.transport.native_connections;
        let Turn {
            route,
            config,
            body: request_body,
            headers: request_headers,
            scope: request_scope,
            ..
        } = turn;
        let (mut plan, native_account) = match native::websocket_plan(
            state,
            route,
            config,
            request_body,
            request_headers,
        ) {
            Ok(plan) => plan,
            Err(error) => {
                websocket.reject(state, route, request_body, request_headers,
                    &serde_json::json!({"type":"error","status":error.status,"error":error.body["error"]}));
                return NativeTurnResult::Finished;
            }
        };
        let previous = request_body
            .get("previous_response_id")
            .and_then(Value::as_str);
        let (route_key, connected_now) = match self.prepare_connection(
            state,
            &plan,
            previous,
            websocket.observation.native_continuation(),
        ) {
            Ok(connection) => connection,
            Err(reason) => {
                websocket.reject(
                    state,
                    route,
                    request_body,
                    request_headers,
                    &previous_response_error(reason),
                );
                return NativeTurnResult::Finished;
            }
        };
        let (activity, fallback_usage) = if let Some(upstream) = self.upstream.as_mut() {
            if upstream.replay_inline_ids {
                emp_protocol::native_responses::remove_inline_input_ids(&mut plan.payload);
            }
            websocket
                .observation
                .native_continuation()
                .connection_reused = Some(!connected_now);
            if upstream.metadata(&plan, connected_now, websocket).is_err() {
                return NativeTurnResult::Closed;
            }
            let client = &mut upstream.client;
            let traffic_before = client.traffic();
            let compression = client.compression_enabled();
            let Some(mut duplex) = downstream.and_then(|socket| Duplex::new(client, socket).ok())
            else {
                websocket
                    .inner
                    .close(1011, "websocket readiness setup failed");
                return NativeTurnResult::Closed;
            };
            let mut usage = crate::services::request_outcome::RequestOutcome::new(
                state,
                route,
                request_body,
                request_headers,
                None,
                "responses",
            )
            .started_at(websocket.observation.execution_started())
            .transport("websocket");
            usage.native_credentials(route, &plan.headers, native_account.as_deref());
            let activity = state.backend.activity.begin(
                crate::services::activity::ActivityIdentity::from_route(route),
            );
            let payload = if let Some(prefill) = prefill::Prefill::plan(&plan.payload, &plan.url) {
                let result = prefill.run(client, &mut duplex, websocket, pending_request);
                websocket.observation.native_continuation().traffic(
                    traffic_before,
                    client.traffic(),
                    compression,
                );
                websocket.observation.native_continuation().peer_close_code =
                    client.peer_close_code();
                match result {
                    Ok(payload) => std::borrow::Cow::Owned(payload),
                    Err(prefill::PrefillError::Disconnected) => {
                        usage.disconnected();
                        return NativeTurnResult::Closed;
                    }
                    Err(error) => {
                        if matches!(&error, prefill::PrefillError::Transport(_)) {
                            native_connections.defer(route_key.clone());
                        }
                        error.report(route, websocket, &mut usage);
                        self.upstream = None;
                        return NativeTurnResult::Finished;
                    }
                }
            } else {
                std::borrow::Cow::Borrowed(&plan.payload)
            };
            usage.dispatch();
            if let Err(error) = client.send_json(&payload) {
                websocket.observation.native_continuation().transport_error =
                    Some(error.to_string());
                if previous.is_none() {
                    native_connections.defer(route_key.clone());
                }
                websocket.observation.native_continuation().traffic(
                    traffic_before,
                    client.traffic(),
                    compression,
                );
                websocket.observation.native_continuation().reason =
                    Some(ContinuationReason::UpstreamDisconnected);
                self.upstream = None;
                let id = format!("resp_{}", random_hex(16).unwrap_or_else(|_| "0".repeat(32)));
                let error = native_stream_error_value_for_route(
                    502,
                    FailureClass::Network,
                    Some("network"),
                    &id,
                    route,
                    false,
                );
                usage.observe(&error);
                let _ = websocket.send_json(&error);
                return NativeTurnResult::Finished;
            }
            let mut terminal = false;
            let mut projected_error = false;
            let mut received_upstream_event = false;
            let mut delivered_output = false;
            let mut replay_allowed = true;
            let mut connection_expired = false;
            loop {
                let message = match duplex.next(client, websocket.inner, pending_request.is_none())
                {
                    Ok(Some(message)) => message,
                    Ok(None) => break,
                    Err(error) => {
                        websocket.observation.native_continuation().transport_error =
                            Some(error.to_string());
                        break;
                    }
                };
                websocket.observation.native_continuation().traffic(
                    traffic_before,
                    client.traffic(),
                    compression,
                );
                let mut event = match message {
                    Message::Upstream(event) => event,
                    Message::DownstreamClosed => {
                        usage.disconnected();
                        return NativeTurnResult::Closed;
                    }
                    Message::Downstream(text) => {
                        if serde_json::from_str::<Value>(&text)
                            .ok()
                            .is_some_and(|value| value["type"] == "response.interrupt")
                        {
                            if let Err(error) = client.send_text(&text) {
                                websocket.observation.native_continuation().transport_error =
                                    Some(error.to_string());
                                break;
                            }
                            state.backend.diagnostics.journal.event("info", "websocket_control", &serde_json::json!({
                                "type":"response.interrupt", "forwarded":true,
                                "request_id":crate::services::observation::request::request_id(request_headers)
                            }));
                        } else {
                            *pending_request = Some(text);
                        }
                        continue;
                    }
                };
                if replay_allowed
                    && emp_protocol::native_responses::persisted_input_lookup_rejected(&event)
                {
                    let mut retry_payload = payload.as_ref().clone();
                    if emp_protocol::native_responses::remove_inline_input_ids(&mut retry_payload)
                        > 0
                    {
                        replay_allowed = false;
                        upstream.replay_inline_ids = true;
                        usage.native_retry(emp_router::native_http::NativeRetryDecision {
                            reason: emp_router::native_http::NativeRetryReason::InlineInputReplay,
                            status: 400,
                            retry: true,
                        });
                        usage.dispatch();
                        if let Err(error) = client.send_json(&retry_payload) {
                            websocket.observation.native_continuation().transport_error =
                                Some(error.to_string());
                            break;
                        }
                        continue;
                    }
                }
                replay_allowed &= matches!(
                    event["type"].as_str(),
                    Some("response.metadata" | "codex.response.metadata" | "codex.rate_limits")
                );
                received_upstream_event = true;
                emp_router::normalize_upstream_error_event(&mut event);
                connection_expired = event["error"]["code"] == "websocket_connection_limit_reached"
                    || event["response"]["error"]["code"] == "websocket_connection_limit_reached";
                if event["error"]["code"] == "previous_response_not_found"
                    || event["response"]["error"]["code"] == "previous_response_not_found"
                {
                    websocket.observation.native_continuation().reason =
                        Some(ContinuationReason::UpstreamRecoveryRequired);
                }
                usage.raw_event(&event);
                let event = match plan.project_event(&event) {
                    Ok(event) => event,
                    Err(error) => {
                        let event = serde_json::json!({
                            "type":"error",
                            "status":error.status,
                            "error":error.body["error"]
                        });
                        usage.observe(&event);
                        let _ = websocket.send_json(&event);
                        projected_error = true;
                        break;
                    }
                };
                usage.observe_upstream(&event);
                if request_body.get("generate") != Some(&Value::Bool(false))
                    && crate::services::context::outcome(&event) == Some(true)
                {
                    crate::services::context::record_payload(state, route, &plan.payload, true);
                }
                terminal = terminal_stream_event(&event);
                if websocket.send_upstream_json(&event).is_err() {
                    return NativeTurnResult::Closed;
                }
                delivered_output |= stream_event_activity(&event).0;
                if terminal {
                    if event["type"] == "response.completed"
                        || (event["type"] == "response.incomplete"
                            && event["response"]["incomplete_details"]["reason"] == "interrupted")
                    {
                        upstream.last_response =
                            event["response"]["id"].as_str().map(|id| LastResponse {
                                id: id.to_owned(),
                                scope: request_scope.clone(),
                            });
                    }
                    break;
                }
            }
            websocket.observation.native_continuation().traffic(
                traffic_before,
                client.traffic(),
                compression,
            );
            let peer_close_code = client.peer_close_code();
            websocket.observation.native_continuation().peer_close_code = peer_close_code;
            if terminal {
                if connection_expired {
                    self.upstream = None;
                }
                return NativeTurnResult::Finished;
            }
            self.upstream = None;
            if projected_error {
                return NativeTurnResult::Finished;
            }
            if previous.is_none() || peer_close_code == Some(1009) {
                native_connections.defer(route_key);
            }
            if !received_upstream_event && peer_close_code == Some(1009) && previous.is_none() {
                (Some(activity), Some(Box::new(usage)))
            } else {
                let reason = ContinuationReason::UpstreamDisconnected;
                websocket.observation.native_continuation().reason = Some(reason);
                let event = if previous.is_some() && !received_upstream_event {
                    previous_response_error(reason)
                } else {
                    let id = format!("resp_{}", random_hex(16).unwrap_or_else(|_| "0".repeat(32)));
                    native_stream_error_value_for_route(
                        502,
                        FailureClass::StreamIncomplete,
                        Some("stream_incomplete"),
                        &id,
                        route,
                        delivered_output,
                    )
                };
                usage.observe(&event);
                let _ = websocket.send_json(&event);
                return NativeTurnResult::Finished;
            }
        } else {
            (None, None)
        };
        self.missing_connection = Some((ContinuationReason::IncrementalFallbackUnavailable, None));
        websocket.observation.native_continuation().http_fallback = true;
        NativeTurnResult::HttpFallback(activity, fallback_usage)
    }
}
