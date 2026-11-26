use super::AccessContext;
use super::{hooks::HookOperation, host::TEAM, planner, team};
use crate::app::ServerState;
use emp_domain::{ResolvedRoute, RouteSource};
use emp_modules::{
    manifest::HookPhase,
    team_hooks::{
        AccessDecision, AccessFacts, AccessOperation, AccountFacts, AccountProjection,
        AccountsSnapshot, CredentialSource,
    },
};
use emp_router::native_http::NativeHttpError;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(super) const PERMISSIONS: &str = "_emp_team_permissions";
const PROJECTED: &str = "_emp_team_projected";

pub(super) fn active(state: &ServerState) -> bool {
    state
        .backend
        .modules
        .registry
        .get(TEAM)
        .is_some_and(|module| module.hooks.contains(&HookPhase::ProjectAccounts))
}

pub(super) fn access_active(state: &ServerState) -> bool {
    state
        .backend
        .modules
        .registry
        .hooks()
        .iter()
        .any(|module| module.hooks.contains(&HookPhase::CheckAccess))
}

pub(super) fn project_accounts(state: &ServerState, config: &mut Value) {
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
    let (permissions, sources) = capture(state, &AccessContext::default())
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
    for account in accounts {
        let id = account["id"].as_str().expect("normalized id");
        if account["workspace_shared"] == true {
            if permissions
                .get(id)
                .is_none_or(|permission| !permission.available)
            {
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

fn capture(state: &ServerState, context: &AccessContext<'_, '_>) -> Option<Arc<HookOperation>> {
    HookOperation::capture(
        &state.backend.modules.registry,
        &state.backend.diagnostics,
        context
            .incoming
            .and_then(|headers| headers.get("X-EMP-Request-ID"))
            .map(String::as_str),
        context.deadline,
    )
}

pub(super) fn projected(route: &ResolvedRoute) -> bool {
    route
        .provider
        .value()
        .get("account")
        .is_some_and(|account| account[PROJECTED] == true)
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
    let shared = facts.credential_source.shared;
    let unavailable = || super::TeamRequestDenied::BudgetUnavailable.public_error(state);
    let team_required = facts.credential_source.projected || (shared && active(state));
    let Some(hooks) =
        capture(state, context).filter(|hooks| hooks.has_phase(HookPhase::CheckAccess))
    else {
        if team_required {
            return Err(super::TeamRequestDenied::ShareUnavailable.public_error(state));
        }
        return Ok(None);
    };
    if let Some(caller) = context
        .incoming
        .and_then(|headers| headers.get("x-emp-caller-id"))
    {
        facts.caller = Some(caller.clone());
        hooks.bind_caller(caller);
    }
    struct Cancel(Arc<HookOperation>);
    impl Drop for Cancel {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let _cancel = Cancel(hooks.clone());
    let expected_scope = state
        .backend
        .team
        .profile()
        .snapshot()
        .ok()
        .and_then(|profile| profile.scope());
    let decision = tokio::task::spawn_blocking(move || {
        hooks.dispatch(
            HookPhase::CheckAccess,
            || json!(facts),
            |module, value: Value| {
                let decision: AccessDecision = planner::decode(value).map_err(|_| ())?;
                match &decision {
                    AccessDecision::Allow { usage_attachment } => {
                        if team_required && module.id.as_ref() != TEAM {
                            return Ok(None);
                        }
                        if usage_attachment.as_ref().is_some_and(|usage| {
                            module.id.as_ref() != TEAM
                                || Some(usage.scope.as_str()) != expected_scope.as_deref()
                        }) {
                            return Err(());
                        }
                    }
                    AccessDecision::Deny { error } if !(400..600).contains(&error.status) => {
                        return Err(());
                    }
                    _ => {}
                }
                Ok(Some(decision))
            },
        )
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(|()| unavailable())?;
    if decision.is_none() && team_required {
        return Err(super::TeamRequestDenied::ShareUnavailable.public_error(state));
    }
    Ok(decision)
}
