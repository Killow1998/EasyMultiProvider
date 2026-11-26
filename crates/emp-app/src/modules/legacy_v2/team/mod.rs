mod access;
mod budget;
pub(crate) use access::RequestDenied;
mod budget_notices;
mod commands;
pub(in crate::modules::legacy_v2) use commands::Command;
mod discovery;
mod sharing;
mod subscriptions;
mod transport;

use crate::app::ServerState;
pub(super) use crate::modules::team::Failure;
use crate::modules::team::{
    Imported, Profile, Result, Session, Store, can_migrate, valid_identifier,
};
use crate::services::configuration::{CommittedChange, after_commit};
use emp_modules::{
    Module,
    team::{BudgetStatuses, IdentityKey, IdentityPlan, Operation, ReportPlan, Request},
    workspace::Role,
};
use emp_state::VaultStore;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Mutex, time::Duration};
use transport::{policy, request, send};

impl Session {
    fn workspace(&self) -> &str {
        self.identity["workspace"]["id"]
            .as_str()
            .expect("workspace ID")
    }

    fn member(&self) -> &str {
        self.identity["member"]["id"]
            .as_str()
            .expect("workspace member ID")
    }

    fn scope(&self, device: &str) -> String {
        format!("{}:{}:{device}", self.workspace(), self.member())
    }
}

#[derive(Deserialize)]
struct ReportReceipt {
    inserted: usize,
    budget: BudgetStatuses,
}

#[cfg(all(test, unix))]
#[derive(Default)]
struct TeamFixtureFlag(std::sync::atomic::AtomicBool);

