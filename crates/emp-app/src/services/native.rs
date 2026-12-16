use crate::app::ServerState;
use crate::modules::{AccessContext, AccessOperation, CallHooks, module_policy};
use crate::services::catalog::response_catalog_etag;
use crate::services::disconnect::DisconnectMonitor;
use crate::services::disconnect::{DisconnectRace, UpstreamCancel};
use crate::services::request_outcome::RequestGuard;
use emp_domain::ResolvedRoute;
use emp_router::ProjectionIds;
use emp_router::native_http::NativeRouter;
use emp_router::native_http::NativeStream;
use emp_router::native_http::NativeWebSocketPlan;
use emp_router::native_http::{NativeCompleteResponse, NativeHttpError};
use serde_json::Value;
use std::collections::BTreeMap;
use std::{future::Future, pin::Pin, sync::Mutex};
mod auth;
use auth::resolve_headers;
pub(crate) mod images;

pub(crate) fn plaintext_collaboration(config: &Value) -> bool {
    config["external_collaboration"] != "off"
}

fn replace_catalog_etag(state: &ServerState, headers: &mut BTreeMap<String, String>) {
    headers.remove("x-models-etag");
    if let Some(etag) = response_catalog_etag(state) {
        headers.insert("X-Models-Etag".to_owned(), etag);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Stream open uses the caller's request receipt and disconnect monitor"
)]
pub(crate) async fn open_stream(
    state: &ServerState,
    route: &ResolvedRoute,
    config: &Value,
    body: &Value,
    incoming: &BTreeMap<String, String>,
    ids: &ProjectionIds,
    monitor: Option<&mut UpstreamCancel<'_>>,
    usage: &mut RequestGuard<'_>,
) -> Result<Option<NativeStream>, NativeHttpError> {
    let result = authorized_http(
        state,
        route,
        incoming,
        (AccessOperation::Responses, None),
        true,
        monitor,
        usage,
        async |router, headers| {
            router
                .open_stream(
                    route,
                    body.as_object().unwrap(),
                    plaintext_collaboration(config),
                    ids,
                    headers,
                )
                .await
        },
    )
    .await;
    let result = match result {
        DisconnectRace::Ready(result) => result,
        DisconnectRace::Disconnected => return Ok(None),
    };
    match result {
        Ok(mut stream) => {
            replace_catalog_etag(state, &mut stream.headers);
            Ok(Some(stream))
        }
        Err(mut error) => {
            usage.native_error(&error);
            crate::services::failure_feedback::annotate_native(&mut error, route);
            Err(error)
        }
    }
}

pub(crate) fn record_open_disconnect(usage: &mut RequestGuard<'_>, monitor: &DisconnectMonitor) {
    if monitor.is_draining() {
        usage.drained();
    } else if monitor.is_interrupted() {
        usage.interrupted();
    } else {
        usage.disconnected_before_delivery();
    }
}

pub(crate) fn buffered_deadline(state: &ServerState) -> std::time::Instant {
    state
        .backend
        .transport
        .client
        .policy()
        .timeout_policy()
        .non_stream_deadline(std::time::Instant::now())
}

