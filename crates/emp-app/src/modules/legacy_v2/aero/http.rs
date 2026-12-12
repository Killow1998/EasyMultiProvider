use super::{
    Relay,
    callback::{AeroCallback, AeroRoute, AeroUnavailable},
};
use crate::{
    app::ServerState,
    http::request::Request,
    modules::{
        backend::{
            SESSION_REQUIRED, UNAVAILABLE,
            http::{open_json, relay_response},
        },
        identity::{CallLease, Caller},
    },
    server::http::stream::BodyOutput,
    server::http::{error::HttpReply, inference::InferenceOutcome},
    services::{
        disconnect::{DisconnectMonitor, DisconnectRace},
        observation::request::{Phase, RequestObservation},
    },
};
use emp_transport::HttpResponse;
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) enum RelayError {
    Disconnected,
    History(emp_context::HistoryError),
    Request(u16, &'static str, &'static str),
}

impl RelayError {
    pub(super) const DISABLED: (u16, &'static str, &'static str) = (
        404,
        "module_disabled",
        "Enable the Aero module to use this model.",
    );

    fn unavailable() -> Self {
        let (status, code, message) = UNAVAILABLE;
        Self::Request(status, code, message)
    }
}

pub(super) struct Upstream {
    pub(super) response: HttpResponse,
    _relay: Relay,
}

impl AeroCallback<'_> {
    pub(crate) fn relay_http(
        &self,
        downstream: &mut BodyOutput,
        request: Request<'_>,
        body: &Value,
        observation: &mut RequestObservation,
        compact: bool,
    ) -> Option<InferenceOutcome> {
        let aero = self.route(body)?;
        if downstream.callback_cancel().is_some() {
            return Some(crate::api::responses::recursive_callback());
        }
        let headers = observation.headers(request.incoming());
        Some(match aero {
            Ok(route) => route.relay(downstream, body, (request, &headers), observation, compact),
            Err(unavailable) => unavailable.reply(body, (request, &headers), observation),
        })
    }
}

impl AeroRoute<'_> {
    fn relay(
        &self,
        downstream: &mut BodyOutput,
        body: &Value,
        (request, incoming): (Request<'_>, &BTreeMap<String, String>),
        observation: &mut RequestObservation,
        compact: bool,
    ) -> InferenceOutcome {
        let state = self.state;
        let monitor = downstream
            .disconnect()
            .map_err(|_| RelayError::unavailable());
        let upstream = monitor.and_then(|mut monitor| {
            state
                .backend
                .transport
                .runtime
                .block_on(open(
                    self,
                    body,
                    (request, incoming),
                    observation,
                    (compact, |caller, authorization, lease| {
                        downstream.delegate(|take_parent| {
                            state.backend.aero_callers.delegate(
                                caller,
                                authorization,
                                lease,
                                take_parent,
                            )
                        })
                    }),
                    &mut monitor,
                ))
                .map(|upstream| (upstream, monitor))
        });
        let (mut upstream, mut monitor) = match upstream {
            Ok(upstream) => upstream,
            Err(RelayError::Disconnected) => return InferenceOutcome::NoBufferedReply,
            Err(RelayError::History(error)) => {
                return InferenceOutcome::Buffered(crate::api::history_http_error(
                    &error,
                    observation,
                ));
            }
            Err(RelayError::Request(status, code, message)) => {
                return InferenceOutcome::Buffered(HttpReply::error(status, message, Some(code)));
            }
        };
        relay_response(
            state,
            downstream,
            observation,
            &mut monitor,
            &mut upstream.response,
        );
        InferenceOutcome::NoBufferedReply
    }
}

type AeroError = (u16, &'static str, &'static str);

fn validate(
    body: &Value,
    request: Request<'_>,
    incoming: &BTreeMap<String, String>,
    observation: &mut RequestObservation,
) -> Result<String, AeroError> {
    observation.delegated_route("aero");
    observation.phase(Phase::ValidateInput);
    let anchor =
        emp_context::request_history_anchor(body.as_object().expect("request body"), incoming).ok();
    let session = anchor
        .as_ref()
        .and_then(|anchor| anchor.thread_id.as_deref())
        .or_else(|| {
            incoming
                .iter()
                .find(|(key, _)| {
                    key.eq_ignore_ascii_case("session-id")
                        || key.eq_ignore_ascii_case("session_id")
                        || key.eq_ignore_ascii_case("x-session-id")
                })
                .map(|(_, value)| value.as_str())
        })
        .or_else(|| body["prompt_cache_key"].as_str())
        .ok_or(SESSION_REQUIRED)?
        .to_owned();
    observation.phase(Phase::Execute);
    if request
        .source
        .is_some_and(|source| source.delegation.is_some())
    {
        return Err((
            403,
            "aero_recursive_route",
            "An Aero role must use an EMP model source.",
        ));
    }
    Ok(session)
}

