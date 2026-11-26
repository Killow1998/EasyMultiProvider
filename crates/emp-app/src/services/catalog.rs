use crate::app::ServerState;
use crate::services::accounts::subscription_auth_headers;
use emp_codex::merged_catalog::CatalogOrigin;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

mod accounts;
mod discovery;
mod provider_models;
mod selection;
mod sources;
mod validation;
#[cfg(all(test, unix))]
pub(crate) use accounts::tests::{
    assert_subscription_refresh_receipt, forget_pending_catalog_publication,
};
pub(crate) use accounts::{
    CatalogRefreshError, CatalogState, account_source_changed, refresh_catalog,
    refresh_subscription, request_refresh, retry_catalog_publication, run_refresh_worker,
    stop_refresh_worker,
};
pub(crate) use discovery::{
    DiscoveryError, ProviderDiscovery, discover, metadata as model_metadata,
    saved_models as saved_provider_models,
};
use sources::CatalogSources;
pub(super) use validation::validate_update;

pub(crate) fn generated_catalog_path(state: &ServerState) -> PathBuf {
    let home = state
        .backend
        .codex
        .auth_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    emp_state::generated_catalog_path(Some(home))
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn response_catalog_etag(state: &ServerState) -> Option<String> {
    let config = state.backend.configuration.read().ok()?.clone();
    let shared_catalog = emp_state::config::client_catalog(&config, server_catalog(state, &config));
    emp_state::catalog_etag(&shared_catalog).ok()
}

pub(crate) fn client_catalog(state: &ServerState, config: &Value) -> Value {
    let catalog = emp_state::config::client_catalog(config, server_catalog(state, config));
    emp_codex::merged_catalog::for_client_version(
        catalog,
        state
            .backend
            .integration
            .inventory
            .selected_trusted_version()
            .as_deref(),
    )
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn server_catalog(state: &ServerState, config: &Value) -> Value {
    crate::modules::legacy_policy(state).project_catalog(config, |origins| {
        unprojected_catalog(state, config, origins)
    })
}

fn unprojected_catalog(
    state: &ServerState,
    config: &Value,
    origins: Option<&mut BTreeMap<String, CatalogOrigin>>,
) -> Value {
    let mut catalog = source_catalog_with_origins(state, config, origins);
    crate::modules::legacy_policy(state).augment_catalog(config, &mut catalog);
    catalog
}

pub(crate) fn source_catalog(state: &ServerState, config: &Value) -> Value {
    source_catalog_with_origins(state, config, None)
}

fn source_catalog_with_origins(
    state: &ServerState,
    config: &Value,
    origins: Option<&mut BTreeMap<String, CatalogOrigin>>,
) -> Value {
    let mut visible = crate::modules::legacy_policy(state).visible_sources(config);
    CatalogSources::load(state, &mut visible).merged(&visible, origins)
}

pub(crate) fn public_configuration(state: &ServerState, config: &Value) -> Value {
    let mut effective = config.clone();
    let sources = CatalogSources::load(state, &mut effective);
    let mut public = sources.public_configuration(state, &effective);
    let policy = crate::modules::legacy_policy(state);
    policy.augment_public(config, &mut public, |origins| {
        let mut catalog = sources.merged(&policy.visible_sources(&effective), Some(origins));
        policy.augment_catalog(config, &mut catalog);
        catalog
    });
    public
}

pub(crate) fn subscription_options(
    state: &ServerState,
    config: &Value,
    id: &str,
) -> Result<Vec<Value>, &'static str> {
    let projection = crate::modules::legacy_policy(state).account_projection(config);
    let config = projection
        .as_ref()
        .map_or(config, |projection| &projection.effective);
    let catalog = if id == "@native" {
        Some(emp_codex::load_native_catalog(config))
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
        emp_codex::cached_subscription_catalog(
            config.as_object().expect("config"),
            auth_path,
            || accounts::catalog_headers(state, config, account),
        )
    };
    Ok(catalog.as_ref().map_or_else(Vec::new, |catalog| {
        emp_codex::management_views::subscription_model_options(catalog, false)
    }))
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
) -> Result<(PathBuf, usize), ()> {
    crate::services::observation::operation::observe(
        &state.backend.diagnostics,
        request_id,
        "catalog_refresh",
        |receipt| {
            let result = receipt.step("publish_catalog", || refresh_catalog(state))?;
            receipt.check("catalog_published", Some(true));
            request_refresh(state, false);
            receipt.fact("subscription_refresh", "scheduled");
            receipt.check("runtime_catalog_matches_target", None);
            Ok(result)
        },
    )
}
