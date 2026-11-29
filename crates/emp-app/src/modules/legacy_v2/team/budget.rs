use super::super::{super::BudgetOwner, policy::LegacyPolicy, runtime::V2Handle};
use super::{Failure, RequestDenied, transport::request_with_worker};
use emp_domain::{ResolvedRoute, RouteSource};
use emp_modules::team::{BudgetKind, BudgetStatuses, Operation};

impl LegacyPolicy<'_> {
    pub(crate) fn model_budget(
        &self,
        route: &ResolvedRoute,
        owner: &BudgetOwner,
    ) -> Result<(), RequestDenied> {
        let state = self.0;
        if owner.legacy.is_none() {
            return Ok(());
        }
        match route.source {
            RouteSource::ImplicitNative => self.native_budget(owner),
            RouteSource::SubscriptionAccount => {
                let account = &route.provider.value()["account"];
                let source = state.backend.team.legacy_team_state.subscription_source(
                    state,
                    &route.provider_id,
                    account,
                    owner.legacy.is_some(),
                );
                self.subscription_budget(&source, owner, || {
                    crate::modules::team::stored_identity(
                        &state.backend.configuration.vault,
                        account,
                    )
                })
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn native_budget(&self, owner: &BudgetOwner) -> Result<(), RequestDenied> {
        let state = self.0;
        self.subscription_budget("codex-native", owner, || {
            let auth =
                crate::services::accounts::native_auth_document(&state.backend.codex.auth_path)?;
            emp_codex::account_auth_headers(&auth)?;
            Some(emp_state::accounts::account_auth_identity(&auth))
        })
    }

    pub(crate) fn subscription_budget(
        &self,
        provider: &str,
        owner: &BudgetOwner,
        identity: impl FnOnce() -> Option<String>,
    ) -> Result<(), RequestDenied> {
        let state = self.0;
        let team = &state.backend.team.legacy_team_state;
        let active = owner.legacy.is_some();
        if self.shared_subscription(provider) {
            team.profile.check_route(provider, active, None)?;
        } else {
            let granted =
                active && identity().is_some_and(|id| team.profile.has_native_usage_grant(&id));
            if !granted {
                return Ok(());
            }
        }
        let worker = owner.legacy.as_ref().and_then(|worker| worker.upgrade());
        self.check_budget(&worker.ok_or(RequestDenied::BudgetUnavailable)?, owner)
    }

    fn check_budget(&self, worker: &V2Handle, owner: &BudgetOwner) -> Result<(), RequestDenied> {
        let state = self.0;
        let team = &state.backend.team.legacy_team_state;
        if !state.backend.modules.team_recovered() {
            return Err(RequestDenied::BudgetUnavailable);
        }
        let unavailable = |Failure(status, _)| {
            if owner.deadline_elapsed() {
                RequestDenied::Deadline
            } else if matches!(status, 401 | 403) {
                RequestDenied::ShareUnavailable
            } else {
                RequestDenied::BudgetUnavailable
            }
        };
        let (session, scope) = team
            .profile
            .store
            .lock()
            .ok()
            .and_then(|store| {
                let store = store.as_ref()?;
                let session = store.session.as_ref()?;
                Some((session.clone(), session.scope(&store.device)))
            })
            .ok_or(RequestDenied::BudgetUnavailable)?;
        loop {
            if owner.deadline_elapsed() {
                return Err(RequestDenied::Deadline);
            }
            if !team
                .flush_batch(state, &session, &scope, worker, owner.deadline)
                .map_err(unavailable)?
            {
                break;
            }
        }
        let reply = request_with_worker(
            state,
            (worker, owner.deadline),
            &session.base,
            Some(&session.token),
            Operation::BudgetStatus,
            None,
        )
        .map_err(unavailable)?;
        if owner.deadline_elapsed() {
            return Err(RequestDenied::Deadline);
        }
        let budgets: BudgetStatuses =
            serde_json::from_value(reply).map_err(|_| RequestDenied::BudgetUnavailable)?;
        let active = budgets.weekly.as_ref().unwrap_or(&budgets.daily);
        let reached = active
            .limit
            .is_some_and(|limit| active.used.unwrap_or(0) >= limit);
        let kind = active.kind;
        team.observe_budget(state, &session, budgets, (worker, owner.deadline));
        if owner.deadline_elapsed() {
            return Err(RequestDenied::Deadline);
        }
        if reached {
            return Err(match kind {
                BudgetKind::DailyUsd => RequestDenied::DailyBudgetReached,
                BudgetKind::WeeklyUsd => RequestDenied::WeeklyBudgetReached,
            });
        }
        Ok(())
    }
}
