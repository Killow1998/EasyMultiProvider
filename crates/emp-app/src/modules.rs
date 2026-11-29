mod aggregate;
pub(crate) mod backend;
pub(crate) mod callbacks;
pub(crate) mod catalog_hook;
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
#[path = "modules/registry/panel_ui.rs"]
mod panel_ui;
pub(crate) mod planner;
pub mod process;
pub mod registry;
mod team;
mod team_access;
pub(crate) mod team_client;

pub(crate) use aggregate::AggregateAvailability;
pub(crate) use team_access::{
    AccessContext, AccessFacts, AccessOperation, BudgetOwner, CallHooks, TeamDelegation,
    UsageAttachment,
};

pub use callbacks::CallbackHost;
pub(crate) use gateway::GatewayClientsHandle;
pub(crate) use legacy_v2::{
    ActiveWorker, AeroRetirement, Call, CallParent, Callers, ProjectedAccounts, RefreshTarget,
    TeamStateHandle, aero_callback, legacy_policy, legacy_runtime, legacy_url,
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

pub(crate) use team::access::RequestDenied as TeamRequestDenied;
