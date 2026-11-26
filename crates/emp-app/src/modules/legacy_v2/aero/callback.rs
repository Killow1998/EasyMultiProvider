use super::CallbackLease;
use crate::{
    app::ServerState,
    http::{
        auth::same_origin,
        request::{Request, RequestMethod},
    },
    modules::identity::CallerDelegation,
    services::observation::request::RequestObservation,
};
use emp_modules::Module;
use serde_json::Value;
use std::net::IpAddr;
use tokio::sync::OwnedSemaphorePermit;

pub(crate) struct AeroCallback<'a>(pub(super) &'a ServerState);

pub(crate) fn aero_callback(state: &ServerState) -> AeroCallback<'_> {
    AeroCallback(state)
}

fn aero_delegation_key<'a>(
    request: Request<'a>,
    state: &ServerState,
    peer: Option<std::net::IpAddr>,
) -> Option<&'a str> {
    if !peer.is_some_and(|address| address.is_loopback())
        || request.header("Origin").is_some()
        || !same_origin(request, state.port)
        || request.header_count("Authorization") != 1
        || !matches!(
            request.raw_path(),
            "/v1/responses"
                | "/v1/responses/compact"
                | "/v1/images/generations"
                | "/v1/images/edits"
                | "/v1/audio/transcriptions"
                | "/v1/realtime/calls"
        )
    {
        return None;
    }
    request.header("Authorization")?.strip_prefix("Bearer ")
}

impl AeroCallback<'_> {
    pub(crate) fn callback_head(&self, peer: IpAddr) -> Option<OwnedSemaphorePermit> {
        let callers = &self.0.backend.aero_callers;
        if peer.is_loopback() && callers.classifies_callbacks() {
            callers.acquire_header()
        } else {
            None
        }
    }

    pub(crate) fn admit(
        &self,
        request: Request<'_>,
        peer: Option<IpAddr>,
    ) -> Option<(CallerDelegation, Option<CallbackLease>)> {
        if request.method != RequestMethod::Post {
            return None;
        }
        let key = aero_delegation_key(request, self.0, peer)?;
        self.0
            .backend
            .aero_callers
            .identify_callback(key, &self.0.lifecycle.test_hooks)
    }

    pub(crate) fn identify(
        &self,
        request: Request<'_>,
        peer: Option<IpAddr>,
    ) -> Option<CallerDelegation> {
        let key = aero_delegation_key(request, self.0, peer)?;
        self.0.backend.aero_callers.identify(key)
    }

    pub(crate) fn selected_config(&self, body: &Value) -> Option<Value> {
        let model = body["model"]
            .as_str()
            .filter(|model| model.starts_with("aero/"))?;
        let config = self.0.backend.configuration.snapshot().ok()?;
        super::profile(&config, model)?;
        Some(config)
    }

    pub(crate) fn prewarm_enabled(&self, observation: &mut RequestObservation) -> bool {
        observation.delegated_route("aero");
        self.0.backend.modules.legacy_active(Module::Aero)
    }
}
