use super::Turn;
use super::socket::{ClientRequest, Downstream, DownstreamEvent, PendingTurns};
use crate::app::ServerState;
use crate::services::compaction;
use crate::services::events::stream_event_activity;
use crate::services::events::terminal_stream_event;
use crate::services::native_connections::{RouteKey, TransportState};
use crate::services::observation::continuation::ContinuationReason;
use crate::services::{native, request_outcome::RequestGuard};
use crate::util::random_hex;
use emp_transport::{AsyncClientWebSocket, ClientWebSocketError, FailureClass, WebSocketEvent};
use serde_json::Value;
use std::{collections::BTreeSet, io};
use tokio::time::Instant;
mod connection;
mod errors;

use connection::{LastResponse, NativeUpstreamConnection};
use errors::native_stream_error_value_for_route;
pub(super) use errors::{native_stream_error_value, previous_response_error};

#[derive(Default)]
pub(super) struct NativeSession {
    upstream: Option<NativeUpstreamConnection>,
    http_only_routes: BTreeSet<RouteKey>,
    pub(super) pending_request: PendingTurns,
    missing_connection: Option<(ContinuationReason, Option<u16>)>,
}

pub(super) enum NativeTurnResult {
    Finished,
    Closed,
    HttpFallback,
}

impl NativeSession {
    pub(super) async fn close_upstream(&mut self) {
        NativeUpstreamConnection::close(&mut self.upstream).await;
    }

    pub(super) async fn read_idle_upstream(
        &mut self,
    ) -> Result<WebSocketEvent, ClientWebSocketError> {
        match self.upstream.as_mut() {
            Some(upstream) => upstream.client.read_idle().await,
            None => std::future::pending().await,
        }
    }

    pub(super) async fn finish_idle_read(
        &mut self,
        event: Result<WebSocketEvent, ClientWebSocketError>,
    ) {
        let upstream = self
            .upstream
            .as_mut()
            .expect("idle read requires an upstream socket");
        if let Ok(WebSocketEvent::Ping(payload)) = event
            && upstream.client.send_pong(&payload).await.is_ok()
        {
            return;
        }
        self.missing_connection = Some((
            ContinuationReason::UpstreamDisconnected,
            upstream.client.peer_close_code(),
        ));
        self.close_upstream().await;
    }

