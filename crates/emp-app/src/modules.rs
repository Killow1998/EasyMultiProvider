pub(crate) mod callbacks;
pub(crate) mod decision;
#[allow(
    dead_code,
    reason = "hooks are wired when their first module consumer migrates"
)]
pub(crate) mod hooks;
pub(crate) mod identity;
mod legacy_v2;
pub mod process;
pub mod registry;

pub use callbacks::CallbackHost;
pub(crate) use legacy_v2::{
    ActiveWorker, AggregateAvailability, Call, CallParent, Callers, GatewayClientsHandle,
    TeamRequestDenied, TeamStateHandle, aero_callback, legacy_policy, legacy_runtime, legacy_url,
};
