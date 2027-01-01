use super::Turn;
use super::socket::{ClientRequest, Downstream, DownstreamEvent, PendingTurns};
use crate::app::ServerState;
use crate::services::compaction;
use crate::services::events::stream_event_activity;
use crate::services::events::terminal_stream_event;
use crate::services::native_connections::{RouteKey, TransportState};
use crate::services::observation::continuation::{
    ContinuationReason, UpstreamClosePhase, UpstreamControl, UpstreamControls,
};
use crate::services::{native, request_outcome::RequestGuard};
use crate::util::random_hex;
use emp_transport::{
    AsyncClientWebSocket, ClientWebSocketError, FailureClass, UploadReply, WebSocketEvent,
    WebSocketPeerClose, WebSocketUpload,
};
use serde::Deserialize;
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
    missing_connection: Option<(ContinuationReason, Option<WebSocketPeerClose>)>,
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
            Some(upstream) if upstream.native => upstream.client.read_socket().await,
            Some(upstream) => upstream.client.read_idle().await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn idle_close_code(
        &self,
        event: &Result<WebSocketEvent, ClientWebSocketError>,
        journal: &emp_storage::diagnostics::Journal,
    ) -> Option<u16> {
        let upstream = self.upstream.as_ref()?;
        if !upstream.native {
            return None;
        }
        let last_response = upstream.last_response.as_ref()?;
        let code = match event {
            Ok(WebSocketEvent::Closed { code, .. }) => Some(code.unwrap_or(1001)),
            Err(_) => Some(1011),
            _ => None,
        }?;
        let close = upstream.client.peer_close();
        journal.event(
            "info",
            "websocket_upstream_idle_close",
            &serde_json::json!({
                "upstream_close_phase": UpstreamClosePhase::BeforeUpload,
                "prior_was_prewarm": last_response.prewarm,
                "peer_close_code": close.map(|close| close.code),
                "peer_close_has_reason": close.map(|close| close.has_reason),
            }),
        );
        Some(code)
    }

    pub(super) async fn finish_idle_read(
        &mut self,
        event: Result<WebSocketEvent, ClientWebSocketError>,
        downstream: &Downstream,
        codex: bool,
    ) -> Result<(), emp_transport::WebSocketError> {
        match event {
            Ok(WebSocketEvent::Text(text)) => {
                if let Some(kind) = event_kind(&text) {
                    if UpstreamControl::from_kind(&kind).is_some() {
                        if codex && matches!(kind.as_ref(), "codex.rate_limits" | "keepalive") {
                            downstream.writer.send_text(text.as_bytes()).await?;
                        }
                    } else {
                        self.retire_idle_upstream().await;
                    }
                }
            }
            Ok(WebSocketEvent::Ping(payload)) => {
                let upstream = self
                    .upstream
                    .as_mut()
                    .expect("idle ping requires an upstream socket");
                if upstream.client.send_pong(&payload).await.is_err() {
                    self.retire_idle_upstream().await;
                }
            }
            _ => self.retire_idle_upstream().await,
        }
        Ok(())
    }

    async fn retire_idle_upstream(&mut self) {
        self.missing_connection = Some((
            ContinuationReason::UpstreamDisconnected,
            self.upstream
                .as_ref()
                .and_then(|upstream| upstream.client.peer_close()),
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
        let native = route.dialect == emp_domain::Dialect::CodexNative;
        let portable = !native && compaction::has_trailing_compaction_trigger(request_body);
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
        let prewarm = request_body["generate"] == false;
        let report = |status| {
            if !prewarm {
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
                    websocket.observation.native_continuation().http_fallback = true;
                    return NativeTurnResult::HttpFallback;
                }
                _ => {}
            }
        }
        if native {
            loop {
                let event = tokio::select! {
                    biased;
                    event = self.read_idle_upstream() => event,
                    () = std::future::ready(()) => break,
                };
                if self
                    .finish_idle_read(event, websocket.inner, websocket.codex)
                    .await
                    .is_err()
                {
                    return NativeTurnResult::Closed;
                }
            }
        }
        let (route_key, connected_now) = match self
            .prepare_connection(
                state,
                &plan,
                native,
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
            if native {
                usage.native_credentials(route, &plan.headers, identity.as_deref());
            }
            usage.access_usage(attachment);
            usage.dispatch();
            let upload = upload(
                state,
                client,
                websocket,
                pending_request,
                &plan.payload,
                native,
            )
            .await;
            let upload_interrupted = matches!(upload, Ok(WebSocketUpload::Interrupted));
            if matches!(upload, Ok(WebSocketUpload::Complete)) {
                websocket.observation.native_continuation().measure_payload(
                    &plan.payload,
                    traffic_before,
                    client.traffic(),
                );
            }
            let closed_before_write = matches!(upload, Ok(WebSocketUpload::ClosedBeforeWrite));
            if upload_interrupted || closed_before_write {
                websocket.observation.native_continuation().transport_error =
                    Some("upstream websocket ended before the request upload completed".into());
            }
            if let Err(error) = upload {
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
                if traffic_before.encoded_sent.is_some() && client.traffic().encoded_sent.is_none()
                {
                    websocket
                        .observation
                        .native_continuation()
                        .upstream_close_phase = Some(UpstreamClosePhase::DuringUpload);
                }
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
            let mut delivered_output = false;
            let mut summary_items = Vec::new();
            let mut saw_response_event = false;
            let mut saw_model_event = false;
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
                    Message::Interrupt(request) => {
                        if websocket
                            .credential
                            .and_then(|credential| credential.command_denial(state))
                            .is_some()
                        {
                            pending_request.push(request);
                            continue;
                        }
                        let ClientRequest(text, _) = request;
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
                    && !saw_response_event
                    && previous.is_some()
                    && errors::cpa_rejected_continuation(&event)
                {
                    upstream.stateless = true;
                    native_connections.unsupported_continuation(route_key.clone());
                    event = previous_response_error(ContinuationReason::UpstreamRecoveryRequired);
                }
                let kind = event["type"].as_str().unwrap_or("");
                let control = UpstreamControl::from_kind(kind);
                saw_response_event |= control.is_none();
                saw_model_event |= control.is_none() && kind.starts_with("response.");
                if let Some(control) = control {
                    let continuation = websocket.observation.native_continuation();
                    continuation.upstream_control_events += 1;
                    continuation.upstream_control_types.record(control);
                }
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
                    if !upload_interrupted
                        && !upstream.stateless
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
                                prewarm,
                                continued: previous.is_some(),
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
            let continuation = websocket.observation.native_continuation();
            continuation.peer_close(client.peer_close());
            continuation.upstream_response_event_seen = Some(saw_response_event);
            if !terminal && !projected_error {
                continuation.upstream_close_phase = Some(if closed_before_write {
                    UpstreamClosePhase::BeforeUpload
                } else if upload_interrupted {
                    UpstreamClosePhase::DuringUpload
                } else if saw_model_event {
                    UpstreamClosePhase::AfterResponseEvent
                } else {
                    UpstreamClosePhase::AwaitingResponseEvent
                });
            }
            if terminal {
                report(if upload_interrupted {
                    TransportState::Interrupted
                } else {
                    TransportState::Connected
                });
                if connection_expired || upload_interrupted {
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
            if !saw_response_event
                && previous.is_none()
                && let Some(turn) = cpa
            {
                native_connections.cpa.interrupted(turn);
            }
            report(TransportState::Interrupted);
            let reason = ContinuationReason::UpstreamDisconnected;
            websocket.observation.native_continuation().reason = Some(reason);
            let event = if previous.is_some() && !saw_response_event {
                previous_response_error(reason)
            } else {
                let id = format!("resp_{}", random_hex(16).unwrap_or_else(|_| "0".repeat(32)));
                let (failure, code) = if closed_before_write {
                    (FailureClass::Network, "network")
                } else {
                    (FailureClass::StreamIncomplete, "stream_incomplete")
                };
                native_stream_error_value_for_route(
                    502,
                    failure,
                    Some(code),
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
            let (status, origin) = websocket
                .observation
                .native_continuation()
                .handshake_status
                .map_or((502, "transport"), |status| (status, "upstream"));
            let event = serde_json::json!({"type":"error","status":status,"error":{
                "code":"websocket_connection_failed","message":"Codex WebSocket connection failed","origin":origin
            }});
            websocket
                .reject(state, route, request_body, request_headers, hooks, &event)
                .await;
            return NativeTurnResult::Finished;
        }
        *missing_connection = Some((ContinuationReason::IncrementalFallbackUnavailable, None));
        websocket.observation.native_continuation().http_fallback = true;
        NativeTurnResult::HttpFallback
    }
}

enum UploadError {
    Disconnected,
    Draining,
    Transport(io::Error),
}

#[derive(Deserialize)]
struct EventKind<'a> {
    #[serde(rename = "type", borrow)]
    kind: std::borrow::Cow<'a, str>,
}

fn event_kind(text: &str) -> Option<std::borrow::Cow<'_, str>> {
    serde_json::from_str::<EventKind>(text)
        .ok()
        .map(|event| event.kind)
}

async fn upload(
    state: &ServerState,
    client: &mut AsyncClientWebSocket,
    websocket: &mut super::ObservedWebSocket<'_>,
    pending: &mut PendingTurns,
    payload: &Value,
    native: bool,
) -> Result<WebSocketUpload, UploadError> {
    let start = Instant::now();
    let mut upload_controls = UpstreamControls::default();
    let send = async {
        if native {
            client
                .send_json_reading_replies(payload, |text| match event_kind(text).as_deref() {
                    Some(kind) if crate::services::events::terminal_stream_kind(kind) => {
                        UploadReply::Terminal
                    }
                    Some(kind) => match UpstreamControl::from_kind(kind) {
                        Some(control) => {
                            upload_controls.record(control);
                            UploadReply::Control
                        }
                        None => UploadReply::Response,
                    },
                    None => UploadReply::Control,
                })
                .await
        } else {
            client
                .send_json_with_timeout(payload, None)
                .await
                .map(|()| WebSocketUpload::Complete)
        }
    };
    let result = {
        tokio::pin!(send);
        loop {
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
        }
    };
    if !matches!(result, Ok(WebSocketUpload::Complete)) {
        pending.interrupt = None;
    }
    let continuation = websocket.observation.native_continuation();
    *continuation.upload_ms.get_or_insert(0) += start.elapsed().as_millis() as u64;
    continuation.upstream_controls_during_upload = upload_controls;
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
