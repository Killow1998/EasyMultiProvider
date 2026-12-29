use crate::app::ServerState;
use crate::services::configuration::ChangeError;
use crate::services::observation::operation::{OperationObservation, observe};
use emp_router::discovery::discover_models;
use emp_state::discovery_merge::SelectedModels;
use serde_json::{Value, json};

pub(crate) enum DiscoveryError {
    Invalid(String),
    Unavailable,
    CatalogConflict,
    Upstream(emp_router::RouterError),
    LocalCli(&'static str),
}

impl From<ChangeError> for DiscoveryError {
    fn from(error: ChangeError) -> Self {
        match error {
            ChangeError::Invalid(message) => Self::Invalid(message),
            ChangeError::Conflict(_) => Self::CatalogConflict,
            ChangeError::Unavailable => Self::Unavailable,
        }
    }
}

pub(crate) fn metadata(
    request_id: Option<&str>,
    state: &ServerState,
    body: &Value,
) -> Result<Value, DiscoveryError> {
    observe(
        &state.backend.diagnostics,
        request_id,
        "model_metadata",
        |receipt| {
            let mut metadata = metadata_inner(state, body, receipt)?;
            if let Some(Value::Object(sources)) = metadata.get_mut("capability_sources") {
                let checked_at = emp_state::observed_at_now();
                for evidence in sources.values_mut() {
                    evidence["observed_at"] = json!(checked_at);
                }
            }
            Ok(metadata)
        },
    )
}

fn metadata_inner(
    state: &ServerState,
    body: &Value,
    receipt: &mut OperationObservation,
) -> Result<Value, DiscoveryError> {
    let (Some(provider_id), Some(model)) = (body["provider"].as_str(), body["model"].as_str())
    else {
        return Err(DiscoveryError::Invalid(
            "provider and model are required".into(),
        ));
    };
    let provider = configured_provider(state, provider_id)?;
    let model = model
        .strip_prefix(&format!("{provider_id}/"))
        .unwrap_or(model);
    if model.trim().is_empty() {
        return Err(DiscoveryError::Invalid(
            "provider and model are required".into(),
        ));
    }
    receipt.step("fetch_metadata", || {
        let fields = provider.as_object().expect("normalized provider");
        let transport = &state.backend.transport;
        let include_evidence = body["include_evidence"] == true;
        if !include_evidence
            || provider["base_url"]
                .as_str()
                .and_then(|base| url::Url::parse(base).ok())
                .is_some_and(|base| base.host_str() == Some("generativelanguage.googleapis.com"))
        {
            let mut metadata = transport
                .runtime
                .block_on(emp_router::discovery::model_metadata(
                    &transport.client,
                    fields,
                    model,
                ))
                .map_err(DiscoveryError::Upstream)?;
            if include_evidence {
                metadata["capability_sources"]["context_window"] =
                    json!({"source":"advertised","input_only":true});
                metadata["capability_sources"]["max_input_tokens"] = json!({"source":"advertised"});
                metadata["capability_sources"]["output_limit"] = json!({"source":"advertised"});
            }
            return Ok(metadata);
        }
        let models = if provider.get("vertex").is_some() {
            super::provider_models::load(state, &provider)
                .ok_or_else(|| {
                    DiscoveryError::Invalid(
                        "Update the model list before checking model capabilities".into(),
                    )
                })?
                .models
        } else {
            discover_provider_models(state, &provider)?
        };
        let Some(mut metadata) = models.into_iter().find(|row| row["upstream_id"] == model) else {
            return Ok(json!({"model": model}));
        };
        metadata["model"] = json!(model);
        metadata["input_token_limit"] = metadata["max_input_tokens"].clone();
        metadata["output_token_limit"] = metadata["output_limit"].clone();
        Ok(metadata)
    })
}

pub(crate) struct ProviderDiscovery {
    provider_id: String,
    cached: bool,
    cache_refresh: bool,
    refresh_configured: bool,
    selected: Option<Result<SelectedModels, emp_state::ConfigError>>,
}

impl ProviderDiscovery {
    pub(crate) fn parse(body: &Value) -> Result<Self, DiscoveryError> {
        let provider_id = body["provider"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| DiscoveryError::Invalid("provider is required".into()))?;
        Ok(Self {
            provider_id: provider_id.to_owned(),
            cached: body["cached"] == true,
            cache_refresh: body["cache_refresh"] == true,
            refresh_configured: body["refresh_configured"] == true,
            selected: body
                .get("selected")
                .filter(|value| !value.is_null())
                .map(SelectedModels::parse),
        })
    }
}

pub(crate) fn discover(
    request_id: Option<&str>,
    state: &ServerState,
    operation: Result<ProviderDiscovery, DiscoveryError>,
) -> Result<Value, DiscoveryError> {
    observe(
        &state.backend.diagnostics,
        request_id,
        "model_discovery",
        |receipt| {
            receipt.check("runtime_catalog_matches_target", None);
            discover_inner(state, operation?, receipt)
        },
    )
}

fn discover_inner(
    state: &ServerState,
    operation: ProviderDiscovery,
    receipt: &mut OperationObservation,
) -> Result<Value, DiscoveryError> {
    let ProviderDiscovery {
        provider_id,
        cached,
        cache_refresh,
        refresh_configured,
        selected,
    } = operation;
    let provider_id = provider_id.as_str();
    let provider = configured_provider(state, provider_id)?;
    let has_vertex_project = provider["vertex"]["project"]
        .as_str()
        .is_some_and(|project| !project.is_empty());
    let _guard = state
        .backend
        .configuration
        .discovery_lock
        .lock()
        .map_err(|_| DiscoveryError::Unavailable)?;
    let saved = if cached {
        receipt.step("read_saved_models", || {
            super::provider_models::load(state, &provider).ok_or_else(|| {
                DiscoveryError::Invalid("Update the model list before saving a selection".into())
            })
        })?
    } else if provider["auth_mode"] == "vertex_api_key"
        && !has_vertex_project
        && let Some(saved) = super::provider_models::load(state, &provider)
            .filter(super::provider_models::SavedModels::fresh_vertex_verification)
    {
        receipt.check("reuse_verified_models", Some(true));
        saved
    } else {
        if cache_refresh && provider["auth_mode"] == "vertex_api_key" && has_vertex_project {
            let refreshed = crate::services::usage::refresh_prices(state, true);
            receipt.check("refresh_litellm_catalog", Some(refreshed));
        }
        let models = receipt.step("discover_models", || {
            discover_provider_models(state, &provider)
        })?;
        let config = state
            .backend
            .configuration
            .read()
            .map_err(|_| DiscoveryError::Unavailable)?;
        if !super::provider_models::unchanged(state, &config, &provider) {
            return Err(DiscoveryError::Invalid(
                "Service changed; update the model list".into(),
            ));
        }
        receipt
            .step("save_model_list", || {
                super::provider_models::save(state, &provider, models)
            })
            .map_err(|_| DiscoveryError::Unavailable)?
    };
    if selected.is_none() && !refresh_configured {
        return Ok(
            json!({"provider":provider_id,"protocol":provider["protocol"],"available":saved.models.len(),"models":saved.models,"updated_at":saved.updated_at,"added":0}),
        );
    }
    match receipt.step("commit_selection", || {
        super::selection::select_models(state, provider_id, &saved.models, selected, &provider)
    }) {
        Ok(selected) => {
            receipt.check("configuration_and_catalog_committed", Some(true));
            Ok(json!({
                "provider":provider_id,"protocol":provider["protocol"],"available":selected.available,
                "added":selected.added,"hidden":selected.hidden,"catalog_path":selected.catalog_path,
                "model_count":selected.model_count,
            }))
        }
        Err(error) => Err(error),
    }
}

fn discover_provider_models(
    state: &ServerState,
    provider: &Value,
) -> Result<Vec<Value>, DiscoveryError> {
    let fields = provider.as_object().expect("normalized provider");
    let prices = &state.backend.usage.ledger.prices;
    let registry = (state.backend.configuration.official_models)();
    let models = if provider["execution_backend"] == "claude_cli"
        && provider["auth_mode"] == "claude_login"
    {
        crate::services::claude_cli::model_query::discover(state)
            .map_err(DiscoveryError::LocalCli)?
    } else {
        let vertex_models = if provider.get("vertex").is_some() {
            prices.vertex_models()
        } else {
            Vec::new()
        };
        let transport = &state.backend.transport;
        let codex_client_version = (provider["cpa"] == "codex")
            .then(|| {
                state
                    .backend
                    .integration
                    .inventory
                    .observe_selected_version()
            })
            .flatten();
        transport
            .runtime
            .block_on(discover_models(
                &transport.client,
                fields,
                &vertex_models,
                &registry,
                codex_client_version.as_deref(),
            ))
            .map_err(DiscoveryError::Upstream)?
    };
    let mut models = registry.enrich_catalog_models(fields, models);
    prices.enrich_models(
        fields,
        registry.identify_provider(fields).as_deref(),
        &mut models,
    );
    Ok(models)
}

fn configured_provider(state: &ServerState, provider_id: &str) -> Result<Value, DiscoveryError> {
    let config = state
        .backend
        .configuration
        .read()
        .map_err(|_| DiscoveryError::Unavailable)?;
    super::provider_models::provider(state, &config, provider_id).ok_or_else(|| {
        DiscoveryError::Invalid(format!("provider is missing or disabled: {provider_id}"))
    })
}

pub(crate) fn saved_models(
    state: &ServerState,
    provider_id: &str,
) -> Result<Value, DiscoveryError> {
    let provider = configured_provider(state, provider_id)?;
    let mut saved = super::provider_models::load(state, &provider);
    if provider["cpa"] == "codex"
        && let Some(list) = &mut saved
    {
        for model in &mut list.models {
            if let Some(Value::Object(sources)) = model.get_mut("capability_sources") {
                for evidence in sources.values_mut() {
                    evidence["observed_at"] = json!(list.updated_at);
                }
            }
        }
    }
    Ok(match saved {
        Some(saved) => json!({"models":saved.models,"updated_at":saved.updated_at,"cached":true}),
        None => json!({"models":[],"updated_at":null,"cached":false}),
    })
}
