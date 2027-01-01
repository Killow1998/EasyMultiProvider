use crate::api::failure_response::emp_websocket_error;
use crate::api::failure_response::websocket_router_error;
use crate::api::history_response::history_stream_error;
use crate::app::ServerState;
use crate::http::request::Request;
use crate::modules::backend;
use crate::proxy::workflow::{self, ContextPreparation, PrepareFailure};
use crate::server::http::error::HttpReply;
use crate::services::catalog::{CatalogOutcome, effective_catalog};
use crate::services::history::DestinationPrepareError;
use crate::services::observation::request::{Phase, RequestObservation};
use crate::services::request_preparation::{
    PreparedRequest, RequestOperation, RequestPreparationError,
};
use crate::util::projection_ids;
use crate::util::random_hex;
use emp_context::HistoryError;
use emp_transport::FailureClass;
use emp_transport::websocket_accept;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::task::block_in_place;

mod claude;
mod control;

mod http_stream;
mod native_socket;
pub(crate) mod socket;
use socket::{ClientRequest, Downstream, DownstreamEvent};

use crate::http::auth::SocketCredential;
use native_socket::{NativeSession, NativeTurnResult, native_stream_error_value};

/// The downstream sender owns delivery evidence; upstream accounting is separate.
pub(crate) struct ObservedWebSocket<'a> {
    inner: &'a Downstream,
    pub(crate) observation: &'a mut RequestObservation,
    control: Option<std::sync::Arc<control::Control>>,
    last_response_id: &'a mut Option<String>,
    credential: Option<&'a SocketCredential>,
    codex: bool,
}
impl ObservedWebSocket<'_> {
    async fn finish_preparation(
        &mut self,
        state: &ServerState,
        result: Result<Value, PrepareFailure<'_>>,
    ) -> Result<Value, TurnResult> {
        match result {
            Ok(body) => {
                self.observation.phase(Phase::Execute);
                Ok(body)
            }
            Err(error) => {
                let event = prepare_websocket_error(state, error, self.observation)
                    .ok_or(TurnResult::Closed)?;
                self.send_json(&event)
                    .await
                    .map_err(|_| TurnResult::Closed)?;
                Err(TurnResult::Finished)
            }
        }
    }

    async fn warmup(&mut self) -> Result<(), emp_transport::WebSocketError> {
        let id = "";
        let usage = serde_json::json!({"input_tokens":0,"input_tokens_details":Value::Null,"output_tokens":0,"output_tokens_details":Value::Null,"total_tokens":0});
        self.send_json(&serde_json::json!({"type":"response.created","response":{"id":id}}))
            .await?;
        self.send_json(&serde_json::json!({"type":"response.completed","response":{"id":id,"object":"response","status":"completed","output":[],"usage":usage}})).await
    }

    async fn reject(
        &mut self,
        state: &ServerState,
        route: &emp_domain::ResolvedRoute,
        body: &Value,
        headers: &BTreeMap<String, String>,
        hooks: &crate::modules::CallHooks,
        event: &Value,
    ) {
        let mut outcome = crate::services::request_outcome::RequestGuard::prepared(
            state,
            route,
            body,
            headers,
            "responses",
            hooks,
        )
        .started_at(self.observation.execution_started())
        .transport("websocket");
        outcome.observe(event);
        let _ = self.send_json(event).await;
    }
    pub(crate) async fn send_json(
        &mut self,
        event: &Value,
    ) -> Result<(), emp_transport::WebSocketError> {
        self.send(event, false).await
    }
    async fn send_upstream_json(
        &mut self,
        event: &Value,
    ) -> Result<(), emp_transport::WebSocketError> {
        self.send(event, true).await
    }
    async fn send_stateless_json(
        &mut self,
        event: &mut Value,
        upstream: bool,
    ) -> Result<(), emp_transport::WebSocketError> {
        if event["type"] != "response.completed" {
            return self.send(event, upstream).await;
        }
        let id = std::mem::replace(&mut event["response"]["id"], Value::String(String::new()));
        let result = self.send(event, upstream).await;
        *self.last_response_id = id.as_str().map(str::to_owned);
        event["response"]["id"] = id;
        result
    }
    async fn send(
        &mut self,
        event: &Value,
        upstream: bool,
    ) -> Result<(), emp_transport::WebSocketError> {
        if !self.codex
            && crate::services::events::codex_event(event["type"].as_str().unwrap_or_default())
        {
            return Ok(());
        }
        let formatted = self.observation.errors().event(event, upstream);
        let event = formatted.as_ref().unwrap_or(event);
        let result = match &self.control {
            Some(control) => match control.send(self.inner, event).await {
                Ok(false) => return Ok(()),
                Ok(true) => Ok(()),
                Err(error) => Err(error),
            },
            None => self.inner.send_json(event).await,
        };
        if upstream {
            self.observation.upstream_event_written(event, result)?;
        } else {
            self.observation.event_written(event, result)?;
        }
        if crate::services::events::terminal_stream_event(event)
            && let Some(id) = event["response"]["id"].as_str()
        {
            *self.last_response_id = Some(id.to_owned());
        }
        Ok(())
    }
    pub(crate) fn interrupted(&self) -> bool {
        self.control.as_ref().is_some_and(|control| {
            control
                .interrupted
                .load(std::sync::atomic::Ordering::Acquire)
        })
    }
}

