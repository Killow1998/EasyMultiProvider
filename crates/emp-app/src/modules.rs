mod aggregate;
pub(crate) mod callbacks;
pub(crate) mod decision;
pub(crate) mod gateway;
pub(crate) mod gateway_http;
#[allow(
    dead_code,
    reason = "hooks are wired when their first module consumer migrates"
)]
pub(crate) mod hooks;
pub(crate) mod host;
pub(crate) mod identity;
mod legacy_v2;
mod planner;
pub mod process;
pub mod registry;
mod team;
mod team_hooks;

use crate::server::disconnect::UpstreamCancel;
pub(crate) use aggregate::AggregateAvailability;
pub(crate) use emp_modules::team_hooks::{AccessFacts, AccessOperation, UsageAttachment};
use std::{collections::BTreeMap, time::Instant};

#[derive(Default)]
pub(crate) struct AccessContext<'a, 'peer> {
    incoming: Option<&'a BTreeMap<String, String>>,
    deadline: Option<Instant>,
    cancel: Option<&'a mut UpstreamCancel<'peer>>,
}

impl<'a, 'peer> AccessContext<'a, 'peer> {
    pub(crate) fn new(
        incoming: &'a BTreeMap<String, String>,
        deadline: Option<Instant>,
        cancel: Option<&'a mut UpstreamCancel<'peer>>,
    ) -> Self {
        Self {
            incoming: Some(incoming),
            deadline,
            cancel,
        }
    }
}

pub use callbacks::CallbackHost;
pub(crate) use gateway::GatewayClientsHandle;
pub(crate) use legacy_v2::{
    ActiveWorker, Call, CallParent, Callers, TeamRequestDenied, TeamStateHandle, aero_callback,
    legacy_policy, legacy_runtime, legacy_url,
};

fn call_error_code(error: emp_modules::peer::CallError) -> &'static str {
    use emp_modules::peer::CallError;
    match error {
        CallError::RequestNotSent => "module_stopped",
        CallError::TimedOut | CallError::Disconnected => "module_unresponsive",
        CallError::Cancelled | CallError::InvalidFrame | CallError::Remote(_) => {
            "invalid_module_reply"
        }
    }
}
