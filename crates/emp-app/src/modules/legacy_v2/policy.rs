use super::{
    aero, aggregate,
    runtime::V2Handle,
    team::{Failure, RequestDenied, TeamState},
};
use crate::{
    app::ServerState, http::auth::constant_time_eq, modules::identity::Caller,
    server::http::error::HttpReply, services::modules::Action,
};
use emp_domain::{ResolvedRoute, RouteResolutionError};
use emp_modules::Module;
use emp_updater::manager::UpdateManager;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub(crate) struct LegacyPolicy<'a>(pub(super) &'a ServerState);

pub(crate) fn legacy_policy(state: &ServerState) -> LegacyPolicy<'_> {
    LegacyPolicy(state)
}

impl<'state> LegacyPolicy<'state> {
    pub(crate) fn gateway_identity(&self, token: &str) -> Option<Caller> {
        let backend = &self.0.backend;
        let worker = backend.modules.v2(Module::Gateway)?;
        if constant_time_eq(token.as_bytes(), backend.gateway_key.as_bytes()) {
            Some(Caller {
                id: "shared".into(),
                name: String::new(),
            })
        } else {
            backend.modules.gateway_clients.0.identify(token, &worker)
        }
    }

    pub(crate) fn select_source(
        &self,
        config: &Value,
        request: &Map<String, Value>,
        incoming: &BTreeMap<String, String>,
    ) -> Option<Result<ResolvedRoute, RouteResolutionError>> {
        aggregate::resolve(self.0, config, request, incoming)
    }

    pub(crate) fn check_route(
        &self,
        route: &ResolvedRoute,
        tier: Option<&str>,
        budget: bool,
    ) -> Result<(), RequestDenied> {
        let team = &self.0.backend.team.0;
        team.check_model_route(self.0, route, tier)?;
        if budget {
            self.model_budget(route)?;
        }
        Ok(())
    }

    pub(crate) fn augment_catalog(&self, config: &Value, catalog: &mut Value) {
        if let Some(worker) = self.0.backend.modules.v2(Module::Aero) {
            aero::augment_catalog(&worker, config, catalog);
        }
    }

    pub(crate) fn visible_sources(&self, config: &Value) -> Value {
        let hide_aggregates = !self.0.backend.modules.legacy_active(Module::Aggregate)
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
            visible["accounts"]
                .as_array_mut()
                .expect("normalized accounts")
                .retain(|account| !unavailable.iter().any(|id| account["id"] == *id));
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
        SubscriptionScan {
            state: self.0,
            team: self.0.backend.modules.v2(Module::Team),
        }
    }

    pub(crate) fn subscription_source<'a>(
        &self,
        provider: &'a str,
        account: &Value,
    ) -> std::borrow::Cow<'a, str> {
        self.subscription_scan().source(provider, account)
    }

    pub(crate) fn subscription_access(&self, provider: &str) -> Result<(), RequestDenied> {
        self.subscription_scan().access(provider)
    }

    pub(crate) fn shared_subscription(&self, provider: &str) -> bool {
        self.0.backend.team.0.shared_subscription(provider)
    }

    pub(crate) fn run_team(&self) {
        TeamState::run(self.0);
    }

    #[cfg(windows)]
    pub(crate) fn take_desktop_notice(&self) -> Option<(String, String)> {
        self.0.backend.team.0.take_desktop_notice()
    }

    pub(crate) fn migration_restricted(&self) -> bool {
        self.0.backend.team.0.migration_restricted()
    }

    pub(crate) fn check_migration(&self) -> Result<(), HttpReply> {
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

pub(crate) struct SubscriptionScan<'a> {
    state: &'a ServerState,
    team: Option<V2Handle>,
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

    pub(crate) fn access(&self, provider: &str) -> Result<(), RequestDenied> {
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

        pub(crate) fn gate_next_gateway_save_for_test(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            self.0
                .backend
                .modules
                .gateway_clients
                .0
                .gate_next_save_for_test()
        }

        pub(crate) fn gate_next_gateway_identify_for_test(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            self.0
                .backend
                .modules
                .gateway_clients
                .0
                .gate_next_identify_for_test()
        }
    }
}
