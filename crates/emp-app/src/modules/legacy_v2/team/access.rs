use super::super::policy::LegacyPolicy;
use super::{RequestDenied, Store, TeamState, can_migrate, subscriptions, transport::request};
use crate::app::ServerState;
use crate::modules::team::{Imported, access::check_tier};
use emp_modules::{Module, team::Operation};
use serde_json::{Value, json};
use std::borrow::Cow;

impl Store {
    fn matching_share(&self, workspace: &str, identity: &str) -> Option<(&String, &Imported)> {
        self.imported
            .iter()
            .filter(|(_, record)| {
                record.workspace == workspace
                    && record.available
                    && record.account_identity.as_deref() == Some(identity)
            })
            .max_by_key(|(_, record)| (record.usable(), record.expires_at))
    }
}
impl TeamState {
    pub(in crate::modules::legacy_v2) fn subscription_source<'a>(
        &self,
        state: &ServerState,
        provider: &'a str,
        account: &Value,
        active: bool,
    ) -> Cow<'a, str> {
        if let Some(source) = account["_emp_shared_source"].as_str() {
            return Cow::Owned(source.to_owned());
        }
        active
            .then(|| self.matching_subscription(state, provider, account))
            .flatten()
            .map_or(Cow::Borrowed(provider), |(id, _, _)| Cow::Owned(id))
    }

    fn matching_subscription(
        &self,
        state: &ServerState,
        provider: &str,
        account: &Value,
    ) -> Option<(String, Option<i64>, Value)> {
        if account["workspace_shared"] == true || (account.is_null() && provider != "codex-native")
        {
            return None;
        }
        let store = self.profile.store.lock().ok()?;
        let store = store.as_ref()?;
        let workspace = store.session.as_ref()?.workspace();
        let shares = store.imported.iter().filter(|(_, record)| {
            record.workspace == workspace && record.account_identity.is_some()
        });
        shares.clone().next()?;
        let auth = if provider == "codex-native" {
            crate::services::accounts::native_auth_document(&state.backend.codex.auth_path)?
        } else {
            crate::modules::team::stored_auth(&state.backend.configuration.vault, account)?
        };
        emp_codex::account_auth_headers(&auth)?;
        let identity = emp_state::accounts::account_auth_identity(&auth);
        let (id, record) = store.matching_share(workspace, &identity)?;
        Some((id.clone(), record.expires_at, auth))
    }

    pub(in crate::modules::legacy_v2) fn check_model_route(
        &self,
        state: &ServerState,
        route: &emp_domain::ResolvedRoute,
        tier: Option<&str>,
        active: bool,
    ) -> std::result::Result<(), RequestDenied> {
        if route.provider.value().get("implicit_native") == Some(&Value::Bool(true)) {
            return Ok(());
        }
        let account = route
            .provider
            .value()
            .get("account")
            .unwrap_or(&Value::Null);
        if account["retained_identity"].is_string() && account["auth_file"] == "" {
            return Err(RequestDenied::ShareUnavailable);
        }
        let source = self.subscription_source(state, &route.provider_id, account, active);
        if source != route.provider_id
            || account["workspace_shared"] == true
            || emp_state::config::is_team_service_id(&source)
        {
            self.profile.check_service(
                &source,
                account["workspace_shared"] == true,
                active,
                tier,
            )?;
        }
        if active
            && tier.is_some()
            && !self.profile.shared_subscription(&source)
            && let Some(identity) =
                crate::modules::team::stored_identity(&state.backend.configuration.vault, account)
            && let Ok(store) = self.profile.store.lock()
            && let Some((session, _)) = store
                .as_ref()
                .and_then(|store| store.native_usage_grant(&identity))
        {
            check_tier(&session.identity["member"], tier)?;
        }
        Ok(())
    }
}

