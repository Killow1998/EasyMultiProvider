use super::{
    legacy_v2::V2Handle,
    registry::{GenerationLease, Protocol, Runtime},
};
use crate::services::modules::Modules;
use emp_modules::{
    Module,
    peer::{CallError, PeerHandle},
    reply_object,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) enum Planner {
    V2(V2Handle),
    V3 {
        peer: PeerHandle,
        _lease: Arc<GenerationLease>,
    },
}

impl Planner {
    pub(super) fn active(modules: &Modules, module: Module, connection_only: bool) -> Option<Self> {
        let slot = modules.registry.running(module);
        if slot.protocol == Some(Protocol::V3) {
            let Some(Runtime::V3(active)) = slot.runtime else {
                return None;
            };
            return (active.has_plan || connection_only).then_some(Self::V3 {
                peer: active.connection.clone(),
                _lease: active.admission.acquire()?,
            });
        }
        modules.v2_in(module, slot).map(Self::V2)
    }

    pub(super) fn call<T: DeserializeOwned, P: Serialize>(
        &self,
        method: &str,
        input: P,
        legacy: impl FnOnce(&V2Handle, P) -> Result<T, String>,
    ) -> Result<T, String> {
        self.call_until(method, input, None, legacy)
    }

    pub(super) fn call_until<T: DeserializeOwned, P: Serialize>(
        &self,
        method: &str,
        input: P,
        deadline: Option<Instant>,
        legacy: impl FnOnce(&V2Handle, P) -> Result<T, String>,
    ) -> Result<T, String> {
        match self {
            Self::V2(worker) => legacy(worker, input),
            Self::V3 { peer, .. } => call_until(peer, method, input, deadline)
                .map_err(|error| super::call_error_code(error).into()),
        }
    }
}

const PLAN_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn call<T: DeserializeOwned>(
    peer: &PeerHandle,
    method: &str,
    input: impl Serialize,
) -> Result<T, CallError> {
    call_until(peer, method, input, None)
}

fn call_until<T: DeserializeOwned>(
    peer: &PeerHandle,
    method: &str,
    input: impl Serialize,
    deadline: Option<Instant>,
) -> Result<T, CallError> {
    let params = serde_json::to_value(input).expect("module plan input");
    let timeout = deadline.map_or(PLAN_TIMEOUT, |deadline| {
        PLAN_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()))
    });
    if timeout.is_zero() {
        return Err(CallError::TimedOut);
    }
    decode(peer.call(method, params, timeout)?)
}

pub(super) fn decode<T: DeserializeOwned>(reply: Value) -> Result<T, CallError> {
    let reply = reply_object(reply).map_err(|_| CallError::InvalidFrame)?;
    if reply.len() == 1
        && reply
            .get("Ok")
            .is_some_and(|plan| !matches!(plan, Value::Object(_) | Value::Null))
    {
        return Err(CallError::InvalidFrame);
    }
    serde_json::from_value(Value::Object(reply)).map_err(|_| CallError::InvalidFrame)
}

pub(super) fn probe<T: DeserializeOwned>(
    peer: &PeerHandle,
    method: &str,
    input: impl Serialize,
    valid: impl FnOnce(T) -> bool,
) -> Result<(), CallError> {
    if valid(call(peer, method, input)?) {
        Ok(())
    } else {
        Err(CallError::InvalidFrame)
    }
}
