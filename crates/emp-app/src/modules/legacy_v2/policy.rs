use super::{
    aero,
    runtime::V2Handle,
    team::{Failure, RequestDenied, TeamState},
};
use crate::modules::{AccessContext, AccessFacts, AccessOperation, UsageAttachment, team_hooks};
use crate::server::disconnect::{DisconnectRace, UpstreamCancel};
use crate::{app::ServerState, server::http::error::HttpReply, services::modules::Action};
use emp_domain::{Dialect, ResolvedRoute, RouteResolutionError};
use emp_modules::{Module, team_hooks::AccessDecision};
use emp_router::native_http::NativeHttpError;
use emp_updater::manager::UpdateManager;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub(crate) struct LegacyPolicy<'a>(pub(super) &'a ServerState);

pub(crate) fn legacy_policy(state: &ServerState) -> LegacyPolicy<'_> {
    LegacyPolicy(state)
}

impl<'state> LegacyPolicy<'state> {
    pub(crate) fn select_source(
        &self,
        config: &Value,
        request: &Map<String, Value>,
        incoming: &BTreeMap<String, String>,
    ) -> Option<Result<ResolvedRoute, RouteResolutionError>> {
        super::super::aggregate::resolve(self.0, config, request, incoming)
    }

    pub(crate) fn check_route(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        budget: bool,
    ) -> Result<(), RequestDenied> {
        if route.dialect == Dialect::CodexNative && team_hooks::active(self.0) {
            return Ok(());
        }
        self.check_legacy_route(route, tier)?;
        if budget {
            self.model_budget(route)?;
        }
        Ok(())
    }

    fn check_legacy_route(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
    ) -> Result<(), RequestDenied> {
        self.0.backend.team.0.check_model_route(self.0, route, tier)
    }

    pub(crate) fn route_candidate(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        incoming: &BTreeMap<String, String>,
    ) -> bool {
        let state = self.0;
        if !team_hooks::active(state) {
            return self.check_legacy_route(route, tier).is_ok();
        }
        let identity = route.provider.value().get("account").and_then(|account| {
            crate::modules::team::stored_identity(&state.backend.configuration.vault, account)
        });
        state
            .backend
            .transport
            .runtime
            .block_on(self.check_outbound(
                route,
                AccessOperation::Candidate,
                identity,
                tier,
                AccessContext::new(incoming, None, None),
            ))
            .is_ok()
    }

    pub(crate) fn access_cancel<T>(&self, watch: impl FnOnce() -> Option<T>) -> Option<T> {
        team_hooks::access_active(self.0).then(watch).flatten()
    }

    pub(crate) fn checks_outbound(&self, route: &ResolvedRoute) -> bool {
        team_hooks::projected(route) || team_hooks::access_active(self.0)
    }

    pub(crate) async fn check_outbound(
        &self,
        route: &ResolvedRoute,
        operation: AccessOperation,
        identity: Option<String>,
        tier: Option<&str>,
        context: AccessContext<'_, '_>,
    ) -> Result<Option<UsageAttachment>, NativeHttpError> {
        self.check_access(
            team_hooks::route_facts(self.0, route, operation, identity, tier),
            context,
        )
        .await
    }

    pub(crate) async fn check_access(
        &self,
        facts: AccessFacts,
        mut context: AccessContext<'_, '_>,
    ) -> Result<Option<UsageAttachment>, NativeHttpError> {
        let cancel = context.cancel.take();
        let DisconnectRace::Ready(decision) =
            UpstreamCancel::race(cancel, team_hooks::access_decision(self.0, facts, &context))
                .await
        else {
            return Err(NativeHttpError::router(499, "client disconnected"));
        };
        match decision? {
            Some(AccessDecision::Allow { usage_attachment }) => Ok(usage_attachment),
            Some(AccessDecision::Deny { error }) => {
                let mut reply = NativeHttpError::router(error.status, error.message);
                reply.body["error"]["code"] = error.code.into();
                Err(reply)
            }
            None => Ok(None),
        }
    }

    pub(crate) fn account_access(
        &self,
        operation: AccessOperation,
        id: &str,
        account: &Value,
        identity: Option<String>,
        context: AccessContext<'_, '_>,
    ) -> Result<(), NativeHttpError> {
        let facts = team_hooks::account_facts(self.0, operation, id, account, identity);
        self.0
            .backend
            .transport
            .runtime
            .block_on(self.check_access(facts, context))
            .map(|_| ())
    }

    pub(crate) fn project_credentials(&self, config: &mut Value) {
        if config.get(team_hooks::PERMISSIONS).is_some() {
            return;
        }
        if team_hooks::active(self.0) {
            team_hooks::project_accounts(self.0, config);
        } else {
            self.project_legacy_credentials(config);
        }
    }