impl LegacyPolicy<'_> {
    pub(in crate::modules::legacy_v2) fn matching_source(&self, identity: &str) -> Option<String> {
        let store = self.0.backend.team.profile().store.lock().ok()?;
        let store = store.as_ref()?;
        let (id, _) = store.matching_share(store.session.as_ref()?.workspace(), identity)?;
        Some(id.clone())
    }

    pub(in crate::modules::legacy_v2) fn check_native_usage_tier(
        &self,
        identity: &str,
        tier: Option<&str>,
    ) -> Result<(), RequestDenied> {
        let store = self.0.backend.team.profile().store.lock();
        let store = store.map_err(|_| RequestDenied::BudgetUnavailable)?;
        match store
            .as_ref()
            .and_then(|store| store.native_usage_grant(identity))
        {
            Some((session, _)) => check_tier(&session.identity["member"], tier),
            None => Ok(()),
        }
    }

    pub(crate) fn replacement_subscription<'a>(
        &self,
        accounts: &'a [Value],
        account: &Value,
    ) -> Option<&'a Value> {
        let state = self.0;
        let team = &state.backend.team.legacy_team_state;
        if account["workspace_shared"] == true || account["_emp_shared_source"].is_string() {
            return None;
        }
        let id = account["id"].as_str()?;
        if !self.team_active() {
            return None;
        }
        let (source, shared_expiry, private_auth) =
            team.matching_subscription(state, id, account)?;
        if team.profile.check_route(&source, true, None).is_err() {
            return None;
        }
        if account["credential_status"] != "invalid"
            && subscriptions::subscription(&private_auth)
                .is_none_or(|private| Some(private.expires_at) >= shared_expiry)
        {
            return None;
        }
        accounts.iter().find(|candidate| {
            candidate["id"] == source
                && candidate["workspace_shared"] == true
                && candidate["enabled"] != false
                && candidate["credential_status"] != "invalid"
        })
    }

    pub(in crate::modules::legacy_v2) fn project_legacy_credentials(&self, config: &mut Value) {
        let accounts = config["accounts"]
            .as_array_mut()
            .expect("normalized accounts");
        let replacements = accounts
            .iter()
            .enumerate()
            .filter_map(|(index, account)| {
                self.replacement_subscription(accounts, account)
                    .map(|source| (index, source.clone()))
            })
            .collect::<Vec<_>>();
        for (index, source) in replacements {
            crate::modules::team::replace_credential(&mut accounts[index], &source);
        }
    }

    pub(crate) fn usage_scope(
        &self,
        route: &emp_domain::ResolvedRoute,
        hooks: &crate::modules::CallHooks,
        identity: Option<&str>,
    ) -> Option<Value> {
        hooks.legacy_team.as_ref()?;
        if route.source == emp_domain::RouteSource::ImplicitNative {
            return hooks
                .native_usage
                .as_ref()
                .filter(|grant| Some(grant.identity.as_str()) == identity)
                .map(|grant| json!(grant.attachment));
        }
        let profile = &self.0.backend.team.legacy_team_state.profile;
        let store = profile.store.lock().ok()?;
        let store = store.as_ref()?;
        let session = store.session.as_ref()?;
        let account = route.provider.value().get("account")?;
        let provider = account["_emp_shared_source"]
            .as_str()
            .or_else(|| {
                if account["workspace_shared"] == true {
                    return None;
                }
                store
                    .matching_share(session.workspace(), identity?)
                    .map(|(id, _)| id.as_str())
            })
            .unwrap_or(&route.provider_id);
        let share = if let Some(record) = store.grant(provider) {
            if !record.usable() || !session.can_sync(record) {
                return None;
            }
            &record.share
        } else {
            store.native_usage_grant(identity?)?.1
        };
        Some(json!({"scope":session.scope(&store.device),"share":share}))
    }

    pub(in crate::modules::legacy_v2) fn legacy_account_permissions(&self, accounts: &mut Value) {
        let team = &self.0.backend.team.legacy_team_state;
        let Ok(store) = team.profile.store.lock() else {
            return;
        };
        let Some(store) = store.as_ref() else { return };
        for account in accounts.as_array_mut().expect("public account list") {
            let Some(id) = account["id"]
                .as_str()
                .filter(|_| account["credential_source"] == "team")
            else {
                continue;
            };
            let can_reset = store.grant(id).is_some_and(|record| {
                record.usable()
                    && store.session.as_ref().is_some_and(|session| {
                        session.can_sync(record) && can_migrate(&session.identity)
                    })
            });
            account["team_shared"] = json!(true);
            account["team_reset_allowed"] = json!(can_reset);
        }
    }

    pub(in crate::modules::legacy_v2) fn legacy_subscription_reset(&self, id: &str) -> bool {
        let state = self.0;
        let team = &state.backend.team.legacy_team_state;
        if !team.profile.shared_subscription(id) {
            return true;
        }
        let Ok(store) = team.profile.snapshot() else {
            return false;
        };
        let Some(record) = store.grant(id) else {
            return false;
        };
        let Some(session) = store.session.as_ref().filter(|session| {
            record.usable()
                && session.workspace() == record.workspace
                && can_migrate(&session.identity)
        }) else {
            return false;
        };
        let Some(worker) = state.backend.modules.v2(Module::Team) else {
            return false;
        };
        request(
            (state, &worker),
            &session.base,
            Some(&session.token),
            Operation::ResetAuthority,
            Some(&json!({"share":record.share,"version":record.version})),
        )
        .is_ok_and(|reply| reply["workspace"] == record.workspace)
    }
}
