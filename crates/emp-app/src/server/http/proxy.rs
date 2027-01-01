use super::{error::EntryError, management::same_origin, raw_head};
use crate::{
    app::ServerState,
    http::{
        auth::{SocketCredential, valid_caller_token},
        request::{Request, RequestMethod, RequestSource},
    },
    modules::{
        decision, gateway, gateway_http,
        identity::{Caller, CallerDelegation},
        team_client,
    },
    server::run_blocking,
    services::{
        connection_admission::BusinessToken,
        emp_keys::{KEY_PREFIX, LEGACY_KEY_PREFIX},
        updates::RequestPermit,
    },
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
}

impl ConnectionIntake {
    pub(crate) fn accept(state: &ServerState) -> Option<Self> {
        state
            .lifecycle
            .admission
            .acquire_request()
            .map(Self::Public)
    }

    pub(crate) fn admit(self) -> (BusinessToken, Option<AdmittedCallback>) {
        match self {
            Self::Public(permit) => (permit, None),
        }
    }
}

pub(crate) fn proxy_identity(
    request: Request<'_>,
    state: &ServerState,
    now: f64,
    peer: Option<std::net::IpAddr>,
) -> Option<Caller> {
    proxy_admission(request, state, now, peer).map(|(caller, _)| caller)
}

fn proxy_admission(
    request: Request<'_>,
    state: &ServerState,
    now: f64,
    peer: Option<IpAddr>,
) -> Option<(Caller, Option<SocketCredential>)> {
    if request.header_count("Authorization") > 1 {
        return None;
    }
    let authorization = request.header("Authorization");
    let token = authorization.and_then(bearer_token);
    if token.is_some_and(|token| token.starts_with(LEGACY_KEY_PREFIX)) {
        return None;
    }
    if let Some(key) = token.filter(|token| token.starts_with(KEY_PREFIX)) {
        if request.header_count(crate::http::auth::SESSION_HEADER) != 0
            || !same_origin(request, state.port)
        {
            return None;
        }
        let caller = state.backend.emp_keys.model_identity(key)?;
        let id = caller.id.parse().ok()?;
        return Some((caller, Some(SocketCredential::Key(id))));
    }
    let gateway = token.and_then(|token| gateway::identity(state, token));
    if gateway.is_some() && request.header("Origin").is_none() {
        return gateway.map(|caller| (caller, None));
    }
    if !same_origin(request, state.port) {
        return None;
    }
    let supplied_session = request.session_token();
    if gateway.is_some() {
        return gateway.map(|caller| (caller, None));
    }
    if token.is_some_and(|token| gateway::owns_device_key(state, token)) {
        return None;
    }
    let local_scheme = authorization.is_some_and(|value| value.starts_with("Bearer "));
    let local_key = local_scheme
        && authorization.zip(token).is_some_and(|(value, token)| {
            value.len() == "Bearer ".len() + token.len() && gateway::is_local_key(state, token)
        });
    let local_decision = decision::proxy_path(request.raw_path())
        && local_key
        && decision::require_active(state, request.raw_path()).is_ok();
    let local_image = request.method == RequestMethod::Post
        && matches!(
            request.raw_path(),
            "/v1/images/generations" | "/v1/images/edits"
        )
        && local_proxy_origin(request, peer)
        && local_key;
    if local_decision || local_image {
        return Some((local_caller(), None));
    }
    if let Some(session) = supplied_session
        && state.sessions.contains(Some(&session), now)
    {
        return Some((
            local_caller(),
            Some(SocketCredential::Session(session.into())),
        ));
    }
    (local_scheme
        && token.is_some_and(|token| valid_caller_token(token, &state.backend.codex.auth_path)))
    .then(|| (local_caller(), None))
}

fn local_proxy_origin(request: Request<'_>, peer: Option<IpAddr>) -> bool {
    peer.is_some_and(|peer| peer.is_loopback()) && request.header("Origin").is_none()
}

pub(super) fn local_caller() -> Caller {
    Caller {
        id: "local".into(),
        name: String::new(),
        uses_caller_key: false,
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
    if request.header_count("Authorization") != 1
        || !token.is_some_and(|token| gateway::is_local_key(state, token))
    {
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
    let delegation = admitted;
    let admission = delegation
        .as_ref()
        .map(|delegate| (delegate.caller.clone(), None))
        .or_else(|| proxy_admission(request, state, now, peer));
    let (caller, socket_credential) = admission
        .map(|(caller, credential)| (Some(caller), credential))
        .unwrap_or_default();
    RequestSource {
        caller,
        socket_credential,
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
    if request.header_count("Authorization") > 1
        || request
            .header("Authorization")
            .and_then(bearer_token)
            .is_some_and(|token| {
                token.starts_with(KEY_PREFIX) || token.starts_with(LEGACY_KEY_PREFIX)
            })
    {
        return require_proxy(request, state, now);
    }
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
        if decision::owns_path(request.raw_path()) {
            decision::require_active(state, request.raw_path())?;
        } else if gateway_http::GatewayRead::for_path(request.raw_path()).is_some() {
            gateway_http::require_active(state)?;
        } else if team_client::owns_path(request.raw_path()) {
            team_client::require_active(state)?;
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
            && !team_client::owns_path(request.raw_path())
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
