use crate::app::ServerState;
use crate::services::accounts::{native_auth_document, subscription_auth_headers};
use serde_json::Value;
use std::path::PathBuf;

mod accounts;
mod discovery;
mod provider_models;
mod selection;
mod sources;
mod validation;
#[cfg(all(test, unix))]
pub(crate) use accounts::tests::{
    NEWER_CATALOG, assert_subscription_refresh_receipt, forget_pending_catalog_publication,
    land_newer_catalog, publish_pending_for_test,
};
pub(crate) use accounts::{
    BackendRoutes, CatalogOutcome, CatalogRefreshError, CatalogState, account_source_changed,
    effective_catalog, effective_catalog_until, preserve_native, publish_after_commit,
    refresh_backend_routes, refresh_catalog, refresh_subscription, request_publication,
    request_refresh, retry_catalog_publication, run_refresh_worker, stop_refresh_worker,
};
pub(crate) use discovery::{
    DiscoveryError, ProviderDiscovery, discover, metadata as model_metadata,
    saved_models as saved_provider_models,
};
pub(crate) use sources::{CatalogSources, native_quota_plan, subscription_plan};
pub(super) use validation::validate_update;

pub(crate) fn generated_catalog_path(state: &ServerState) -> PathBuf {
    emp_state::generated_catalog_path(Some(&state.backend.codex.home))
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn response_catalog_etag(state: &ServerState) -> Option<String> {
    effective_catalog(state).ok()?.etag()
}

impl BackendRoutes {
    pub(crate) fn etag(&self) -> Option<String> {
        let catalog = codex_catalog(&self.config, self.catalog.clone());
        emp_state::catalog_etag(&catalog).ok()
    }
}

pub(crate) fn client_catalog(state: &ServerState, config: &Value) -> Value {
    codex_catalog(config, server_catalog(state, config))
}

pub(crate) fn codex_catalog(config: &Value, server: Value) -> Value {
    let mut catalog = emp_codex::merged_catalog::client_catalog(config, server);
    for model in catalog["models"].as_array_mut().expect("model catalog") {
        if let Some(slug) = model["slug"]
            .as_str()
            .filter(|slug| !slug.is_empty() && !super::auto_review::is_auto_review_model(slug))
        {
            model["auto_review_model_override"] = slug.to_owned().into();
        }
    }
    catalog
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn server_catalog(state: &ServerState, config: &Value) -> Value {
    server_catalog_with_routes(state, config).0
}

pub(crate) fn server_catalog_with_routes(
    state: &ServerState,
    config: &Value,
) -> (Value, crate::modules::catalog_hook::CatalogDelta) {
    crate::modules::module_policy(state).execution_catalog(
        config,
        state.lifecycle.test_hooks.catalog_now(),
        None,
        None,
    )
}

pub(crate) fn public_configuration(state: &ServerState, config: &Value) -> Value {
    let mut effective = config.clone();
    let mut sources = CatalogSources::load(state, &mut effective, None, None);
    let mut public = sources.public_configuration(state, &effective);
    let policy = crate::modules::module_policy(state);
    policy.augment_public(config, &effective, &mut public, &mut sources);
    public
}

pub(crate) fn subscription_options(
    state: &ServerState,
    config: &Value,
    id: &str,
) -> Result<Vec<Value>, &'static str> {
    let projection = crate::modules::module_policy(state).account_projection(config);
    let config = projection
        .as_ref()
        .map_or(config, |projection| &projection.effective);
    let (catalog, plan) = if id == "@native" {
        let auth = native_auth_document(&state.backend.codex.auth_path);
        (
            Some(emp_codex::load_native_catalog(config)),
            sources::native_plan(state, auth.as_ref()),
        )
    } else {
        let account = config["accounts"]
            .as_array()
            .and_then(|accounts| accounts.iter().find(|account| account["id"] == id))
            .ok_or("Subscription account is unavailable")?;
        let auth_path = account
            .get("_emp_catalog_auth_file")
            .unwrap_or(&account["auth_file"])
            .as_str()
            .filter(|path| !path.is_empty())
            .ok_or("Subscription account is unavailable")?;
        let catalog = emp_codex::cached_subscription_catalog(
            config.as_object().expect("config"),
            auth_path,
            || accounts::catalog_headers(state, config, account),
        );
        (catalog, subscription_plan(&account["quota"]))
    };
    Ok(catalog.map_or_else(Vec::new, |mut catalog| {
        sources::apply_plan(&mut catalog, plan);
        emp_codex::management_views::subscription_model_options(&catalog, false)
    }))
}

pub(super) fn pool_reference(state: &ServerState, config: &Value, slug: &str) -> Option<Value> {
    use emp_codex::merged_catalog::pool;
    if let Some(model) = pool::find(&emp_codex::load_native_catalog(config), slug) {
        return Some(model.clone());
    }
    let account = config["accounts"].as_array()?.iter().find_map(|account| {
        let path = account
            .get("_emp_catalog_auth_file")
            .unwrap_or(&account["auth_file"])
            .as_str()?;
        let cached = emp_codex::cached_subscription_catalog(config.as_object()?, path, || {
            accounts::catalog_headers(state, config, account)
        })?;
        pool::find(&cached, slug).cloned()
    });
    account.or_else(|| {
        let bundled = state.backend.integration.inventory.bundled_models()?;
        pool::find(&bundled, slug).cloned()
    })
}

pub(crate) fn subscription_model(
    state: &ServerState,
    config: &serde_json::Map<String, Value>,
    slug: &str,
    account: Option<&serde_json::Map<String, Value>>,
) -> Option<serde_json::Map<String, Value>> {
    let catalog_auth_path =
        account.and_then(|account| account.get("_emp_catalog_auth_file")?.as_str());
    emp_codex::subscription_route_model(config, slug, account, catalog_auth_path, |account| {
        subscription_auth_headers(account, &state.backend.configuration.vault)
    })
}

/// Publish locally, then schedule subscription refresh without claiming completion or client load.
pub(crate) fn refresh_for_management(
    request_id: Option<&str>,
    state: &ServerState,
) -> Result<(PathBuf, usize), CatalogRefreshError> {
    crate::services::observation::operation::observe(
        &state.backend.diagnostics,
        request_id,
        "catalog_refresh",
        |receipt| {
            if state.catalog.native_save_failed() {
                let config = state
                    .backend
                    .configuration
                    .published()
                    .map_err(|_| CatalogRefreshError::Internal)?;
                receipt
                    .step("preserve_native", || preserve_native(state, &config))
                    .map_err(|_| CatalogRefreshError::NativeSave)?;
            }
            let result = receipt
                .step("publish_catalog", || refresh_catalog(state))
                .map_err(|_| CatalogRefreshError::Internal)?;
            receipt.check("catalog_published", Some(true));
            request_refresh(state, false);
            receipt.fact("subscription_refresh", "scheduled");
            receipt.check("runtime_catalog_matches_target", None);
            Ok(result)
        },
    )
}
