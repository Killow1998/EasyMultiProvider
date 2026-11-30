use super::{error::EntryError, management::same_origin, raw_head};
use crate::{
    app::ServerState,
    http::{
        auth::{constant_time_eq, valid_caller_authorization},
        request::{Request, RequestMethod, RequestSource},
    },
    modules::{
        aero_callback, decision, gateway, gateway_http,
        identity::{Caller, CallerDelegation},
        legacy_url,
    },
    server::run_blocking,
    services::{connection_admission::BusinessToken, updates::RequestPermit},
    util::system_now,
};
use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::request::Parts,
};
use emp_transport::bearer_token;
use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

fn proxy_allowed(request: Request<'_>, state: &ServerState, now: f64) -> bool {
    request.source.map_or_else(
        || proxy_identity(request, state, now, None).is_some(),
        |source| source.caller.is_some(),
    )
}

#[derive(Clone)]
pub(crate) struct AdmittedCallback {
    pub(crate) identity: CallerDelegation,
    pub(crate) work: Option<Arc<RequestPermit>>,
    pub(in crate::server) history: Option<(
        Arc<emp_modules::manifest::backend::BackendInput>,
        crate::modules::callbacks::CallbackCancel,
    )>,
}

pub(crate) enum ConnectionIntake {
    Public(BusinessToken),
    CallbackHead(tokio::sync::OwnedSemaphorePermit),
}

impl ConnectionIntake {
    pub(crate) fn accept(state: &ServerState, peer: IpAddr) -> Option<Self> {
        if let Some(header) = aero_callback(state).callback_head(peer) {
            return Some(Self::CallbackHead(header));
        }
        state
            .lifecycle
            .admission
            .acquire_request()
            .map(Self::Public)
    }

    pub(crate) fn admit(
        self,
        request: Option<Request<'_>>,
        state: &ServerState,
        peer: Option<IpAddr>,
    ) -> Option<(BusinessToken, Option<AdmittedCallback>)> {
        let callback = request.and_then(|request| aero_callback(state).admit(request, peer));
        if let Some((identity, Some(lease))) = callback {
            drop(self);
            return Some((
                lease.business,
                Some(AdmittedCallback {
                    identity,
                    work: Some(lease.work),
                    history: None,
                }),
            ));
        }

        match self {
            Self::Public(permit) => Some((permit, None)),
            Self::CallbackHead(header) => {
                drop(header);
                let permit = state.lifecycle.admission.acquire_request()?;
                let identity = callback.map(|(identity, _)| AdmittedCallback {
                    identity,
                    work: None,
                    history: None,
                });
                Some((permit, identity))
            }
        }
    }
}

pub(crate) fn proxy_identity(
    request: Request<'_>,
    state: &ServerState,
    now: f64,
    peer: Option<std::net::IpAddr>,
) -> Option<Caller> {
    if request.header_count("Authorization") > 1 {
        return None;
    }
    let token = request
        .header("Authorization")
        .and_then(|value| value.strip_prefix("Bearer "));
    let gateway = token.and_then(|token| gateway::identity(state, token));
    if gateway.is_some() && request.header("Origin").is_none() {
        return gateway;
    }
    if !same_origin(request, state.port) {
        return None;
    }
    let supplied_session = request.session_token();
    if gateway.is_some() {
        return gateway;
    }
    if request
        .header("Authorization")
        .and_then(bearer_token)
        .filter(|&core_owned| !local_key_matches(Some(core_owned), state))
        .is_some_and(|token| state.backend.modules.gateway_clients.holds(token))
    {
        return None;
    }
    let local_decision = decision::proxy_path(request.raw_path())
        && local_key_matches(token, state)
        && decision::require_active(state, request.raw_path()).is_ok();
    let local_image = request.method == RequestMethod::Post
        && matches!(
            request.raw_path(),
            "/v1/images/generations" | "/v1/images/edits"
        )
        && local_proxy_origin(request, peer)
        && local_key_matches(token, state);
    (local_decision
        || local_image
        || state.sessions.contains(supplied_session.as_deref(), now)
        || valid_caller_authorization(
            request.header("Authorization"),
            &state.backend.codex.auth_path,
        ))
    .then(local_caller)
}

