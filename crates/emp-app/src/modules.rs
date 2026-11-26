pub(crate) mod callbacks;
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
    aero::{Call, CallParent, Callers, aero_callback},
    gateway::GatewayClients,
    policy::legacy_policy,
    runtime::legacy_runtime,
    team::{RequestDenied as TeamRequestDenied, TeamState},
    url::legacy_url,
};
