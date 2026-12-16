use super::aero_routes as aero;
use crate::modules::TeamRequestDenied as RequestDenied;
use crate::modules::{
    AccessContext, AccessFacts, AccessOperation, BudgetOwner, CallHooks, TeamDelegation,
    UsageAttachment, catalog_hook, hooks::HookOperation, host, team_access as team_hooks,
};
use crate::server::disconnect::{DisconnectRace, UpstreamCancel};
use crate::services::catalog::{CatalogOutcome, CatalogSources};
use crate::services::request_preparation::RequestPreparationError;
use crate::{app::ServerState, server::http::error::HttpReply, services::modules::Action};
use emp_codex::merged_catalog::CatalogOrigin;
use emp_domain::{Dialect, ResolvedRoute, RouteResolutionError, RouteSource};
use emp_modules::{
    Module,
    manifest::HookPhase::ProjectCatalog,
    team_hooks::{AccessDecision, CallFinished as Completion, CallOutcome},
};
use emp_router::native_http::NativeHttpError;
use emp_updater::manager::UpdateManager;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

use crate::modules::team::{Failure, Profile, can_migrate};
use crate::services::modules::SaveUninstall;
use std::sync::Arc;

pub(crate) struct TeamStateHandle {
    profile: Profile,
}

impl TeamStateHandle {
    pub(crate) fn open(
        path: std::path::PathBuf,
        vault: &emp_state::VaultStore,
        config: &Value,
    ) -> Self {
        Self {
            profile: Profile::open(path, vault, config),
        }
    }

    pub(in crate::modules) fn profile(&self) -> &Profile {
        &self.profile
    }
}

pub(crate) struct ModulePolicy<'a>(&'a ServerState);

pub(crate) fn module_policy(state: &ServerState) -> ModulePolicy<'_> {
    ModulePolicy(state)
}

impl<'state> ModulePolicy<'state> {
    pub(crate) fn select_source(
        &self,
        config: &Value,
        request: &Map<String, Value>,
        context: AccessContext<'_, '_>,
        catalog: Option<&Value>,
        prior: Option<&Value>,
    ) -> Option<Result<ResolvedRoute, RequestPreparationError>> {
        super::aggregate::resolve(self.0, config, request, context, catalog, prior)
    }

    pub(crate) fn check_route(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        owner: &BudgetOwner,
    ) -> Result<(), RequestDenied> {
        if owner.api3 {
            if route.dialect == Dialect::CodexNative {
                return Ok(());
            }
            let source = route
                .provider
                .value()
                .get("account")
                .and_then(|account| account["_emp_shared_source"].as_str())
                .unwrap_or(&route.provider_id);
            return self
                .0
                .backend
                .team
                .profile()
                .check_route(source, false, tier);
        }
        if owner.deadline_elapsed() {
            return Err(RequestDenied::Deadline);
        }
        self.check_inactive_route(route, tier)
    }

    /// Route checks that apply from the stored Team profile while no Team module projects
    /// accounts, so shared services stay unavailable instead of silently becoming personal.
    fn check_inactive_route(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
    ) -> Result<(), RequestDenied> {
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
        let shared = account["workspace_shared"] == true;
        let source = account["_emp_shared_source"]
            .as_str()
            .unwrap_or(&route.provider_id);
        if source != route.provider_id || shared || emp_state::config::is_team_service_id(source) {
            self.0
                .backend
                .team
                .profile()
                .check_service(source, shared, false, tier)?;
        }
        Ok(())
    }