fn local_proxy_origin(request: Request<'_>, peer: Option<IpAddr>) -> bool {
    peer.is_some_and(|peer| peer.is_loopback()) && request.header("Origin").is_none()
}

pub(super) fn local_key_matches(token: Option<&str>, state: &ServerState) -> bool {
    token.is_some_and(|value| {
        constant_time_eq(value.as_bytes(), state.backend.gateway_key.as_bytes())
    })
}

pub(super) fn local_caller() -> Caller {
    Caller {
        id: "local".into(),
        name: String::new(),
        used_device_key: false,
    }
}

pub(super) fn require_local_proxy(
    request: Request<'_>,
    state: &ServerState,
    peer: IpAddr,
) -> Result<Caller, EntryError> {
    if !local_proxy_origin(request, Some(peer)) || !same_origin(request, state.port) {
        return Err(EntryError::CrossOrigin("local proxy origin is required"));
    }
    let token = request
        .header("Authorization")
        .and_then(|value| value.strip_prefix("Bearer "));
    if request.header_count("Authorization") != 1 || !local_key_matches(token, state) {
        return Err(EntryError::Json(
            401,
            "local proxy authentication is required",
            None,
        ));
    }
    Ok(local_caller())
}

pub(crate) fn request_source(
    request: Request<'_>,
    state: &ServerState,
    now: f64,
    peer: Option<IpAddr>,
    admitted: Option<CallerDelegation>,
) -> RequestSource {
    let delegation = admitted.or_else(|| aero_callback(state).identify(request, peer));
    let caller = delegation
        .as_ref()
        .map(|delegate| delegate.caller.clone())
        .or_else(|| proxy_identity(request, state, now, peer));
    RequestSource {
        caller,
        peer,
        delegation,
        aero_lease: None,
    }
}

pub(crate) fn require_model_catalog(
    request: Request<'_>,
    state: &ServerState,
    now: f64,
) -> Result<(), EntryError> {
    if same_origin(request, state.port) || proxy_allowed(request, state, now) {
        return Ok(());
    }
    Err(EntryError::CrossOrigin(
        "cross-origin model catalog request rejected",
    ))
}

pub(crate) fn require_proxy(
    request: Request<'_>,
    state: &ServerState,
    now: f64,
) -> Result<(), EntryError> {
    if proxy_allowed(request, state, now) {
        return Ok(());
    }
    let status = if same_origin(request, state.port) {
        401
    } else {
        403
    };
    match request.raw_path() {
        "/v1/decisions" | "/v1/systemone" => Err(EntryError::Json(
            401,
            "EMP gateway authentication is required",
            None,
        )),
        "/v1/live" if status == 401 && !crate::api::realtime::has_native_subscription(state) => {
            Err(crate::api::realtime::native_subscription_unavailable().into())
        }
        path if path == "/v1/live" || path.starts_with("/v1/live/") => {
            Err(crate::api::realtime::RealtimeError::new(
                status,
                "realtime_caller_unauthorized",
                "Caller authentication is required for Codex Voice",
            )
            .into())
        }
        _ => Err(EntryError::Json(
            status,
            "proxy caller authentication is required",
            None,
        )),
    }
}

pub(crate) struct RequestAccess {
    pub(crate) permit: Option<Arc<RequestPermit>>,
}

impl RequestAccess {
    pub(crate) fn require(
        request: Request<'_>,
        state: &ServerState,
        work: Option<&Arc<RequestPermit>>,
    ) -> Result<Self, EntryError> {
        let legacy = legacy_url(state);
        if decision::owns_path(request.raw_path()) {
            decision::require_active(state, request.raw_path())?;
        } else if gateway_http::GatewayRead::for_path(request.raw_path()).is_some() {
            gateway_http::require_active(state)?;
        } else if let Some(module) = legacy.required_module(request.raw_path()) {
            legacy.require_active(module)?;
        }
        Self::permit(request, state, work)
    }

