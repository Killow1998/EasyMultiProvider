use super::{
    body::{
        BodyError, JsonBody, MANAGEMENT_BODY_LIMIT, body_size_error, read_frame, request_length,
    },
    error::{EntryError, JsonReply, insert_security_headers},
    management::ManagementSession,
    proxy::{
        RequestAccess, local_caller, proxy_identity_with_decision, request_source,
        require_local_proxy, require_proxy,
    },
};
use crate::{
    app::ServerState,
    http::request::{
        Request as RawRequest, RequestSource, module_runtime_target, request_body_timeout,
    },
    modules::{
        accounts::AccountScope,
        identity::CallerDelegation,
        process::DataEndpoint,
        registry::{ActiveModule, HttpRoute, Protocol, Runtime, public_route},
    },
    server::{
        connection::{ConnectionContext, ForwardCancellation, wait_for_read_close},
        run_blocking,
    },
    util::system_now,
};
use axum::{
    body::Body,
    extract::{ConnectInfo, Request},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, Version, header},
    response::{IntoResponse, Response},
};
use emp_modules::{
    handshake::{OPERATION_HEADER, ROUTE_ID_HEADER},
    manifest::RouteAuth,
};
use emp_transport::TimeoutPolicy;
use futures_util::{StreamExt as _, stream};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use std::{
    convert::Infallible,
    future::pending,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
};
use tokio::{
    net::TcpStream,
    sync::{oneshot, watch},
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};

const UNAVAILABLE: EntryError = EntryError::Json(503, "module data endpoint is unavailable", None);
const BAD_GATEWAY: EntryError = EntryError::Json(502, "module data request failed", None);
const CORE_REQUEST_HEADERS: &[&str] = &[
    "authorization",
    "content-length",
    "cookie",
    "cookie2",
    "forwarded",
    "host",
    "origin",
    "referer",
    "x-real-ip",
];
const HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

impl From<ForwardCancellation> for EntryError {
    fn from(cause: ForwardCancellation) -> Self {
        match cause {
            ForwardCancellation::Generation => UNAVAILABLE,
            ForwardCancellation::UploadTimeout => BodyError::Timeout.into(),
            ForwardCancellation::Peer | ForwardCancellation::ResponseTimeout => BAD_GATEWAY,
        }
    }
}

#[derive(Clone)]
pub(in crate::server) enum ModuleTarget {
    Scoped {
        id: String,
        target: String,
    },
    Public {
        route: HttpRoute,
        limit: usize,
        module: Arc<ActiveModule>,
    },
}

impl ModuleTarget {
    pub(in crate::server) async fn resolve(
        request: RawRequest<'_>,
        state: &Arc<ServerState>,
    ) -> Result<Option<Self>, EntryError> {
        if let Some(target) = module_runtime_target(request.target) {
            let end = target.find(['/', '?']).unwrap_or(target.len());
            let (id, target) = target.split_at(end);
            return Ok(Some(Self::Scoped {
                id: id.into(),
                target: target.into(),
            }));
        }
        let Some(route) = public_route(request.method.as_str(), request.raw_path()) else {
            return Ok(None);
        };
        let state = state.clone();
        run_blocking(move || {
            let slot = state.backend.modules.registry.running(route.owner);
            match (slot.protocol, slot.runtime) {
                (Some(Protocol::V3), Some(Runtime::V3(module))) => {
                    let declared = module
                        .routes
                        .get(route.path)
                        .and_then(|methods| methods.get(route.method))
                        .filter(|route| route.public)
                        .cloned()
                        .ok_or(EntryError::MODULE_DISABLED)?;
                    Ok(Some(Self::Public {
                        route: declared,
                        module,
                        limit: route.limit,
                    }))
                }
                (Some(Protocol::V3), _) => Err(EntryError::MODULE_DISABLED),
                _ => Ok(None),
            }
        })
        .await
        .map_err(|_| EntryError::internal())?
    }
}