impl AeroUnavailable {
    fn error(
        self,
        body: &Value,
        (request, incoming): (Request<'_>, &BTreeMap<String, String>),
        observation: &mut RequestObservation,
    ) -> AeroError {
        validate(body, request, incoming, observation)
            .err()
            .unwrap_or(RelayError::DISABLED)
    }

    pub(crate) fn reply(
        self,
        body: &Value,
        request: (Request<'_>, &BTreeMap<String, String>),
        observation: &mut RequestObservation,
    ) -> InferenceOutcome {
        let (status, code, message) = self.error(body, request, observation);
        InferenceOutcome::Buffered(HttpReply::error(status, message, Some(code)))
    }

    pub(crate) fn websocket_error(
        self,
        turn: Option<(&Value, Request<'_>, &BTreeMap<String, String>)>,
        observation: &mut RequestObservation,
    ) -> Value {
        let (status, code, message) = match turn {
            Some((body, request, incoming)) => self.error(body, (request, incoming), observation),
            None => {
                observation.delegated_route("aero");
                RelayError::DISABLED
            }
        };
        crate::api::emp_websocket_error(status, code, message)
    }
}

pub(super) async fn open(
    route: &AeroRoute<'_>,
    body: &Value,
    (request, incoming): (Request<'_>, &BTreeMap<String, String>),
    observation: &mut RequestObservation,
    (compact, register): (
        bool,
        impl FnOnce(Caller, Option<String>, Option<CallLease>) -> Option<String>,
    ),
    monitor: &mut DisconnectMonitor,
) -> Result<Upstream, RelayError> {
    let session = validate(body, request, incoming, observation)
        .map_err(|(status, code, message)| RelayError::Request(status, code, message))?;
    let state = route.state;
    let endpoint = tokio::task::block_in_place(|| route.worker.aero(state, &route.config))
        .map_err(|_| RelayError::unavailable())?;
    let caller = request
        .source
        .and_then(|source| source.caller.clone())
        .unwrap_or_else(|| Caller {
            id: "local".into(),
            name: String::new(),
            used_device_key: false,
        });
    let caller_id = caller.id.clone();
    let caller_key = register(
        caller,
        request.header("Authorization").map(str::to_owned),
        request.source.and_then(|source| source.aero_lease.clone()),
    )
    .ok_or_else(RelayError::unavailable)?;
    let mut headers = BTreeMap::from([
        (
            "Authorization".into(),
            format!("Bearer {}", endpoint.inbound_key),
        ),
        ("Content-Type".into(), "application/json".into()),
        ("session_id".into(), session),
        ("X-Aero-Caller-Key".into(), caller_key),
        ("X-Aero-Caller-Id".into(), caller_id),
    ]);
    for (key, value) in incoming {
        if matches!(
            key.to_ascii_lowercase().as_str(),
            "x-codex-turn-metadata"
                | "x-codex-thread-id"
                | "x-codex-parent-thread-id"
                | "originator"
                | "version"
        ) {
            headers.insert(key.clone(), value.clone());
        }
    }
    let url = format!(
        "{}/responses{}",
        endpoint.url,
        if compact { "/compact" } else { "" }
    );
    let sanitized;
    let body = if body.get("_aero_visible_input").is_some() {
        sanitized = {
            let mut clean = body.clone();
            clean
                .as_object_mut()
                .expect("request object")
                .remove("_aero_visible_input");
            clean
        };
        &sanitized
    } else {
        body
    };
    let mut response = open_module(state, monitor, &url, &headers, body).await?;
    if response.status() == 409 && response.header("x-aero-history") == Some("required") {
        observation.phase(Phase::PrepareHistory);
        let reader = emp_codex::history::CodexHomeHistoryReader::new(&state.backend.codex.home);
        let visible =
            tokio::task::block_in_place(|| emp_context::prepare(body, incoming, false, &reader))
                .map_err(RelayError::History)?;
        let mut materialized = body.clone();
        materialized["_aero_visible_input"] = visible["input"].clone();
        response = open_module(state, monitor, &url, &headers, &materialized).await?;
        observation.phase(Phase::Execute);
    }
    Ok(Upstream {
        response,
        _relay: endpoint,
    })
}

async fn open_module(
    state: &ServerState,
    monitor: &mut DisconnectMonitor,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: &Value,
) -> Result<HttpResponse, RelayError> {
    match open_json(state, monitor, url, headers, body).await {
        DisconnectRace::Ready(Ok(response)) => Ok(response),
        DisconnectRace::Ready(Err(_)) => Err(RelayError::unavailable()),
        DisconnectRace::Disconnected => Err(RelayError::Disconnected),
    }
}
