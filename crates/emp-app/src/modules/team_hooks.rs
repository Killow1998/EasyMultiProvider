use super::{hooks::HookOperation, host::TEAM, legacy_policy, planner, team};
use crate::{
    app::ServerState,
    server::disconnect::{DisconnectRace, UpstreamCancel},
};
use emp_domain::{ResolvedRoute, RouteSource};
use emp_modules::{
    manifest::HookPhase,
    team_hooks::{
        AccessDecision, AccessFacts, AccessOperation, AccountFacts, AccountProjection,
        AccountsSnapshot, CredentialSource, UsageAttachment,
    },
};
use emp_router::native_http::NativeHttpError;
use serde_json::{Value, json};
use std::{sync::Arc, time::Instant};

pub(crate) const PERMISSIONS: &str = "_emp_team_permissions";
const PROJECTED: &str = "_emp_team_projected";

pub(crate) fn active(state: &ServerState) -> bool {
    state
        .backend
        .modules
        .registry
        .get(TEAM)
        .is_some_and(|module| module.hooks.contains(&HookPhase::ProjectAccounts))
}

pub(crate) fn access_active(state: &ServerState) -> bool {
    state
        .backend
        .modules
        .registry
        .hooks()
        .iter()
        .any(|module| module.hooks.contains(&HookPhase::CheckAccess))
}

