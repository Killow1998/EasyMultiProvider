pub(super) mod http;
pub(super) mod websocket;

use super::{
    callbacks::{HistoryRequest, OperationRef},
    catalog_hook::CatalogDelta,
    identity::CallerDelegation,
    process::DataEndpoint,
};
use crate::{
    api::websocket::{ObservedWebSocket, TurnResult},
    app::ServerState,
    http::request::Request,
    server::{
        connection::ForwardSignal,
        http::{error::HttpReply, inference::InferenceOutcome, stream::BodyOutput},
    },
    services::{
        connection_admission::BusinessToken,
        disconnect::{DisconnectMonitor, DisconnectRace},
        observation::request::{Phase, RequestObservation},
    },
};
use emp_modules::handshake::OPERATION_HEADER;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, Copy)]
pub(crate) enum Operation {
    Responses,
    Compact,
}

pub(crate) struct BackendTarget<'a> {
    endpoint: &'a DataEndpoint,
    path: &'a str,
    owner: &'a str,
    route_id: &'a str,
    settings: Option<&'a Value>,
}

pub(crate) fn lookup_backend<'a>(
    snapshot: &'a CatalogDelta,
    model: &str,
    operation: Operation,
) -> Option<BackendTarget<'a>> {
    let route = snapshot.route(model)?;
    let (module, settings) = snapshot.backend(&route.owner)?;
    let route_id = route.backend_route_id.as_deref()?;
    let backend_id = route_id.split_once('/').map_or(route_id, |(id, _)| id);
    let (responses, compact) = module.backends.get(backend_id)?;
    Some(BackendTarget {
        endpoint: module
            .data_endpoint
            .as_ref()
            .expect("registered backend endpoint"),
        path: match operation {
            Operation::Responses => responses,
            Operation::Compact => compact,
        },
        owner: &route.owner,
        route_id,
        settings,
    })
}

pub(crate) fn relay_http<'a>(
    state: &ServerState,
    downstream: &mut BodyOutput<'a>,
    request: Request<'_>,
    body: &Value,
    observation: &mut RequestObservation,
    operation: Operation,
) -> Option<InferenceOutcome> {
    let model = body.get("model")?.as_str()?;
    if !state.backend.modules.registry.has_inference_backends() {
        return None;
    }
    let config = state.backend.configuration.snapshot().ok()?;
    let (_, snapshot) = crate::services::catalog::server_catalog_with_routes(state, &config);
    let target = lookup_backend(&snapshot, model, operation)?;
    if request
        .source
        .is_some_and(|source| source.delegation.is_some())
    {
        return Some(crate::api::responses::recursive_callback());
    }
    let mut monitor = match downstream.disconnect() {
        Ok(monitor) => monitor,
        Err(_) => return Some(unavailable_reply().into()),
    };
    let incoming = observation.headers(request.incoming());
    observation.delegated_route(target.owner);
    observation.phase(Phase::Execute);
    let runtime = &state.backend.transport.runtime;
    let result =
        runtime.block_on(
            target.open(state, body, (request, &incoming), &mut monitor, || {
                downstream.take_business()
            }),
        );
    let (mut operation, result) = match result {
        Some(result) => result,
        None => return Some(unavailable_reply().into()),
    };
    let result = match result {
        DisconnectRace::Ready(Ok(mut response)) => {
            if response.status() == 409 && response.header("x-aero-history") == Some("failed") {
                let result = runtime.block_on(monitor.race(response.read_limited(64 * 1024)));
                if let DisconnectRace::Ready(Ok(bytes)) = result
                    && let Ok(error) = serde_json::from_slice::<Value>(&bytes)
                    && let Some(reason) = error["error"]["reason"].as_str()
                {
                    operation.finish(true, |_| {});
                    return Some(
                        crate::api::history_http_error(
                            &emp_context::HistoryError::new(reason),
                            observation,
                        )
                        .into(),
                    );
                }
                return Some(InferenceOutcome::Closed);
            }
            let delivered =
                http::relay_response(state, downstream, observation, &mut monitor, &mut response);
            operation.finish(delivered, |_| {});
            InferenceOutcome::NoBufferedReply
        }
        DisconnectRace::Ready(Err(_)) => unavailable_reply().into(),
        DisconnectRace::Disconnected if monitor.generation_disconnected() => {
            unavailable_reply().into()
        }
        DisconnectRace::Disconnected => InferenceOutcome::Closed,
    };
    Some(result)
}

