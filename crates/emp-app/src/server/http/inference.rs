use super::{
    body::JsonBody,
    error::{EntryError, HttpReply, no_response},
    proxy::{AdmittedCallback, RequestAccess, request_source, require_proxy},
    raw_head,
    stream::{BodyOutput, InferencePeer, StreamConnection},
};
use crate::{
    api::{compact, images, responses, search},
    app::ServerState,
    http::{
        auth::same_origin,
        request::{Request, RequestMethod},
    },
    modules::{backend, decision},
    server::{connection::ConnectionContext, run_blocking},
    services::observation::request::{Phase, RequestObservation},
    util::system_now,
};
use axum::{
    Extension, Router,
    body::Bytes,
    extract::{ConnectInfo, FromRequest, Request as AxumRequest, State},
    response::Response,
    routing::post,
};
use serde_json::Value;
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::oneshot;

#[derive(Clone, Copy)]
pub(crate) enum InferenceRoute {
    Responses,
    Compact,
    Decisions,
    Images(&'static str),
    Search,
}

pub(crate) enum InferenceOutcome {
    Buffered(HttpReply),
    Closed,
    NoBufferedReply,
}

pub(crate) enum ModelOutcome {
    Buffered(HttpReply),
    Closed,
    Finished,
}

impl From<HttpReply> for ModelOutcome {
    fn from(reply: HttpReply) -> Self {
        Self::Buffered(reply)
    }
}

impl From<Option<HttpReply>> for ModelOutcome {
    fn from(reply: Option<HttpReply>) -> Self {
        reply.map_or(Self::Closed, Self::Buffered)
    }
}

impl From<ModelOutcome> for InferenceOutcome {
    fn from(outcome: ModelOutcome) -> Self {
        match outcome {
            ModelOutcome::Buffered(reply) => Self::Buffered(reply),
            ModelOutcome::Closed => Self::Closed,
            ModelOutcome::Finished => Self::NoBufferedReply,
        }
    }
}

impl From<HttpReply> for InferenceOutcome {
    fn from(reply: HttpReply) -> Self {
        Self::Buffered(reply)
    }
}

impl From<Option<HttpReply>> for InferenceOutcome {
    fn from(reply: Option<HttpReply>) -> Self {
        reply.map_or(Self::Closed, Self::Buffered)
    }
}

const ROUTES: &[(&str, InferenceRoute)] = &[
    ("/v1/responses", InferenceRoute::Responses),
    ("/v1/responses/compact", InferenceRoute::Compact),
    ("/v1/decisions", InferenceRoute::Decisions),
    ("/v1/systemone", InferenceRoute::Decisions),
    (
        "/v1/images/generations",
        InferenceRoute::Images("generations"),
    ),
    ("/v1/images/edits", InferenceRoute::Images("edits")),
    ("/v1/alpha/search", InferenceRoute::Search),
];

impl InferenceRoute {
    pub(crate) fn for_request(request: Request<'_>) -> Option<Self> {
        if request.method != RequestMethod::Post {
            return None;
        }
        ROUTES
            .iter()
            .find_map(|&(path, route)| (path == request.raw_path()).then_some(route))
    }

    fn authorize(
        self,
        request: Request<'_>,
        state: &ServerState,
        now: f64,
        observation: Option<&mut RequestObservation>,
    ) -> Result<(), HttpReply> {
        require_proxy(request, state, now).map_err(EntryError::reply)?;
        if matches!(self, Self::Decisions) {
            decision::validate_headers(state, request)?;
        }
        if let Some(observation) = observation {
            if matches!(self, Self::Responses)
                && same_origin(request, state.port)
                && state
                    .sessions
                    .contains(request.session_token().as_deref(), now)
                && let Some(kind) = request.header("x-emp-probe")
                && emp_domain::MODEL_TEST_OPERATIONS.contains(&kind)
            {
                observation.probe(kind);
            }
            observation.phase(Phase::ReadBody);
        }
        Ok(())
    }