pub(super) async fn dispatch(
    state: Arc<ServerState>,
    resolved: ModuleTarget,
    mut incoming: Request,
) -> Result<Response, EntryError> {
    let raw = super::raw_head(incoming.extensions())?.clone();
    let connection = incoming
        .extensions()
        .get::<ConnectionContext>()
        .expect("connection context")
        .clone();
    let ConnectInfo(peer) = *incoming
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .expect("connection peer");
    let request = raw.request();
    let (module, route, target, public) = match resolved {
        ModuleTarget::Scoped { id, target } => {
            if !target.starts_with('/') {
                return Err(EntryError::NotFound);
            }
            let state = state.clone();
            let module = run_blocking(move || state.backend.modules.registry.get(&id))
                .await
                .map_err(|_| EntryError::internal())?
                .ok_or(EntryError::NotFound)?;
            let path = target
                .split_once('?')
                .map_or(target.as_str(), |(path, _)| path);
            let methods = module.routes.get(path).ok_or(EntryError::NotFound)?;
            let Some(route) = methods
                .get(request.method.as_str())
                .filter(|route| !route.public)
            else {
                let allow = methods
                    .iter()
                    .filter(|(_, route)| !route.public)
                    .map(|(method, _)| method.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                if allow.is_empty() {
                    return Err(EntryError::NotFound);
                }
                return Ok(JsonReply::new(405, "")
                    .with_status_text("Method Not Allowed")
                    .with_header("Allow", allow)
                    .into_response());
            };
            let route = route.clone();
            (module, route, target, None)
        }
        ModuleTarget::Public {
            route,
            module,
            limit,
        } => (module, route, request.target.to_owned(), Some(limit)),
    };

    if public.is_some() {
        connection.retain_request_access(RequestAccess::permit(request, &state, None)?);
    }
    let caller = match route.auth {
        RouteAuth::Management => {
            ManagementSession::require(request, &state, system_now())?;
            local_caller()
        }
        RouteAuth::Proxy => {
            let state = Arc::clone(&state);
            let raw = raw.clone();
            run_blocking(move || {
                let mut request = raw.request();
                let now = system_now();
                let source = if public.is_some() {
                    RequestSource {
                        caller: proxy_identity_with_decision(
                            request,
                            &state,
                            now,
                            Some(peer.ip()),
                            true,
                        ),
                        peer: Some(peer.ip()),
                        delegation: None,
                        aero_lease: None,
                    }
                } else {
                    request_source(request, &state, now, Some(peer.ip()), None)
                };
                request.source = Some(&source);
                require_proxy(request, &state, now)?;
                Ok::<_, EntryError>(source.caller.expect("authorized proxy caller"))
            })
            .await
            .map_err(|_| EntryError::internal())??
        }
        RouteAuth::LocalProxy => require_local_proxy(request, &state, peer.ip())?,
    };
    if public.is_none() {
        connection.retain_request_access(RequestAccess::permit(request, &state, None)?);
    }
    state
        .lifecycle
        .test_hooks
        .module_route(&route.id, &module, &caller);
    let endpoint = module.data_endpoint.clone().ok_or(UNAVAILABLE)?;
    let target = super::routing_path(&target)
        .parse::<Uri>()
        .map_err(|_| EntryError::InvalidHead)?;
    let length = if let Some(limit) = public {
        let (mut parts, body) = incoming.into_parts();
        let JsonBody(value) = JsonBody::read_with_limit(
            Request::from_parts(parts.clone(), body),
            &state.backend.transport.request_limits,
            Some(limit),
        )
        .await?;
        let body = run_blocking(move || serde_json::to_vec(&value).expect("JSON request"))
            .await
            .map_err(|_| EntryError::internal())?;
        let length = body.len();
        parts.headers.remove(header::CONTENT_ENCODING);
        incoming = Request::from_parts(parts, Body::from(body));
        length
    } else {
        let limit = MANAGEMENT_BODY_LIMIT;
        let length = request_length(request, limit)?;
        if length > limit {
            return Err(body_size_error(limit, false).into());
        }
        length
    };
    let accounts = public.map(|_| {
        let mut headers = request.incoming();
        headers.remove("authorization");
        headers.insert("x-emp-caller-id".into(), caller.id.clone());
        headers.insert("x-emp-caller-name".into(), caller.name.clone());
        headers.insert("x-emp-peer-ip".into(), peer.ip().to_string());
        AccountScope {
            auth: route.auth,
            incoming: headers,
        }
    });
    let identity = CallerDelegation {
        caller,
        authorization: request.header("Authorization").map(str::to_owned),
    };
    let result = forward(
        incoming,
        target,
        endpoint,
        &route,
        &connection,
        length,
        (identity, accounts),
    )
    .await;
    if result.is_err()
        && let Some(mut operation) = connection
            .module_forwarding()
            .operation
            .lock()
            .expect("module operation")
            .take()
    {
        operation.finish(false, |_| {});
    }
    result
}

async fn forward(
    request: Request,
    target: Uri,
    endpoint: DataEndpoint,
    route: &HttpRoute,
    public: &ConnectionContext,
    length: usize,
    (identity, accounts): (CallerDelegation, Option<AccountScope>),
) -> Result<Response, EntryError> {
    let raw = super::raw_head(request.extensions())?.clone();
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, endpoint.port.get()));
    let deadline = Instant::now() + request_body_timeout(length);
    let forwarding = public.module_forwarding();
    let read_probe = forwarding
        .read_probe
        .lock()
        .expect("module read probe")
        .take();
    let (mut parts, body) = request.into_parts();
    let has_content_length = parts.headers.contains_key(header::CONTENT_LENGTH);
    parts.uri = target;
    parts.version = Version::HTTP_11;
    parts.extensions.clear();
    strip_headers(&mut parts.headers, |name| {
        CORE_REQUEST_HEADERS.contains(&name)
            || (core_reserved_header(name) && !(route.public && name == "x-emp-provider"))
            || name.starts_with("x-forwarded-")
            || name.starts_with("sec-fetch-")
    });
    parts.headers.insert(
        header::HOST,
        HeaderValue::from_str(&address.to_string()).expect("loopback host"),
    );
    parts
        .headers
        .insert(header::AUTHORIZATION, endpoint.authorization);
    parts.headers.insert(ROUTE_ID_HEADER, route.id.clone());
    if let Some(callbacks) = &endpoint.callbacks
        && let Some(lease) = public.aero_call_lease()
    {
        let operation = callbacks
            .issue(identity, lease, forwarding.signal.clone(), accounts, || {
                super::super::take_business().expect("forwarding owns the parent request")
            })
            .map_err(|_| EntryError::internal())?
            .ok_or(UNAVAILABLE)?;
        let mut header = HeaderValue::from_str(&operation.key).expect("hex operation reference");
        header.set_sensitive(true);
        parts.headers.insert(OPERATION_HEADER, header);
        *forwarding.operation.lock().expect("module operation") = Some(operation);
    }
    if let Some(request_id) = public.request_id() {
        parts.headers.insert(
            "x-emp-request-id",
            HeaderValue::from_str(request_id).expect("hex request ID"),
        );
    }
    parts
        .headers
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    if has_content_length {
        parts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }

    let failure = Arc::new(Mutex::new(None));
    let (body_read, read_complete) = watch::channel(length == 0);
    let upload = if length == 0 {
        drop(body_read);
        Body::empty()
    } else {
        Body::from_stream(stream::try_unfold(
            Some((
                body,
                length,
                body_read,
                failure.clone(),
                forwarding.signal.clone(),
            )),
            move |state| async move {
                let Some((mut body, remaining, body_read, failure, signal)) = state else {
                    return Ok(None);
                };
                let chunk = read_frame(&mut body, deadline).await.and_then(|frame| {
                    frame
                        .and_then(|frame| frame.into_data().ok())
                        .filter(|chunk| chunk.len() <= remaining)
                        .ok_or_else(BodyError::incomplete)
                });
                match chunk {
                    Ok(chunk) => {
                        let remaining = remaining - chunk.len();
                        if remaining == 0 {
                            body_read.send_replace(true);
                        }
                        let next = (remaining != 0)
                            .then_some((body, remaining, body_read, failure, signal));
                        Ok(Some((chunk, next)))
                    }
                    Err(error) => {
                        if matches!(error, BodyError::Timeout) {
                            signal.cancel(ForwardCancellation::UploadTimeout);
                        }
                        *failure.lock().expect("module upload failure") = Some(error);
                        Err(io::Error::other("module upload interrupted"))
                    }
                }
            },
        ))
    };
    let timeouts = TimeoutPolicy::default();
    let (progress, mut progressed) = watch::channel(None::<Instant>);
    let watch_progress = progress.clone();
    let mut uploaded = read_complete.clone();
    let deadlines = async move {
        let _progress = watch_progress;
        if timeout_at(deadline, uploaded.wait_for(|complete| *complete))
            .await
            .is_err()
        {
            return ForwardCancellation::UploadTimeout;
        }
        if timeout(timeouts.first_event, progressed.wait_for(Option::is_some))
            .await
            .is_ok()
        {
            loop {
                let deadline = progressed
                    .borrow_and_update()
                    .expect("module response deadline");
                if timeout_at(deadline, progressed.changed()).await.is_err() {
                    break;
                }
            }
        }
        ForwardCancellation::ResponseTimeout
    };
    let signal = forwarding.signal.clone();
    let mut disconnected = endpoint.disconnected.clone();
    let (ready, sender) = oneshot::channel::<http1::SendRequest<Body>>();
    let exchange = async move {
        let socket = TcpStream::connect(address).await?;
        let (sender, connection) = http1::handshake(TokioIo::new(socket))
            .await
            .map_err(io::Error::other)?;
        if ready.send(sender).is_ok() {
            let _ = connection.await;
        }
        Ok::<_, io::Error>(())
    };
    let mut driver = JoinSet::new();
    driver.spawn(async move {
        let exchange = async {
            let _ = exchange.await;
            pending::<Infallible>().await
        };
        tokio::pin!(exchange);
        let cause = tokio::select! {
            biased;
            _ = signal.cancelled() => return,
            _ = disconnected.wait_for(|closed| *closed) => ForwardCancellation::Generation,
            _ = wait_for_read_close(read_probe, read_complete) => ForwardCancellation::Peer,
            cause = deadlines => cause,
            never = &mut exchange => match never {},
        };
        signal.cancel(cause);
    });
    let response = tokio::select! {
        biased;
        cause = forwarding.signal.cancelled() => return Err(cause.into()),
        response = async {
            let mut sender = sender.await.map_err(|_| BAD_GATEWAY)?;
            raw.allow_body();
            sender
                .send_request(Request::from_parts(parts, upload))
                .await
                .map_err(|_| {
                    failure
                        .lock()
                        .expect("module upload failure")
                        .take()
                        .map_or(BAD_GATEWAY, EntryError::from)
                })
        } => response,
    };
    let response = response.map_err(|error| {
        forwarding.signal.cause().map_or_else(
            || {
                if *endpoint.disconnected.borrow() {
                    UNAVAILABLE
                } else {
                    error
                }
            },
            EntryError::from,
        )
    })?;
    let (mut parts, body) = response.into_parts();
    if parts.status.is_informational()
        || parts.status.is_redirection() && parts.status != StatusCode::NOT_MODIFIED
    {
        return Err(BAD_GATEWAY);
    }
    let length = response_length(&parts.headers)?;
    strip_headers(&mut parts.headers, |name| {
        core_reserved_header(name)
            || name.starts_with("access-control-")
            || matches!(
                name,
                "content-length" | "set-cookie" | "set-cookie2" | "location" | "refresh"
            )
    });
    if let Some(length) = length {
        parts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    insert_security_headers(&mut parts.headers);
    progress.send_replace(Some(Instant::now() + timeouts.stream_idle));
    let body = Body::new(body).into_data_stream().map(move |chunk| {
        progress.send_replace(Some(Instant::now() + timeouts.stream_idle));
        chunk
    });
    assert!(forwarding.driver.set(driver).is_ok());
    Ok(Response::from_parts(parts, Body::from_stream(body)))
}

