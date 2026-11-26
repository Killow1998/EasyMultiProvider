#![deny(private_interfaces, private_bounds)]

mod aero;
mod aggregate;
mod decision;
mod gateway;
mod gateway_http;
mod policy;
mod runtime;
mod team;
mod team_http;
mod ui;
mod url;
mod worker;

pub(super) use runtime::V2Handle;

pub(crate) use {
    aero::{Call, CallParent, Callers, aero_callback},
    policy::legacy_policy,
    runtime::{ActiveWorker, legacy_runtime},
    team::RequestDenied as TeamRequestDenied,
    url::legacy_url,
};

pub(crate) struct TeamStateHandle(team::TeamState);
pub(crate) struct GatewayClientsHandle(gateway::GatewayClients);

#[derive(Default)]
pub(crate) struct AggregateAvailability(crate::services::auto_review::ReviewState);

fn module_by_id(id: &str) -> emp_modules::Module {
    emp_modules::Module::ALL
        .into_iter()
        .find(|module| module.id() == id)
        .expect("known legacy module ID")
}
