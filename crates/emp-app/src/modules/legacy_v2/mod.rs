//! Host entry points for API2.
//! Worker and panel: Worker, AeroEndpoint, panel_entry.
//! Aero: Call, Callers, CallParent, augment_aero_catalog, augment_aero_public, validate_aero_update,
//! selected_aero_config, relay_aero, serve_aero_websocket.
//! Decision: DecisionDiscovery, discover_decision, execute_decision, validate_decision_headers.
//! Gateway: GatewayClients. Aggregate: resolve_aggregate.
//! Team: TeamState, TeamCommand, TeamFailure, TeamRequestDenied.

pub(super) mod aero;
pub(super) mod aggregate;
pub(super) mod decision;
pub(super) mod gateway;
pub(super) mod team;
pub(super) mod ui;
pub(super) mod worker;
