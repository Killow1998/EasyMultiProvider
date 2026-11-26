use super::{super::runtime::V2Handle, CallbackLease};
use crate::{
    app::ServerState,
    http::{
        auth::same_origin,
        request::{Request, RequestMethod},
    },
    modules::{identity::CallerDelegation, registry::Runtime},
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

pub(crate) struct AeroRoute<'a> {
    pub(super) state: &'a ServerState,
    pub(super) worker: V2Handle,
    pub(super) config: Value,
}

pub(crate) struct AeroUnavailable;

impl<'a> AeroCallback<'a> {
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

    pub(crate) fn route(&self, body: &Value) -> Option<Result<AeroRoute<'a>, AeroUnavailable>> {
        let model = body["model"]
            .as_str()
            .filter(|model| model.starts_with("aero/"))?;
        let state = self.0;
        let modules = &state.backend.modules;
        let slot = modules.registry.running(Module::Aero);
        if matches!(slot.runtime, Some(Runtime::V3(_))) {
            return None;
        }
        let config = state.backend.configuration.snapshot().ok()?;
        super::profile(&config, model)?;
        Some(
            modules
                .v2_in(Module::Aero, slot)
                .map(|worker| AeroRoute {
                    state,
                    worker,
                    config,
                })
                .ok_or(AeroUnavailable),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl AeroCallback<'_> {
        pub(crate) fn delegate_for_test(
            &self,
            caller: crate::modules::identity::Caller,
            authorization: Option<String>,
            lease: Option<crate::modules::identity::CallLease>,
            parent: impl FnOnce() -> super::super::CallParent,
        ) -> Option<super::super::Call> {
            self.0
                .backend
                .aero_callers
                .delegate(caller, authorization, lease, parent)
        }

        #[cfg(unix)]
        pub(crate) fn acquire_header_for_test(&self) -> Option<OwnedSemaphorePermit> {
            self.0.backend.aero_callers.acquire_header()
        }
    }
}
