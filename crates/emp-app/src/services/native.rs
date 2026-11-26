use crate::app::ServerState;
use crate::modules::{callbacks::CallbackCancel, team_hooks};
use crate::services::catalog::response_catalog_etag;
use crate::services::disconnect::DisconnectMonitor;
use crate::services::disconnect::{DisconnectRace, UpstreamCancel};
use crate::services::request_outcome::RequestGuard;
use emp_domain::ResolvedRoute;
use emp_modules::team_hooks::AccessOperation;
use emp_router::ProjectionIds;
use emp_router::native_http::NativeRouter;
use emp_router::native_http::NativeStream;
use emp_router::native_http::NativeWebSocketPlan;
use emp_router::native_http::{NativeCompleteResponse, NativeHttpError};
use serde_json::Value;
use std::collections::BTreeMap;
use std::{future::Future, pin::Pin, sync::Mutex, time::Instant};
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
    let cancel = monitor
        .as_deref()
        .and_then(UpstreamCancel::callback)
        .cloned();
    let result = {
        let receipt = Mutex::new(&mut *usage);
        let identity = Mutex::new(None);
        let before_request = |tier, deadline| -> Authorization<'_> {
            Box::pin(authorize(
                state,
                route,
                incoming,
                AccessOperation::Responses,
                &receipt,
                &identity,
                tier,
                deadline,
                cancel.as_ref(),
            ))
        };
        let on_retry = |decision| receipt.lock().unwrap().native_retry(decision);
        let router = NativeRouter::new(&state.backend.transport.client)
            .with_retry_observer(&on_retry)
            .with_before_request(&before_request);
        let open = router.open_stream(
            route,
            body.as_object().unwrap(),
            plaintext_collaboration(config),
            ids,
            |refresh| {
                let headers = tokio::task::block_in_place(|| {
                    resolve_headers(state, route, incoming, true, refresh, cancel.as_ref())
                })?;
                *identity.lock().unwrap() = headers.identity;
                receipt.lock().unwrap().native_credentials(
                    route,
                    &headers.headers,
                    headers.native_account.as_deref(),
                );
                Ok(headers.headers)
            },
        );
        UpstreamCancel::race(monitor, open).await
    };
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

pub(crate) fn buffered(
    state: &ServerState,
    route: &ResolvedRoute,
    config: &Value,
    body: &Value,
    incoming: &BTreeMap<String, String>,
    compact: bool,
    monitor: Option<&mut UpstreamCancel<'_>>,
) -> Option<Result<NativeCompleteResponse, NativeHttpError>> {
    let cancel = monitor
        .as_deref()
        .and_then(UpstreamCancel::callback)
        .cloned();
    let operation = if compact { "compact" } else { "responses" };
    let mut usage = RequestGuard::new(state, route, body, incoming, None, operation);
    let result = {
        let receipt = Mutex::new(&mut usage);
        let identity = Mutex::new(None);
        let before_request = |tier, deadline| -> Authorization<'_> {
            let operation = if compact {
                AccessOperation::Compact
            } else {
                AccessOperation::Responses
            };
            Box::pin(authorize(
                state,
                route,
                incoming,
                operation,
                &receipt,
                &identity,
                tier,
                deadline,
                cancel.as_ref(),
            ))
        };
        let on_retry = |decision| receipt.lock().unwrap().native_retry(decision);
        let router = NativeRouter::new(&state.backend.transport.client)
            .with_retry_observer(&on_retry)
            .with_before_request(&before_request);
        let headers = |refresh| {
            let headers = resolve_headers(state, route, incoming, false, refresh, cancel.as_ref())?;
            *identity.lock().unwrap() = headers.identity;
            receipt.lock().unwrap().native_credentials(
                route,
                &headers.headers,
                headers.native_account.as_deref(),
            );
            Ok(headers.headers)
        };
        let execute = router.execute_buffered(
            route,
            body.as_object().unwrap(),
            plaintext_collaboration(config),
            true,
            compact,
            headers,
        );
        UpstreamCancel::raced(&state.backend.transport.runtime, monitor, execute)
    };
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
) -> Result<(NativeWebSocketPlan, Option<String>, Option<String>), NativeHttpError> {
    let headers = resolve_headers(state, route, incoming, true, false, None)?;
    NativeRouter::new(&state.backend.transport.client)
        .prepare_websocket(
            route,
            body.as_object().unwrap(),
            plaintext_collaboration(config),
            headers.headers,
        )
        .map(|plan| (plan, headers.native_account, headers.identity))
}

type Authorization<'a> = Pin<Box<dyn Future<Output = Result<(), NativeHttpError>> + Send + 'a>>;

#[expect(
    clippy::too_many_arguments,
    reason = "Authorization binds the exact outbound payload to the credentials and request receipt"
)]
async fn authorize(
    state: &ServerState,
    route: &ResolvedRoute,
    incoming: &BTreeMap<String, String>,
    operation: AccessOperation,
    receipt: &Mutex<&mut RequestGuard<'_>>,
    identity: &Mutex<Option<String>>,
    tier: Option<String>,
    deadline: Option<Instant>,
    cancel: Option<&CallbackCancel>,
) -> Result<(), NativeHttpError> {
    auth::check_cancelled(cancel)?;
    let identity = identity.lock().unwrap().clone();
    let facts = team_hooks::facts(state, route, operation, identity, tier.as_deref());
    let attachment = team_hooks::check(state, facts, incoming, deadline).await?;
    let mut receipt = receipt.lock().unwrap();
    receipt.access_usage(attachment);
    receipt.dispatch();
    Ok(())
}