    pub(crate) fn account_permissions(&self, config: &Value, accounts: &mut Value) {
        if config.get(team_hooks::PERMISSIONS).is_some() {
            team_hooks::public_permissions(config, accounts);
        } else {
            self.legacy_account_permissions(accounts);
        }
    }

    pub(crate) fn public_configuration_permissions(&self, config: &Value, public: &mut Value) {
        self.account_permissions(config, &mut public["accounts"]);
        public
            .as_object_mut()
            .expect("public config")
            .remove(team_hooks::PERMISSIONS);
    }

    pub(crate) fn catalog_credentials<T>(
        &self,
        config: &mut Value,
        read: impl FnOnce(&Value) -> T,
    ) -> T {
        if team_hooks::active(self.0) {
            if config.get(team_hooks::PERMISSIONS).is_none() {
                team_hooks::project_accounts(self.0, config);
            }
            read(config)
        } else {
            let credentials = read(config);
            self.project_legacy_credentials(config);
            credentials
        }
    }

    pub(crate) fn prepare_projection<G, T, E>(
        &self,
        current: G,
        reacquire: impl FnOnce() -> Result<G, E>,
        changed: E,
        prepare: impl FnOnce(&Value) -> Result<T, E>,
    ) -> Result<(G, Option<T>), E>
    where
        G: std::ops::Deref<Target = Value>,
    {
        if !team_hooks::active(self.0) {
            return Ok((current, None));
        }
        let snapshot = (*current).clone();
        drop(current);
        let projected = prepare(&snapshot)?;
        let current = reacquire()?;
        if *current != snapshot {
            return Err(changed);
        }
        Ok((current, Some(projected)))
    }

    pub(crate) fn image_budget(&self, route: &ResolvedRoute) -> Result<(), NativeHttpError> {
        if !team_hooks::active(self.0) {
            self.model_budget(route)
                .map_err(|error| error.public_error(self.0))?;
        }
        Ok(())
    }

    pub(crate) fn prepare_realtime(
        &self,
        auth: &Value,
    ) -> Result<Option<AccessFacts>, NativeHttpError> {
        if team_hooks::access_active(self.0) {
            return Ok(Some(team_hooks::account_facts(
                self.0,
                AccessOperation::Realtime,
                "codex-native",
                &Value::Null,
                Some(emp_state::accounts::account_auth_identity(auth)),
            )));
        }
        self.native_budget()
            .map_err(|denial| denial.public_error(self.0))?;
        Ok(None)
    }

    pub(crate) fn shared_subscription_reset(&self, id: &str) -> bool {
        if !team_hooks::active(self.0) {
            return self.legacy_subscription_reset(id);
        }
        self.account_access(
            AccessOperation::Reset,
            id,
            &Value::Null,
            None,
            AccessContext::default(),
        )
        .is_ok()
    }

    pub(crate) fn refresh_access(&self, id: &str) -> Result<(), NativeHttpError> {
        if !team_hooks::active(self.0) && self.shared_subscription(id) {
            self.subscription_scan()
                .access(id)
                .map_err(|denial| denial.public_error(self.0))?;
        }
        Ok(())
    }

    pub(crate) fn refresh_target(&self, id: &str) -> Option<RefreshTarget> {
        if !team_hooks::active(self.0) {
            return Some(RefreshTarget {
                replacement: self.replacement_account(id),
                snapshot: None,
                authorized: Ok(()),
            });
        }
        let snapshot = self.0.backend.configuration.snapshot().ok()?;
        let mut projection = snapshot.clone();
        self.project_credentials(&mut projection);
        let account = find_account(&projection, id).unwrap_or(&Value::Null);
        Some(RefreshTarget {
            replacement: account["_emp_shared_source"].as_str().map(str::to_owned),
            snapshot: Some(snapshot),
            authorized: self.account_access(
                AccessOperation::Refresh,
                id,
                account,
                None,
                AccessContext::default(),
            ),
        })
    }

    fn replacement_account(&self, id: &str) -> Option<String> {
        if id == "@native" {
            return None;
        }
        let config = self.0.backend.configuration.read().ok()?;
        let account = find_account(&config, id)?;
        self.replacement_subscription(config["accounts"].as_array()?, account)?["id"]
            .as_str()
            .map(str::to_owned)
    }

    pub(crate) fn quota_snapshot<T>(
        &self,
        defer: impl FnOnce() -> T,
        render: impl FnOnce() -> T,
    ) -> T {
        if team_hooks::active(self.0) {
            defer()
        } else {
            render()
        }
    }