    pub(crate) fn route_candidate(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        context: AccessContext<'_, '_>,
    ) -> bool {
        let state = self.0;
        let owner = context.budget_owner(state);
        if !owner.api3 && self.check_route(route, tier, &owner).is_err() {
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
        let facts = team_hooks::route_facts(self.0, route, operation, identity, tier);
        if operation == AccessOperation::Images
            && !context.team_owns_budget(self.0)
            && facts.credential_source.shared
        {
            self.0
                .backend
                .team
                .profile()
                .check_service(&facts.credential_source.id, true, false, tier)
                .map_err(|denial| denial.public_error(self.0))?;
        }
        self.check_access(facts, context).await
    }

    pub(crate) async fn check_access(
        &self,
        facts: AccessFacts,
        mut context: AccessContext<'_, '_>,
    ) -> Result<Option<Option<UsageAttachment>>, NativeHttpError> {
        let deferred = if facts.is_model_use()
            && facts.route_source == RouteSource::ImplicitNative
            && !facts.credential_source.shared
            && let Some(identity) = facts.credential_source.identity.as_deref()
            && context.budget_owner(self.0).api3
        {
            self.0.backend.team.profile().deferred_usage(identity)
        } else {
            None
        };
        let cancel = context.cancel.take();
        let DisconnectRace::Ready(decision) =
            UpstreamCancel::race(cancel, team_hooks::access_decision(self.0, facts, &context))
                .await
        else {
            return Err(NativeHttpError::router(499, "client disconnected"));
        };
        match decision? {
            Some(AccessDecision::Allow { usage_attachment }) => {
                Ok(Some(usage_attachment.or(deferred)))
            }
            Some(AccessDecision::Deny { error }) => {
                let mut reply = NativeHttpError::router(error.status, error.message);
                reply.body["error"]["code"] = error.code.into();
                Err(reply)
            }
            None => Ok(deferred.map(Some)),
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
        team_hooks::project_accounts(
            self.0,
            config,
            &context.captured_hooks(self.0),
            context.deadline,
        );
    }

    pub(crate) fn projected_route_denial(
        &self,
        config: &Value,
        error: &RouteResolutionError,
        resolve: impl FnOnce(&Value) -> Result<ResolvedRoute, RouteResolutionError>,
    ) -> Option<RequestDenied> {
        (matches!(error, RouteResolutionError::ProviderUnavailable(_))
            && team_hooks::hidden_route(config, resolve))
        .then_some(
            if config[team_hooks::PERMISSIONS][team_hooks::PROJECTION_INCOMPLETE] == true {
                RequestDenied::ModuleUnavailable
            } else {
                RequestDenied::ShareUnavailable
            },
        )
    }

    pub(crate) fn account_permissions(&self, config: &Value, accounts: &mut Value) {
        if config.get(team_hooks::PERMISSIONS).is_some() {
            team_hooks::public_permissions(config, accounts);
        } else {
            self.inactive_account_permissions(accounts);
        }
        for account in accounts.as_array_mut().expect("public accounts") {
            if account["team_shared"] == true
                && let Some(issue) =
                    self.expired_team_login(config, account["id"].as_str().expect("account ID"))
            {
                account["credential_status"] = "invalid".into();
                account["team_login_issue"] = issue.into();
            }
        }
    }

    pub(crate) fn expired_team_login(&self, config: &Value, id: &str) -> Option<&'static str> {
        if find_account(config, id)?["workspace_shared"] != true {
            return None;
        }
        let store = self.0.backend.team.profile().store.lock().ok()?;
        let store = store.as_ref()?;
        let record = store.grant(id)?;
        if !record.available || !store.session.as_ref()?.can_sync(record) {
            return None;
        }
        if record.expired {
            return Some("team_shared_login_expired");
        }
        (!record.usable()).then_some("team_login_expired")
    }

    pub(crate) fn unavailable_projection(&self, config: &Value, id: &str) -> bool {
        config[team_hooks::PERMISSIONS][team_hooks::PROJECTION_INCOMPLETE] == true
            && find_account(config, id)
                .is_some_and(|account| account[team_hooks::HIDDEN_ROUTE] == true)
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
        request: Option<&CallHooks>,
        deadline: Option<std::time::Instant>,
        read: impl FnOnce(&Value) -> T,
    ) -> T {
        if config.get(team_hooks::PERMISSIONS).is_some() {
            return read(config);
        }
        let captured;
        let hooks = match request {
            Some(request) => request,
            None => {
                captured = self.call_hooks(None, deadline);
                &captured
            }
        };
        team_hooks::project_accounts(self.0, config, hooks, deadline);
        read(config)
    }

    pub(crate) fn projects_configuration(&self) -> bool {
        team_hooks::active(self.0) || self.capture_catalog().is_some()
    }

    pub(crate) fn prepare_realtime(
        &self,
        auth: &Value,
        context: &AccessContext<'_, '_>,
    ) -> Result<(AccessFacts, TeamDelegation), NativeHttpError> {
        let owner = context.budget_owner(self.0);
        if !owner.api3 {
            self.inactive_budget("codex-native")
                .map_err(|denial| denial.public_error(self.0))?;
        }
        let facts = team_hooks::account_facts(
            self.0,
            AccessOperation::Realtime,
            "codex-native",
            &Value::Null,
            Some(emp_state::accounts::account_auth_identity(auth)),
        );
        let delegation =
            TeamDelegation(owner.api3 && team_hooks::requires_team_budget(self.0, &facts));
        Ok((facts, delegation))
    }

    pub(crate) fn shared_subscription_reset(&self, id: &str) -> bool {
        if !team_hooks::active(self.0) {
            return !self.shared_subscription(id);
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
        self.0
            .backend
            .transport
            .runtime
            .block_on(self.refresh_target_until(id, AccessContext::default()))
            .ok()
    }

    pub(crate) async fn refresh_target_until(
        &self,
        id: &str,
        mut context: AccessContext<'_, '_>,
    ) -> Result<RefreshTarget, NativeHttpError> {
        let unavailable = || NativeHttpError::router(503, "Codex account quota check failed");
        let config = self
            .0
            .backend
            .configuration
            .snapshot()
            .map_err(|_| unavailable())?;
        let hooks = context.captured_hooks(self.0);
        let deadline = context.deadline;
        let cancel = context.cancel.take();
        let wait = async {
            if hooks.projection_generation().is_none() {
                return Ok(RefreshTarget {
                    replacement: None,
                    projection: None,
                    authorized: Ok(()),
                });
            }
            let state = self.0.shared().ok_or_else(unavailable)?;
            let projection = hooks
                .clone()
                .wait(deadline, move |hooks, deadline| {
                    module_policy(&state).account_projection_with(&config, hooks, deadline)
                })
                .await
                .ok()
                .flatten()
                .ok_or_else(unavailable)?;
            let config = &projection.effective;
            let account = find_account(config, id).unwrap_or(&Value::Null);
            let replacement = account["_emp_shared_source"].as_str().map(str::to_owned);
            let authorized = if self.unavailable_projection(config, id) {
                Err(RequestDenied::ModuleUnavailable.public_error(self.0))
            } else if self.projected_share_denied(config, account) {
                Err(RequestDenied::ShareUnavailable.public_error(self.0))
            } else {
                let facts =
                    team_hooks::account_facts(self.0, AccessOperation::Refresh, id, account, None);
                self.check_access(facts, context.with_hooks(&hooks))
                    .await
                    .map(|_| ())
            };
            Ok(RefreshTarget {
                replacement,
                projection: Some(projection),
                authorized,
            })
        };
        match UpstreamCancel::race(cancel, async {
            match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline.into(), wait).await,
                None => Ok(wait.await),
            }
        })
        .await
        {
            DisconnectRace::Ready(Ok(target))
                if deadline.is_none_or(|deadline| std::time::Instant::now() < deadline) =>
            {
                target
            }
            DisconnectRace::Ready(_) => Err(RequestDenied::Deadline.public_error(self.0)),
            _ => Err(NativeHttpError::router(499, "client disconnected")),
        }
    }

