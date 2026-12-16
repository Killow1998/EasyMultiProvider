pub(super) mod http;
pub(super) mod websocket;

use super::{callbacks::OperationRef, identity::CallerDelegation, process::DataEndpoint};
use crate::{
    api::websocket::{ObservedWebSocket, TurnResult},
    app::ServerState,
    http::request::Request,
    server::{
        connection::{ForwardCancellation, ForwardSignal},
        http::{error::HttpReply, inference::InferenceOutcome, stream::BodyOutput},
    },
    services::{
        catalog::{BackendRoutes, CatalogOutcome, effective_catalog_until},
        connection_admission::BusinessToken,
        disconnect::{DisconnectMonitor, DisconnectRace},
        observation::request::{Phase, RequestObservation},
    },
};
use emp_domain::RouteResolutionError;
use emp_modules::{
    handshake::OPERATION_HEADER,
    manifest::backend::{BackendInput, BackendRequest},
};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

pub(crate) struct BackendTarget<'a> {
    endpoint: &'a DataEndpoint,
    path: &'a str,
    owner: &'a str,
    route_id: &'a str,
    settings: Option<&'a Value>,
}

pub(crate) enum Backend<'a> {
    Absent,
    Hidden(RouteResolutionError),
    Target(BackendTarget<'a>),
}

impl<'a> Backend<'a> {
    pub(crate) fn target(self) -> Option<BackendTarget<'a>> {
        match self {
            Self::Target(target) => Some(target),
            Self::Absent | Self::Hidden(_) => None,
        }
    }
}

pub(crate) fn lookup_backend<'a>(
    state: &ServerState,
    snapshot: &'a BackendRoutes,
    model: &str,
    compact: bool,
) -> CatalogOutcome<Backend<'a>> {
    let routes = &snapshot.routes;
    let Some((route, route_id)) = routes
        .route(model)
        .and_then(|route| Some((route, route.backend_route_id.as_deref()?)))
    else {
        return if routes.unpublished_backend(model) {
            CatalogOutcome::Pending
        } else {
            CatalogOutcome::Complete(Backend::Absent)
        };
    };
    let registry = &state.backend.modules.registry;
    let active = registry.get(&route.owner);
    if active.is_none() && route.owner == "aero" && registry.aero_uses_api2() {
        return CatalogOutcome::Complete(Backend::Absent);
    }
    let Some((module, settings)) = routes.backend(&route.owner).filter(|(module, _)| {
        active
            .as_deref()
            .is_some_and(|active| std::ptr::eq(*module, active))
    }) else {
        return CatalogOutcome::Unavailable;
    };
    if routes.unpublished_backend(model) {
        return CatalogOutcome::Pending;
    }
    if route.model.is_none() {
        return CatalogOutcome::Complete(Backend::Hidden(RouteResolutionError::UnknownModel(
            model.to_owned(),
        )));
    }
    let backend_id = route_id.split_once('/').map_or(route_id, |(id, _)| id);
    let Some((responses, compactions)) = module.backends.get(backend_id) else {
        return CatalogOutcome::Complete(Backend::Absent);
    };
    CatalogOutcome::Complete(Backend::Target(BackendTarget {
        endpoint: module
            .data_endpoint
            .as_ref()
            .expect("registered backend endpoint"),
        path: if compact { compactions } else { responses },
        owner: &route.owner,
        route_id,
        settings,
    }))
}

pub(crate) fn relay_http<'a>(
    state: &ServerState,
    downstream: &mut BodyOutput<'a>,
    request: Request<'_>,
    body: &Value,
    observation: &mut RequestObservation,
    compact: bool,
) -> Option<InferenceOutcome> {
    let model = body["model"].as_str()?;
    let previous = state.catalog.cached_view();
    let known = |view: &BackendRoutes| {
        view.routes.route(model).is_some() || view.routes.unpublished_backend(model)
    };
    if !state.backend.modules.registry.has_inference_backends()
        && previous.as_deref().is_none_or(|view| !known(view))
    {
        return None;
    }
    let snapshot = previous
        .filter(|view| view.is_current(state) && (!view.incomplete() || known(view)))
        .or_else(|| {
            let deadline = crate::services::native::buffered_deadline(state);
            effective_catalog_until(state, Some(deadline)).ok()
        })?;
    let target = match lookup_backend(state, &snapshot, model, compact) {
        CatalogOutcome::Complete(Backend::Target(target)) => target,
        CatalogOutcome::Complete(Backend::Absent) => return None,
        CatalogOutcome::Complete(Backend::Hidden(error)) => {
            return Some(crate::api::route_resolution_response(error).into());
        }
        CatalogOutcome::Pending | CatalogOutcome::Unavailable => {
            return Some(unavailable_reply().into());
        }
    };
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
    let result = state.backend.transport.runtime.block_on(target.open(
        state,
        body,
        request,
        observation,
        &mut monitor,
        || downstream.take_business(),
    ));
    let response = result.and_then(|(operation, response)| {
        downstream.attach_backend(operation);
        response
    });
    let Some(mut response) = response else {
        return Some(
            if monitor.is_disconnected() && !monitor.generation_disconnected() {
                InferenceOutcome::Closed
            } else {
                unavailable_reply().into()
            },
        );
    };
    if let Some(error) = http::history_error(&response) {
        return Some(crate::api::history_http_error(&error, observation).into());
    }
    if response.status() == 400 && response.header("x-aero-error") == Some(SESSION_REQUIRED.1) {
        let (status, code, message) = SESSION_REQUIRED;
        return Some(HttpReply::error(status, message, Some(code)).into());
    }
    http::relay_response(state, downstream, observation, &mut monitor, &mut response);
    Some(InferenceOutcome::NoBufferedReply)
}

