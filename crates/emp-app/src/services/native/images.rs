//! Native image forwarding shares account authentication, never response projection.
use super::resolve_headers;
use crate::app::ServerState;
use crate::modules::{AccessContext, AccessOperation, legacy_policy};
use crate::server::disconnect::UpstreamCancel;
use crate::services::request_outcome::RequestGuard;
use emp_router::native_http::{NativeCompleteResponse, NativeHttpError};
use emp_transport::{HttpMethod, HttpTransportErrorKind};
use serde_json::{Value, json};
use std::collections::BTreeMap;

mod credit;
mod routing;
pub(crate) use credit::status as credit_status;
pub(crate) use routing::ImageRoutes;

static CREDIT_IMAGE_REQUESTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(10);

pub(crate) fn execute(
    state: &ServerState,
    operation: &str,
    body: &Value,
    incoming: &BTreeMap<String, String>,
    mut monitor: Option<&mut crate::services::disconnect::DisconnectMonitor>,
) -> Result<NativeCompleteResponse, NativeHttpError> {
    let mut cancel = monitor.as_deref_mut().map(UpstreamCancel::WebSocketPeer);
    let team = legacy_policy(state);
    let hooks = team.call_hooks_for(incoming);
    let mut context = AccessContext::new(incoming, cancel.as_mut())
        .with_hooks(&hooks)
        .with_subscription_scan(state);
    let route = state
        .backend
        .transport
        .image_routes
        .resolve(state, body, context.reborrow())?;
    let delegation = team.image_budget(&route, &context)?;
    let base = route
        .provider
        .value()
        .get("base_url")
        .and_then(Value::as_str)
        .ok_or_else(|| NativeHttpError::router(503, "image backend is not configured"))?
        .trim_end_matches('/');
    let base = base.strip_suffix("/responses").unwrap_or(base);
    let endpoint = format!("{base}/images/{operation}");
    let credit = route.provider.value().get("image_credit").is_some();
    let _credit_slot = if credit {
        Some(CREDIT_IMAGE_REQUESTS.try_acquire().map_err(|_| {
            NativeHttpError::router(
                429,
                "Ten image credit requests are in progress. Retry when an image finishes.",
            )
        })?)
    } else {
        None
    };
    let mut upstream_body;
    let routed_body = if credit {
        upstream_body = body.clone();
        upstream_body["model"] = json!(route.upstream_model);
        &upstream_body
    } else {
        body
    };
    let encoded = serde_json::to_vec(routed_body)
        .map_err(|_| NativeHttpError::router(400, "image request is invalid"))?;
    let mut usage = RequestGuard::prepared(
        state,
        &route,
        body,
        incoming,
        if operation == "edits" {
            "image_edit"
        } else {
            "image_generation"
        },
        &hooks,
    );
    let result =
        (|| {
            let mut incoming = incoming.clone();
            if route.provider.value().get("implicit_native") == Some(&Value::Bool(true)) {
                incoming.retain(|name, _| {
                    !name.eq_ignore_ascii_case("authorization")
                        && !name.eq_ignore_ascii_case("chatgpt-account-id")
                });
            }
            let mut auth = if route.source == emp_domain::RouteSource::ForwardProvider {
                super::auth::ResolvedHeaders {
                    headers: emp_router::upstream_headers(
                        route.provider.value(),
                        emp_domain::Protocol::Responses,
                        &incoming,
                    )
                    .map_err(|error| NativeHttpError::router(error.status(), error.to_string()))?,
                    native_account: None,
                    identity: None,
                }
            } else {
                resolve_headers(state, &route, &incoming, false, false, None)?
            };
            for attempt in 0..2 {
                usage.native_credentials(&route, &auth.headers, auth.native_account.as_deref());
                let mut cancel = monitor.as_deref_mut().map(UpstreamCancel::WebSocketPeer);
                let context = AccessContext::new(&incoming, cancel.as_mut())
                    .with_delegation(delegation)
                    .with_hooks(&hooks);
                usage.access_usage(state.backend.transport.runtime.block_on(
                    team.check_outbound(
                        &route,
                        AccessOperation::Images,
                        auth.identity.clone(),
                        routed_body["service_tier"].as_str(),
                        context,
                    ),
                )?);
                usage.dispatch();
                let runtime = &state.backend.transport.runtime;
                let request = async {
                    let upstream = state
                        .backend
                        .transport
                        .client
                        .open(
                            HttpMethod::Post,
                            &endpoint,
                            auth.headers.clone(),
                            Some(encoded.clone()),
                            false,
                        )
                        .await?;
                    let status = upstream.status();
                    let content_type = upstream
                        .header("content-type")
                        .unwrap_or("application/json")
                        .to_owned();
                    let values = upstream
                        .headers()
                        .map(|(name, value)| (name.to_owned(), json!(value)))
                        .collect::<serde_json::Map<_, _>>();
                    let mut headers: BTreeMap<String, String> =
                        emp_router::native_metadata::native_response_headers(
                            &json!({"headers":values}),
                            &route.requested_model,
                            &route.upstream_model,
                        )
                        .into_iter()
                        .filter_map(|(name, value)| {
                            value.as_str().map(|value| (name, value.to_owned()))
                        })
                        .collect();
                    for name in ["x-codex-imagegen-request-id", "retry-after"] {
                        if let Some(value) = upstream.header(name) {
                            headers.insert(name.to_owned(), value.to_owned());
                        }
                    }
                    let raw = upstream.read_limited(64 * 1024 * 1024).await?;
                    Ok::<_, emp_transport::HttpTransportError>((status, content_type, headers, raw))
                };
                let (status, content_type, headers, raw) = match crate::services::disconnect::raced(
                    runtime,
                    monitor.as_deref_mut(),
                    request,
                ) {
                    crate::services::disconnect::DisconnectRace::Ready(result) => {
                        result.map_err(|error| {
                            if credit && error.may_have_dispatched() {
                                usage.image_credit(None);
                            }
                            transport_error(error.kind())
                        })?
                    }
                    crate::services::disconnect::DisconnectRace::Disconnected => {
                        if credit {
                            usage.image_credit(None);
                        }
                        usage.disconnected();
                        return Err(NativeHttpError::router(499, "Image request cancelled"));
                    }
                };
                let receipt_id = headers
                    .get("x-codex-imagegen-request-id")
                    .or_else(|| headers.get("x-request-id"))
                    .or_else(|| incoming.get("X-EMP-Request-ID"))
                    .cloned();
                if status == 401
                    && attempt == 0
                    && route
                        .provider
                        .value()
                        .get("auth_mode")
                        .and_then(Value::as_str)
                        == Some("account")
                {
                    let refreshed = resolve_headers(state, &route, &incoming, false, true, None);
                    usage.native_retry(emp_router::native_http::NativeRetryDecision {
                        reason: emp_router::native_http::NativeRetryReason::AccountRefresh,
                        status,
                        retry: refreshed.is_ok(),
                    });
                    if let Ok(headers) = refreshed {
                        auth = headers;
                        continue;
                    }
                }
                usage.http_status(status);
                let mut value = serde_json::from_slice::<Value>(&raw).ok();
                if credit && (200..300).contains(&status) {
                    usage.image_credit(value.as_ref().and_then(credit::estimated_cost_nanos));
                }
                state.backend.transport.image_routes.observe(
                    &route,
                    status,
                    &headers,
                    value.as_ref(),
                );
                if let Some(value) = value.as_mut() {
                    if let Some(object) = value.as_object_mut()
                        && !object.contains_key("id")
                        && let Some(id) = receipt_id
                    {
                        object.insert("id".into(), json!(id));
                    }
                    usage.observe(value);
                }
                return Ok(NativeCompleteResponse {
                    status,
                    content_type,
                    body: raw,
                    headers,
                    observation: Default::default(),
                });
            }
            unreachable!("image authentication retries are bounded")
        })();
    if let Err(error) = &result
        && error.status != 499
    {
        usage.native_error(error);
    }
    result
}

fn transport_error(kind: HttpTransportErrorKind) -> NativeHttpError {
    let (status, code) = match kind {
        HttpTransportErrorKind::DnsFailure => (503, "dns_failure"),
        HttpTransportErrorKind::TlsFailure => (502, "tls_failure"),
        HttpTransportErrorKind::ProxyUnavailable => (503, "proxy_unavailable"),
        HttpTransportErrorKind::ConnectTimeout | HttpTransportErrorKind::ReadTimeout => {
            (504, "upstream_timeout")
        }
        HttpTransportErrorKind::ResponseTooLarge => (502, "image_response_too_large"),
        _ => (503, "network_error"),
    };
    NativeHttpError {
        status,
        headers: BTreeMap::new(),
        body: json!({"error":{
        "origin":"transport", "code":code, "type":"network_error",
        "message":format!("[EMP connection] Image request failed: {code}")}}),
    }
}