struct Turn {
    config: Value,
    route: emp_domain::ResolvedRoute,
    body: Value,
    headers: BTreeMap<String, String>,
    ids: emp_router::ProjectionIds,
    scope: (Option<String>, Option<String>),
    hooks: crate::modules::CallHooks,
}

pub(crate) enum TurnResult {
    Finished,
    Closed,
}

pub(crate) fn connection_has_upgrade_token(value: &str) -> bool {
    value
        .split(',')
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
}

pub(crate) fn prepare_upgrade(
    request: Request<'_>,
    key_error: impl FnOnce(emp_transport::WebSocketError) -> String,
) -> Result<String, HttpReply> {
    if request
        .header("Upgrade")
        .is_none_or(|value| !value.eq_ignore_ascii_case("websocket"))
        || !connection_has_upgrade_token(request.header("Connection").unwrap_or_default())
        || request.header("Sec-WebSocket-Version") != Some("13")
    {
        return Err(HttpReply::error(400, "invalid websocket upgrade", None));
    }
    websocket_accept(request.header("Sec-WebSocket-Key").unwrap_or_default())
        .map_err(|error| HttpReply::error(400, &key_error(error), None))
}

pub(crate) async fn run_responses(
    state: &Arc<ServerState>,
    request: Request<'_>,
    connection_id: Option<&str>,
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    prefix: &[u8],
    monitor: Option<crate::server::disconnect::WebSocketDisconnect>,
    permit: Option<Arc<crate::services::connection_admission::ConnectionSlot>>,
) {
    let Ok(websocket) = Downstream::new(
        io,
        prefix,
        Arc::clone(&state.backend.transport.request_limits),
    ) else {
        return;
    };
    let Some(permit) = permit else {
        state.backend.diagnostics.journal.event(
            "warning",
            "request_rejected",
            &serde_json::json!({"transport":"websocket", "reason":"connection_capacity"}),
        );
        websocket
            .close(1013, "too many websocket connections")
            .await;
        return;
    };
    let mut native_session = NativeSession::default();
    let session = responses_turns(
        state,
        request,
        connection_id,
        &websocket,
        monitor.as_ref(),
        (&mut native_session, &permit),
    );
    session.await;
    native_session.close_upstream().await;
}

async fn wait_for_drain(state: &ServerState) {
    tokio::select! {
        _ = state.wait_for_shutdown() => {}
        _ = state.lifecycle.admission.wait_for_websocket_drain() => {}
    }
}