    pub(crate) fn augment_catalog(&self, config: &Value, catalog: &mut Value) {
        if let Some(worker) = self.0.backend.modules.v2(Module::Aero) {
            aero::augment_catalog(&worker, config, catalog);
        }
    }

    pub(crate) fn visible_sources(&self, config: &Value) -> Value {
        let hide_aggregates = super::super::planner::Planner::active(
            &self.0.backend.modules,
            Module::Aggregate,
            false,
        )
        .is_none()
            && config["model_groups"]
                .as_array()
                .is_some_and(|groups| !groups.is_empty());
        let unavailable = self
            .0
            .backend
            .team
            .0
            .unavailable_providers(self.team_active(), config);
        let mut visible = config.clone();
        if hide_aggregates {
            visible["model_groups"] = serde_json::json!([]);
        }
        if !unavailable.is_empty() {
            if !team_hooks::active(self.0) {
                visible["accounts"]
                    .as_array_mut()
                    .expect("normalized accounts")
                    .retain(|account| !unavailable.iter().any(|id| account["id"] == *id));
            }
            visible["models"]
                .as_array_mut()
                .expect("normalized models")
                .retain(|model| {
                    !unavailable
                        .iter()
                        .any(|provider| model["provider"] == *provider)
                });
        }
        visible
    }

    pub(crate) fn augment_public(&self, config: &Value, public: &mut Value) {
        if let Some(worker) = self.0.backend.modules.v2(Module::Aero) {
            public["aero_profiles"] = config
                .get("aero_profiles")
                .cloned()
                .unwrap_or(serde_json::json!([]));
            aero::augment_public(&worker, config, public);
        }
    }

    pub(crate) fn validate_aero_update(
        &self,
        current: &Value,
        updated: &Value,
    ) -> Result<(), String> {
        if current["aero_profiles"] == updated["aero_profiles"] {
            return Ok(());
        }
        let worker = self
            .0
            .backend
            .modules
            .v2(Module::Aero)
            .ok_or("module_disabled")?;
        aero::validate_update(&worker, current, updated, || {
            crate::services::catalog::source_catalog(self.0, updated)
        })
    }

    pub(crate) fn team_active(&self) -> bool {
        self.0.backend.modules.legacy_active(Module::Team)
    }

    pub(crate) fn subscription_scan(&self) -> SubscriptionScan<'state> {
        let projected = team_hooks::active(self.0);
        SubscriptionScan {
            state: self.0,
            team: self.0.backend.modules.v2(Module::Team),
            projected,
            search_hooks: projected || team_hooks::access_active(self.0),
        }
    }

    pub(crate) fn subscription_source<'a>(
        &self,
        provider: &'a str,
        account: &Value,
    ) -> std::borrow::Cow<'a, str> {
        self.subscription_scan().source(provider, account)
    }

    pub(crate) fn shared_subscription(&self, provider: &str) -> bool {
        self.0.backend.team.0.profile.shared_subscription(provider)
    }

    pub(crate) fn run_team(&self) {
        TeamState::run(self.0);
    }

    #[cfg(windows)]
    pub(crate) fn take_desktop_notice(&self) -> Option<(String, String)> {
        self.0.backend.team.0.take_desktop_notice()
    }

    pub(crate) fn migration_restricted(&self) -> bool {
        self.0.backend.team.0.profile.migration_restricted()
    }

    pub(crate) fn check_migration(&self) -> Result<(), HttpReply> {
        if team_hooks::active(self.0) {
            let state = self.0;
            let facts = team_hooks::account_facts(
                state,
                AccessOperation::Migration,
                "",
                &Value::Null,
                None,
            );
            let decision = state
                .backend
                .transport
                .runtime
                .block_on(team_hooks::access_decision(
                    state,
                    facts,
                    &AccessContext::default(),
                ))
                .map_err(|error| {
                    HttpReply::error(
                        error.status,
                        "Could not confirm team permissions for service migration",
                        error.body["error"]["code"].as_str(),
                    )
                })?;
            return match decision {
                Some(AccessDecision::Deny { error }) => Err(HttpReply::error(
                    error.status,
                    &error.message,
                    Some(&error.code),
                )),
                _ => Ok(()),
            };
        }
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

    pub(crate) fn change_module(
        &self,
        id: &str,
        action: Action,
        revision: Option<&str>,
        updater: &UpdateManager,
    ) -> Result<(), String> {
        let state = self.0;
        let backend = &state.backend;
        let module = super::module_by_id(id);
        let change = || {
            backend
                .modules
                .change(module, action, revision, updater, |save| {
                    backend
                        .team
                        .0
                        .purge_local(state, Some(save))
                        .map_err(|error| error.1)
                })
        };
        if module == Module::Team {
            backend.team.0.change_module(state, change)
        } else {
            change()
        }
    }

    pub(crate) fn completion_recorded(&self, event: &Value) {
        if event["team_usage"].is_object() {
            self.0.backend.team.0.event_ready();
        }
    }

    pub(crate) fn source_finished(&self, owner: Option<&str>, event: &Value) {
        if let Some(owner) = owner {
            let availability = &self.0.backend.aggregate_availability.0;
            availability.record_source_result(
                owner,
                event["success"] == true,
                event["failure_reason"].as_str().unwrap_or_default(),
                event["error_class"].as_str().unwrap_or_default(),
            );
        }
    }
}

