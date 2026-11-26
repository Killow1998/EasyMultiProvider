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
    aero::{
        Call, CallParent, Callers, Endpoint as AeroEndpoint,
        augment_catalog as augment_aero_catalog, augment_public as augment_aero_public,
        relay as relay_aero, selected_config as selected_aero_config,
        serve as serve_aero_websocket, validate_update as validate_aero_update,
    },
    aggregate::resolve as resolve_aggregate,
    decision::{
        DecisionDiscovery, discover as discover_decision, execute as execute_decision,
        validate_headers as validate_decision_headers,
    },
    gateway::GatewayClients,
    team::{
        Command as TeamCommand, Failure as TeamFailure, RequestDenied as TeamRequestDenied,
        TeamState,
    },
    ui::entry as panel_entry,
    worker::Worker,
};
