use super::{hooks::HookOperation, host::TEAM, planner, team};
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

pub(crate) type CallHooks = Option<Arc<HookOperation>>;

pub(crate) use emp_modules::team_hooks::{AccessFacts, AccessOperation, UsageAttachment};

use crate::server::disconnect::UpstreamCancel;
use std::time::Instant;

/// Set when preparation skipped the API2 budget because Team API3 owned it;
/// the later access check then requires Team's own answer.
#[derive(Clone, Copy, Default)]
#[must_use]
pub(crate) struct TeamDelegation(pub(super) bool);

/// Who checks this call's Team budget, read once from the call's snapshot.
pub(crate) struct BudgetOwner {
    pub(super) api3: bool,
    pub(super) legacy: Option<super::legacy_v2::V2Handle>,
}

#[derive(Default)]
pub(crate) struct AccessContext<'a, 'peer> {
    pub(crate) incoming: Option<&'a BTreeMap<String, String>>,
    pub(super) deadline: Option<Instant>,
    pub(super) cancel: Option<&'a mut UpstreamCancel<'peer>>,
    pub(super) delegation: TeamDelegation,
    hooks: Option<&'a CallHooks>,
    legacy_team: Option<Option<super::legacy_v2::V2Handle>>,
}

impl<'a, 'peer> AccessContext<'a, 'peer> {
    pub(crate) fn new(
        incoming: &'a BTreeMap<String, String>,
        cancel: Option<&'a mut UpstreamCancel<'peer>>,
    ) -> Self {
        Self {
            incoming: Some(incoming),
            deadline: None,
            cancel,
            delegation: TeamDelegation::default(),
            hooks: None,
            legacy_team: None,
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

    /// Binds the call's snapshot: its hook capture and the API2 Team worker of the same moment.
    pub(crate) fn with_hooks(mut self, state: &ServerState, hooks: &'a CallHooks) -> Self {
        self.hooks = Some(hooks);
        self.legacy_team = Some(super::legacy_v2::team_worker(state));
        self
    }

    /// Whether Team API3 owns this call's budget, judged from the call's hook snapshot
    /// (the live registry only when no snapshot was taken), so route admission and the
    /// outbound check never see different Team generations.
    pub(crate) fn team_owns_budget(&self, state: &ServerState) -> bool {
        match self.hooks {
            Some(hooks) => hooks
                .as_ref()
                .and_then(|hooks| hooks.module(TEAM))
                .is_some_and(|module| module.hooks.contains(&HookPhase::ProjectAccounts)),
            None => active(state),
        }
    }

    pub(crate) fn budget_owner(&self, state: &ServerState) -> BudgetOwner {
        BudgetOwner {
            api3: self.team_owns_budget(state),
            legacy: self.legacy_team(state),
        }
    }

    pub(super) fn legacy_team(&self, state: &ServerState) -> Option<super::legacy_v2::V2Handle> {
        self.legacy_team
            .clone()
            .unwrap_or_else(|| super::legacy_v2::team_worker(state))
    }

    pub(super) fn captured_hooks(&self, state: &ServerState) -> CallHooks {
        self.hooks
            .cloned()
            .unwrap_or_else(|| super::legacy_policy(state).call_hooks(None))
    }

    pub(crate) fn reborrow(&mut self) -> AccessContext<'_, 'peer> {
        AccessContext {
            incoming: self.incoming,
            deadline: self.deadline,
            cancel: self.cancel.as_deref_mut(),
            delegation: self.delegation,
            hooks: self.hooks,
            legacy_team: self.legacy_team.clone(),
        }
    }
}

pub(super) const PERMISSIONS: &str = "_emp_team_permissions";
const PROJECTED: &str = "_emp_team_projected";

pub(super) fn active(state: &ServerState) -> bool {
    active_module(state).is_some()
}

pub(super) fn active_module(state: &ServerState) -> Option<Arc<super::registry::ActiveModule>> {
    state
        .backend
        .modules
        .registry
        .get(TEAM)
        .filter(|module| module.hooks.contains(&HookPhase::ProjectAccounts))
}

pub(super) fn project_accounts(state: &ServerState, config: &mut Value, hooks: CallHooks) -> bool {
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
    let shared = |id: &str| {
        find(id).filter(|account| {
            emp_state::config::is_team_service_id(id) && account["workspace_shared"] == true
        })
    };
    let (permissions, sources) = hooks
        .and_then(|hooks| {
            hooks
                .dispatch(
                    HookPhase::ProjectAccounts,
                    || json!(snapshot()),
                    |module, reply: Value| {
                        if module.id.as_ref() != TEAM {
                            return Ok(None);
                        }
                        let projection: AccountProjection =
                            planner::decode(reply).map_err(|_| ())?;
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
                )
                .ok()
                .flatten()
        })
        .unwrap_or_default();
    let mut denied = false;
    for account in accounts {
        let id = account["id"].as_str().expect("normalized id");
        if account["workspace_shared"] == true {
            if permissions
                .get(id)
                .is_none_or(|permission| !permission.available)
            {
                denied |= account["enabled"] != false;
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
    denied
}

pub(super) fn public_permissions(config: &Value, accounts: &mut Value) {
    let configured = config["accounts"].as_array().expect("normalized accounts");
    for account in accounts.as_array_mut().expect("public account list") {
        let id = account["id"].as_str().expect("normalized id");
        if configured
            .iter()
            .any(|entry| entry["id"] == id && entry["workspace_shared"] == true)
        {
            account["team_reset_allowed"] =
                (config[PERMISSIONS][id]["reset_allowed"] == true).into();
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

pub(super) async fn access_decision(
    state: &ServerState,
    mut facts: AccessFacts,
    context: &AccessContext<'_, '_>,
) -> Result<Option<AccessDecision>, NativeHttpError> {
    let unavailable = || super::TeamRequestDenied::BudgetUnavailable.public_error(state);
    let captured = context.hooks.cloned().unwrap_or_else(|| {
        super::legacy_policy(state).call_hooks(
            context
                .incoming
                .and_then(|headers| headers.get("X-EMP-Request-ID"))
                .map(String::as_str),
        )
    });
    let team = captured
        .as_ref()
        .and_then(|hooks| hooks.module(TEAM))
        .is_some_and(|module| module.hooks.contains(&HookPhase::ProjectAccounts));
    let team_required = context.delegation.0
        || facts.credential_source.projected
        || matches!(
            facts.operation,
            AccessOperation::Migration | AccessOperation::Reset
        )
        || (team
            && (facts.credential_source.shared
                || facts
                    .credential_source
                    .identity
                    .as_deref()
                    .is_some_and(|id| {
                        super::legacy_policy(state).native_usage_scope(id).is_some()
                    })));
    let Some(hooks) = captured.filter(|hooks| hooks.has_phase(HookPhase::CheckAccess)) else {
        if team_required {
            return Err(super::TeamRequestDenied::ShareUnavailable.public_error(state));
        }
        return Ok(None);
    };
    let caller = context
        .incoming
        .and_then(|headers| headers.get("x-emp-caller-id"))
        .cloned();
    facts.caller = caller.clone();
    struct Cancel(CallHooks);
    impl Drop for Cancel {
        fn drop(&mut self) {
            if let Some(hooks) = &self.0 {
                hooks.cancel();
            }
        }
    }
    let mut cancel = Cancel(Some(hooks.clone()));
    let deadline = context.deadline;
    let expected_scope = state
        .backend
        .team
        .profile()
        .snapshot()
        .ok()
        .and_then(|profile| profile.scope());
    let result = tokio::task::spawn_blocking(move || {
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
            deadline,
            caller.as_deref(),
        )?;
        Ok(denied.or(allowed))
    })
    .await;
    cancel.0 = None;
    let decision = result
        .map_err(|_| unavailable())?
        .map_err(|()| unavailable())?;
    if decision.is_none() && team_required {
        return Err(super::TeamRequestDenied::ShareUnavailable.public_error(state));
    }
    Ok(decision)
}