pub(crate) struct RefreshTarget {
    pub(crate) replacement: Option<String>,
    snapshot: Option<Value>,
    pub(crate) authorized: Result<(), NativeHttpError>,
}

impl RefreshTarget {
    pub(crate) fn unchanged(&self, state: &ServerState, id: &str) -> bool {
        match &self.snapshot {
            Some(snapshot) => state
                .backend
                .configuration
                .read()
                .is_ok_and(|current| *current == *snapshot),
            None => legacy_policy(state).replacement_account(id) == self.replacement,
        }
    }
}

fn find_account<'a>(config: &'a Value, id: &str) -> Option<&'a Value> {
    config["accounts"]
        .as_array()?
        .iter()
        .find(|account| account["id"] == id)
}

pub(crate) struct SubscriptionScan<'a> {
    state: &'a ServerState,
    team: Option<V2Handle>,
    projected: bool,
    search_hooks: bool,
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
            self.team.as_ref(),
        )
    }

    pub(crate) fn image_candidate(
        &self,
        id: &str,
        account: Option<&Value>,
    ) -> Result<(), NativeHttpError> {
        if !self.projected {
            let source = account.map_or(id.into(), |account| self.source(id, account));
            self.access(&source)
                .map_err(|error| error.public_error(self.state))?;
        }
        Ok(())
    }

    pub(crate) fn image_follow(
        &self,
        config: Value,
        input: Value,
        incoming: &BTreeMap<String, String>,
    ) -> Result<
        crate::services::request_preparation::PreparedRequest,
        crate::services::request_preparation::RequestPreparationError,
    > {
        use crate::services::request_preparation::{
            RequestOperation::Images, prepare_request, prepare_with_config,
        };
        if self.projected {
            prepare_with_config(self.state, config, input, Images, incoming)
        } else {
            prepare_request(self.state, input, Images, &Default::default())
        }
    }

    pub(crate) fn project_accounts(&self, config: &mut Value) {
        if self.projected && config.get(team_hooks::PERMISSIONS).is_none() {
            team_hooks::project_accounts(self.state, config);
        }
    }

    pub(crate) fn search_budget(
        &self,
        id: &str,
        account: &Value,
        auth: &Value,
        context: AccessContext<'_, '_>,
    ) -> Result<(), NativeHttpError> {
        let team = legacy_policy(self.state);
        let identity = || Some(emp_state::accounts::account_auth_identity(auth));
        if self.search_hooks {
            return team.account_access(AccessOperation::Search, id, account, identity(), context);
        }
        let result = if id == "codex-native" {
            team.native_budget()
        } else {
            team.subscription_budget(id, identity)
        };
        result.map_err(|denial| denial.public_error(self.state))
    }

    pub(crate) fn search_candidate<'a>(
        &self,
        id: &'a str,
        account: &Value,
        context: AccessContext<'_, '_>,
    ) -> Result<std::borrow::Cow<'a, str>, NativeHttpError> {
        if self.projected {
            legacy_policy(self.state).account_access(
                AccessOperation::Candidate,
                id,
                account,
                None,
                context,
            )?;
            Ok(id.into())
        } else {
            let source = self.source(id, account);
            self.access(&source)
                .map_err(|error| error.public_error(self.state))?;
            Ok(source)
        }
    }

    fn access(&self, provider: &str) -> Result<(), RequestDenied> {
        let access = self
            .state
            .backend
            .team
            .0
            .check_route(provider, self.team.is_some(), None);
        self.state.lifecycle.test_hooks.subscription_candidate();
        access
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    impl LegacyPolicy<'_> {
        pub(crate) fn isolate_team_for_test(&self) {
            let team = &self.0.backend.team.0;
            team.isolate_discovery_for_test();
            team.pause_background_for_test();
        }

        pub(crate) fn reopen_team_status_for_test(
            &self,
            path: std::path::PathBuf,
            config: &Value,
        ) -> Option<Value> {
            super::super::TeamStateHandle::open(path, &self.0.backend.configuration.vault, config)
                .0
                .local_status()
                .ok()
        }
    }
}
