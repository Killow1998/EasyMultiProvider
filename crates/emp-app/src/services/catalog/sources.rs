use crate::app::ServerState;
use crate::services::accounts::{credentials_from, native_auth_document, regular_file};
use emp_codex::merged_catalog::CatalogOrigin;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

fn plan_key(plan: &Value) -> Option<String> {
    let key = plan
        .as_str()?
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '-', '_'], "");
    match key.as_str() {
        "" | "unknown" => None,
        "litepro" => Some("prolite".into()),
        "chatgptplus" => Some("plus".into()),
        "chatgptpro" => Some("pro".into()),
        _ => Some(key),
    }
}

pub(crate) fn subscription_plan(quota: &Value) -> Option<String> {
    [
        &quota["rate_limits_by_limit_id"]["codex"]["planType"],
        &quota["rate_limits"]["planType"],
        &quota["plan_type"],
    ]
    .into_iter()
    .find_map(plan_key)
}

pub(super) fn apply_plan(catalog: &mut Value, plan: Option<String>) {
    let Some(plan) = plan else { return };
    for model in catalog["models"].as_array_mut().into_iter().flatten() {
        let Some(plans) = model["available_in_plans"].as_array() else {
            continue;
        };
        if !plans.is_empty()
            && plans
                .iter()
                .all(|entry| plan_key(entry).is_some_and(|allowed| allowed != plan))
        {
            model["_emp_catalog_retained"] = json!(true);
        }
    }
}

pub(crate) fn native_quota_plan(state: &ServerState) -> Option<String> {
    state
        .backend
        .quota
        .with_native_quota(subscription_plan)
        .flatten()
}

pub(super) fn native_plan(state: &ServerState, auth: Option<&Value>) -> Option<String> {
    native_quota_plan(state).or_else(|| {
        let auth = auth?;
        let tokens = auth.get("tokens").unwrap_or(auth);
        ["id_token", "access_token"].into_iter().find_map(|field| {
            let claims = emp_state::accounts::local_token_claims(tokens[field].as_str()?)?;
            plan_key(&claims["https://api.openai.com/auth"]["chatgpt_plan_type"])
        })
    })
}

pub(crate) struct CatalogSources {
    pub(super) native: Value,
    pub(crate) accounts: BTreeMap<String, Value>,
    duplicates: BTreeMap<String, String>,
    native_is_local_key: bool,
    registry: emp_state::official_registry::RegistrySource,
    bundled: Option<Arc<Value>>,
}

impl CatalogSources {
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub(crate) fn load(
        state: &ServerState,
        config: &mut Value,
        request: Option<&crate::modules::CallHooks>,
        deadline: Option<std::time::Instant>,
    ) -> Self {
        let mut native = emp_codex::load_native_catalog(config);
        let team = crate::modules::module_policy(state);
        let credentials = team.catalog_credentials(config, request, deadline, |config| {
            credentials_from(config, &state.backend.configuration.vault, |account| {
                account
                    .get("_emp_catalog_auth_file")
                    .unwrap_or(&account["auth_file"])
            })
        });
        let by_id: BTreeMap<_, _> = credentials
            .iter()
            .map(|(id, auth)| (id.as_str(), auth))
            .collect();
        let mut accounts = BTreeMap::new();
        let configured_accounts = config["accounts"].as_array().expect("normalized accounts");
        for record in configured_accounts {
            let id = record["id"].as_str().expect("normalized account ID");
            let credential_id = record["_emp_shared_source"].as_str().unwrap_or(id);
            let auth_path = record
                .get("_emp_catalog_auth_file")
                .unwrap_or(&record["auth_file"]);
            let mut catalog = emp_codex::cached_subscription_catalog(
                config.as_object().expect("config object"),
                auth_path.as_str().expect("normalized auth path"),
                || {
                    by_id
                        .get(credential_id)
                        .and_then(|auth| emp_codex::account_auth_headers(auth))
                },
            )
            .unwrap_or_else(|| {
                let mut catalog = native.clone();
                catalog["_emp_catalog_origin"] = serde_json::json!("reference");
                catalog
            });
            apply_plan(&mut catalog, subscription_plan(&record["quota"]));
            accounts.insert(id.to_owned(), catalog);
        }
        let native_auth = native_auth_document(&state.backend.codex.auth_path);
        apply_plan(&mut native, native_plan(state, native_auth.as_ref()));
        let duplicates = emp_state::duplicate_account_status(native_auth.as_ref(), &credentials);
        let native_is_local_key = native_auth
            .as_ref()
            .is_some_and(emp_codex::configuration::local_auth::is_local);
        let bundled = config["providers"]
            .as_array()
            .expect("normalized providers")
            .iter()
            .any(|provider| provider["cpa"] == "codex" && provider["enabled"] != false)
            .then(|| state.backend.integration.inventory.bundled_models())
            .flatten();
        Self {
            native,
            accounts,
            duplicates,
            native_is_local_key,
            registry: state.backend.configuration.official_models,
            bundled,
        }
    }

    pub(crate) fn merged(
        &self,
        config: &Value,
        origins: Option<&mut BTreeMap<String, CatalogOrigin>>,
    ) -> Value {
        let mut catalog = emp_codex::merged_catalog::build_catalog_with_origins(
            config,
            &self.native,
            &self.accounts,
            &self.duplicates,
            self.registry,
            self.bundled.as_deref(),
            origins,
        );
        if self.native_is_local_key {
            emp_codex::merged_catalog::hide_native_models(&mut catalog, &self.native);
        }
        catalog
    }

    pub(super) fn public_configuration(&self, state: &ServerState, config: &Value) -> Value {
        let mut public = emp_state::public_configuration_with_file_status(
            config,
            &self.duplicates,
            regular_file,
        );
        crate::modules::module_policy(state).public_configuration_permissions(config, &mut public);
        public["claude_quota"] = state
            .backend
            .claude_quota
            .snapshot(crate::util::system_now());
        public["emp_version"] = json!(crate::VERSION);
        public["memory_routing_status"] = state.backend.memory_status.snapshot();
        public["codex_context_settings"] = state
            .backend
            .integration
            .preferences
            .snapshot(
                state
                    .backend
                    .integration
                    .inventory
                    .selected_trusted_version()
                    .as_deref(),
            )
            .unwrap_or_else(|_| json!({"unavailable":true}));
        public["native_account"] =
            crate::services::accounts::native_account_snapshot(state, config);
        public
    }

    pub(crate) fn render_views(&self, config: &Value, public: &mut Value) {
        let views = emp_codex::management_views::model_views(
            config,
            &self.native,
            &self.accounts,
            &self.duplicates,
            self.native_is_local_key,
            self.registry,
            self.bundled.as_deref(),
        );
        public
            .as_object_mut()
            .expect("public config")
            .extend(views.as_object().expect("model views").clone());
    }
}