fn response_length(headers: &HeaderMap) -> Result<Option<u64>, EntryError> {
    let encodings = headers.get_all(header::TRANSFER_ENCODING);
    let lengths = headers.get_all(header::CONTENT_LENGTH);
    let mut encodings = encodings.iter();
    if let Some(encoding) = encodings.next() {
        return if encoding.as_bytes().eq_ignore_ascii_case(b"chunked")
            && encodings.next().is_none()
            && lengths.iter().next().is_none()
        {
            Ok(None)
        } else {
            Err(BAD_GATEWAY)
        };
    }

    let mut length = None;
    for value in lengths.iter() {
        let value = value.to_str().map_err(|_| BAD_GATEWAY)?;
        for value in value.split(',').map(str::trim) {
            let parsed = value.parse::<u64>().map_err(|_| BAD_GATEWAY)?;
            if !value.bytes().all(|byte| byte.is_ascii_digit())
                || length.is_some_and(|previous| previous != parsed)
            {
                return Err(BAD_GATEWAY);
            }
            length = Some(parsed);
        }
    }
    length.map(Some).ok_or(BAD_GATEWAY)
}

fn core_reserved_header(name: &str) -> bool {
    name.starts_with("x-emp-") || name.starts_with("x-aero-")
}

fn strip_headers(headers: &mut HeaderMap, exclude: impl Fn(&str) -> bool) {
    let named: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
        .filter_map(|name| HeaderName::from_bytes(name.trim_ascii()).ok())
        .collect();
    let excluded: Vec<_> = headers
        .keys()
        .filter(|name| {
            named.contains(name) || HOP_HEADERS.contains(&name.as_str()) || exclude(name.as_str())
        })
        .cloned()
        .collect();
    for name in excluded {
        headers.remove(name);
    }
}
