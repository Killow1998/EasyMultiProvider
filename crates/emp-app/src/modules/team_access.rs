use super::{
    hooks::{CancelOnDrop, Failure, HookOperation},
    host::TEAM,
    planner, team,
};
use crate::app::ServerState;
use emp_domain::{ResolvedRoute, RouteSource};
use emp_modules::{
    manifest::HookPhase,
    team_hooks::{
        AccessDecision, AccountFacts, AccountProjection, AccountsSnapshot, CredentialSource,
    },
};
use emp_router::native_http::NativeHttpError;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct CallHooks {
    pub(crate) operation: Option<Arc<HookOperation>>,
    pub(crate) catalog_generation: u64,
    pub(super) legacy_team: Option<super::legacy_v2::V2Ref>,
    pub(crate) native_usage: Option<Arc<NativeUsage>>,
}

#[derive(Debug)]
pub(crate) struct NativeUsage {
    pub(super) identity: String,
    pub(super) attachment: UsageAttachment,
}

impl CallHooks {
    pub(super) async fn wait<T: Send + 'static>(
        self,
        deadline: Option<Instant>,
        run: impl FnOnce(Self, Option<Instant>) -> T + Send + 'static,
    ) -> Result<T, tokio::task::JoinError> {
        let mut cancel = CancelOnDrop(self.operation.clone());
        let result = tokio::task::spawn_blocking(move || run(self, deadline)).await;
        cancel.0 = None;
        result
    }

    fn team_owns_budget(&self) -> bool {
        self.projection_generation().is_some()
    }

    /// The generation of the Team module that projects accounts in this snapshot, so a result
    /// computed from these hooks is versioned by the module that actually produced it.
    pub(crate) fn projection_generation(&self) -> Option<u64> {
        self.operation
            .as_deref()
            .and_then(|operation| operation.module(TEAM))
            .filter(|module| module.hooks.contains(&HookPhase::ProjectAccounts))
            .map(|module| module.generation)
    }
}

pub(crate) use emp_modules::team_hooks::{AccessFacts, AccessOperation, UsageAttachment};

use crate::server::disconnect::UpstreamCancel;
use std::time::Instant;

/// Realtime preparation captured API3 ownership for its resolved credentials.
#[derive(Clone, Copy, Default)]
#[must_use]
pub(crate) struct TeamDelegation(pub(super) bool);

/// Who checks the budget, as of the call snapshot. `legacy` is set when API2 Team was running
/// then; it is upgraded only for the VPS budget call, and a stopped worker makes that call
/// unavailable instead of skipping it.
pub(crate) struct BudgetOwner {
    pub(super) api3: bool,
    pub(super) deadline: Option<Instant>,
    pub(super) legacy: Option<super::legacy_v2::V2Ref>,
}