#[cfg(all(test, unix))]
impl TeamFixtureFlag {
    fn enable(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn enabled(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(not(all(test, unix)))]
#[derive(Default)]
struct TeamFixtureFlag {}

#[cfg(not(all(test, unix)))]
impl TeamFixtureFlag {
    fn enabled(&self) -> bool {
        false
    }
}

pub(super) struct TeamState {
    pub(super) profile: Profile,
    operations: Mutex<()>,
    background: Mutex<()>,
    background_paused: TeamFixtureFlag,
    events: tokio::sync::Notify,
    discovery: discovery::Discovery,
    budget_notices: budget_notices::Notices,
}

impl super::TeamStateHandle {
    pub(crate) fn open(path: PathBuf, vault: &VaultStore, config: &Value) -> Self {
        let profile = Profile::open(path, vault, config);
        let budget_notices = budget_notices::Notices::open(profile.budget_notices_path());
        Self(TeamState {
            profile,
            operations: Mutex::new(()),
            background: Mutex::new(()),
            background_paused: Default::default(),
            events: Default::default(),
            discovery: Default::default(),
            budget_notices,
        })
    }
}

impl TeamState {
    #[cfg(all(test, unix))]
    pub(super) fn pause_background_for_test(&self) {
        self.background_paused.enable();
    }

    fn save_store(&self, state: &ServerState, store: Store) -> Result<()> {
        let profile = &self.profile;
        profile
            .write(&state.backend.configuration.vault, &store)
            .map_err(|_| Failure::unavailable())?;
        *profile.store.lock().map_err(|_| Failure::unavailable())? = Some(store);
        if profile.migration_restricted() {
            state.backend.lan_migration.cancel();
        }
        Ok(())
    }

    pub(in crate::modules::legacy_v2) fn check_migration(&self, state: &ServerState) -> Result<()> {
        let denied = || Failure(403, "workspace_migration_permission_required".into());
        if self.profile.migration_restricted() {
            return Err(denied());
        }
        if self.local_status()?["joined"] == true {
            let _operation = self.operations.lock().map_err(|_| Failure::unavailable())?;
            if !self
                .refresh_status(state, self.profile.snapshot()?)?
                .migration_allowed
            {
                return Err(denied());
            }
        }
        Ok(())
    }

    pub(in crate::modules::legacy_v2) fn change_module(
        &self,
        state: &ServerState,
        change: impl FnOnce() -> std::result::Result<(), String>,
    ) -> std::result::Result<(), String> {
        let _operation = self.operations.lock().map_err(|_| "module_unavailable")?;
        let _background = self.background.lock().map_err(|_| "module_unavailable")?;
        change()?;
        if !state.backend.modules.legacy_active(Module::Team) {
            self.discovery.stop();
        }
        self.event_ready();
        Ok(())
    }

    pub(super) fn local_status(&self) -> Result<Value> {
        let profile = &self.profile;
        let store = profile.store.lock().map_err(|_| Failure::unavailable())?;
        let Some(store) = store.as_ref() else {
            return Err(Failure::unavailable());
        };
        Ok(match &store.session {
            Some(session) => {
                let mut identity = session.identity.clone();
                identity
                    .as_object_mut()
                    .expect("workspace identity")
                    .remove("native_usage");
                json!({"joined":true,"base":session.base,"identity":identity})
            }
            None => {
                json!({"joined":false,"recovery_required":store.recovery_required || !store.imported.is_empty()})
            }
        })
    }

    pub(in crate::modules::legacy_v2) fn notices(&self) -> Value {
        let Ok(store) = self.profile.store.lock() else {
            return json!([]);
        };
        match store.as_ref().and_then(|store| store.session.as_ref()) {
            Some(session) => self.budget_notices.history(session),
            None => json!([]),
        }
    }

    #[cfg(windows)]
    pub(in crate::modules::legacy_v2) fn take_desktop_notice(&self) -> Option<(String, String)> {
        self.budget_notices.take_desktop()
    }

    fn refresh_status(&self, state: &ServerState, mut store: Store) -> Result<IdentityPlan> {
        let session = store.session.as_mut().ok_or_else(Failure::signed_out)?;
        let (identity, plan) = remote_identity(state, session)?;
        if session.identity != identity {
            let membership_changed = session.identity["workspace"] != identity["workspace"]
                || session.identity["member"] != identity["member"];
            session.identity = identity;
            self.save_store(state, store)?;
            if membership_changed {
                after_commit(state, CommittedChange::Team).map_err(|_| Failure::unavailable())?;
            }
        }
        Ok(plan)
    }

    pub(in crate::modules::legacy_v2) fn event_ready(&self) {
        self.events.notify_one();
    }

    pub(in crate::modules::legacy_v2) fn run(state: &ServerState) {
        let team = &state.backend.team.0;
        let runtime = &state.backend.transport.runtime;
        let mut next_budget_check = std::time::Instant::now();
        loop {
            let active = super::policy::legacy_policy(state).team_active();
            let stopped = runtime.block_on(async {
                tokio::select! {
                    () = state.wait_for_shutdown() => true,
                    () = team.events.notified() => false,
                    () = tokio::time::sleep(Duration::from_secs(15)), if active => false,
                }
            });
            if stopped {
                break;
            }
            if team.background_paused.enabled() {
                continue;
            }
            let Ok(_background) = team.background.lock() else {
                break;
            };
            let worked = if let Some(worker) = state.backend.modules.v2(Module::Team) {
                team.process_background(state, &mut next_budget_check, &worker);
                true
            } else {
                next_budget_check = std::time::Instant::now();
                false
            };
            state.lifecycle.test_hooks.team_background_pass(worked);
        }
        team.discovery.stop();
    }

    fn process_background(
        &self,
        state: &ServerState,
        next_budget_check: &mut std::time::Instant,
        worker: &super::runtime::V2Handle,
    ) {
        let _ = self.flush(state, worker);
        if std::time::Instant::now() >= *next_budget_check {
            *next_budget_check = std::time::Instant::now() + Duration::from_secs(60);
            if let Ok(_operation) = self.operations.try_lock()
                && let Ok(store) = self.profile.snapshot()
                && store.session.is_some()
            {
                let _ = self.refresh_status(state, store);
            }
            if let Ok(store) = self.profile.snapshot()
                && let Some(session) = store.session
                && let Ok(reply) = request(
                    state,
                    &session.base,
                    Some(&session.token),
                    Operation::BudgetStatus,
                    None,
                )
                && let Ok(budget) = serde_json::from_value(reply)
            {
                self.observe_budget(state, &session, budget);
                let _ = request(
                    state,
                    &session.base,
                    Some(&session.token),
                    Operation::Heartbeat,
                    None,
                );
            }
        }
    }

    fn flush(&self, state: &ServerState, worker: &super::runtime::V2Handle) -> Result<()> {
        let store = self.profile.snapshot()?;
        if let Some(session) = store.session {
            self.flush_batch(state, &session, &session.scope(&store.device), worker)?;
        }
        Ok(())
    }

    fn flush_batch(
        &self,
        state: &ServerState,
        session: &Session,
        scope: &str,
        worker: &super::runtime::V2Handle,
    ) -> Result<bool> {
        let ledger = &state.backend.usage.ledger;
        let events = ledger
            .team_events(scope)
            .map_err(|_| Failure::unavailable())?;
        if events.is_empty() {
            return Ok(false);
        }
        let report_events = events
            .iter()
            .map(|(_, event)| serde_json::from_value(event.clone()))
            .collect::<std::result::Result<_, _>>()
            .map_err(|_| Failure::unavailable())?;
        let plan: ReportPlan = transport::policy_v2(
            worker,
            Request::Report {
                base: session.base.clone(),
                events: report_events,
            },
        )?;
        let report = serde_json::to_vec(&plan.report).expect("workspace report");
        let reply = send(state, &plan.endpoint, Some(&session.token), Some(report))?;
        let receipt: ReportReceipt = serde_json::from_value(reply)
            .map_err(|_| Failure(502, "invalid_workspace_reply".into()))?;
        if receipt.inserted > events.len() {
            return Err(Failure(502, "invalid_workspace_reply".into()));
        }
        self.observe_budget(state, session, receipt.budget);
        let ids: Vec<_> = events.iter().map(|(id, _)| id.as_str()).collect();
        ledger
            .ack_team_events(scope, &ids)
            .map_err(|_| Failure::unavailable())?;
        Ok(true)
    }

    fn observe_budget(&self, state: &ServerState, session: &Session, budget: BudgetStatuses) {
        let english = state
            .backend
            .configuration
            .read()
            .is_ok_and(|config| config["language"] == "en");
        if let Ok(store) = self.profile.store.lock()
            && store
                .as_ref()
                .and_then(|store| store.session.as_ref())
                .is_some_and(|current| current.token == session.token)
        {
            self.budget_notices
                .observe(state, english, session, budget.daily);
            if let Some(weekly) = budget.weekly {
                self.budget_notices.observe(state, english, session, weekly);
            }
        }
    }
}

impl Imported {
    fn usable(&self) -> bool {
        self.available
            && self
                .expires_at
                .is_none_or(|expiry| expiry > crate::util::system_now() as i64)
    }
}

fn identity_key(identity: &Value) -> IdentityKey {
    IdentityKey {
        workspace: identity["workspace"]["id"].as_str().map(str::to_owned),
        member: identity["member"]["id"].as_str().map(str::to_owned),
    }
}

fn plan_identity(
    state: &ServerState,
    current: Option<&Session>,
    identity: &Value,
) -> Result<IdentityPlan> {
    let role = match identity["member"]["role"].as_str() {
        Some("vps_admin") => Some(Role::VpsAdmin),
        Some("team_admin") => Some(Role::TeamAdmin),
        Some("member") => Some(Role::Member),
        _ => None,
    };
    policy(
        state,
        Request::Identity {
            current: current.map(|session| identity_key(&session.identity)),
            received: identity_key(identity),
            role,
            sync: identity["member"]["sync"] == true,
        },
    )
}

fn remote_identity(state: &ServerState, session: &Session) -> Result<(Value, IdentityPlan)> {
    let identity = request(
        state,
        &session.base,
        Some(&session.token),
        Operation::Status,
        None,
    )?;
    let plan = plan_identity(state, Some(session), &identity)?;
    Ok((identity, plan))
}