async fn responses_turns(
    state: &Arc<ServerState>,
    request: Request<'_>,
    connection_id: Option<&str>,
    websocket: &Downstream,
    monitor: Option<&crate::server::disconnect::WebSocketDisconnect>,
    (native_session, permit): (
        &mut NativeSession,
        &Arc<crate::services::connection_admission::ConnectionSlot>,
    ),
) {
    let mut last_response_id = None;
    let incoming = request.incoming();
    let codex = crate::services::events::codex_client(&incoming);
    let credential = request
        .source
        .and_then(|source| source.socket_credential.as_ref());
    loop {
        let next = match native_session.pending_request.pop() {
            Some(text) => Some(text),
            None => {
                async {
                    loop {
                        let event = tokio::select! {
                            biased;
                            _ = wait_for_drain(state) => break,
                            event = native_session.read_idle_upstream() => {
                                if let Some(code) = native_session.idle_close_code(&event, &state.backend.diagnostics.journal) {
                                    websocket.writer.close(code, "").await;
                                    return None;
                                }
                                if native_session.finish_idle_read(event, websocket, codex).await.is_err() {
                                    return None;
                                }
                                continue;
                            }
                            event = websocket.read() => event,
                        };
                        match websocket.finish_read(event).await {
                            DownstreamEvent::Text(text) => return Some(text),
                            DownstreamEvent::Control => continue,
                            DownstreamEvent::Closed => return None,
                        }
                    }
                    websocket
                        .writer
                        .close(1001, "EMP connection is draining")
                        .await;
                    None
                }
                .await
            }
        };
        let Some(ClientRequest(text, _request_budget)) = next else {
            return;
        };
        let denial = if let Some(credential) = credential {
            credential.command_denial(state)
        } else if request
            .source
            .and_then(|source| source.caller.as_ref())
            .is_some_and(|caller| caller.uses_caller_key)
        {
            block_in_place(|| {
                crate::http::auth::proxy_identity(request, state, crate::util::system_now(), None)
                    .is_none()
                    .then_some("caller key was revoked")
            })
        } else {
            None
        };
        if let Some(reason) = denial {
            websocket.close(1008, reason).await;
            return;
        }
        if state.lifecycle.admission.is_quiescing() {
            websocket.close(1001, "EMP connection is draining").await;
            return;
        }
        let decoded_bytes = text.len() as u64;
        let decoded = serde_json::from_str::<Value>(&text);
        drop(text);
        if let Ok(value) = &decoded
            && value["type"] == "response.interrupt"
        {
            let late = value["response_id"]
                .as_str()
                .is_some_and(|id| Some(id) == last_response_id.as_deref())
                && value["mode"] == "discard_partial_items";
            state.backend.diagnostics.journal.event("info", "websocket_control", &serde_json::json!({
                "type":"response.interrupt", "late":late, "accepted":late, "connection_id":connection_id,
                "error_origin":if late {"none"} else {"emp"}, "error_code":if late {""} else {"invalid_request"}
            }));
            if !late
                && websocket
                    .send_json(&emp_websocket_error(
                        400,
                        "invalid_request",
                        "interrupt response_id does not identify an active response",
                    ))
                    .await
                    .is_err()
            {
                return;
            }
            continue;
        }
        let mut observation = RequestObservation::new(
            Arc::clone(&state.backend.diagnostics),
            random_hex(8).ok(),
            connection_id,
            "websocket",
            "responses",
        )
        .with_delivery_recorder(
            state
                .backend
                .usage
                .delivery_recorder(&state.backend.diagnostics),
        );
        let mut presentation = crate::services::error_presentation::ErrorPresentation::new(state);
        presentation.thread(incoming.get("thread-id").map(String::as_str));
        observation = observation.with_errors(presentation);
        let mut websocket = ObservedWebSocket {
            codex,
            inner: websocket,
            observation: &mut observation,
            control: None,
            last_response_id: &mut last_response_id,
            credential,
        };
        websocket.observation.phase(Phase::ReadBody);
        let Some(work) = state.lifecycle.updates().enter() else {
            let _ = websocket
                .send_json(&emp_websocket_error(
                    503,
                    "updating",
                    "EMP is installing an update. Please retry shortly.",
                ))
                .await;
            continue;
        };
        let mut request_body = match decoded {
            Ok(value @ Value::Object(_)) => value,
            _ => {
                let _ = websocket
                    .send_json(&emp_websocket_error(
                        400,
                        "invalid_request",
                        "websocket request must be a JSON object",
                    ))
                    .await;
                continue;
            }
        };
        websocket.observation.body(
            request_body.get("reasoning"),
            request_body.get("input"),
            request_body.get("client_metadata"),
            request_body.get("stream"),
        );
        if request_body
            .as_object_mut()
            .unwrap()
            .remove("type")
            .and_then(|value| value.as_str().map(str::to_owned))
            .as_deref()
            != Some("response.create")
        {
            let _ = websocket
                .send_json(&emp_websocket_error(
                    400,
                    "invalid_request",
                    "websocket request.type must be response.create",
                ))
                .await;
            continue;
        }
        request_body
            .as_object_mut()
            .expect("WebSocket object")
            .remove("_aero_visible_input");
        let snapshot = block_in_place(|| effective_catalog(state));
        if let Some(etag) = snapshot.as_ref().ok().and_then(|snapshot| snapshot.etag())
            && websocket.send_json(&serde_json::json!({"type":"codex.response.metadata","headers":{"x-models-etag":etag}})).await.is_err()
        {
            return;
        }
        websocket.observation.phase(Phase::ResolveRoute);
        let target = match (&snapshot, request_body["model"].as_str()) {
            (Ok(snapshot), Some(model)) => {
                block_in_place(|| backend::lookup_backend(state, snapshot, model, false))
            }
            (Ok(_), None) => CatalogOutcome::Complete(backend::Backend::Absent),
            (Err(_), _) => CatalogOutcome::Unavailable,
        };
        let backend = match target {
            CatalogOutcome::Complete(backend::Backend::Hidden(error)) => {
                let error = emp_websocket_error(error.status(), "router_error", &error.to_string());
                if websocket.send_json(&error).await.is_err() {
                    return;
                }
                continue;
            }
            CatalogOutcome::Complete(target) => target.target(),
            _ => {
                let (status, code, message) = backend::UNAVAILABLE;
                if websocket
                    .send_json(&emp_websocket_error(status, code, message))
                    .await
                    .is_err()
                {
                    return;
                }
                continue;
            }
        };
        if let Some(target) = backend {
            let generate = request_body.as_object_mut().unwrap().remove("generate");
            if generate == Some(Value::Bool(false)) {
                websocket.observation.delegated_route("aero");
                if websocket.warmup().await.is_err() {
                    return;
                }
                continue;
            }
            request_body["stream"] = Value::Bool(true);
            let (control, mut monitor) = control::TurnControl::start(
                state,
                &mut websocket,
                std::mem::take(&mut native_session.pending_request),
            );
            let mut source = request.source.expect("authorized WebSocket caller").clone();
            source.aero_lease = Some(crate::modules::identity::CallLease {
                connection: permit.clone(),
                work: Arc::new(work),
            });
            let request = Request {
                source: Some(&source),
                ..request
            };
            let result = target
                .serve(state, &request_body, request, &mut websocket, &mut monitor)
                .await;
            let result = control
                .finish(&mut websocket, &mut native_session.pending_request, result)
                .await;
            if matches!(result, TurnResult::Closed) {
                return;
            }
            continue;
        }
        let (control, mut preparation) = control::TurnControl::start(
            state,
            &mut websocket,
            std::mem::take(&mut native_session.pending_request),
        );
        let route_headers =
            websocket
                .observation
                .headers(crate::services::auto_review::with_guardian_metadata(
                    incoming.clone(),
                    &request_body,
                ));
        let resolved = block_in_place(|| {
            let mut cancel =
                crate::server::disconnect::UpstreamCancel::WebSocketPeer(&mut preparation);
            workflow::resolve(
                state,
                request_body,
                RequestOperation::Responses,
                (&route_headers, Some(&mut cancel)),
                None,
                websocket.observation,
            )
        });
        if matches!(
            control
                .finish_access(
                    &mut websocket,
                    &mut native_session.pending_request,
                    &preparation
                )
                .await,
            TurnResult::Closed
        ) {
            return;
        }
        if preparation.is_interrupted() {
            continue;
        }
        let PreparedRequest {
            config,
            route,
            body: request_body,
            hooks,
        } = match resolved {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(event) = prepare_websocket_error(state, error, websocket.observation) {
                    let _ = websocket.send_json(&event).await;
                }
                continue;
            }
        };
        state
            .backend
            .claude_turns
            .selected(&route, &request_body, &incoming, None);
        websocket.observation.phase(Phase::ValidateInput);
        if crate::services::claude_cli::selected(&route)
            && let Err(error) = crate::services::claude_cli::preflight_input(&request_body)
        {
            if websocket
                .send_json(&crate::api::claude_response::websocket_value_for_route(
                    &error, &route,
                ))
                .await
                .is_err()
            {
                return;
            }
            continue;
        }
        let ids = match projection_ids() {
            Ok(ids) => ids,
            Err(_) => {
                let _ = websocket
                    .send_json(&emp_websocket_error(
                        500,
                        "internal_error",
                        "internal server error",
                    ))
                    .await;
                continue;
            }
        };
        let request_headers = route_headers;
        let context =
            ContextPreparation::begin(state, &route, &request_headers, websocket.observation);
        let request_scope = match emp_context::request_history_anchor(
            request_body.as_object().unwrap(),
            &request_headers,
        ) {
            Ok(anchor) => (anchor.thread_id, anchor.window_id),
            Err(error) => {
                let failed = history_stream_error(&error, websocket.observation);
                let _ = websocket.send_json(&failed).await;
                continue;
            }
        };
        websocket
            .observation
            .native_continuation()
            .downstream_decoded_bytes = Some(decoded_bytes);
        let compact = crate::services::compaction::has_trailing_compaction_trigger(&request_body);
        let native = route.dialect == emp_domain::Dialect::CodexNative;
        let incremental = request_body["previous_response_id"].is_string();
        let stateful = native
            || (route.can_try_cpa_websocket()
                && request_body["generate"] != false
                && (!compact || incremental));
        if let Some(reason) = native_session.check_scope(
            stateful,
            native && request_body["generate"] != false,
            &request_scope,
            request_body.get("previous_response_id"),
            websocket.observation.native_continuation(),
        ) {
            websocket
                .reject(
                    state,
                    &route,
                    &request_body,
                    &request_headers,
                    &hooks,
                    &native_socket::previous_response_error(reason),
                )
                .await;
            continue;
        }
        let upstream_websocket = (stateful && !native)
            .then(|| crate::services::native::plaintext_collaboration(&config));
        let preparation = context.prepare_websocket(
            request_body,
            websocket.observation,
            monitor,
            upstream_websocket,
        );
        let portable_codex = !native && websocket.codex;
        let prepared = websocket
            .inner
            .with_keepalive(portable_codex && !incremental, preparation)
            .await;
        let request_body = match websocket.finish_preparation(state, prepared).await {
            Ok(body) => body,
            Err(TurnResult::Closed) => return,
            Err(TurnResult::Finished) => continue,
        };
        let mut turn = Turn {
            config,
            route,
            body: request_body,
            headers: request_headers,
            ids,
            scope: request_scope,
            hooks,
        };
        if stateful {
            let result = websocket
                .inner
                .with_keepalive(
                    portable_codex && compact,
                    native_session.serve(state, &turn, &mut websocket),
                )
                .await;
            match result {
                NativeTurnResult::Finished => continue,
                NativeTurnResult::Closed => return,
                NativeTurnResult::HttpFallback if !native => {
                    let context = ContextPreparation::begin(
                        state,
                        &turn.route,
                        &turn.headers,
                        websocket.observation,
                    );
                    websocket.observation.phase(Phase::PrepareDestination);
                    let preparation = context.stream_destination(turn.body, monitor);
                    let prepared = websocket
                        .inner
                        .with_keepalive(portable_codex, preparation)
                        .await;
                    turn.body = match websocket.finish_preparation(state, prepared).await {
                        Ok(body) => body,
                        Err(TurnResult::Closed) => return,
                        Err(TurnResult::Finished) => continue,
                    };
                }
                NativeTurnResult::HttpFallback => {}
            }
        }
        let body = turn.body.as_object_mut().unwrap();
        body.remove("previous_response_id");
        let generate = body
            .get("generate")
            .and_then(|value| value.as_bool())
            .unwrap_or(true);
        if !generate {
            if websocket.warmup().await.is_err() {
                return;
            }
            continue;
        }
        body.remove("generate");
        body.insert("stream".to_owned(), Value::Bool(true));
        if stateful {
            state.backend.native_websocket_connections.observe(
                &turn.route.provider_id,
                turn.scope.0.as_deref(),
                crate::services::native_connections::TransportState::HttpFallback,
            );
        }
        let (control, mut monitor) = control::TurnControl::start(
            state,
            &mut websocket,
            std::mem::take(&mut native_session.pending_request),
        );
        let result = if compact {
            let result = websocket
                .inner
                .with_keepalive(
                    portable_codex,
                    http_stream::serve_compaction(state, &turn, &mut websocket, &mut monitor),
                )
                .await;
            control
                .finish(&mut websocket, &mut native_session.pending_request, result)
                .await
        } else if crate::services::claude_cli::selected(&turn.route) {
            claude::serve(
                state,
                turn,
                &mut websocket,
                monitor,
                control,
                &mut native_session.pending_request,
            )
            .await
        } else {
            let mut usage = crate::services::request_outcome::RequestGuard::prepared(
                state,
                &turn.route,
                &turn.body,
                &turn.headers,
                "responses",
                &turn.hooks,
            );
            let result =
                http_stream::serve_external(state, &turn, &mut websocket, &mut monitor, &mut usage)
                    .await;
            usage.finish();
            control
                .finish(&mut websocket, &mut native_session.pending_request, result)
                .await
        };
        if matches!(result, TurnResult::Closed) {
            return;
        }
    }
}