pub(crate) fn project_accounts(state: &ServerState, config: &mut Value) {
    if config.get(PERMISSIONS).is_some() {
        return;
    }
    if !active(state) {
        legacy_policy(state).project_credentials(config);
        return;
    }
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
    let projection = capture(state, None, None)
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
                        let find = |id: &str| accounts.iter().find(|account| account["id"] == id);
                        let shared = |id: &str| {
                            find(id).filter(|account| {
                                emp_state::config::is_team_service_id(id)
                                    && account["workspace_shared"] == true
                            })
                        };
                        if projection.permissions.keys().any(|id| shared(id).is_none())
                            || projection.credentials.iter().any(|(id, source)| {
                                find(id).is_none_or(|account| account["workspace_shared"] == true)
                                    || shared(source).is_none_or(|account| {
                                        account["enabled"] == false
                                            || account["credential_status"] == "invalid"
                                            || account["auth_file"]
                                                .as_str()
                                                .is_none_or(str::is_empty)
                                    })
                                    || projection
                                        .permissions
                                        .get(source)
                                        .is_none_or(|permission| !permission.available)
                            })
                        {
                            return Err(());
                        }
                        Ok(Some(projection))
                    },
                )
                .ok()
                .flatten()
        })
        .unwrap_or_default();
    let sources = projection
        .credentials
        .iter()
        .map(|(id, source)| {
            (
                id.clone(),
                accounts
                    .iter()
                    .find(|account| account["id"] == source.as_str())
                    .expect("validated credential source")
                    .clone(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    for account in accounts {
        let id = account["id"].as_str().expect("normalized id").to_owned();
        if let Some(source) = sources
            .get(&id)
            .filter(|_| account.get("_emp_shared_source").is_none())
        {
            account["_emp_catalog_auth_file"] = account["auth_file"].clone();
            account["auth_file"] = source["auth_file"].clone();
            account["credential_status"] = source["credential_status"].clone();
            if !source["quota"].is_null() {
                account["quota"] = source["quota"].clone();
            }
            account["_emp_shared_source"] = source["id"].clone();
            account[PROJECTED] = true.into();
        }
        if account["workspace_shared"] == true {
            account[PROJECTED] = true.into();
            if projection
                .permissions
                .get(&id)
                .is_none_or(|permission| !permission.available)
            {
                account["enabled"] = false.into();
            }
        }
    }
    config[PERMISSIONS] = json!(projection.permissions);
}

pub(crate) fn public_permissions(state: &ServerState, config: &Value, accounts: &mut Value) {
    if let Some(permissions) = config.get(PERMISSIONS) {
        for account in accounts.as_array_mut().expect("public account list") {
            let id = account["id"].as_str().expect("normalized id");
            if config["accounts"]
                .as_array()
                .expect("normalized accounts")
                .iter()
                .any(|entry| entry["id"] == id && entry["workspace_shared"] == true)
            {
                let reset_allowed = permissions[id]["reset_allowed"] == true;
                account["team_shared"] = true.into();
                account["team_reset_allowed"] = reset_allowed.into();
            }
        }
    } else {
        legacy_policy(state).account_permissions(accounts);
    }
}

fn capture(
    state: &ServerState,
    id: Option<&str>,
    deadline: Option<Instant>,
) -> Option<Arc<HookOperation>> {
    HookOperation::capture(
        &state.backend.modules.registry,
        &state.backend.diagnostics,
        id,
        deadline,
    )
}

pub(crate) fn facts(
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
        .and_then(Value::as_object);
    let source = account
        .and_then(|account| account.get("_emp_shared_source"))
        .and_then(Value::as_str)
        .or_else(|| {
            account
                .filter(|account| account.get("workspace_shared") == Some(&Value::Bool(true)))
                .map(|_| route.provider_id.as_str())
        });
    let mut facts = service_facts(
        state,
        operation,
        route.source,
        &route.provider_id,
        source,
        identity,
        &route.upstream_model,
        tier,
    );
    facts.credential_source.projected =
        account.is_some_and(|account| account.get(PROJECTED) == Some(&Value::Bool(true)));
    facts
}

#[expect(
    clippy::too_many_arguments,
    reason = "Access facts describe independent properties of the selected credential and outbound call"
)]
fn service_facts(
    state: &ServerState,
    operation: AccessOperation,
    route_source: RouteSource,
    selected: &str,
    shared_source: Option<&str>,
    identity: Option<String>,
    model: &str,
    tier: Option<&str>,
) -> AccessFacts {
    let source = shared_source.unwrap_or(selected);
    AccessFacts {
        caller: None,
        operation,
        route_source,
        selected_account: selected.into(),
        credential_source: CredentialSource {
            id: source.into(),
            shared: shared_source.is_some()
                || (route_source != RouteSource::ImplicitNative
                    && legacy_policy(state).shared_subscription(source)),
            projected: false,
            identity,
        },
        model: model.into(),
        forwarded_tier: tier.map(str::to_owned),
        english: state
            .backend
            .configuration
            .read()
            .is_ok_and(|config| config["language"] == "en"),
    }
}

pub(crate) fn account_facts(
    state: &ServerState,
    operation: AccessOperation,
    id: &str,
    account: &Value,
    identity: Option<String>,
) -> AccessFacts {
    let mut facts = service_facts(
        state,
        operation,
        if matches!(id, "@native" | "codex-native") {
            RouteSource::ImplicitNative
        } else {
            RouteSource::SubscriptionAccount
        },
        id,
        account["_emp_shared_source"]
            .as_str()
            .or_else(|| (account["workspace_shared"] == true).then_some(id)),
        identity,
        "",
        None,
    );
    facts.credential_source.projected = account[PROJECTED] == true;
    facts
}

pub(crate) async fn access_decision(
    state: &ServerState,
    mut facts: AccessFacts,
    incoming: &std::collections::BTreeMap<String, String>,
    deadline: Option<Instant>,
) -> Result<Option<AccessDecision>, NativeHttpError> {
    let shared = facts.credential_source.shared;
    let unavailable = || super::TeamRequestDenied::BudgetUnavailable.public_error(state);
    let request_id = incoming.get("X-EMP-Request-ID").map(String::as_str);
    let team_required = facts.credential_source.projected || (shared && active(state));
    let Some(hooks) = capture(state, request_id, deadline)
        .filter(|hooks| hooks.has_phase(HookPhase::CheckAccess))
    else {
        if team_required {
            return Err(super::TeamRequestDenied::ShareUnavailable.public_error(state));
        }
        return Ok(None);
    };
    if let Some(caller) = incoming.get("x-emp-caller-id") {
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

pub(crate) async fn check(
    state: &ServerState,
    facts: AccessFacts,
    incoming: &std::collections::BTreeMap<String, String>,
    deadline: Option<Instant>,
) -> Result<Option<UsageAttachment>, NativeHttpError> {
    match access_decision(state, facts, incoming, deadline).await? {
        Some(AccessDecision::Allow { usage_attachment }) => Ok(usage_attachment),
        Some(AccessDecision::Deny { error }) => {
            let mut reply = NativeHttpError::router(error.status, error.message);
            reply.body["error"]["code"] = error.code.into();
            Err(reply)
        }
        None => Ok(None),
    }
}

pub(crate) fn check_blocking(
    state: &ServerState,
    facts: AccessFacts,
    incoming: &std::collections::BTreeMap<String, String>,
    cancel: Option<&mut UpstreamCancel<'_>>,
) -> Result<Option<UsageAttachment>, NativeHttpError> {
    match UpstreamCancel::raced(
        &state.backend.transport.runtime,
        cancel,
        check(state, facts, incoming, None),
    ) {
        DisconnectRace::Ready(result) => result,
        DisconnectRace::Disconnected => Err(NativeHttpError::router(499, "client disconnected")),
    }
}
