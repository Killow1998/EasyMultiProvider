use crate::app::ServerState;
use crate::modules::{CallHooks, callbacks::CallbackCancel};
use crate::services::disconnect::{DisconnectRace, UpstreamCancel};
use crate::services::providers::save_learned_protocol;
use crate::services::request_outcome::RequestGuard;
use emp_domain::{ResolvedRoute, RouteResolutionError};
use emp_router::failure_policy;
use emp_router::{CompleteResponse, ExternalRouter, ExternalStream, ProjectionIds, RouterError};
use emp_state::{config::LearnedProtocol, observed_at_now};
use emp_transport::{FailureClass, FailurePhase, UpstreamFailure};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub(crate) enum ExternalRequestError {
    Router(RouterError, Box<ResolvedRoute>),
    Route(RouteResolutionError),
    Unsupported,
    Disconnected,
}

pub(crate) fn complete(
    state: &ServerState,
    route: &ResolvedRoute,
    body: &Value,
    (incoming, hooks): (&BTreeMap<String, String>, &CallHooks),
    ids: &ProjectionIds,
    cancel: Option<&CallbackCancel>,
) -> Result<CompleteResponse, ExternalRequestError> {
    let started = Instant::now();
    let cancelled = || cancel.is_some_and(CallbackCancel::is_cancelled);
    let router = router(state, &cancelled);
    let router = &router;
    let mut outcome = RequestGuard::prepared(state, route, body, incoming, "responses", hooks)
        .started_at(started);
    let execution = Execution {
        state,
        route,
        body,
        incoming,
    };
    let mut cancel = cancel.cloned().map(UpstreamCancel::Callback);
    let (result, candidate) = state.backend.transport.runtime.block_on(execution.run(
        cancel.as_mut(),
        &mut outcome,
        |candidate| async move {
            router
                .execute_complete(&candidate, body, incoming, ids)
                .await
        },
    ))?;
    let learned = LearnedProtocol::from_route(route, candidate.protocol, observed_at_now());
    outcome.http_status(result.status);
    outcome.upstream_observation(&result.observation);
    outcome.observe(&result.body);
    if result.body["status"] == "completed" {
        crate::services::context::record(state, &candidate, body, incoming, true);
    }
    save_learned_protocol(state, learned);
    Ok(result)
}

pub(crate) async fn open_stream(
    state: &ServerState,
    route: &ResolvedRoute,
    body: &Value,
    incoming: &BTreeMap<String, String>,
    ids: &ProjectionIds,
    monitor: Option<&mut UpstreamCancel<'_>>,
    outcome: &mut RequestGuard<'_>,
) -> Result<(ExternalStream, ResolvedRoute), ExternalRequestError> {
    let cancel = monitor
        .as_deref()
        .and_then(UpstreamCancel::callback)
        .cloned();
    let cancelled = || cancel.as_ref().is_some_and(CallbackCancel::is_cancelled);
    let router = router(state, &cancelled);
    let router = &router;
    Execution {
        state,
        route,
        body,
        incoming,
    }
    .run(monitor, outcome, |candidate| async move {
        router.open_stream(&candidate, body, incoming, ids).await
    })
    .await
}

pub(super) fn router<'state>(
    state: &'state ServerState,
    cancelled: &'state (dyn Fn() -> bool + Sync),
) -> ExternalRouter<'state> {
    ExternalRouter::new(
        &state.backend.transport.client,
        state.backend.configuration.official_models,
    )
    .with_gemini_signatures(state.backend.transport.gemini_signatures.clone())
    .with_deepseek_reasoning(std::sync::Arc::new(DeepSeekCipher(
        state.backend.configuration.vault.cipher(),
    )))
    .with_cancellation(cancelled)
}

pub(super) fn project_context_payload(
    state: &ServerState,
    route: &ResolvedRoute,
    body: &Value,
    incoming: &BTreeMap<String, String>,
) -> Result<Value, RouterError> {
    if emp_router::preserves_deepseek_reasoning(route) {
        return router(state, &|| false).project_payload(route, body, incoming);
    }
    emp_router::project_external_payload(route, body)
}

struct DeepSeekCipher(emp_state::fernet::Fernet);