    fn projected_share_denied(&self, config: &Value, account: &Value) -> bool {
        let id = account["id"].as_str().unwrap_or_default();
        account["workspace_shared"] == true
            && config
                .get(team_hooks::PERMISSIONS)
                .is_some_and(|permissions| permissions[id]["available"] != true)
    }

    pub(crate) fn account_projection(&self, config: &Value) -> Option<ProjectedAccounts> {
        self.account_projection_with(config, self.call_hooks(None, None), None)
    }

    fn account_projection_with(
        &self,
        config: &Value,
        hooks: CallHooks,
        deadline: Option<std::time::Instant>,
    ) -> Option<ProjectedAccounts> {
        let version = (
            hooks.projection_generation()?,
            self.0.backend.team.profile().revision(),
        );
        let mut effective = config.clone();
        team_hooks::project_accounts(self.0, &mut effective, &hooks, deadline);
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
        Some(account)
    }

    fn projection_version(&self) -> Option<(u64, Option<String>)> {
        Some((
            self.projection_generation()?,
            self.0.backend.team.profile().revision(),
        ))
    }

    pub(crate) fn authorization_revision(&self) -> Option<String> {
        self.0.backend.team.profile().revision()
    }

    pub(crate) fn projection_generation(&self) -> Option<u64> {
        team_hooks::active_module(self.0).map(|module| module.generation)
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

    fn capture_catalog(&self) -> Option<Arc<HookOperation>> {
        HookOperation::from_snapshot(
            self.0.backend.modules.registry.hooks().0,
            &self.0.backend.diagnostics,
            None,
            None,
        )
        .filter(|operation| operation.has_phase(ProjectCatalog))
    }

    pub(crate) fn execution_catalog(
        &self,
        config: &Value,
        started_at: f64,
        request: Option<&CallHooks>,
        deadline: Option<std::time::Instant>,
    ) -> (Value, catalog_hook::CatalogDelta) {
        let expires_at = self.catalog_expiry(config, started_at);
        let operation = request.map_or_else(
            || self.capture_catalog(),
            |hooks| {
                hooks
                    .operation
                    .clone()
                    .filter(|operation| operation.has_phase(ProjectCatalog))
            },
        );
        let mut visible = self.visible_sources(config, operation.as_deref(), request);
        let mut sources = CatalogSources::load(self.0, &mut visible, request, deadline);
        let (mut catalog, mut delta) = self.project_catalog(
            config,
            &mut visible,
            &mut sources,
            operation.as_deref(),
            None,
            deadline,
        );
        delta.expires_at = expires_at;
        match visible[team_hooks::PERMISSIONS].get(team_hooks::PROJECTION_INCOMPLETE) {
            Some(Value::Bool(true)) => delta.outcome = CatalogOutcome::Unavailable,
            Some(_) if delta.outcome == CatalogOutcome::Complete(()) => {
                delta.outcome = CatalogOutcome::Pending
            }
            _ => {}
        }
        delta.apply(&mut catalog);
        (catalog, delta)
    }

    fn catalog_expiry(&self, config: &Value, started_at: f64) -> Option<i64> {
        let profile = self.0.backend.team.profile();
        let store = profile.store.lock().ok()?;
        let store = store.as_ref()?;
        let session = store.session.as_ref()?;
        ["accounts", "providers"]
            .into_iter()
            .flat_map(|kind| config[kind].as_array().expect("normalized services"))
            .filter_map(|entry| {
                let record = store.grant(entry["id"].as_str()?)?;
                record.expires_at.filter(|expiry| {
                    record.available
                        && !record.expired
                        && session.can_sync(record)
                        && *expiry as f64 > started_at
                })
            })
            .min()
    }

    fn project_catalog(
        &self,
        config: &Value,
        visible: &mut Value,
        sources: &mut CatalogSources,
        operation: Option<&HookOperation>,
        management: Option<&Value>,
        deadline: Option<std::time::Instant>,
    ) -> (Value, catalog_hook::CatalogDelta) {
        let build = |sources: &CatalogSources,
                     visible: &Value,
                     origins: Option<&mut BTreeMap<String, CatalogOrigin>>| {
            sources.merged(visible, origins)
        };
        let mut origins = BTreeMap::new();
        let catalog = build(sources, &*visible, operation.map(|_| &mut origins));
        let Some(operation) = operation else {
            return (catalog, Default::default());
        };
        let permissions = visible[team_hooks::PERMISSIONS].clone();
        let (rebuilt, delta) = catalog_hook::project(
            self.0,
            operation,
            config,
            (&catalog, &origins),
            (&permissions, management, team_projects(operation)),
            |hidden| {
                emp_codex::merged_catalog::hide_projected_models(
                    visible,
                    &mut sources.accounts,
                    &origins,
                    hidden,
                );
                build(sources, &*visible, None)
            },
            deadline,
        );
        (rebuilt.unwrap_or(catalog), delta)
    }

    fn visible_sources(
        &self,
        config: &Value,
        operation: Option<&HookOperation>,
        captured: Option<&CallHooks>,
    ) -> Value {
        let mut visible = config.clone();
        if super::planner::Planner::active(&self.0.backend.modules, Module::Aggregate, false)
            .is_none()
            && config["model_groups"]
                .as_array()
                .is_some_and(|groups| !groups.is_empty())
        {
            visible["model_groups"] = serde_json::json!([]);
        }
        if operation.is_some_and(team_projects) {
            return visible;
        }
        let unavailable = self
            .0
            .backend
            .team
            .profile()
            .unavailable_providers(false, config);
        if !unavailable.is_empty() {
            if !captured.map_or_else(
                || team_hooks::active(self.0),
                |hooks| hooks.projection_generation().is_some(),
            ) {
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
        sources: &mut CatalogSources,
    ) {
        let operation = self.capture_catalog();
        let mut visible = self.visible_sources(effective, operation.as_deref(), None);
        let projected = operation
            .as_deref()
            .is_some_and(HookOperation::projects_ordinary_catalog);
        if !projected {
            let mut views = visible.clone();
            views["model_groups"] = effective["model_groups"].clone();
            sources.render_views(&views, public);
        }
        let projection = operation.as_deref().map(|operation| {
            self.project_catalog(
                config,
                &mut visible,
                sources,
                Some(operation),
                (!projected).then_some(&public["catalog_models"]),
                None,
            )
        });
        if projected {
            sources.render_views(&visible, public);
        }
        if let Some(section) = operation
            .as_deref()
            .and_then(|operation| operation.module(Module::Aero.id()))
            .and_then(|module| module.settings)
        {
            public[section.key()] = section.value(config);
        }
        if let Some((mut catalog, delta)) = projection {
            delta.apply_management(config, public, &mut catalog, projected);
        }
        if !projected {
            let mut full = serde_json::json!({});
            sources.render_views(effective, &mut full);
            emp_codex::management_views::keep_listed_sources(effective, &full, public);
        }
    }

    /// Role availability is input validation only. Sources change outside
    /// EMP's locks, so a pair whose role later disappears is simply not
    /// published; commit does not recheck it.
    pub(crate) fn validate_aero_update(
        &self,
        current: &Value,
        updated: &Value,
        normalized_by_module: bool,
    ) -> Result<(), String> {
        if current["aero_profiles"] == updated["aero_profiles"] {
            return Ok(());
        }
        if !normalized_by_module {
            return Err("module_disabled".into());
        }
        aero::validate_update(current, updated, || {
            let operation = self.capture_catalog();
            let mut visible = self.visible_sources(updated, operation.as_deref(), None);
            CatalogSources::load(self.0, &mut visible, None, None).merged(&visible, None)
        })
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

    pub(crate) fn shared_subscription(&self, provider: &str) -> bool {
        self.0.backend.team.profile().shared_subscription(provider)
    }

    pub(in crate::modules) fn display_budget_notice(&self, title: String, message: String) {
        self.0
            .backend
            .team
            .profile()
            .desktop_notices
            .display(title, message);
    }

    #[cfg(windows)]
    pub(crate) fn take_desktop_notice(&self) -> Option<(String, String)> {
        self.0.backend.team.profile().desktop_notices.take_desktop()
    }

    pub(crate) fn exclude_shared_migration_providers(
        &self,
        config: &mut Value,
    ) -> crate::modules::team::Result<()> {
        self.0
            .backend
            .team
            .profile()
            .exclude_shared_migration_providers(config)
    }

    pub(crate) fn migration_restricted(&self) -> bool {
        self.0.backend.team.profile().migration_restricted()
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
        self.check_inactive_migration()
    }

    fn check_inactive_migration(&self) -> Result<(), HttpReply> {
        let profile = self.0.backend.team.profile();
        if profile.migration_restricted() {
            return Err(HttpReply::error(
                403,
                "Service migration requires a team administrator",
                Some("workspace_migration_permission_required"),
            ));
        }
        let joined = profile
            .store
            .lock()
            .ok()
            .and_then(|store| store.as_ref().map(|store| store.session.is_some()));
        match joined {
            Some(false) => Ok(()),
            Some(true) => Err(HttpReply::error(
                400,
                "Could not confirm team permissions for service migration",
                Some("module_disabled"),
            )),
            None => {
                let Failure(status, code) = Failure::unavailable();
                Err(HttpReply::error(
                    status,
                    "Could not confirm team permissions for service migration",
                    Some(&code),
                ))
            }
        }
    }

    pub(crate) fn prepare_team(&self) -> std::io::Result<()> {
        use emp_state::FilesystemError;
        use std::io::{Error, ErrorKind};
        match *self.0.backend.team.profile().load_error.lock().unwrap() {
            None => Ok(()),
            Some(
                error @ (FilesystemError::CredentialFileUnavailable
                | FilesystemError::ManagedFileUnavailable),
            ) => Err(Error::other(error)),
            Some(error) => Err(Error::new(ErrorKind::InvalidData, error)),
        }
    }

    fn purge_team_for_uninstall(&self, save: SaveUninstall<'_>) -> Result<(), String> {
        let state = self.0;
        state
            .backend
            .team
            .profile()
            .purge_local(&state.backend.configuration, Some(save))
            .map_err(|error| error.1)
    }

    fn inactive_account_permissions(&self, accounts: &mut Value) {
        let Ok(store) = self.0.backend.team.profile().store.lock() else {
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
            account["team_shared"] = serde_json::json!(true);
            account["team_reset_allowed"] = serde_json::json!(can_reset);
        }
    }

    /// Without a Team module nothing can confirm a shared subscription's budget.
    fn inactive_budget(&self, provider: &str) -> Result<(), RequestDenied> {
        if self.shared_subscription(provider) {
            self.0
                .backend
                .team
                .profile()
                .check_route(provider, false, None)?;
            return Err(RequestDenied::BudgetUnavailable);
        }
        Ok(())
    }

    pub(crate) fn route_needs_budget(&self, route: &ResolvedRoute, owner: &BudgetOwner) -> bool {
        if !owner.api3 {
            return false;
        }
        let identity = self.review_budget_identity(route);
        let facts =
            team_hooks::route_facts(self.0, route, AccessOperation::Responses, identity, None);
        team_hooks::requires_team_budget(self.0, &facts)
    }

    pub(crate) fn review_budget_available(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        context: AccessContext<'_, '_>,
    ) -> bool {
        self.0
            .backend
            .transport
            .runtime
            .block_on(self.check_outbound(
                route,
                AccessOperation::Responses,
                self.review_budget_identity(route),
                tier,
                context,
            ))
            .is_ok()
    }

    fn review_budget_identity(&self, route: &ResolvedRoute) -> Option<String> {
        match route.source {
            RouteSource::ImplicitNative => {
                let auth = crate::services::accounts::native_auth_document(
                    &self.0.backend.codex.auth_path,
                )?;
                emp_codex::account_auth_headers(&auth)?;
                Some(emp_state::accounts::account_auth_identity(&auth))
            }
            RouteSource::SubscriptionAccount => crate::modules::team::stored_identity(
                &self.0.backend.configuration.vault,
                &route.provider.value()["account"],
            ),
            _ => None,
        }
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
        let module = Module::ALL
            .into_iter()
            .find(|module| module.id() == id)
            .expect("known module ID");
        backend
            .modules
            .change(module, action, revision, updater, |save| {
                self.purge_team_for_uninstall(save)
            })?;
        if module == Module::Team && action == Action::Uninstall {
            let _ = crate::services::configuration::after_commit(
                state,
                crate::services::configuration::CommittedChange::Team,
            );
        }
        Ok(())
    }

    pub(crate) fn completion_recorded(&self, event: &Value) {
        if event["team_usage"].is_object() {
            self.0.backend.modules.team_usage_ready();
        }
    }

    pub(crate) fn call_hooks_for(&self, headers: &BTreeMap<String, String>) -> CallHooks {
        self.call_hooks(headers.get("X-EMP-Request-ID").map(String::as_str), None)
    }

    pub(crate) fn call_hooks(
        &self,
        id: Option<&str>,
        deadline: Option<std::time::Instant>,
    ) -> CallHooks {
        let modules = &self.0.backend.modules;
        let catalog_generation = modules.registry.catalog_generation();
        let (hooks, _) = modules.registry.hooks();
        CallHooks {
            catalog_generation,
            operation: HookOperation::from_snapshot(
                hooks,
                &self.0.backend.diagnostics,
                id,
                deadline,
            ),
        }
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
            && Some(&self.version) == module_policy(state).projection_version().as_ref()
    }
}

pub(crate) struct RefreshTarget {
    pub(crate) replacement: Option<String>,
    projection: Option<ProjectedAccounts>,
    pub(crate) authorized: Result<(), NativeHttpError>,
}

impl RefreshTarget {
    pub(crate) fn unchanged(&self, state: &ServerState) -> bool {
        match &self.projection {
            Some(projection) => projection.current(state),
            None => !team_hooks::active(state) && self.replacement.is_none(),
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
            && team_hooks::project_accounts(
                self.state,
                config,
                &context.captured_hooks(self.state),
                context.deadline,
            )
            .unwrap_or_default()
    }

    pub(crate) fn search_budget(
        &self,
        id: &str,
        account: &Value,
        auth: &Value,
        context: AccessContext<'_, '_>,
    ) -> Result<(), NativeHttpError> {
        let team = module_policy(self.state);
        if !self.owner.api3 {
            team.inactive_budget(id)
                .map_err(|denial| denial.public_error(self.state))?;
        }
        let identity = Some(emp_state::accounts::account_auth_identity(auth));
        team.account_access(AccessOperation::Search, id, account, identity, context)
    }

    pub(crate) fn search_candidate<'a>(
        &self,
        id: &'a str,
        account: &Value,
        context: AccessContext<'_, '_>,
    ) -> Result<std::borrow::Cow<'a, str>, NativeHttpError> {
        if self.owner.api3 {
            module_policy(self.state).account_access(
                AccessOperation::Candidate,
                id,
                account,
                None,
                context,
            )?;
            Ok(id.into())
        } else {
            let source = source(id, account);
            self.access(&source)
                .map_err(|error| error.public_error(self.state))?;
            Ok(source)
        }
    }

    pub(crate) fn image_candidate(
        &self,
        id: &str,
        account: Option<&Value>,
    ) -> Result<(), NativeHttpError> {
        if !self.owner.api3 {
            let source = account.map_or(id.into(), |account| source(id, account));
            self.access(&source)
                .map_err(|error| error.public_error(self.state))?;
        }
        Ok(())
    }

    pub(crate) fn access(&self, provider: &str) -> Result<(), RequestDenied> {
        let access = self
            .state
            .backend
            .team
            .profile()
            .check_route(provider, false, None);
        self.state.lifecycle.test_hooks.subscription_candidate();
        access
    }
}

fn source<'a>(provider: &'a str, account: &Value) -> std::borrow::Cow<'a, str> {
    account["_emp_shared_source"]
        .as_str()
        .map_or(provider.into(), |source| source.to_owned().into())
}

fn team_projects(operation: &HookOperation) -> bool {
    operation
        .module(host::TEAM)
        .is_some_and(|module| module.catalog && module.hooks.contains(&ProjectCatalog))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    impl ModulePolicy<'_> {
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
    }
}