pub(crate) fn buffered(
    state: &ServerState,
    route: &ResolvedRoute,
    config: &Value,
    body: &Value,
    (incoming, hooks): (&BTreeMap<String, String>, &CallHooks),
    compact: bool,
    (deadline, monitor): (std::time::Instant, Option<&mut UpstreamCancel<'_>>),
) -> Option<Result<NativeCompleteResponse, NativeHttpError>> {
    let (operation, label) = if compact {
        (AccessOperation::Compact, "compact")
    } else {
        (AccessOperation::Responses, "responses")
    };
    let mut usage = RequestGuard::prepared(state, route, body, incoming, label, hooks);
    let result = state.backend.transport.runtime.block_on(authorized_http(
        state,
        route,
        incoming,
        (operation, Some(deadline)),
        false,
        monitor,
        &mut usage,
        async |router, headers| {
            let execute = router.execute_buffered(
                route,
                body.as_object().unwrap(),
                plaintext_collaboration(config),
                true,
                (compact, Some(deadline)),
                headers,
            );
            tokio::time::timeout_at(deadline.into(), execute)
                .await
                .map_err(|_| NativeHttpError::router(504, "upstream request timed out"))?
        },
    ));
    let DisconnectRace::Ready(result) = result else {
        usage.disconnected_before_delivery();
        return None;
    };
    Some(match result {
        Ok(mut result) => {
            usage.http_status(result.status);
            usage.upstream_observation(&result.observation);
            if let Ok(value) = serde_json::from_slice::<Value>(&result.body) {
                usage.observe(&value);
                if !compact {
                    crate::services::context::record_event(
                        state,
                        route,
                        body,
                        &serde_json::json!({"type":format!("response.{}",value["status"].as_str().unwrap_or("unknown")),"response":value}),
                    );
                }
            }
            replace_catalog_etag(state, &mut result.headers);
            Ok(result)
        }
        Err(mut error) => {
            usage.native_error(&error);
            if !compact {
                crate::services::context::record_event(
                    state,
                    route,
                    body,
                    &serde_json::json!({"type":"error","error":error.body["error"]}),
                );
            }
            crate::services::failure_feedback::annotate_native(&mut error, route);
            Err(error)
        }
    })
}

pub(crate) fn websocket_plan(
    state: &ServerState,
    route: &ResolvedRoute,
    config: &Value,
    body: &Value,
    incoming: &BTreeMap<String, String>,
) -> Result<(NativeWebSocketPlan, Option<String>), NativeHttpError> {
    let headers = if route.can_try_cpa_websocket() {
        let mut headers =
            emp_router::upstream_headers(route.provider.value(), route.protocol, incoming)
                .map_err(|error| NativeHttpError::router(error.status(), error.to_string()))?;
        headers.insert(
            "OpenAI-Beta".into(),
            "responses_websockets=2026-02-06".into(),
        );
        auth::ResolvedHeaders {
            headers,
            identity: None,
        }
    } else {
        resolve_headers(state, route, incoming, true, false, None)?
    };
    NativeRouter::new(&state.backend.transport.client)
        .prepare_websocket(
            route,
            body.as_object().unwrap(),
            plaintext_collaboration(config),
            headers.headers,
        )
        .map(|plan| (plan, headers.identity))
}

type Authorization<'a> = Pin<Box<dyn Future<Output = Result<(), NativeHttpError>> + Send + 'a>>;

type RefreshedHeaders<'a> =
    Pin<Box<dyn Future<Output = Result<BTreeMap<String, String>, NativeHttpError>> + Send + 'a>>;

type HeaderResolver<'a> =
    dyn Fn(bool) -> Result<BTreeMap<String, String>, NativeHttpError> + Sync + 'a;

#[expect(
    clippy::too_many_arguments,
    reason = "Native HTTP binds the final payload to its authentication and request receipt"
)]
async fn authorized_http<T>(
    state: &ServerState,
    route: &ResolvedRoute,
    incoming: &BTreeMap<String, String>,
    (operation, deadline): (AccessOperation, Option<std::time::Instant>),
    streaming: bool,
    monitor: Option<&mut UpstreamCancel<'_>>,
    usage: &mut RequestGuard<'_>,
    execute: impl AsyncFnOnce(&NativeRouter<'_>, &HeaderResolver<'_>) -> T,
) -> DisconnectRace<T> {
    let team = module_policy(state);
    let cancel = monitor
        .as_deref()
        .and_then(UpstreamCancel::callback)
        .cloned();
    let hooks = usage.hooks().clone();
    let attempt = Mutex::new((usage, None::<String>));
    let before_request = |tier: Option<String>, attempt_deadline| -> Authorization<'_> {
        let (attempt, cancel, team, hooks) = (&attempt, cancel.as_ref(), &team, &hooks);
        Box::pin(async move {
            auth::check_cancelled(cancel)?;
            let identity = attempt.lock().unwrap().1.clone();
            let attachment = team
                .check_outbound(
                    route,
                    operation,
                    identity,
                    tier.as_deref(),
                    AccessContext::new(incoming, None)
                        .with_deadline(deadline.or(attempt_deadline))
                        .with_hooks(hooks),
                )
                .await?;
            if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                return Err(NativeHttpError::router(504, "upstream request timed out"));
            }
            let mut attempt = attempt.lock().unwrap();
            attempt.0.access_usage(attachment);
            attempt.0.dispatch();
            Ok(())
        })
    };
    let on_retry = |decision| attempt.lock().unwrap().0.native_retry(decision);
    let set_headers = |headers: auth::ResolvedHeaders| {
        let mut attempt = attempt.lock().unwrap();
        attempt
            .0
            .native_credentials(route, &headers.headers, headers.identity.as_deref());
        attempt.1 = headers.identity;
        headers.headers
    };
    let retry_refresh = crate::services::quota::RetryRefresh::default();
    let refresh = |deadline| -> RefreshedHeaders<'_> {
        let (hooks, cancel, set_headers, retry_refresh) =
            (&hooks, cancel.as_ref(), &set_headers, &retry_refresh);
        Box::pin(async move {
            let provider = route.provider.value();
            let account = provider["account"].as_object().expect("account route");
            let id = auth::refreshable_account(state, account)?;
            let mut access_cancel = cancel.cloned().map(UpstreamCancel::Callback);
            let context = AccessContext::new(incoming, access_cancel.as_mut())
                .with_deadline(Some(deadline))
                .with_hooks(hooks);
            crate::services::quota::refresh_for_retry(state, id, context, deadline, retry_refresh)
                .await?;
            auth::check_cancelled(cancel)?;
            let headers = tokio::task::block_in_place(|| {
                resolve_headers(state, route, incoming, false, false, None)
            })?;
            Ok(set_headers(headers))
        })
    };
    let router = NativeRouter::new(&state.backend.transport.client)
        .with_retry_observer(&on_retry)
        .with_before_request(&before_request)
        .with_refresh_headers(&refresh);
    let resolve = |_| {
        let read = || resolve_headers(state, route, incoming, streaming, false, cancel.as_ref());
        let headers = if streaming {
            tokio::task::block_in_place(read)
        } else {
            read()
        }?;
        Ok(set_headers(headers))
    };
    let result = UpstreamCancel::race(monitor, execute(&router, &resolve)).await;
    let completion = retry_refresh.cancel();
    if matches!(result, DisconnectRace::Disconnected)
        && let Some(completion) = completion
    {
        let _ = completion.await;
    }
    result
}
