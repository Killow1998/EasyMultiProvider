use super::{
    aero,
    team::{Failure, RequestDenied, TeamState},
};
use crate::modules::{
    AccessContext, AccessFacts, AccessOperation, BudgetOwner, CallHooks, TeamDelegation,
    UsageAttachment, catalog_hook, hooks::HookOperation, host, team_access as team_hooks,
};
use crate::server::disconnect::{DisconnectRace, UpstreamCancel};
use crate::{app::ServerState, server::http::error::HttpReply, services::modules::Action};
use emp_codex::merged_catalog::CatalogOrigin;
use emp_domain::{Dialect, ResolvedRoute, RouteResolutionError};
use emp_modules::{
    Module,
    manifest::HookPhase::ProjectCatalog,
    team_hooks::{AccessDecision, CallFinished as Completion, CallOutcome},
};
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
        context: AccessContext<'_, '_>,
    ) -> Option<Result<ResolvedRoute, RouteResolutionError>> {
        super::super::aggregate::resolve(self.0, config, request, context)
    }

    pub(crate) fn check_route(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        budget: bool,
        owner: &BudgetOwner,
    ) -> Result<(), RequestDenied> {
        if route.dialect == Dialect::CodexNative && owner.api3 {
            return Ok(());
        }
        self.check_legacy_route(route, tier, owner)?;
        if budget {
            self.model_budget(route, owner)?;
        }
        Ok(())
    }

    fn check_legacy_route(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        owner: &BudgetOwner,
    ) -> Result<(), RequestDenied> {
        self.0
            .backend
            .team
            .0
            .check_model_route(self.0, route, tier, owner.legacy.as_ref())
    }

    pub(crate) fn route_candidate(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        context: AccessContext<'_, '_>,
    ) -> bool {
        let state = self.0;
        let owner = context.budget_owner(state);
        if !owner.api3 && self.check_legacy_route(route, tier, &owner).is_err() {
            return false;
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
                context,
            ))
            .is_ok()
    }

    pub(crate) async fn check_outbound(
        &self,
        route: &ResolvedRoute,
        operation: AccessOperation,
        identity: Option<String>,
        tier: Option<&str>,
        context: AccessContext<'_, '_>,
    ) -> Result<Option<Option<UsageAttachment>>, NativeHttpError> {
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
    ) -> Result<Option<Option<UsageAttachment>>, NativeHttpError> {
        let cancel = context.cancel.take();
        let DisconnectRace::Ready(decision) =
            UpstreamCancel::race(cancel, team_hooks::access_decision(self.0, facts, &context))
                .await
        else {
            return Err(NativeHttpError::router(499, "client disconnected"));
        };
        match decision? {
            Some(AccessDecision::Allow { usage_attachment }) => Ok(Some(usage_attachment)),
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

    pub(crate) fn project_credentials(&self, config: &mut Value, context: &AccessContext<'_, '_>) {
        if config.get(team_hooks::PERMISSIONS).is_some() {
            return;
        }
        if context.team_owns_budget(self.0) {
            team_hooks::project_accounts(self.0, config, context.captured_hooks(self.0));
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
        if config.get(team_hooks::PERMISSIONS).is_some() {
            read(config)
        } else if team_hooks::active(self.0) {
            team_hooks::project_accounts(self.0, config, self.call_hooks(None));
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
        if !team_hooks::active(self.0) && catalog_hook::capture(self.0).is_none() {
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

    pub(crate) fn image_budget(
        &self,
        route: &ResolvedRoute,
        context: &AccessContext<'_, '_>,
    ) -> Result<TeamDelegation, NativeHttpError> {
        let owner = context.budget_owner(self.0);
        if owner.api3 {
            return Ok(TeamDelegation(true));
        }
        self.model_budget(route, &owner)
            .map_err(|error| error.public_error(self.0))?;
        Ok(TeamDelegation(false))
    }

    pub(crate) fn prepare_realtime(
        &self,
        auth: &Value,
        context: &AccessContext<'_, '_>,
    ) -> Result<(AccessFacts, TeamDelegation), NativeHttpError> {
        let owner = context.budget_owner(self.0);
        let delegated = owner.api3;
        if !delegated {
            self.native_budget(&owner)
                .map_err(|denial| denial.public_error(self.0))?;
        }
        let facts = team_hooks::account_facts(
            self.0,
            AccessOperation::Realtime,
            "codex-native",
            &Value::Null,
            Some(emp_state::accounts::account_auth_identity(auth)),
        );
        Ok((facts, TeamDelegation(delegated)))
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
            self.subscription_scan(&AccessContext::default())
                .access(id)
                .map_err(|denial| denial.public_error(self.0))?;
        }
        Ok(())
    }

    pub(crate) fn refresh_target(&self, id: &str) -> Option<RefreshTarget> {
        let config = self.0.backend.configuration.snapshot().ok()?;
        let Some(projection) = self.account_projection(&config) else {
            return Some(RefreshTarget {
                replacement: self.replacement_account(id),
                projection: None,
                authorized: Ok(()),
            });
        };
        let config = &projection.effective;
        let account = find_account(config, id).unwrap_or(&Value::Null);
        let replacement = account["_emp_shared_source"].as_str().map(str::to_owned);
        let authorized = if self.projected_share_denied(config, account) {
            Err(RequestDenied::ShareUnavailable.public_error(self.0))
        } else {
            self.account_access(
                AccessOperation::Refresh,
                id,
                account,
                None,
                AccessContext::default(),
            )
        };
        Some(RefreshTarget {
            replacement,
            projection: Some(projection),
            authorized,
        })
    }

    fn projected_share_denied(&self, config: &Value, account: &Value) -> bool {
        let id = account["id"].as_str().unwrap_or_default();
        account["workspace_shared"] == true
            && config
                .get(team_hooks::PERMISSIONS)
                .is_some_and(|permissions| permissions[id]["available"] != true)
    }

    pub(crate) fn account_projection(&self, config: &Value) -> Option<ProjectedAccounts> {
        let version = self.projection_version()?;
        let mut effective = config.clone();
        team_hooks::project_accounts(self.0, &mut effective, self.call_hooks(None));
        Some(ProjectedAccounts {
            config: config.clone(),
            effective,
            version,
        })
    }

    pub(crate) fn catalog_account<'a>(
        &self,
        config: &'a Value,
        account: &'a Value,
    ) -> Option<&'a Value> {
        if config.get(team_hooks::PERMISSIONS).is_some() {
            return (!self.projected_share_denied(config, account)).then_some(account);
        }
        Some(
            self.replacement_subscription(config["accounts"].as_array()?, account)
                .unwrap_or(account),
        )
    }

    fn projection_version(&self) -> Option<(u64, Option<String>)> {
        let module = team_hooks::active_module(self.0)?;
        Some((module.generation, self.0.backend.team.profile().revision()))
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

    pub(crate) fn project_catalog(
        &self,
        config: &Value,
        build: impl FnOnce(Value, Option<&mut BTreeMap<String, CatalogOrigin>>) -> (Value, Value),
    ) -> Value {
        let operation = catalog_hook::capture(self.0);
        let mut origins = BTreeMap::new();
        let sources = self.visible_sources(
            config,
            operation
                .as_deref()
                .is_some_and(catalog_hook::team_projects),
        );
        let (mut catalog, effective) = build(sources, operation.as_ref().map(|_| &mut origins));
        if let Some(operation) = operation {
            let (hidden, added) = catalog_hook::project(
                self.0,
                &operation,
                config,
                &effective[team_hooks::PERMISSIONS],
                &catalog,
                &origins,
                || self.0.backend.team.0.unavailable_providers(true, config),
            );
            let models = catalog["models"].as_array_mut().expect("catalog models");
            models.retain(|model| {
                model["slug"]
                    .as_str()
                    .is_none_or(|slug| !hidden.contains(slug))
            });
            models.extend(added.into_iter().map(|(_, model)| model));
        }
        catalog
    }

    pub(crate) fn visible_sources(&self, config: &Value, team_projects: bool) -> Value {
        let hide_aggregates = super::super::planner::Planner::active(
            &self.0.backend.modules,
            Module::Aggregate,
            false,
        )
        .is_none()
            && config["model_groups"]
                .as_array()
                .is_some_and(|groups| !groups.is_empty());
        let mut visible = config.clone();
        if hide_aggregates {
            visible["model_groups"] = serde_json::json!([]);
        }
        if team_projects {
            return visible;
        }
        let unavailable = self
            .0
            .backend
            .team
            .0
            .unavailable_providers(self.team_active(), config);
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

    pub(crate) fn augment_public(
        &self,
        config: &Value,
        effective: &Value,
        public: &mut Value,
        build: impl FnOnce(bool, &mut BTreeMap<String, CatalogOrigin>) -> Value,
    ) {
        let operation = catalog_hook::capture(self.0);
        let mut origins = BTreeMap::new();
        let catalog = operation
            .as_deref()
            .map(|operation| build(catalog_hook::team_projects(operation), &mut origins));
        if let Some(worker) = self.0.backend.modules.v2(Module::Aero) {
            public["aero_profiles"] = config
                .get("aero_profiles")
                .cloned()
                .unwrap_or(serde_json::json!([]));
            aero::augment_public(&worker, config, public, catalog.as_ref());
        }
        if let Some((operation, catalog)) = operation.zip(catalog) {
            let (hidden, added) = catalog_hook::project(
                self.0,
                &operation,
                config,
                &effective[team_hooks::PERMISSIONS],
                &catalog,
                &origins,
                || self.0.backend.team.0.unavailable_providers(true, config),
            );
            emp_codex::management_views::project_catalog(config, public, &catalog, &hidden, &added);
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
            crate::services::catalog::source_catalog(
                self.0,
                updated,
                self.0
                    .backend
                    .modules
                    .registry
                    .get(host::TEAM)
                    .is_some_and(|team| team.catalog && team.hooks.contains(&ProjectCatalog)),
            )
        })
    }

    pub(crate) fn team_active(&self) -> bool {
        self.0.backend.modules.legacy_active(Module::Team)
    }

    pub(crate) fn subscription_scan(
        &self,
        context: &AccessContext<'_, '_>,
    ) -> SubscriptionScan<'state> {
        SubscriptionScan {
            state: self.0,
            owner: context.budget_owner(self.0),
        }
    }

    pub(crate) fn subscription_source<'a>(
        &self,
        provider: &'a str,
        account: &Value,
    ) -> std::borrow::Cow<'a, str> {
        self.subscription_scan(&AccessContext::default())
            .source(provider, account)
    }

    pub(crate) fn shared_subscription(&self, provider: &str) -> bool {
        self.0.backend.team.0.profile.shared_subscription(provider)
    }

    pub(crate) fn run_team(&self) {
        TeamState::run(self.0);
    }

    pub(in crate::modules) fn display_budget_notice(&self, title: String, message: String) {
        self.0.backend.team.0.display_budget_notice(title, message);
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
            if let Some(team) = self.0.backend.modules.registry.get(host::TEAM) {
                host::usage_ready(&team);
            }
        }
    }

    pub(crate) fn call_hooks_for(&self, headers: &BTreeMap<String, String>) -> CallHooks {
        self.call_hooks(headers.get("X-EMP-Request-ID").map(String::as_str))
    }

    pub(crate) fn call_hooks(&self, id: Option<&str>) -> CallHooks {
        HookOperation::capture(
            &self.0.backend.modules.registry,
            &self.0.backend.diagnostics,
            id,
            None,
        )
    }

    pub(crate) fn call_finished(&self, operation: &HookOperation, event: &Value, recorded: bool) {
        let text = |field: &str| event[field].as_str().unwrap_or_default().to_owned();
        operation.notify_finished(serde_json::json!(Completion {
            operation_id: event["request_id"].as_str().map(str::to_owned),
            outcome: CallOutcome {
                state: emp_state::usage::call_state(event).into(),
                route: text("route"),
                provider_id: text("provider_id"),
                upstream_model: text("upstream_model"),
                status: event["status"]
                    .as_u64()
                    .and_then(|status| status.try_into().ok()),
            },
            recorded,
        }));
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

pub(crate) struct ProjectedAccounts {
    config: Value,
    pub(crate) effective: Value,
    version: (u64, Option<String>),
}

impl ProjectedAccounts {
    pub(crate) fn current(&self, state: &ServerState) -> bool {
        state
            .backend
            .configuration
            .read()
            .is_ok_and(|config| self.unchanged(state, &config))
    }

    pub(crate) fn unchanged(&self, state: &ServerState, config: &Value) -> bool {
        self.config == *config
            && Some(&self.version) == legacy_policy(state).projection_version().as_ref()
    }
}

pub(crate) struct RefreshTarget {
    pub(crate) replacement: Option<String>,
    projection: Option<ProjectedAccounts>,
    pub(crate) authorized: Result<(), NativeHttpError>,
}

impl RefreshTarget {
    pub(crate) fn unchanged(&self, state: &ServerState, id: &str) -> bool {
        match &self.projection {
            Some(projection) => projection.current(state),
            None => {
                !team_hooks::active(state)
                    && legacy_policy(state).replacement_account(id) == self.replacement
            }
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
    owner: BudgetOwner,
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
            self.owner.legacy.as_ref(),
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

    pub(crate) fn image_follow(
        &self,
        config: Value,
        input: Value,
        context: AccessContext<'_, '_>,
    ) -> Result<
        crate::services::request_preparation::PreparedRequest,
        crate::services::request_preparation::RequestPreparationError,
    > {
        use crate::services::request_preparation::{RequestOperation::Images, prepare_with_config};
        prepare_with_config(self.state, config, input, Images, context)
    }

    pub(crate) fn project_accounts(
        &self,
        config: &mut Value,
        context: &AccessContext<'_, '_>,
    ) -> bool {
        self.owner.api3
            && config.get(team_hooks::PERMISSIONS).is_none()
            && team_hooks::project_accounts(self.state, config, context.captured_hooks(self.state))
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
        if !self.owner.api3 {
            let result = if id == "codex-native" {
                team.native_budget(&self.owner)
            } else {
                team.subscription_budget(id, &self.owner, identity)
            };
            result.map_err(|denial| denial.public_error(self.state))?;
        }
        team.account_access(AccessOperation::Search, id, account, identity(), context)
    }

    pub(crate) fn search_candidate<'a>(
        &self,
        id: &'a str,
        account: &Value,
        context: AccessContext<'_, '_>,
    ) -> Result<std::borrow::Cow<'a, str>, NativeHttpError> {
        if self.owner.api3 {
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
