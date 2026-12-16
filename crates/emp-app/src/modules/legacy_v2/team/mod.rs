mod access;
mod budget;
use crate::modules::TeamRequestDenied as RequestDenied;
mod budget_notices;
mod commands;
pub(in crate::modules::legacy_v2) use commands::Command;
mod discovery;
pub(super) mod http;
mod sharing;
mod transport;

use super::runtime::V2Handle;
use crate::app::ServerState;
pub(super) use crate::modules::team::Failure;
use crate::modules::team::{
    Profile, Result, Session, Store, can_migrate, subscriptions, valid_identifier,
};
use crate::services::configuration::{CommittedChange, after_commit};
use emp_modules::{
    Module,
    team::{BudgetStatuses, IdentityKey, IdentityPlan, Operation, ReportPlan, Request},
    workspace::Role,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use transport::{policy_v2, request, send};

#[derive(Deserialize)]
struct ReportReceipt {
    inserted: usize,
    budget: BudgetStatuses,
}

#[cfg(all(test, unix))]
mod background_fixture {
    #[derive(Default)]
    pub(super) struct TeamFixtureFlag(std::sync::atomic::AtomicBool);

    impl TeamFixtureFlag {
        pub(super) fn enable(&self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        pub(super) fn enabled(&self) -> bool {
            self.0.load(std::sync::atomic::Ordering::Relaxed)
        }
    }
}
#[cfg(not(all(test, unix)))]
mod background_fixture {
    #[derive(Default)]
    pub(super) struct TeamFixtureFlag;

    impl TeamFixtureFlag {
        pub(super) fn enabled(&self) -> bool {
            false
        }
    }
}

use background_fixture::TeamFixtureFlag;

pub(super) struct TeamState {
    pub(super) profile: Arc<Profile>,
    transition: Arc<super::policy::TeamTransition>,
    pub(super) activity: emp_modules::team_host::SessionActivity,
    background_paused: TeamFixtureFlag,
    discovery: discovery::Discovery,
    budget_notices: budget_notices::Notices,
}

impl TeamState {
    pub(crate) fn prepare(&self, api2: bool) -> std::io::Result<()> {
        use emp_state::FilesystemError;
        use std::io::{Error, ErrorKind};

        let history = if api2 {
            self.budget_notices.reload()
        } else {
            Ok(())
        };
        if history
            .as_ref()
            .is_err_and(|error| error.kind() != ErrorKind::InvalidData)
        {
            return history;
        }
        if let Some(error) = *self.profile.load_error.lock().unwrap() {
            let kind = match error {
                FilesystemError::CredentialFileUnavailable
                | FilesystemError::ManagedFileUnavailable => ErrorKind::Other,
                _ => ErrorKind::InvalidData,
            };
            return Err(Error::new(kind, error));
        }
        history
    }

    pub(super) fn open(
        profile: Arc<Profile>,
        transition: Arc<super::policy::TeamTransition>,
    ) -> Self {
        let budget_notices = budget_notices::Notices::open(profile.budget_notices_path());
        Self {
            profile,
            transition,
            activity: Default::default(),
            background_paused: Default::default(),
            discovery: Default::default(),
            budget_notices,
        }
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
            let _operation = self
                .transition
                .operations
                .lock()
                .map_err(|_| Failure::unavailable())?;
            let worker = transport::live_worker(state)?;
            if !self
                .refresh_status((state, &worker), self.profile.snapshot()?)?
                .migration_allowed
            {
                return Err(denied());
            }
        }
        Ok(())
    }

    pub(super) fn stop_discovery(&self) {
        self.discovery.stop();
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
                let recovery_required = store.recovery_required || !store.imported.is_empty();
                emp_modules::team_host::signed_out_status(recovery_required, store.sign_in_required)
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

    fn refresh_status(
        &self,
        (state, worker): (&ServerState, &V2Handle),
        store: Store,
    ) -> Result<IdentityPlan> {
        let mut session = store.session.clone().ok_or_else(Failure::signed_out)?;
        let (identity, plan) = remote_identity((state, worker), &session)?;
        if session.identity != identity || identity["native_usage"].is_array() {
            session.identity = identity;
            self.profile
                .apply_legacy(state, &store, session, Vec::new(), false)?;
        }
        Ok(plan)
    }

    pub(in crate::modules::legacy_v2) fn run(state: &ServerState) {
        let team = &state.backend.team.legacy_team_state;
        let runtime = &state.backend.transport.runtime;
        let modules = &state.backend.modules;
        let mut next_budget_check = std::time::Instant::now();
        loop {
            let active = modules.team_legacy_background() && modules.legacy_active(Module::Team);
            let stopped = runtime.block_on(async {
                tokio::select! {
                    () = state.wait_for_shutdown() => true,
                    () = team.transition.events.notified() => false,
                    () = tokio::time::sleep(Duration::from_secs(15)), if active => false,
                }
            });
            if stopped {
                break;
            }
            if team.background_paused.enabled() {
                continue;
            }
            let worked = if modules.team_legacy_background()
                && let Some(worker) = modules.v2(Module::Team)
            {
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
            if let Ok(_operation) = self.transition.operations.try_lock()
                && let Ok(store) = self.profile.snapshot()
                && store.session.is_some()
            {
                let _ = self.refresh_status((state, worker), store);
            }
            if let Ok(store) = self.profile.snapshot()
                && let Some(session) = store.session
                && let Ok(reply) = transport::request_with_worker(
                    state,
                    (worker, None),
                    &session.base,
                    Some(&session.token),
                    Operation::BudgetStatus,
                    None,
                )
                && let Ok(budget) = serde_json::from_value(reply)
            {
                self.observe_budget(state, &session, budget, (worker, None));
                let _ = request(
                    (state, worker),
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
            self.flush_batch(state, &session, &session.scope(&store.device), worker, None)?;
        }
        Ok(())
    }

    fn flush_batch(
        &self,
        state: &ServerState,
        session: &Session,
        scope: &str,
        worker: &super::runtime::V2Handle,
        deadline: Option<std::time::Instant>,
    ) -> Result<bool> {
        let ledger = &state.backend.usage.ledger;
        let scopes = self.profile.snapshot()?.report_scopes(scope.to_owned())?;
        let events = ledger
            .pending_team_events(&scopes, None)
            .map_err(|_| Failure::unavailable())?;
        if events.is_empty() {
            return Ok(false);
        }
        let report_events = events
            .iter()
            .map(|(_, event)| serde_json::from_value(event.clone()))
            .collect::<std::result::Result<_, _>>()
            .map_err(|_| Failure::unavailable())?;
        let plan: ReportPlan = transport::policy_until(
            state,
            worker,
            Request::Report {
                base: session.base.clone(),
                events: report_events,
            },
            deadline,
        )?;
        let report = serde_json::to_vec(&plan.report).expect("workspace report");
        let reply = send(
            state,
            &plan.endpoint,
            Some(&session.token),
            Some(report),
            deadline,
        )?;
        let receipt: ReportReceipt = serde_json::from_value(reply)
            .map_err(|_| Failure(502, "invalid_workspace_reply".into()))?;
        if receipt.inserted > events.len() {
            return Err(Failure(502, "invalid_workspace_reply".into()));
        }
        self.observe_budget(state, session, receipt.budget, (worker, deadline));
        let ids: Vec<_> = events.iter().map(|(id, _)| id.as_str()).collect();
        ledger
            .ack_team_events(&scopes, &ids)
            .map_err(|_| Failure::unavailable())?;
        Ok(true)
    }

    fn observe_budget(
        &self,
        state: &ServerState,
        session: &Session,
        budget: BudgetStatuses,
        (worker, deadline): (&super::runtime::V2Handle, Option<std::time::Instant>),
    ) {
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
            for status in std::iter::once(budget.daily).chain(budget.weekly) {
                if let Some((title, message)) =
                    self.budget_notices
                        .observe(english, session, status, |request| {
                            transport::policy_until(state, worker, request, deadline)
                        })
                {
                    self.profile.desktop_notices.display(title, message);
                }
            }
        }
    }
}

fn identity_key(identity: &Value) -> IdentityKey {
    IdentityKey {
        workspace: identity["workspace"]["id"].as_str().map(str::to_owned),
        member: identity["member"]["id"].as_str().map(str::to_owned),
    }
}

fn plan_identity(
    worker: &V2Handle,
    current: Option<&Session>,
    identity: &Value,
) -> Result<IdentityPlan> {
    let role = match identity["member"]["role"].as_str() {
        Some("vps_admin") => Some(Role::VpsAdmin),
        Some("team_admin") => Some(Role::TeamAdmin),
        Some("member") => Some(Role::Member),
        _ => None,
    };
    policy_v2(
        worker,
        Request::Identity {
            current: current.map(|session| identity_key(&session.identity)),
            received: identity_key(identity),
            role,
            sync: identity["member"]["sync"] == true,
        },
    )
}

fn remote_identity(
    (state, worker): (&ServerState, &V2Handle),
    session: &Session,
) -> Result<(Value, IdentityPlan)> {
    let identity = request(
        (state, worker),
        &session.base,
        Some(&session.token),
        Operation::Status,
        None,
    )?;
    let plan = plan_identity(worker, Some(session), &identity)?;
    Ok((identity, plan))
}
