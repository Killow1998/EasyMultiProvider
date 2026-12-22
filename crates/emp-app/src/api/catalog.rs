use crate::app::ServerState;
use crate::http::request::Request;
use crate::http::request::percent_decode;
use crate::http::request::query_values;
use crate::http::response::json_error_body;
use crate::server::http::error::{EntryError, JsonReply};
use crate::services::catalog::{self, CatalogRefreshError, DiscoveryError, effective_catalog};
use emp_codex::native_catalog_needs_preservation;
use serde_json::Value;
use serde_json::json;
pub(crate) fn discovery_reply(
    result: Result<Value, DiscoveryError>,
    upstream_error: impl FnOnce(emp_router::RouterError) -> JsonReply,
) -> JsonReply {
    match result {
        Ok(value) => JsonReply::ok_json(&value),
        Err(DiscoveryError::Invalid(message)) => JsonReply::error(400, &message, None),
        Err(DiscoveryError::CatalogConflict) => JsonReply::error(
            409,
            "Model catalog changed during selection; retry the selection",
            None,
        ),
        Err(DiscoveryError::Unavailable) => EntryError::internal().reply(),
        Err(DiscoveryError::LocalCli(code)) => {
            let (status, code, message) = crate::services::claude_cli::failure_details(code);
            JsonReply::error(status, message, Some(code))
        }
        Err(DiscoveryError::Upstream(error)) => upstream_error(error),
    }
}

pub(crate) fn metadata_request(
    request_id: Option<&str>,
    state: &ServerState,
    body: &Value,
) -> JsonReply {
    discovery_reply(catalog::model_metadata(request_id, state, body), |error| {
        if error.status() == 500 && error.to_string() == "internal server error" {
            EntryError::internal().reply()
        } else {
            metadata_error_response(error)
        }
    })
}

const NATIVE_SAVE_FAILED: EntryError = EntryError::Json(
    500,
    "EMP could not save the native model catalog. Check the easy-multi-provider directory in Codex home and its write permissions, then refresh the model list.",
    Some("native_catalog_save_failed"),
);

pub(crate) fn refresh_error(error: CatalogRefreshError) -> JsonReply {
    match error {
        CatalogRefreshError::Upstream(error) => super::failure_response::router_error_reply(error),
        CatalogRefreshError::Invalid(message) => JsonReply::error(400, message, None),
        CatalogRefreshError::NativeSave => NATIVE_SAVE_FAILED.reply(),
        CatalogRefreshError::Internal => EntryError::internal().reply(),
    }
}

pub(crate) fn models_request(
    request: Request<'_>,
    state: &ServerState,
) -> Result<JsonReply, EntryError> {
    if request.raw_path() == "/v1/models" {
        crate::services::catalog::request_refresh(state, false);
    }
    let rich = request.raw_path() == "/v1/models"
        && query_values(request.target, "client_version")
            .iter()
            .any(|version| !version.is_empty());
    if rich {
        let permit = state.lifecycle.updates().enter();
        let config = state
            .backend
            .configuration
            .published()
            .map_err(|_| EntryError::internal())?;
        if permit.is_some() {
            catalog::preserve_native(state, &config).map_err(|_| NATIVE_SAVE_FAILED)?;
        } else if native_catalog_needs_preservation(&config) {
            return Err(EntryError::Updating);
        }
    }
    let snapshot = effective_catalog(state).map_err(|_| EntryError::internal())?;
    let config = &snapshot.config;
    let catalog = &snapshot.catalog;
    if let Some(raw_id) = request.raw_path().strip_prefix("/v1/models/") {
        let id = percent_decode(raw_id, false);
        if snapshot.routes.unpublished_backend(&id) {
            let (status, code, message) = crate::modules::backend::UNAVAILABLE;
            return Ok(JsonReply::error(status, message, Some(code)));
        }
        let ordinary = emp_state::config::resolve_client_model(config, &id);
        let canonical = ordinary.as_deref().or_else(|| snapshot.routes.resolve(&id));
        if let Some(canonical) = canonical
            && catalog["models"].as_array().is_some_and(|models| {
                models
                    .iter()
                    .any(|model| model.get("slug").and_then(Value::as_str) == Some(canonical))
            })
        {
            return Ok(JsonReply::ok_json(
                &json!({"id":id,"object":"model","created":0}),
            ));
        }
        return Ok(JsonReply::new(
            404,
            json_error_body(&format!("unknown model: {id}"), None),
        ));
    }
    if rich {
        let catalog = catalog::codex_catalog(config, catalog.clone());
        let etag = emp_state::catalog_etag(&catalog).map_err(|_| EntryError::internal())?;
        return Ok(JsonReply::ok_json(&catalog).with_header("ETag", etag));
    }
    let catalog = emp_codex::merged_catalog::client_catalog(config, catalog.clone());
    let models = catalog["models"]
        .as_array()
        .expect("catalog models")
        .iter()
        .filter(|model| {
            model
                .get("visibility")
                .and_then(Value::as_str)
                .unwrap_or("list")
                == "list"
        })
        .filter_map(|model| model["slug"].as_str())
        .map(|id| json!({"id":id,"object":"model","created":0,"owned_by":"easy-multi-provider"}))
        .collect::<Vec<_>>();
    Ok(JsonReply::ok_json(&json!({"object":"list","data":models})))
}

pub(crate) fn read_configuration(state: &ServerState) -> JsonReply {
    let Ok(snapshot) = state.backend.configuration.versioned() else {
        return EntryError::internal().reply();
    };
    configuration_reply(state, snapshot)
}

pub(super) fn configuration_reply(
    state: &ServerState,
    snapshot: emp_state::ConfigurationSnapshot,
) -> JsonReply {
    let config = &snapshot.config;
    let mut public = crate::services::catalog::public_configuration(state, config);
    public["provider_balances"] = crate::services::provider_balance::snapshot(state, config);
    public["provider_quotas"] = crate::services::cpa_quota::snapshot(state, config);
    public["app_icon"] = state.backend.app_icon.snapshot().metadata();
    JsonReply::ok_json(&snapshot.stamp(public))
}

pub(crate) fn provider_models_request(id: Option<&str>, state: &ServerState) -> JsonReply {
    let result = match id {
        Some(id) => catalog::saved_provider_models(state, &percent_decode(id, false)),
        None if state.backend.configuration.read().is_err() => Err(DiscoveryError::Unavailable),
        None => Err(DiscoveryError::Invalid(
            "Subscription account is unavailable".into(),
        )),
    };
    discovery_reply(result, |_| EntryError::internal().reply())
}

fn metadata_error_response(error: emp_router::RouterError) -> JsonReply {
    let error_class = error.error_class().as_str();
    let code = if error.error_class() == emp_transport::FailureClass::RateLimit {
        "rate_limit_exceeded"
    } else {
        error.failure_reason().unwrap_or(error_class)
    };
    let mut detail = json!({
        "code":code,
        "type":error_class,
        "message":error.to_string(),
    });
    if let Some(reason) = error.failure_reason() {
        detail["failure_reason"] = Value::String(reason.to_owned());
    }
    if let Some(delay) = error.retry_after_seconds() {
        detail["retry_after_seconds"] = Value::from(delay);
    }
    let body = serde_json::to_vec(&json!({"error":detail})).expect("JSON error response");
    let reply = JsonReply::new(error.status(), body);
    match error.retry_after_seconds() {
        Some(delay) => reply.with_header("Retry-After", delay.to_string()),
        None => reply,
    }
}
