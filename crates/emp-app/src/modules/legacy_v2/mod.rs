#![deny(private_interfaces, private_bounds)]

pub(super) mod aero;
mod decision;
mod policy;
mod runtime;
mod team;
mod ui;
mod url;

pub(super) use runtime::{V2Handle, V2Ref, team_worker};
pub(super) use ui::factory as panel_factory;

pub(crate) use {
    aero::{Call, CallParent, Callers, aero_callback},
    policy::{ProjectedAccounts, RefreshTarget, TeamStateHandle, legacy_policy},
    runtime::{ActiveWorker, AeroRetirement, legacy_runtime},
    url::legacy_url,
};

fn module_by_id(id: &str) -> emp_modules::Module {
    emp_modules::Module::ALL
        .into_iter()
        .find(|module| module.id() == id)
        .expect("known legacy module ID")
}