    fn execute<'a>(
        self,
        sink: &mut BodyOutput<'a>,
        request: Request<'_>,
        mut body: Value,
        state: &'a ServerState,
        mut observation: Option<&mut RequestObservation>,
    ) -> InferenceOutcome {
        if matches!(self, Self::Responses | Self::Compact) {
            if let Some(body) = body.as_object_mut() {
                body.remove("_aero_visible_input");
            }
            let observation = observation.as_deref_mut().expect("model observation");
            observation.body(
                body.get("reasoning"),
                body.get("input"),
                body.get("client_metadata"),
                body.get("stream"),
            );
            observation.phase(Phase::ResolveRoute);
            let compact = matches!(self, Self::Compact);
            if let Some(result) =
                backend::relay_http(state, sink, request, &body, observation, compact).or_else(
                    || {
                        crate::modules::aero_callback(state).relay_http(
                            sink,
                            request,
                            &body,
                            observation,
                            compact,
                        )
                    },
                )
            {
                return result;
            }
        }
        let disconnect = || sink.disconnect().ok();
        match self {
            Self::Responses => responses::execute(
                sink,
                request,
                body,
                state,
                observation.expect("model observation"),
            ),
            Self::Compact => compact::execute(
                sink,
                request,
                body,
                state,
                observation.expect("model observation"),
            ),
            Self::Decisions => decision::execute(disconnect, request, body, state).into(),
            Self::Images(operation) => {
                images::execute(disconnect, request, body, state, operation).into()
            }
            Self::Search => search::execute(request, body, state, sink.buffered_cancel()).into(),
        }
    }
}

pub(in crate::server) fn routes() -> Router<Arc<ServerState>> {
    inference_routes(ROUTES.iter().copied())
}

pub(in crate::server) fn callback_routes() -> Router<Arc<ServerState>> {
    inference_routes(
        ROUTES.iter().copied().filter(|(_, route)| {
            matches!(route, InferenceRoute::Responses | InferenceRoute::Compact)
        }),
    )
    .route(
        emp_modules::manifest::backend::MATERIALIZE,
        post(materialize),
    )
}

async fn materialize(
    State(state): State<Arc<ServerState>>,
    Extension(call): Extension<AdmittedCallback>,
) -> Response {
    run_blocking(move || {
        let _work = call.work;
        let (history, cancellation) = call.history.expect("admitted history capability");
        if cancellation.is_cancelled() {
            return no_response();
        }
        let reader = emp_codex::history::CodexHomeHistoryReader::new(&state.backend.codex.home);
        let prepared = emp_context::prepare(&history.body, &history.headers, false, &reader);
        if cancellation.is_cancelled() {
            return no_response();
        }
        match prepared {
            Ok(mut body) => {
                let mut materialized = history.body.clone();
                materialized["_aero_visible_input"] = body["input"].take();
                if serde_json::to_vec(&materialized)
                    .expect("request JSON")
                    .len()
                    > emp_transport::MAX_PROXY_REQUEST_BYTES
                {
                    HttpReply::error(
                        400,
                        "request body must be 1..67108864 bytes",
                        Some("aero_error"),
                    )
                } else {
                    HttpReply::ok_json(
                        &serde_json::json!({"input": materialized["_aero_visible_input"].take()}),
                    )
                }
            }
            Err(error) => crate::api::history_conflict(&error),
        }
        .into_http_response()
    })
    .await
    .unwrap_or_else(|_| EntryError::internal().reply().into_http_response())
}

