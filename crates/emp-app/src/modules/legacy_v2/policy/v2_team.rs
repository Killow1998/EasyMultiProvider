use super::{LegacyPolicy, SubscriptionScan, TeamTransition, find_account};
use crate::modules::legacy_v2::team::Failure;
use crate::modules::team::Profile;
use crate::modules::{BudgetOwner, TeamRequestDenied as RequestDenied};
use crate::server::http::error::HttpReply;
use emp_domain::ResolvedRoute;
use emp_modules::Module;
use emp_router::native_http::NativeHttpError;
use serde_json::Value;
use std::sync::Arc;

pub(in crate::modules::legacy_v2) use super::super::team::TeamState as LegacyTeamState;

pub(super) fn open_legacy_team(
    profile: Arc<Profile>,
    transition: Arc<TeamTransition>,
) -> LegacyTeamState {
    LegacyTeamState::open(profile, transition)
}

impl LegacyPolicy<'_> {
    pub(crate) fn team_state_available(&self) -> bool {
        self.0.backend.team.legacy_team_state.available()
    }

    pub(crate) fn reload_budget_notices(&self) -> std::io::Result<()> {
        self.0
            .backend
            .team
            .legacy_team_state
            .reload_budget_notices()
    }

    pub(super) fn check_legacy_route(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        owner: &BudgetOwner,
        budget: bool,
    ) -> Result<(), RequestDenied> {
        if owner.deadline_elapsed() {
            return Err(RequestDenied::Deadline);
        }
        self.0.backend.team.legacy_team_state.check_model_route(
            self.0,
            route,
            tier,
            owner.legacy.is_some(),
        )?;
        if budget {
            self.model_budget(route, owner)?;
        }
        Ok(())
    }

    pub(super) fn replacement_account(&self, id: &str) -> Option<String> {
        if id == "@native" {
            return None;
        }
        let config = self.0.backend.configuration.read().ok()?;
        let account = find_account(&config, id)?;
        self.replacement_subscription(config["accounts"].as_array()?, account)?["id"]
            .as_str()
            .map(str::to_owned)
    }

    pub(crate) fn team_active(&self) -> bool {
        self.0.backend.modules.legacy_active(Module::Team)
    }

    pub(crate) fn run_team(&self) {
        LegacyTeamState::run(self.0);
    }

    pub(super) fn check_legacy_migration(&self) -> Result<(), HttpReply> {
        self.0
            .backend
            .team
            .legacy_team_state
            .check_migration(self.0)
            .map_err(|Failure(status, code)| {
                let message = if code == "workspace_migration_permission_required" {
                    "Service migration requires a team administrator"
                } else {
                    "Could not confirm team permissions for service migration"
                };
                HttpReply::error(status, message, Some(&code))
            })
    }
}

impl LegacyPolicy<'_> {
    pub(super) fn stop_legacy_discovery(&self) {
        self.0.backend.team.legacy_team_state.stop_discovery();
    }
}

impl LegacyPolicy<'_> {
    pub(in crate::modules::legacy_v2) fn legacy_team_read(
        &self,
        worker: &super::super::V2Handle,
        notices: bool,
    ) -> crate::server::http::error::JsonReply {
        use super::super::team::http;
        if notices {
            http::notices(self.0, worker)
        } else {
            http::read(self.0, worker)
        }
    }

    pub(in crate::modules::legacy_v2) fn legacy_team_command(
        &self,
        path: &str,
        body: Value,
        worker: &super::super::V2Handle,
    ) -> crate::server::http::error::JsonReply {
        super::super::team::http::command(self.0, path, body, worker)
    }
}

impl SubscriptionScan<'_> {
    pub(crate) fn source<'a>(
        &self,
        provider: &'a str,
        account: &Value,
    ) -> std::borrow::Cow<'a, str> {
        self.state
            .backend
            .team
            .legacy_team_state
            .subscription_source(self.state, provider, account, self.owner.legacy.is_some())
    }

    pub(crate) fn image_candidate(
        &self,
        id: &str,
        account: Option<&Value>,
    ) -> Result<(), NativeHttpError> {
        if !self.owner.api3 {
            let source = account.map_or(id.into(), |account| self.source(id, account));
            self.access(&source)
                .map_err(|error| error.public_error(self.state))?;
        }
        Ok(())
    }

    pub(super) fn access(&self, provider: &str) -> Result<(), RequestDenied> {
        let access = self.state.backend.team.profile().check_route(
            provider,
            self.owner.legacy.is_some(),
            None,
        );
        self.state.lifecycle.test_hooks.subscription_candidate();
        access
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    impl LegacyPolicy<'_> {
        pub(crate) fn commit_team_login_for_test(
            &self,
            request: emp_modules::team_host::LoginState,
        ) {
            let state = self.0;
            let _writes = state.backend.modules.team_host_change().unwrap();
            state
                .backend
                .team
                .profile()
                .login(state, request, "")
                .map_err(|error| error.1)
                .unwrap();
        }

        pub(crate) fn isolate_team_for_test(&self) {
            let team = &self.0.backend.team.legacy_team_state;
            team.isolate_discovery_for_test();
            team.pause_background_for_test();
        }

        pub(crate) fn reopen_team_status_for_test(
            &self,
            path: std::path::PathBuf,
            config: &Value,
        ) -> Option<Value> {
            crate::modules::TeamStateHandle::open(path, &self.0.backend.configuration.vault, config)
                .legacy_team_state
                .local_status()
                .ok()
        }
    }
}
