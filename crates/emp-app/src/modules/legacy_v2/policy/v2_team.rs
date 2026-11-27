use super::{LegacyPolicy, SubscriptionScan, find_account};
use crate::modules::BudgetOwner;
use crate::modules::legacy_v2::team::{Failure, RequestDenied, TeamState};
use crate::server::http::error::HttpReply;
use emp_domain::ResolvedRoute;
use emp_modules::Module;
use emp_router::native_http::NativeHttpError;
use serde_json::Value;

impl LegacyPolicy<'_> {
    pub(super) fn check_legacy_route(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        owner: &BudgetOwner,
        budget: bool,
    ) -> Result<(), RequestDenied> {
        self.0
            .backend
            .team
            .0
            .check_model_route(self.0, route, tier, owner.legacy.is_some())?;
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
        TeamState::run(self.0);
    }

    pub(super) fn check_legacy_migration(&self) -> Result<(), HttpReply> {
        self.0
            .backend
            .team
            .0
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

impl SubscriptionScan<'_> {
    pub(crate) fn source<'a>(
        &self,
        provider: &'a str,
        account: &Value,
    ) -> std::borrow::Cow<'a, str> {
        self.state.backend.team.0.subscription_source(
            self.state,
            provider,
            account,
            self.owner.legacy.is_some(),
        )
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
        let access =
            self.state
                .backend
                .team
                .0
                .check_route(provider, self.owner.legacy.is_some(), None);
        self.state.lifecycle.test_hooks.subscription_candidate();
        access
    }
}