    fn permit(
        request: Request<'_>,
        state: &ServerState,
        work: Option<&Arc<RequestPermit>>,
    ) -> Result<Self, EntryError> {
        let path = request.raw_path();
        if (request.method == RequestMethod::Post && !path.starts_with("/api/updates/"))
            || matches!(
                request.method,
                RequestMethod::Delete | RequestMethod::Put | RequestMethod::Patch
            )
        {
            if let Some(work) = work {
                return Ok(Self {
                    permit: Some(work.clone()),
                });
            }
            return state
                .lifecycle
                .updates()
                .enter()
                .map(|permit| Self {
                    permit: Some(Arc::new(permit)),
                })
                .ok_or(EntryError::Updating);
        }
        Ok(Self { permit: None })
    }
}

impl FromRequestParts<Arc<ServerState>> for RequestAccess {
    type Rejection = EntryError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let raw = raw_head(&parts.extensions)?;
        let request = raw.request();
        let work = parts
            .extensions
            .get::<AdmittedCallback>()
            .and_then(|call| call.work.as_ref());
        if !decision::owns_path(request.raw_path())
            && gateway_http::GatewayRead::for_path(request.raw_path()).is_none()
            && legacy_url(state)
                .required_module(request.raw_path())
                .is_none()
        {
            return Self::permit(request, state, work);
        }
        let raw = raw.clone();
        let state = state.clone();
        run_blocking(move || Self::require(raw.request(), &state, None))
            .await
            .map_err(|_| EntryError::internal())?
    }
}

fn peer(parts: &Parts) -> Option<IpAddr> {
    parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| peer.ip())
}

#[cfg(not(test))]
pub(crate) struct ProxyCaller {
    pub(crate) incoming: BTreeMap<String, String>,
}

#[cfg(test)]
pub(crate) struct ProxyCaller {
    pub(crate) caller: Caller,
    pub(crate) incoming: BTreeMap<String, String>,
}

impl ProxyCaller {
    #[cfg(not(test))]
    fn new(incoming: BTreeMap<String, String>, _: RequestSource) -> Self {
        Self { incoming }
    }

    #[cfg(test)]
    fn new(incoming: BTreeMap<String, String>, source: RequestSource) -> Self {
        Self {
            caller: source.caller.expect("authorized proxy caller"),
            incoming,
        }
    }
}

impl FromRequestParts<Arc<ServerState>> for ProxyCaller {
    type Rejection = EntryError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let raw = raw_head(&parts.extensions)?.clone();
        let peer = peer(parts);
        let delegation = parts
            .extensions
            .get::<AdmittedCallback>()
            .map(|call| call.identity.clone());
        let state = state.clone();
        run_blocking(move || {
            let mut request = raw.request();
            let now = system_now();
            let source = request_source(request, &state, now, peer, delegation);
            request.source = Some(&source);
            require_proxy(request, &state, now)?;
            let incoming = request.incoming();
            Ok(Self::new(incoming, source))
        })
        .await
        .map_err(|_| EntryError::internal())?
    }
}

pub(crate) struct ModelCatalog;

impl FromRequestParts<Arc<ServerState>> for ModelCatalog {
    type Rejection = EntryError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let raw = raw_head(&parts.extensions)?.clone();
        let peer = peer(parts);
        let state = state.clone();
        run_blocking(move || {
            let mut request = raw.request();
            let now = system_now();
            let source = request_source(request, &state, now, peer, None);
            request.source = Some(&source);
            require_model_catalog(request, &state, now)?;
            Ok(Self)
        })
        .await
        .map_err(|_| EntryError::internal())?
    }
}