    pub(super) async fn serve(
        &mut self,
        state: &std::sync::Arc<ServerState>,
        turn: &Turn,
        websocket: &mut super::ObservedWebSocket<'_>,
    ) -> NativeTurnResult {
        let native_connections = &state.backend.native_websocket_connections;
        let Turn {
            route,
            config,
            body: request_body,
            headers: request_headers,
            scope: request_scope,
            hooks,
            ..
        } = turn;
        let portable = route.dialect != emp_domain::Dialect::CodexNative
            && compaction::has_trailing_compaction_trigger(request_body);
        let summary = portable.then(|| {
            let mut summary = compaction::compaction_summary_body(request_body);
            summary["previous_response_id"] = request_body["previous_response_id"].clone();
            summary
        });
        let payload = summary.as_ref().unwrap_or(request_body);
        let (plan, identity) = match tokio::task::block_in_place(|| {
            native::websocket_plan(state, route, config, payload, request_headers)
        }) {
            Ok(plan) => plan,
            Err(error) => {
                websocket.reject(state, route, request_body, request_headers, hooks,
                    &serde_json::json!({"type":"error","status":error.status,"error":error.body["error"]})).await;
                return NativeTurnResult::Finished;
            }
        };
        use crate::{
            modules::{AccessContext, AccessOperation, module_policy},
            server::disconnect::UpstreamCancel,
        };
        let (control, mut monitor) = super::control::TurnControl::start(
            state,
            websocket,
            std::mem::take(&mut self.pending_request),
        );
        let checked = module_policy(state)
            .check_outbound(
                route,
                AccessOperation::Websocket,
                identity.clone(),
                plan.payload["service_tier"].as_str(),
                AccessContext::new(
                    request_headers,
                    Some(&mut UpstreamCancel::WebSocketPeer(&mut monitor)),
                )
                .with_hooks(hooks),
            )
            .await;
        if matches!(
            control
                .finish_access(websocket, &mut self.pending_request, &monitor)
                .await,
            super::TurnResult::Closed
        ) {
            return NativeTurnResult::Closed;
        }
        if monitor.is_interrupted() {
            return NativeTurnResult::Finished;
        }
        let attachment = match checked {
            Ok(attachment) => attachment,
            Err(error) => {
                websocket.reject(state, route, request_body, request_headers, hooks,
                    &serde_json::json!({"type":"error","status":error.status,"error":error.body["error"]})).await;
                return NativeTurnResult::Finished;
            }
        };
        let report = |status| {
            if request_body.get("generate") != Some(&Value::Bool(false)) {
                native_connections.observe(&route.provider_id, request_scope.0.as_deref(), status);
            }
        };
        let previous = request_body
            .get("previous_response_id")
            .and_then(Value::as_str);
        let cpa = crate::services::native_connections::CpaTurn::identify(
            route,
            request_body,
            request_headers,
        );
        if let Some(turn) = cpa {
            match native_connections.cpa.retry_over_http(turn) {
                Err(error) => {
                    let event = crate::api::failure_response::websocket_router_error_for_route(
                        &error, route,
                    );
                    websocket
                        .reject(state, route, request_body, request_headers, hooks, &event)
                        .await;
                    return NativeTurnResult::Finished;
                }
                Ok(true) if previous.is_none() => {
                    report(TransportState::HttpFallback);
                    websocket.observation.native_continuation().http_fallback = true;
                    return NativeTurnResult::HttpFallback;
                }
                _ => {}
            }
        }
        let (route_key, connected_now) = match self
            .prepare_connection(
                state,
                &plan,
                previous,
                websocket.observation.native_continuation(),
            )
            .await
        {
            Ok(connection) => connection,
            Err(reason) => {
                if matches!(reason, ContinuationReason::UpstreamDisconnected) {
                    report(TransportState::Interrupted);
                }
                websocket
                    .reject(
                        state,
                        route,
                        request_body,
                        request_headers,
                        hooks,
                        &previous_response_error(reason),
                    )
                    .await;
                return NativeTurnResult::Finished;
            }
        };
        let Self {
            upstream: native_upstream,
            pending_request,
            missing_connection,
            ..
        } = self;
        if let Some(upstream) = native_upstream.as_mut() {
            websocket
                .observation
                .native_continuation()
                .connection_reused = Some(!connected_now);
            if upstream
                .metadata(&plan, connected_now, websocket)
                .await
                .is_err()
            {
                return NativeTurnResult::Closed;
            }
            let client = &mut upstream.client;
            let traffic_before = client.traffic();
            let compression = client.compression_enabled();
            let mut usage = RequestGuard::prepared(
                state,
                route,
                request_body,
                request_headers,
                if portable { "compact" } else { "responses" },
                hooks,
            )
            .started_at(websocket.observation.execution_started())
            .transport("websocket");
            let native = route.dialect == emp_domain::Dialect::CodexNative;
            if native {
                usage.native_credentials(route, &plan.headers, identity.as_deref());
            }
            usage.access_usage(attachment);
            usage.dispatch();
            if let Err(error) =
                upload(state, client, websocket, pending_request, &plan.payload).await
            {
                let error = match error {
                    UploadError::Transport(error) => error,
                    UploadError::Disconnected => {
                        usage.disconnected();
                        *native_upstream = None;
                        return NativeTurnResult::Closed;
                    }
                    UploadError::Draining => {
                        usage.drained();
                        *native_upstream = None;
                        return NativeTurnResult::Closed;
                    }
                };
                report(TransportState::Interrupted);
                websocket.observation.native_continuation().transport_error =
                    Some(error.to_string());
                websocket.observation.native_continuation().traffic(
                    traffic_before,
                    client.traffic(),
                    compression,
                );
                websocket.observation.native_continuation().reason =
                    Some(ContinuationReason::UpstreamDisconnected);
                NativeUpstreamConnection::close(native_upstream).await;
                if previous.is_some() && !native {
                    let reason = ContinuationReason::UpstreamDisconnected;
                    websocket.observation.native_continuation().reason = Some(reason);
                    let error = previous_response_error(reason);
                    usage.observe(&error);
                    let _ = websocket.send_json(&error).await;
                    return NativeTurnResult::Finished;
                }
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
                let _ = websocket.send_json(&error).await;
                return NativeTurnResult::Finished;
            }
            let mut terminal = false;
            let mut projected_error = false;
            let mut received_upstream_event = false;
            let mut delivered_output = false;
            let mut summary_items = Vec::new();
            let mut before_generation = true;
            let mut connection_expired = false;
            loop {
                let message =
                    match next_message(state, client, websocket.inner, pending_request).await {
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
                    Message::ServerDraining => {
                        usage.drained();
                        return NativeTurnResult::Closed;
                    }
                    Message::Interrupt(ClientRequest(text, _)) => {
                        if let Err(error) = client.send_text(&text).await {
                            websocket.observation.native_continuation().transport_error =
                                Some(error.to_string());
                            break;
                        }
                        state.backend.diagnostics.journal.event("info", "websocket_control", &serde_json::json!({
                            "type":"response.interrupt", "forwarded":true,
                            "request_id":crate::services::observation::request::request_id(request_headers)
                        }));
                        continue;
                    }
                };
                if !native
                    && before_generation
                    && previous.is_some()
                    && errors::cpa_rejected_continuation(&event)
                {
                    upstream.stateless = true;
                    native_connections.unsupported_continuation(route_key.clone());
                    event = previous_response_error(ContinuationReason::UpstreamRecoveryRequired);
                }
                before_generation &= matches!(
                    event["type"].as_str(),
                    Some("response.metadata" | "codex.response.metadata" | "codex.rate_limits")
                );
                received_upstream_event = true;
                native_connections
                    .cpa
                    .observe_error(route, request_body, request_headers, &event);
                emp_router::normalize_upstream_error_event(&mut event);
                connection_expired = event["error"]["code"] == "websocket_connection_limit_reached"
                    || event["response"]["error"]["code"] == "websocket_connection_limit_reached";
                if event["error"]["code"] == "previous_response_not_found"
                    || event["response"]["error"]["code"] == "previous_response_not_found"
                {
                    upstream.last_response = None;
                    websocket.observation.native_continuation().reason =
                        Some(ContinuationReason::UpstreamRecoveryRequired);
                }
                usage.raw_event(&event);
                let mut event = match plan.project_event(&event) {
                    Ok(event) => event,
                    Err(error) => {
                        let event = serde_json::json!({
                            "type":"error",
                            "status":error.status,
                            "error":error.body["error"]
                        });
                        usage.observe(&event);
                        let _ = websocket.send_json(&event).await;
                        projected_error = true;
                        break;
                    }
                };
                usage.observe_upstream(&event);
                terminal = terminal_stream_event(&event);
                if portable {
                    if event["type"] == "response.output_item.done"
                        && event["item"]["type"] == "message"
                    {
                        summary_items.push(event["item"].take());
                    }
                    if !terminal {
                        continue;
                    }
                    upstream.last_response = None;
                    if event["type"] == "response.completed"
                        || event["type"] == "response.incomplete"
                            && event["response"]["incomplete_details"]["reason"] != "interrupted"
                    {
                        let response = &mut event["response"];
                        if response["output"].as_array().is_none_or(Vec::is_empty) {
                            response["output"] = Value::Array(summary_items);
                        }
                        let result = compaction::external_compaction_result(request_body, response);
                        if matches!(
                            super::http_stream::send_compaction(result, turn, websocket, false)
                                .await,
                            super::TurnResult::Closed
                        ) {
                            return NativeTurnResult::Closed;
                        }
                        break;
                    }
                }
                let sent = if upstream.stateless {
                    websocket.send_stateless_json(&mut event, true).await
                } else {
                    websocket.send_upstream_json(&event).await
                };
                if sent.is_err() {
                    return NativeTurnResult::Closed;
                }
                delivered_output |= stream_event_activity(&event).0;
                if terminal {
                    if !upstream.stateless
                        && (event["type"] == "response.completed"
                            || (event["type"] == "response.incomplete"
                                && event["response"]["incomplete_details"]["reason"]
                                    == "interrupted"))
                    {
                        upstream.last_response = event["response"]["id"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .map(|id| LastResponse {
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
                report(TransportState::Connected);
                if connection_expired {
                    NativeUpstreamConnection::close(native_upstream).await;
                }
                return NativeTurnResult::Finished;
            }
            NativeUpstreamConnection::close(native_upstream).await;
            if projected_error {
                return NativeTurnResult::Finished;
            }
            if native && peer_close_code == Some(1009) {
                report(TransportState::Interrupted);
                usage.disconnected();
                websocket
                    .inner
                    .close(1009, "Upstream message too large")
                    .await;
                return NativeTurnResult::Closed;
            }
            if !received_upstream_event
                && previous.is_none()
                && let Some(turn) = cpa
            {
                native_connections.cpa.interrupted(turn);
            }
            report(TransportState::Interrupted);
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
            let _ = websocket.send_json(&event).await;
            return NativeTurnResult::Finished;
        }
        if route.dialect == emp_domain::Dialect::CodexNative {
            report(TransportState::Interrupted);
            let status = websocket
                .observation
                .native_continuation()
                .handshake_status
                .unwrap_or(502);
            let event = serde_json::json!({"type":"error","status":status,"error":{"code":"websocket_connection_failed","message":"Codex WebSocket connection failed"}});
            websocket
                .reject(state, route, request_body, request_headers, hooks, &event)
                .await;
            return NativeTurnResult::Finished;
        }
        *missing_connection = Some((ContinuationReason::IncrementalFallbackUnavailable, None));
        report(TransportState::HttpFallback);
        websocket.observation.native_continuation().http_fallback = true;
        NativeTurnResult::HttpFallback
    }
}

enum UploadError {
    Disconnected,
    Draining,
    Transport(io::Error),
}

async fn upload(
    state: &ServerState,
    client: &mut AsyncClientWebSocket,
    websocket: &mut super::ObservedWebSocket<'_>,
    pending: &mut PendingTurns,
    payload: &Value,
) -> Result<(), UploadError> {
    let start = Instant::now();
    let send = client.send_json_with_timeout(payload, None);
    tokio::pin!(send);
    let result = loop {
        tokio::select! {
            biased;
            _ = super::wait_for_drain(state) => {
                websocket.inner.close(1001, "EMP connection is draining").await;
                break Err(UploadError::Draining);
            }
            result = &mut send => break result.map_err(|error| UploadError::Transport(io::Error::other(error))),
            event = websocket.inner.read(), if pending.can_read() => {
                match websocket.inner.finish_read(event).await {
                    DownstreamEvent::Text(request) if request.is_interrupt() => pending.interrupt=Some(request),
                    DownstreamEvent::Text(request) => pending.push(request),
                    DownstreamEvent::Control => {}
                    DownstreamEvent::Closed => break Err(UploadError::Disconnected),
                }
            }
        }
    };
    if result.is_err() {
        pending.interrupt = None;
    }
    *websocket
        .observation
        .native_continuation()
        .upload_ms
        .get_or_insert(0) += start.elapsed().as_millis() as u64;
    result
}

enum Message {
    Upstream(Value),
    Interrupt(ClientRequest),
    DownstreamClosed,
    ServerDraining,
}

async fn next_message(
    state: &ServerState,
    client: &mut AsyncClientWebSocket,
    downstream: &Downstream,
    pending: &mut PendingTurns,
) -> io::Result<Option<Message>> {
    if let Some(request) = pending.interrupt.take() {
        return Ok(Some(Message::Interrupt(request)));
    }
    loop {
        tokio::select! {
            biased;
            _ = super::wait_for_drain(state) => {
                downstream.close(1001, "EMP connection is draining").await;
                return Ok(Some(Message::ServerDraining));
            }
            event = downstream.read(), if pending.can_read() => {
                match downstream.finish_read(event).await {
                    DownstreamEvent::Text(request) => {
                        if request.is_interrupt() {
                            return Ok(Some(Message::Interrupt(request)));
                        }
                        pending.push(request);
                    }
                    DownstreamEvent::Control => {}
                    DownstreamEvent::Closed => return Ok(Some(Message::DownstreamClosed)),
                }
            }
            event = client.read() => match event {
                Ok(WebSocketEvent::Text(text)) => {
                    if let Ok(value @ Value::Object(_)) = serde_json::from_str(&text) {
                        return Ok(Some(Message::Upstream(value)));
                    }
                }
                Ok(WebSocketEvent::Ping(payload)) => {
                    client.send_pong(&payload).await.map_err(io::Error::other)?;
                }
                Ok(WebSocketEvent::Closed { .. }) => {
                    client.close(1000, "").await;
                    return Ok(None);
                }
                Err(error) => {
                    client.close(1000, "").await;
                    return Err(io::Error::other(error));
                }
            }
        }
    }
}