impl emp_router::DeepSeekReasoningCodec for DeepSeekCipher {
    fn seal(&self, state: &Value) -> String {
        String::from_utf8(self.0.encrypt(state.to_string().as_bytes()))
            .expect("Fernet tokens are ASCII")
    }

    fn open(&self, token: &str) -> Option<Value> {
        let state = self.0.decrypt(token.as_bytes()).ok()?;
        serde_json::from_slice(&state).ok()
    }
}

struct Execution<'a> {
    state: &'a ServerState,
    route: &'a ResolvedRoute,
    body: &'a Value,
    incoming: &'a BTreeMap<String, String>,
}

impl Execution<'_> {
    async fn run<T, F: Future<Output = Result<T, RouterError>>>(
        &self,
        mut monitor: Option<&mut UpstreamCancel<'_>>,
        outcome: &mut RequestGuard<'_>,
        mut request: impl FnMut(ResolvedRoute) -> F,
    ) -> Result<(T, ResolvedRoute), ExternalRequestError> {
        let Self {
            state,
            route,
            body,
            incoming,
        } = *self;
        let recovery = &state.backend.native_websocket_connections.cpa;
        let cpa = super::native_connections::CpaTurn::identify(route, body, incoming);
        if let Some(turn) = cpa
            && let Err(error) = recovery.retry_over_http(turn)
        {
            outcome.router_error(&error);
            return Err(ExternalRequestError::Router(error, Box::new(route.clone())));
        }
        let candidates = emp_router::protocol_candidates(route);
        'candidate: for (index, protocol) in candidates.iter().copied().enumerate() {
            let candidate = route
                .with_protocol(protocol)
                .map_err(ExternalRequestError::Route)?;
            outcome.candidate(&candidate);
            for attempt in 0..3 {
                outcome.dispatch();
                let DisconnectRace::Ready(result) =
                    UpstreamCancel::race(monitor.as_deref_mut(), request(candidate.clone())).await
                else {
                    outcome.disconnected_before_delivery();
                    return Err(ExternalRequestError::Disconnected);
                };
                let error = match result {
                    Ok(result) => return Ok((result, candidate)),
                    Err(error) => error,
                };
                if error.error_class() == FailureClass::ContextLengthExceeded {
                    tokio::task::block_in_place(|| {
                        crate::services::context::record(state, &candidate, body, incoming, false)
                    });
                }
                let retry = if let Some(turn) = cpa
                    && error.retry_after_seconds().is_some_and(|delay| delay > 0)
                {
                    recovery.defer(turn, &error);
                    None
                } else {
                    retry_delay(&error, attempt, &candidate)
                };
                let fallback = retry.is_none()
                    && index + 1 < candidates.len()
                    && error.failure_reason() != Some("model_not_found")
                    && failure_policy::protocol_fallback_allowed(error.status(), false, false);
                if let Some(delay) = retry.or(fallback.then_some(Duration::ZERO)) {
                    outcome.retry(attempt, delay, &error, fallback);
                    if fallback {
                        continue 'candidate;
                    }
                    if matches!(
                        UpstreamCancel::race(monitor.as_deref_mut(), tokio::time::sleep(delay))
                            .await,
                        DisconnectRace::Disconnected
                    ) {
                        outcome.disconnected_before_delivery();
                        return Err(ExternalRequestError::Disconnected);
                    }
                    continue;
                }
                outcome.router_error(&error);
                return Err(ExternalRequestError::Router(error, Box::new(candidate)));
            }
        }
        outcome.status(503, "router_error");
        Err(ExternalRequestError::Unsupported)
    }
}

fn retry_delay(error: &RouterError, attempt: usize, route: &ResolvedRoute) -> Option<Duration> {
    let failure = UpstreamFailure {
        error_class: error.error_class(),
        status: error.status(),
        phase: FailurePhase::TerminalValidation,
        terminal_event: false,
        failure_reason: error.failure_reason().map(str::to_owned),
        retry_after_seconds: error.retry_after_seconds(),
    };
    let free_route = route
        .upstream_model
        .trim()
        .to_ascii_lowercase()
        .ends_with(":free");
    failure_policy::external_http_retry_allowed(&failure, attempt, false, false, free_route).then(
        || {
            failure
                .retry_after_seconds
                .map(Duration::from_secs)
                .unwrap_or_else(|| failure_policy::external_backoff_delay(attempt))
        },
    )
}
