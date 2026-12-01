//! Provider discovery and selection own credentials, serialization and commits.
use crate::app::ServerState;
use crate::services::configuration::ChangeError;
use crate::services::observation::operation::{OperationObservation, observe};
use emp_router::discovery::discover_models;
use serde_json::{Value, json};

pub(crate) enum DiscoveryError {
    Invalid(String),
    Unavailable,
    Upstream(emp_router::RouterError),
    LocalCli(&'static str),
}

impl From<ChangeError> for DiscoveryError {
    fn from(error: ChangeError) -> Self {
        match error {
            ChangeError::Invalid(message) => Self::Invalid(message),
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
            if let Some(sources) = metadata
                .get_mut("capability_sources")
                .and_then(Value::as_object_mut)
            {
                let checked_at = emp_state::config::observed_at_now();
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
    let Some(provider_id) = body.get("provider").and_then(Value::as_str) else {
        return Err(DiscoveryError::Invalid(
            "provider and model are required".into(),
        ));
    };
    let Some(mut model) = body.get("model").and_then(Value::as_str).map(str::to_owned) else {
        return Err(DiscoveryError::Invalid(
            "provider and model are required".into(),
        ));
    };
    let provider = configured_provider(state, provider_id)?;
    if let Some(upstream) = model.strip_prefix(&format!("{provider_id}/")) {
        model = upstream.to_owned();
    }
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
                    &model,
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

pub(crate) fn discover(
    request_id: Option<&str>,
    state: &ServerState,
    body: &Value,
) -> Result<Value, DiscoveryError> {
    observe(
        &state.backend.diagnostics,
        request_id,
        "model_discovery",
        |receipt| {
            receipt.check("runtime_catalog_matches_target", None);
            discover_inner(state, body, receipt)
        },
    )
}

fn discover_inner(
    state: &ServerState,
    body: &Value,
    receipt: &mut OperationObservation,
) -> Result<Value, DiscoveryError> {
    let Some(provider_id) = body
        .get("provider")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return Err(DiscoveryError::Invalid("provider is required".into()));
    };
    let provider = configured_provider(state, provider_id)?;
    let _guard = state
        .backend
        .configuration
        .discovery_lock
        .lock()
        .map_err(|_| DiscoveryError::Unavailable)?;
    let saved = if body["cached"] == true {
        receipt.step("read_saved_models", || {
            super::provider_models::load(state, &provider).ok_or_else(|| {
                DiscoveryError::Invalid("Update the model list before saving a selection".into())
            })
        })?
    } else if provider["auth_mode"] == "vertex_api_key"
        && provider["vertex"]["project"] == ""
        && let Some(saved) = super::provider_models::load(state, &provider)
            .filter(super::provider_models::SavedModels::fresh_vertex_verification)
    {
        receipt.check("reuse_verified_models", Some(true));
        saved
    } else {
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
    let selected = body.get("selected").filter(|value| !value.is_null());
    if selected.is_none() && body["refresh_configured"] != true {
        return Ok(
            json!({"provider":provider_id,"protocol":provider["protocol"],"available":saved.models.len(),"models":saved.models,"updated_at":saved.updated_at,"added":0}),
        );
    }
    match receipt.step("commit_selection", || {
        crate::services::catalog::select_models(
            state,
            provider_id,
            &saved.models,
            selected,
            &provider,
        )
    }) {
        Ok(selected) => {
            receipt.check("configuration_and_catalog_committed", Some(true));
            Ok(json!({
                "provider":provider_id,"protocol":provider["protocol"],"available":selected.available,
                "added":selected.added,"hidden":selected.hidden,"catalog_path":selected.catalog_path,
                "model_count":selected.model_count,
            }))
        }
        Err(error) => Err(error.into()),
    }
}

fn discover_provider_models(
    state: &ServerState,
    provider: &Value,
) -> Result<Vec<Value>, DiscoveryError> {
    let fields = provider.as_object().expect("normalized provider");
    let prices = &state.backend.usage.ledger.prices;
    let mut models = if provider["execution_backend"] == "claude_cli"
        && provider["auth_mode"] == "claude_login"
    {
        let models = crate::services::claude_cli::model_query::discover(state)
            .map_err(DiscoveryError::LocalCli)?;
        emp_state::official_registry::enrich_discovered_models(fields, models)
    } else {
        let vertex_models = if provider.get("vertex").is_some() {
            prices.vertex_models()
        } else {
            Vec::new()
        };
        let transport = &state.backend.transport;
        transport
            .runtime
            .block_on(discover_models(&transport.client, fields, &vertex_models))
            .map_err(DiscoveryError::Upstream)?
    };
    prices.enrich_models(fields, &mut models);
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
    let saved = super::provider_models::load(state, &provider);
    Ok(match saved {
        Some(saved) => json!({"models":saved.models,"updated_at":saved.updated_at,"cached":true}),
        None => json!({"models":[],"updated_at":null,"cached":false}),
    })
}