impl BudgetOwner {
    pub(crate) fn deadline_elapsed(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

#[derive(Default)]
pub(crate) struct AccessContext<'a, 'peer> {
    pub(crate) incoming: Option<&'a BTreeMap<String, String>>,
    pub(super) deadline: Option<Instant>,
    pub(super) cancel: Option<&'a mut UpstreamCancel<'peer>>,
    pub(super) delegation: TeamDelegation,
    hooks: Option<&'a CallHooks>,
}

impl<'a, 'peer> AccessContext<'a, 'peer> {
    pub(crate) fn new(
        incoming: &'a BTreeMap<String, String>,
        cancel: Option<&'a mut UpstreamCancel<'peer>>,
    ) -> Self {
        Self {
            incoming: Some(incoming),
            cancel,
            ..Self::default()
        }
    }

    pub(crate) fn with_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    pub(crate) fn with_delegation(mut self, delegation: TeamDelegation) -> Self {
        self.delegation = delegation;
        self
    }

    pub(crate) fn with_hooks(mut self, hooks: &'a CallHooks) -> Self {
        self.hooks = Some(hooks);
        self
    }

    pub(crate) fn team_owns_budget(&self, state: &ServerState) -> bool {
        self.hooks
            .map_or_else(|| active(state), CallHooks::team_owns_budget)
    }

    pub(crate) fn budget_owner(&self, state: &ServerState) -> BudgetOwner {
        BudgetOwner {
            api3: self.team_owns_budget(state),
            deadline: self.deadline,
            legacy: self.hooks.map_or_else(
                || super::legacy_v2::team_worker(state),
                |hooks| hooks.legacy_team.clone(),
            ),
        }
    }

    pub(crate) fn captured_hooks(&self, state: &ServerState) -> CallHooks {
        self.hooks.cloned().unwrap_or_else(|| {
            let id = self
                .incoming
                .and_then(|headers| headers.get("X-EMP-Request-ID"));
            super::legacy_policy(state).call_hooks(id.map(String::as_str), self.deadline)
        })
    }

    pub(crate) fn reborrow(&mut self) -> AccessContext<'_, 'peer> {
        AccessContext {
            incoming: self.incoming,
            deadline: self.deadline,
            cancel: self.cancel.as_deref_mut(),
            delegation: self.delegation,
            hooks: self.hooks,
        }
    }
}

pub(super) const PERMISSIONS: &str = "_emp_team_permissions";
pub(super) const PROJECTION_INCOMPLETE: &str = "_projection_incomplete";
const PROJECTED: &str = "_emp_team_projected";
pub(super) const HIDDEN_ROUTE: &str = "_emp_team_hidden_route";

pub(super) fn hidden_route(
    config: &Value,
    resolve: impl FnOnce(&Value) -> Result<ResolvedRoute, emp_domain::RouteResolutionError>,
) -> bool {
    let Some(accounts) = config["accounts"].as_array() else {
        return false;
    };
    if !accounts.iter().any(|account| account[HIDDEN_ROUTE] == true) {
        return false;
    }
    let mut restored = config.clone();
    for account in restored["accounts"]
        .as_array_mut()
        .expect("normalized accounts")
    {
        if account[HIDDEN_ROUTE] == true {
            account["enabled"] = true.into();
        }
    }
    resolve(&restored).is_ok_and(|route| {
        route.source == RouteSource::SubscriptionAccount
            && route.provider.value()["account"][HIDDEN_ROUTE] == true
    })
}

pub(super) fn active(state: &ServerState) -> bool {
    state.backend.modules.registry.team_projects_accounts()
}

pub(super) fn active_module(state: &ServerState) -> Option<Arc<super::registry::ActiveModule>> {
    state
        .backend
        .modules
        .registry
        .get(TEAM)
        .filter(|module| module.hooks.contains(&HookPhase::ProjectAccounts))
}

pub(super) fn project_accounts(
    state: &ServerState,
    config: &mut Value,
    hooks: &CallHooks,
    deadline: Option<Instant>,
) -> Option<bool> {
    if config.get(PERMISSIONS).is_some() {
        return Some(false);
    }
    let hooks = hooks.operation.as_ref().filter(|hooks| {
        hooks
            .module(TEAM)
            .is_some_and(|module| module.hooks.contains(&HookPhase::ProjectAccounts))
    })?;
    let accounts = config["accounts"]
        .as_array_mut()
        .expect("normalized accounts");
    let snapshot = || AccountsSnapshot {
        accounts: accounts
            .iter()
            .map(|account| {
                let auth = team::stored_auth(&state.backend.configuration.vault, account);
                let identity = auth
                    .as_ref()
                    .filter(|auth| emp_codex::account_auth_headers(auth).is_some())
                    .map(emp_state::accounts::account_auth_identity);
                let expires_at = auth
                    .as_ref()
                    .and_then(team::subscriptions::subscription)
                    .map(|auth| auth.expires_at);
                (
                    account["id"].as_str().expect("normalized id").into(),
                    AccountFacts {
                        shared: account["workspace_shared"] == true,
                        enabled: account["enabled"] != false,
                        invalid: account["credential_status"] == "invalid",
                        identity,
                        expires_at,
                    },
                )
            })
            .collect(),
    };
    let find = |id: &str| accounts.iter().find(|account| account["id"] == id);
    let shared = |id: &str| find(id).filter(|account| account["workspace_shared"] == true);
    let projection = hooks.dispatch_until(
        HookPhase::ProjectAccounts,
        || json!(snapshot()),
        |module, reply: Value| {
            if module.id.as_ref() != TEAM {
                return Ok(None);
            }
            let projection: AccountProjection = planner::decode(reply).map_err(|_| ())?;
            if projection.permissions.keys().any(|id| shared(id).is_none()) {
                return Err(());
            }
            let mut sources = BTreeMap::new();
            for (id, source) in projection.credentials {
                if find(&id).is_none_or(|account| account["workspace_shared"] == true) {
                    return Err(());
                }
                let account = shared(&source)
                    .filter(|account| {
                        account["enabled"] != false
                            && account["credential_status"] != "invalid"
                            && account["auth_file"]
                                .as_str()
                                .is_some_and(|path| !path.is_empty())
                            && projection
                                .permissions
                                .get(&source)
                                .is_some_and(|p| p.available)
                    })
                    .ok_or(())?;
                sources.insert(id, account.clone());
            }
            Ok(Some((projection.permissions, sources)))
        },
        (deadline, None),
        false,
    );
    let incomplete = projection
        .as_ref()
        .err()
        .map(|reason| *reason == Failure::Unavailable);
    let (permissions, sources) = projection.ok().flatten().unwrap_or_default();
    let mut denied = false;
    for account in accounts {
        let id = account["id"].as_str().expect("normalized id");
        let retained = account["retained_identity"].is_string() && account["auth_file"] == "";
        if account["workspace_shared"] == true || retained {
            if retained
                || permissions
                    .get(id)
                    .is_none_or(|permission| !permission.available)
            {
                if account["enabled"] != false {
                    denied = true;
                    account[HIDDEN_ROUTE] = true.into();
                }
                account["enabled"] = false.into();
            }
        } else if let Some(source) = sources.get(id)
            && account.get("_emp_shared_source").is_none()
        {
            team::replace_credential(account, source);
        } else {
            continue;
        }
        account[PROJECTED] = true.into();
    }
    config[PERMISSIONS] = json!(permissions);
    if let Some(unavailable) = incomplete {
        config[PERMISSIONS][PROJECTION_INCOMPLETE] = json!(unavailable);
    }
    Some(denied)
}

pub(super) fn public_permissions(config: &Value, accounts: &mut Value) {
    let configured = config["accounts"].as_array().expect("normalized accounts");
    for account in accounts.as_array_mut().expect("public account list") {
        let id = account["id"].as_str().expect("normalized id");
        if configured
            .iter()
            .any(|entry| entry["id"] == id && entry["workspace_shared"] == true)
        {
            let permissions = &config[PERMISSIONS][id];
            account["team_available"] = (permissions["available"] == true).into();
            account["team_reset_allowed"] = (permissions["reset_allowed"] == true).into();
            account["team_shared"] = true.into();
        }
    }
}

pub(super) fn route_facts(
    state: &ServerState,
    route: &ResolvedRoute,
    operation: AccessOperation,
    identity: Option<String>,
    tier: Option<&str>,
) -> AccessFacts {
    let account = route
        .provider
        .value()
        .get("account")
        .unwrap_or(&Value::Null);
    let mut facts = facts(
        state,
        operation,
        route.source,
        &route.provider_id,
        account,
        identity,
    );
    facts.model.clone_from(&route.upstream_model);
    facts.forwarded_tier = tier.map(str::to_owned);
    facts
}

pub(super) fn account_facts(
    state: &ServerState,
    operation: AccessOperation,
    id: &str,
    account: &Value,
    identity: Option<String>,
) -> AccessFacts {
    let source = if matches!(id, "@native" | "codex-native") {
        RouteSource::ImplicitNative
    } else {
        RouteSource::SubscriptionAccount
    };
    facts(state, operation, source, id, account, identity)
}

fn facts(
    state: &ServerState,
    operation: AccessOperation,
    route_source: RouteSource,
    selected: &str,
    account: &Value,
    identity: Option<String>,
) -> AccessFacts {
    let shared = account["_emp_shared_source"]
        .as_str()
        .or_else(|| (account["workspace_shared"] == true).then_some(selected));
    let source = shared.unwrap_or(selected);
    AccessFacts {
        caller: None,
        operation,
        route_source,
        selected_account: selected.into(),
        credential_source: CredentialSource {
            id: source.into(),
            shared: shared.is_some()
                || (route_source != RouteSource::ImplicitNative
                    && (account.is_null() || emp_state::config::is_team_service_id(source))
                    && state.backend.team.profile().shared_subscription(source)),
            projected: account[PROJECTED] == true,
            identity,
        },
        model: String::new(),
        forwarded_tier: None,
        english: state
            .backend
            .configuration
            .read()
            .is_ok_and(|config| config["language"] == "en"),
    }
}

pub(super) fn requires_team_budget(state: &ServerState, facts: &AccessFacts) -> bool {
    let credentials = &facts.credential_source;
    credentials.shared
        || credentials
            .identity
            .as_deref()
            .is_some_and(|id| state.backend.team.profile().has_native_usage_grant(id))
}

pub(super) async fn access_decision(
    state: &ServerState,
    mut facts: AccessFacts,
    context: &AccessContext<'_, '_>,
) -> Result<Option<AccessDecision>, NativeHttpError> {
    let unavailable = || super::TeamRequestDenied::BudgetUnavailable.public_error(state);
    let captured = context.captured_hooks(state);
    let team = captured.team_owns_budget();
    let team_required = context.delegation.0
        || facts.credential_source.projected
        || matches!(
            facts.operation,
            AccessOperation::Migration | AccessOperation::Reset
        )
        || (team && requires_team_budget(state, &facts));
    let forbidden = || super::TeamRequestDenied::ShareUnavailable.public_error(state);
    if !captured
        .operation
        .as_ref()
        .is_some_and(|hooks| hooks.has_phase(HookPhase::CheckAccess))
    {
        if team_required {
            return Err(forbidden());
        }
        return Ok(None);
    }
    let caller = context
        .incoming
        .and_then(|headers| headers.get("x-emp-caller-id"))
        .cloned();
    facts.caller = caller.clone();
    let expected_scope = state
        .backend
        .team
        .profile()
        .snapshot()
        .ok()
        .and_then(|profile| profile.scope());
    let result = captured
        .wait(context.deadline, move |captured, deadline| {
            let hooks = captured.operation.expect("access hooks");
            let mut allowed = None;
            let denied = hooks.dispatch_until(
                HookPhase::CheckAccess,
                || json!(facts),
                |module, value: Value| {
                    let decision: AccessDecision = planner::decode(value).map_err(|_| ())?;
                    match &decision {
                        AccessDecision::Allow { usage_attachment } => {
                            if usage_attachment.as_ref().is_some_and(|usage| {
                                module.id.as_ref() != TEAM
                                    || Some(usage.scope.as_str()) != expected_scope.as_deref()
                            }) {
                                return Err(());
                            }
                            if team && module.id.as_ref() == TEAM {
                                allowed = Some(decision);
                            }
                            return Ok(None);
                        }
                        AccessDecision::Deny { error } if !(400..600).contains(&error.status) => {
                            return Err(());
                        }
                        _ => {}
                    }
                    Ok(Some(decision))
                },
                (deadline, caller.as_deref()),
                !team_required,
            )?;
            Ok::<_, super::hooks::Failure>(denied.or(allowed))
        })
        .await;
    let decision = result
        .map_err(|_| unavailable())?
        .map_err(|reason| match reason {
            Failure::Unavailable if team_required => {
                super::TeamRequestDenied::ModuleUnavailable.public_error(state)
            }
            super::hooks::Failure::InactiveTeam => forbidden(),
            _ => unavailable(),
        })?;
    if decision.is_none() && team_required {
        return Err(forbidden());
    }
    Ok(decision)
}
