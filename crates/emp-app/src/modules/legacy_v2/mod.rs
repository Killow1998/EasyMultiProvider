#![deny(private_interfaces, private_bounds)]

pub(super) mod aero;
mod decision;
mod policy;
mod runtime;
mod team;
mod team_http;
mod ui;
mod url;
mod worker;

pub(super) use runtime::{V2Handle, V2Ref};

pub(crate) use {
    aero::{Call, CallParent, Callers, aero_callback},
    policy::{ProjectedAccounts, legacy_policy},
    runtime::{ActiveWorker, legacy_runtime},
    team::RequestDenied as TeamRequestDenied,
    url::legacy_url,
};

pub(super) fn team_worker(state: &crate::app::ServerState) -> Option<V2Ref> {
    state
        .backend
        .modules
        .v2(emp_modules::Module::Team)
        .map(|worker| worker.downgrade())
}

pub(crate) struct TeamStateHandle(team::TeamState);

impl TeamStateHandle {
    pub(super) fn profile(&self) -> &super::team::Profile {
        &self.0.profile
    }
}

fn module_by_id(id: &str) -> emp_modules::Module {
    emp_modules::Module::ALL
        .into_iter()
        .find(|module| module.id() == id)
        .expect("known legacy module ID")
}