fn prepare_websocket_error(
    state: &ServerState,
    error: PrepareFailure<'_>,
    observation: &mut RequestObservation,
) -> Option<Value> {
    Some(match error {
        PrepareFailure::Request(error) => match error {
            RequestPreparationError::ModelRequired => {
                emp_websocket_error(400, "invalid_request", "request.model is required")
            }
            RequestPreparationError::Route(error) => {
                emp_websocket_error(error.status(), "router_error", &error.to_string())
            }
            RequestPreparationError::MemoryUnavailable(reason) => emp_websocket_error(
                503,
                "memory_routing_unavailable",
                crate::services::memory_routing::error_message(reason),
            ),
            RequestPreparationError::TeamAccess(denial) => {
                let error = denial.public_error(state);
                serde_json::json!({"type":"error", "status":error.status, "error":error.body["error"]})
            }
            RequestPreparationError::ConfigurationUnavailable
            | RequestPreparationError::ModelSnapshotTooLarge => {
                emp_websocket_error(500, "internal_error", "internal server error")
            }
        },
        PrepareFailure::History(error) => history_stream_error(&error, observation),
        PrepareFailure::Destination(error, route) => match error {
            DestinationPrepareError::Collaboration {
                status,
                code,
                message,
            } => emp_websocket_error(status, code, message),
            DestinationPrepareError::WebSocket(error) => {
                serde_json::json!({"type":"error","status":error.status,"error":error.body["error"]})
            }
            DestinationPrepareError::Router(error) => websocket_router_error(&error),
            DestinationPrepareError::ClaudeCli(error) => {
                crate::api::claude_response::websocket_value_for_route(&error, route)
            }
            DestinationPrepareError::Disconnected => return None,
            DestinationPrepareError::History(reason) => {
                history_stream_error(&HistoryError::new(reason), observation)
            }
            DestinationPrepareError::Context(_) => {
                let id = format!("resp_{}", random_hex(16).unwrap_or_else(|_| "0".repeat(32)));
                native_stream_error_value(
                    413,
                    FailureClass::ContextLengthExceeded,
                    Some("context_length_exceeded"),
                    &id,
                )
            }
        },
    })
}