impl BackendTarget<'_> {
    async fn open(
        &self,
        state: &ServerState,
        body: &Value,
        (request, incoming): (Request<'_>, &BTreeMap<String, String>),
        monitor: &mut DisconnectMonitor,
        business: impl FnOnce() -> BusinessToken,
    ) -> Option<(
        OperationRef,
        DisconnectRace<Result<emp_transport::HttpResponse, emp_transport::HttpTransportError>>,
    )> {
        let source = request.source.expect("authorized backend request");
        let caller = source.caller.clone().expect("authorized backend caller");
        let caller_id = caller.id.clone();
        let identity = CallerDelegation {
            caller,
            authorization: incoming.get("authorization").cloned(),
        };
        let anchor = emp_context::request_history_anchor(
            body.as_object().expect("request object"),
            incoming,
        )
        .ok();
        let headers = incoming
            .iter()
            .filter(|(name, _)| {
                matches!(
                    name.as_str(),
                    "thread-id"
                        | "session-id"
                        | "session_id"
                        | "x-session-id"
                        | "x-codex-window-id"
                        | "x-codex-turn-metadata"
                        | "x-codex-thread-id"
                        | "x-codex-parent-thread-id"
                        | "originator"
                        | "version"
                )
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let history = Arc::new(HistoryRequest {
            body: body.clone(),
            headers,
        });
        let payload = emp_modules::manifest::backend::BackendRequest {
            body,
            headers: &history.headers,
            request_id: incoming.get("X-EMP-Request-ID").map(String::as_str),
            caller_id: &caller_id,
            thread_id: anchor.and_then(|anchor| anchor.thread_id),
            route_id: self.route_id,
            settings: self.settings,
        };
        let operation = self
            .endpoint
            .callbacks
            .as_ref()
            .expect("registered backend callbacks")
            .issue(
                identity,
                source.aero_lease.clone()?,
                ForwardSignal::open(),
                None,
                Some(history.clone()),
                business,
            )
            .ok()??;
        monitor.bind_generation(self.endpoint.disconnected.clone());
        let headers = BTreeMap::from([
            (
                "Authorization".into(),
                self.endpoint.authorization.to_str().expect("bearer").into(),
            ),
            ("Content-Type".into(), "application/json".into()),
            (OPERATION_HEADER.into(), operation.key.clone()),
        ]);
        let url = format!("http://127.0.0.1:{}{}", self.endpoint.port, self.path);
        let response = http::open_json(state, monitor, &url, &headers, &payload).await;
        Some((operation, response))
    }

    pub(crate) async fn serve(
        &self,
        state: &ServerState,
        body: &Value,
        request: (Request<'_>, &BTreeMap<String, String>),
        websocket: &mut ObservedWebSocket<'_>,
        monitor: &mut DisconnectMonitor,
    ) -> TurnResult {
        websocket.observation.delegated_route(self.owner);
        websocket.observation.phase(Phase::Execute);
        let source = request.0.source.expect("authorized WebSocket caller");
        let lease = source.aero_lease.as_ref().expect("WebSocket turn lease");
        if let Some((mut operation, result)) = self
            .open(state, body, request, monitor, || {
                lease.connection.admit_callback()
            })
            .await
        {
            match result {
                DisconnectRace::Ready(Ok(response)) => {
                    let result = websocket::relay_response(
                        state,
                        websocket,
                        monitor,
                        response,
                        ("aero_error", "The Aero module rejected the request."),
                        (
                            "aero_stream_incomplete",
                            "The Aero stream ended before a terminal event.",
                        ),
                    )
                    .await;
                    operation.finish(
                        !matches!(result, TurnResult::Closed)
                            && !monitor.is_disconnected()
                            && !monitor.is_interrupted(),
                        |_| {},
                    );
                    return result;
                }
                DisconnectRace::Disconnected if !monitor.generation_disconnected() => {
                    return TurnResult::Closed;
                }
                DisconnectRace::Disconnected | DisconnectRace::Ready(Err(_)) => {}
            }
        }
        let (_, code, message) = UNAVAILABLE;
        websocket::send(
            websocket,
            &crate::api::emp_websocket_error(503, code, message),
        )
        .await
    }
}

const UNAVAILABLE: (u16, &str, &str) = (
    503,
    "aero_runtime_unavailable",
    "The Aero module could not start or connect.",
);

fn unavailable_reply() -> HttpReply {
    let (status, code, message) = UNAVAILABLE;
    HttpReply::error(status, message, Some(code))
}