impl BackendTarget<'_> {
    async fn open(
        &self,
        state: &ServerState,
        body: &Value,
        request: Request<'_>,
        observation: &mut RequestObservation,
        monitor: &mut DisconnectMonitor,
        business: impl FnOnce() -> BusinessToken,
    ) -> Option<(OperationRef, Option<emp_transport::HttpResponse>)> {
        observation.delegated_route(self.owner);
        observation.phase(Phase::Execute);
        let incoming = observation.headers(request.incoming());
        let source = request.source.expect("authorized backend request");
        let caller = source.caller.clone().expect("authorized backend caller");
        let caller_id = caller.id.clone();
        let identity = CallerDelegation {
            caller,
            authorization: incoming.get("authorization").cloned(),
        };
        let anchor = emp_context::request_history_anchor(
            body.as_object().expect("request object"),
            &incoming,
        )
        .ok();
        let input = Arc::new(BackendInput::capture(body, &incoming));
        let payload = BackendRequest {
            input: &input,
            request_id: incoming.get("X-EMP-Request-ID").map(String::as_str),
            caller_id: &caller_id,
            thread_id: anchor.and_then(|anchor| anchor.thread_id),
            route_id: self.route_id,
            settings: self.settings,
        };
        let callbacks = self
            .endpoint
            .callbacks
            .as_ref()
            .expect("registered backend callbacks");
        let deadline = (callbacks.claude_cli && !emp_domain::json_truthy(&body["stream"]))
            .then(|| crate::services::native::buffered_deadline(state));
        let operation = callbacks
            .issue(
                identity,
                source.aero_lease.clone()?,
                ForwardSignal::open().with_deadline(deadline),
                None,
                Some(input.clone()),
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
        let response = match http::open_json(state, monitor, &url, &headers, &payload).await {
            DisconnectRace::Ready(Ok(response)) => Some(response),
            _ => {
                operation.parent_signal().cancel(ForwardCancellation::Peer);
                None
            }
        };
        Some((operation, response))
    }

    pub(crate) async fn serve(
        &self,
        state: &ServerState,
        body: &Value,
        request: Request<'_>,
        websocket: &mut ObservedWebSocket<'_>,
        monitor: &mut DisconnectMonitor,
    ) -> TurnResult {
        let source = request.source.expect("authorized WebSocket caller");
        let lease = source.aero_lease.as_ref().expect("WebSocket turn lease");
        if let Some((mut operation, Some(response))) = self
            .open(state, body, request, websocket.observation, monitor, || {
                lease.connection.admit_callback()
            })
            .await
        {
            let result = websocket::relay_response(state, websocket, monitor, response).await;
            operation.finish_with(
                !matches!(result, TurnResult::Closed)
                    && !monitor.is_disconnected()
                    && !monitor.is_interrupted(),
                |_| {},
                || {},
            );
            return result;
        }
        if monitor.is_disconnected() && !monitor.generation_disconnected() {
            return TurnResult::Closed;
        }
        let (status, code, message) = UNAVAILABLE;
        websocket::send(
            websocket,
            &crate::api::emp_websocket_error(status, code, message),
        )
        .await
    }
}

pub(crate) const UNAVAILABLE: (u16, &str, &str) = (
    503,
    "aero_runtime_unavailable",
    "The Aero module could not start or connect.",
);

pub(super) const SESSION_REQUIRED: (u16, &str, &str) = (
    400,
    "aero_session_required",
    "Aero requires a stable session-id header or prompt_cache_key.",
);

fn unavailable_reply() -> HttpReply {
    let (status, code, message) = UNAVAILABLE;
    HttpReply::error(status, message, Some(code))
}