fn inference_routes(
    routes: impl Iterator<Item = (&'static str, InferenceRoute)>,
) -> Router<Arc<ServerState>> {
    routes.fold(Router::new(), |router, (path, route)| {
        router.route(path, post(handle).layer(Extension(route)))
    })
}

pub(in crate::server) struct InferenceConnection {
    pub(in crate::server) peer: InferencePeer,
    pub(in crate::server) stream: Arc<StreamConnection>,
    pub(in crate::server) model: Mutex<Option<RequestObservation>>,
    pub(in crate::server) receipt: OnceLock<BufferedReceipt>,
}

pub(in crate::server) enum BufferedReceipt {
    Response { status: u16, body: Bytes },
    Closed,
}

async fn handle(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(route): Extension<InferenceRoute>,
    Extension(context): Extension<ConnectionContext>,
    Extension(inference): Extension<Arc<InferenceConnection>>,
    access: Result<RequestAccess, EntryError>,
    request: AxumRequest,
) -> Response {
    match submit(&state, peer, route, context, &inference, access, request).await {
        Ok(response) => response,
        Err(reply) => buffered(
            reply,
            inference.model.lock().expect("model observation").as_ref(),
            &inference.receipt,
        ),
    }
}

async fn submit(
    state: &Arc<ServerState>,
    peer: SocketAddr,
    route: InferenceRoute,
    context: ConnectionContext,
    inference: &Arc<InferenceConnection>,
    access: Result<RequestAccess, EntryError>,
    request: AxumRequest,
) -> Result<Response, HttpReply> {
    context.retain_request_access(access.map_err(EntryError::reply)?);
    let raw = raw_head(request.extensions())
        .map_err(EntryError::reply)?
        .clone();
    let delegation = request
        .extensions()
        .get::<AdmittedCallback>()
        .map(|call| call.identity.clone());
    let callback = matches!(inference.peer, InferencePeer::Callback(_));
    let lease = if !callback {
        context.aero_call_lease()
    } else {
        None
    };
    let source = run_blocking({
        let state = state.clone();
        let inference = inference.clone();
        let raw = raw.clone();
        move || {
            let now = system_now();
            let mut request = raw.request();
            let mut source = request_source(request, &state, now, Some(peer.ip()), delegation);
            source.aero_lease = lease;
            request.source = Some(&source);
            route.authorize(
                request,
                &state,
                now,
                inference.model.lock().expect("model observation").as_mut(),
            )?;
            Ok::<_, HttpReply>(source)
        }
    })
    .await
    .map_err(|_| EntryError::internal().reply())??;

    let JsonBody(body) = JsonBody::<Value>::from_request(request, state)
        .await
        .map_err(EntryError::reply)?;
    let (sender, response) = oneshot::channel();
    let delivery = inference.stream.delivery.clone();
    let worker = crate::server::spawn_response_work({
        let state = state.clone();
        let inference = inference.clone();
        move |business| {
            let (business, _callback_work) = if callback {
                (None, Some(business))
            } else {
                (Some(business), None)
            };
            let mut observation = inference.model.lock().expect("model observation").take();
            let mut request = raw.request();
            request.source = Some(&source);
            request.observation_id = context.request_id();
            let mut sink = BodyOutput::new(
                inference.peer.clone(),
                delivery,
                sender,
                business,
                state.lifecycle.test_hooks.shared(),
            );
            let reply = route.execute(&mut sink, request, body, &state, observation.as_mut());
            let _ = sink.finish(|| match reply {
                InferenceOutcome::Buffered(reply) => {
                    buffered(reply, observation.as_ref(), &inference.receipt)
                }
                InferenceOutcome::Closed => {
                    let _ = inference.receipt.set(BufferedReceipt::Closed);
                    no_response()
                }
                InferenceOutcome::NoBufferedReply => no_response(),
            });
            *inference.model.lock().expect("model observation") = observation;
        }
    });
    *inference.stream.worker.lock().expect("stream worker") = Some(worker);
    state.lifecycle.test_hooks.before_response_receive().await;
    response.await.map_err(|_| EntryError::internal().reply())
}

fn buffered(
    mut reply: HttpReply,
    model: Option<&RequestObservation>,
    receipt: &OnceLock<BufferedReceipt>,
) -> Response {
    if let Some(model) = model {
        reply.present(model.errors());
    }
    let _ = receipt.set(reply.receipt());
    reply.into_http_response()
}
