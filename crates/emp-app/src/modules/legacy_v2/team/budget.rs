use super::super::{super::BudgetOwner, policy::LegacyPolicy};
use super::{Failure, RequestDenied, transport::request_with_worker};
use crate::modules::{UsageAttachment, team_access::NativeUsage};
use emp_domain::{ResolvedRoute, RouteSource};
use emp_modules::team::{BudgetKind, BudgetStatuses, Operation};
use std::sync::Arc;

impl LegacyPolicy<'_> {
    pub(crate) fn model_budget(
        &self,
        route: &ResolvedRoute,
        owner: &BudgetOwner,
    ) -> Result<Option<Arc<NativeUsage>>, RequestDenied> {
        if route.source == RouteSource::ImplicitNative && owner.legacy.is_some() {
            let required = self.subscription_needs_budget("codex-native", owner, || None)?;
            return self.check_subscription_budget(owner, self.native_budget_identity(), required);
        }
        if self.route_needs_budget(route, owner)? {
            self.check_subscription_budget(owner, None, true)
        } else {
            Ok(None)
        }
    }

    pub(crate) fn route_needs_budget(
        &self,
        route: &ResolvedRoute,
        owner: &BudgetOwner,
    ) -> Result<bool, RequestDenied> {
        let state = self.0;
        if owner.api3 {
            use crate::modules::{AccessOperation, team_access};
            let identity = self.review_budget_identity(route);
            let facts =
                team_access::route_facts(state, route, AccessOperation::Responses, identity, None);
            return Ok(team_access::requires_team_budget(state, &facts));
        }
        if owner.legacy.is_none() {
            return Ok(false);
        }
        match route.source {
            RouteSource::ImplicitNative => {
                self.subscription_needs_budget("codex-native", owner, || {
                    self.native_budget_identity()
                })
            }
            RouteSource::SubscriptionAccount => {
                let account = &route.provider.value()["account"];
                let source = state.backend.team.legacy_team_state.subscription_source(
                    state,
                    &route.provider_id,
                    account,
                    true,
                );
                self.subscription_needs_budget(&source, owner, || {
                    crate::modules::team::stored_identity(
                        &state.backend.configuration.vault,
                        account,
                    )
                })
            }
            _ => Ok(false),
        }
    }

    pub(crate) fn review_budget_available(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        context: crate::modules::AccessContext<'_, '_>,
    ) -> bool {
        self.0
            .backend
            .transport
            .runtime
            .block_on(self.check_outbound(
                route,
                crate::modules::AccessOperation::Responses,
                self.review_budget_identity(route),
                tier,
                context,
            ))
            .is_ok()
    }

    fn review_budget_identity(&self, route: &ResolvedRoute) -> Option<String> {
        match route.source {
            RouteSource::ImplicitNative => self.native_budget_identity(),
            RouteSource::SubscriptionAccount => crate::modules::team::stored_identity(
                &self.0.backend.configuration.vault,
                &route.provider.value()["account"],
            ),
            _ => None,
        }
    }

    fn native_budget_identity(&self) -> Option<String> {
        let auth =
            crate::services::accounts::native_auth_document(&self.0.backend.codex.auth_path)?;
        emp_codex::account_auth_headers(&auth)?;
        Some(emp_state::accounts::account_auth_identity(&auth))
    }

    pub(crate) fn native_budget(&self, owner: &BudgetOwner) -> Result<(), RequestDenied> {
        self.subscription_budget("codex-native", owner, || self.native_budget_identity())
    }

    pub(crate) fn subscription_budget(
        &self,
        provider: &str,
        owner: &BudgetOwner,
        identity: impl FnOnce() -> Option<String>,
    ) -> Result<(), RequestDenied> {
        if self.subscription_needs_budget(provider, owner, identity)? {
            self.check_subscription_budget(owner, None, true)?;
        }
        Ok(())
    }

    fn subscription_needs_budget(
        &self,
        provider: &str,
        owner: &BudgetOwner,
        identity: impl FnOnce() -> Option<String>,
    ) -> Result<bool, RequestDenied> {
        let team = &self.0.backend.team.legacy_team_state;
        let active = owner.legacy.is_some();
        if self.shared_subscription(provider) {
            team.profile.check_route(provider, active, None)?;
            return Ok(true);
        }
        Ok(active && identity().is_some_and(|id| team.profile.has_native_usage_grant(&id)))
    }

    fn check_subscription_budget(
        &self,
        owner: &BudgetOwner,
        identity: Option<String>,
        required: bool,
    ) -> Result<Option<Arc<NativeUsage>>, RequestDenied> {
        let state = self.0;
        let team = &state.backend.team.legacy_team_state;
        let snapshot = team.profile.store.lock().ok().and_then(|store| {
            let store = store.as_ref()?;
            let session = store.session.as_ref()?;
            team.activity.mark(&session.token);
            let share = identity
                .as_deref()
                .and_then(|identity| Some(store.native_usage_grant(identity)?.1.to_owned()));
            (required || share.is_some())
                .then(|| (session.clone(), session.scope(&store.device), share))
        });
        let (session, scope, share) = match snapshot {
            Some(snapshot) => snapshot,
            None if !required => return Ok(None),
            None => return Err(RequestDenied::BudgetUnavailable),
        };
        let worker = owner
            .legacy
            .as_ref()
            .and_then(|worker| worker.upgrade())
            .ok_or(RequestDenied::BudgetUnavailable)?;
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
        loop {
            if owner.deadline_elapsed() {
                return Err(RequestDenied::Deadline);
            }
            if !team
                .flush_batch(state, &session, &scope, &worker, owner.deadline)
                .map_err(unavailable)?
            {
                break;
            }
        }
        let reply = request_with_worker(
            state,
            (&worker, owner.deadline),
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
        team.observe_budget(state, &session, budgets, (&worker, owner.deadline));
        if owner.deadline_elapsed() {
            return Err(RequestDenied::Deadline);
        }
        if reached {
            return Err(match kind {
                BudgetKind::DailyUsd => RequestDenied::DailyBudgetReached,
                BudgetKind::WeeklyUsd => RequestDenied::WeeklyBudgetReached,
            });
        }
        Ok(identity.zip(share).map(|(identity, share)| {
            Arc::new(NativeUsage {
                identity,
                attachment: UsageAttachment { scope, share },
            })
        }))
    }
}
