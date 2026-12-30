use crate::{
    app::ServerState,
    services::{
        accounts, catalog,
        configuration::{ChangeError, settings},
    },
};
use emp_state::{
    ConfigurationSnapshot,
    config::{
        client_route_aliases, is_team_service_id, normalize_provider_base_url,
        normalize_provider_id,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path};

pub(crate) const SERVICE_NOT_FOUND: &str = "external_service_not_found";
pub(crate) const SERVICE_NOT_EDITABLE: &str = "external_service_not_editable";
pub(crate) const SERVICE_EXISTS: &str = "external_service_exists";
pub(crate) const REPLACEMENT_KEY_REQUIRED: &str = "replacement_key_required";
pub(crate) const INVALID_MODEL_ID: &str = "external_model_id_invalid";

pub(crate) fn list_services(state: &ServerState) -> Result<Value, ()> {
    let snapshot = state.backend.configuration.versioned()?;
    let config = &snapshot.config;
    let mut services: Vec<_> = rows(config, "providers").iter().map(service).collect();
    let mut account_config = (**config).clone();
    services.extend(accounts::project_public_accounts(state, &mut account_config).iter().map(|account| {
        let status = if account["team_available"] == false || account["duplicate"] == true {
            "unavailable"
        } else if account["enabled"] == false {
            "disabled"
        } else if account["credential_set"] != true || account["credential_status"] == "invalid" {
            "sign_in_required"
        } else {
            "configured"
        };
        json!({"id":account["id"], "kind":"subscription", "status":status, "editable":false})
    }));
    let native_status = match native_auth_mode(state) {
        "subscription" | "api_key" => "configured",
        "local_key" => "managed_in_emp",
        _ => "sign_in_required",
    };
    services
        .push(json!({"id":"@native", "kind":"native", "status":native_status, "editable":false}));
    Ok(snapshot.stamp(json!({"services":services})))
}

pub(crate) fn list_models(state: &ServerState) -> Result<Value, ()> {
    let routes = catalog::effective_catalog(state)?;
    let config = &routes.config;
    let native = emp_codex::load_native_catalog(config);
    let native_auth = native_auth_mode(state);
    let available: BTreeSet<_> = rows(&routes.catalog, "models")
        .iter()
        .filter(|model| emp_codex::management_views::api_visible(model))
        .filter_map(|model| model["slug"].as_str())
        .collect();
    let external = rows(config, "models");
    let mut models = external
        .iter()
        .map(|model| {
            let provider = rows(config, "providers")
                .iter()
                .find(|provider| provider["id"] == model["provider"]);
            let configured = provider.is_some_and(|provider| {
                provider["enabled"] != false
                    && match provider["auth_mode"].as_str() {
                        Some("forward") => native_auth == "subscription",
                        Some("claude_login" | "vertex_adc") => true,
                        _ => has_credentials(provider),
                    }
            });
            json!({"id":model["id"], "service_id":model["provider"], "kind":"external",
            "upstream_id":model["upstream_id"], "display_name":model["display_name"],
            "enabled":model["enabled"], "visibility":model["visibility"],
            "available":configured && available.contains(model["id"].as_str().unwrap_or_default())})
        })
        .collect::<Vec<_>>();
    models.extend(
        available
            .into_iter()
            .filter(|id| !external.iter().any(|model| model["id"] == *id))
            .map(|id| {
                let (kind, service_id) = model_source(config, &native, id);
                let available =
                    kind != "native" || matches!(native_auth, "subscription" | "api_key");
                json!({"id":id, "kind":kind, "service_id":service_id, "available":available})
            }),
    );
    Ok(json!({"models":models}))
}

fn native_auth_mode(state: &ServerState) -> &'static str {
    emp_codex::configuration::local_auth::mode(&state.backend.codex.auth_path)
}

fn model_source<'a>(
    config: &'a Value,
    native: &Value,
    id: &str,
) -> (&'static str, Option<&'a str>) {
    if rows(config, "model_groups")
        .iter()
        .any(|model| model["id"] == id)
    {
        return ("aggregate", None);
    }
    if let Some((prefix, _)) = id.split_once('/')
        && let Some(account) = rows(config, "accounts")
            .iter()
            .find(|account| account["prefix"] == prefix)
    {
        return ("subscription", account["id"].as_str());
    }
    if rows(native, "models")
        .iter()
        .any(|model| model["slug"] == id)
    {
        return ("native", Some("@native"));
    }
    ("other", None)
}

fn editable(provider: &Value) -> bool {
    provider["execution_backend"].as_str().unwrap_or("http") == "http"
        && matches!(
            provider["auth_mode"].as_str(),
            Some("api_key" | "anthropic_api_key")
        )
        && provider.get("decision_api").is_none()
        && provider.get("cpa").is_none()
        && provider["id"]
            .as_str()
            .is_some_and(|id| !is_team_service_id(id))
}

fn has_credentials(provider: &Value) -> bool {
    provider["api_key"]
        .as_str()
        .is_some_and(|key| !key.is_empty())
        || provider["api_key_file"]
            .as_str()
            .filter(|path| !path.is_empty())
            .is_some_and(|path| accounts::regular_file(Path::new(path)))
}

fn service(provider: &Value) -> Value {
    let status = if provider["enabled"] == false {
        "disabled"
    } else if matches!(
        provider["auth_mode"].as_str(),
        Some("claude_login" | "forward" | "vertex_adc")
    ) {
        "managed_in_emp"
    } else if has_credentials(provider) {
        "configured"
    } else {
        "key_required"
    };
    json!({"id":provider["id"], "name":provider["name"], "kind":"external_api",
        "enabled":provider["enabled"], "status":status, "editable":editable(provider), "protocol":provider["protocol"], "auth_mode":provider["auth_mode"]})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServiceChange {
    instance: String,
    revision: u64,
    id: Option<String>,
    name: Option<String>,
    base_url: Option<String>,
    protocol: Option<String>,
    auth_mode: Option<String>,
    api_key: Option<String>,
    enabled: Option<bool>,
    models: Option<Vec<ModelChange>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelChange {
    id: String,
    upstream_id: Option<String>,
    display_name: Option<String>,
    enabled: Option<bool>,
    visibility: Option<String>,
}

impl ServiceChange {
    pub(crate) fn apply(
        self,
        state: &ServerState,
        request_id: Option<&str>,
        existing: Option<&str>,
    ) -> Result<Value, ChangeError> {
        let id = match (existing, &self.id) {
            (Some(id), None) => id,
            (None, Some(id)) => id,
            _ => return Err(ChangeError::Invalid("invalid external service id".into())),
        };
        let id = normalize_provider_id(Some(&json!(id)))
            .map_err(|error| ChangeError::Invalid(error.to_string()))?;
        if is_team_service_id(&id) {
            return Err(ChangeError::Invalid(SERVICE_NOT_EDITABLE.into()));
        }
        let saved = settings::update(request_id, state, true, |current| {
            self.edit(current, &id, existing.is_none())
        })?;
        let provider = rows(&saved.config, "providers")
            .iter()
            .find(|provider| provider["id"] == id)
            .ok_or(ChangeError::Unavailable)?;
        Ok(saved.stamp(json!({"service":service(provider)})))
    }

    fn edit(
        self,
        current: &ConfigurationSnapshot,
        id: &str,
        create: bool,
    ) -> Result<Value, ChangeError> {
        if current
            .web_update(json!({"instance":self.instance, "revision":self.revision}))
            .is_none()
        {
            return Err(ChangeError::Conflict(settings::REVISION_CONFLICT.into()));
        }
        let mut updated = (*current.config).clone();
        let providers = updated["providers"]
            .as_array_mut()
            .expect("normalized providers");
        let existing = providers.iter().position(|provider| provider["id"] == id);
        let mut provider = match (create, existing) {
            (true, None) => json!({"id":id, "auth_mode":"api_key"}),
            (true, Some(_)) => return Err(ChangeError::Conflict(SERVICE_EXISTS.into())),
            (false, Some(index)) if editable(&providers[index]) => providers[index].clone(),
            (false, Some(_)) => return Err(ChangeError::Invalid(SERVICE_NOT_EDITABLE.into())),
            (false, None) => return Err(ChangeError::Invalid(SERVICE_NOT_FOUND.into())),
        };
        let api_key = self.api_key.as_deref().map(str::trim);
        if api_key
            .is_some_and(|key| key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()))
        {
            return Err(ChangeError::Invalid("invalid API key".into()));
        }
        if let Some(base_url) = self.base_url {
            let base_url = normalize_provider_base_url(Some(&json!(base_url)))
                .map_err(|error| ChangeError::Invalid(error.to_string()))?;
            if provider["base_url"] != base_url && api_key.is_none() {
                return Err(ChangeError::Invalid(REPLACEMENT_KEY_REQUIRED.into()));
            }
            provider["base_url"] = json!(base_url);
        }
        if let Some(auth_mode) = self.auth_mode {
            if !matches!(auth_mode.as_str(), "api_key" | "anthropic_api_key") {
                return Err(ChangeError::Invalid(SERVICE_NOT_EDITABLE.into()));
            }
            if provider["auth_mode"] != auth_mode && api_key.is_none() {
                return Err(ChangeError::Invalid(REPLACEMENT_KEY_REQUIRED.into()));
            }
            provider["auth_mode"] = json!(auth_mode);
        }
        if create && api_key.is_none() {
            return Err(ChangeError::Invalid(REPLACEMENT_KEY_REQUIRED.into()));
        }
        for (field, value) in [
            ("name", self.name.map(|name| json!(name.trim()))),
            ("protocol", self.protocol.map(Value::from)),
            ("enabled", self.enabled.map(Value::from)),
            ("api_key", api_key.map(Value::from)),
        ] {
            if let Some(value) = value {
                provider[field] = value;
            }
        }
        if let Some(index) = existing {
            providers[index] = provider;
        } else {
            providers.push(provider);
        }
        if let Some(changes) = self.models {
            let models = updated["models"].as_array_mut().expect("normalized models");
            let replacements = changes
                .into_iter()
                .map(|change| change.model(id, models))
                .collect::<Result<Vec<_>, _>>()?;
            let mut replacements = replacements.into_iter();
            models.retain_mut(|model| {
                if model["provider"] != id {
                    return true;
                }
                match replacements.next() {
                    Some(replacement) => {
                        *model = replacement;
                        true
                    }
                    None => false,
                }
            });
            models.extend(replacements);
        }
        validate_route_ownership(&current.config, &updated)?;
        Ok(updated)
    }
}

impl ModelChange {
    fn model(self, provider: &str, models: &[Value]) -> Result<Value, ChangeError> {
        let id = self.id.trim();
        let mut model = match models.iter().find(|model| model["id"] == id) {
            Some(model) if model["provider"] == provider => model.clone(),
            None if id
                .split_once('/')
                .is_some_and(|(prefix, model)| prefix == provider && !model.is_empty()) =>
            {
                json!({"id":id, "provider":provider})
            }
            _ => return Err(ChangeError::Invalid(INVALID_MODEL_ID.into())),
        };
        for (field, value) in [
            ("upstream_id", self.upstream_id.map(Value::from)),
            ("display_name", self.display_name.map(Value::from)),
            ("enabled", self.enabled.map(Value::from)),
            ("visibility", self.visibility.map(Value::from)),
        ] {
            if let Some(value) = value {
                model[field] = value;
            }
        }
        if model["upstream_id"]
            .as_str()
            .is_none_or(|upstream| upstream.trim().is_empty())
        {
            return Err(ChangeError::Invalid(INVALID_MODEL_ID.into()));
        }
        Ok(model)
    }
}

fn validate_route_ownership(current: &Value, updated: &Value) -> Result<(), ChangeError> {
    let native = emp_codex::load_native_catalog(current);
    let reserved: BTreeSet<_> = rows(&native, "models")
        .iter()
        .filter_map(|model| model["slug"].as_str())
        .collect();
    let old_aliases = client_route_aliases(current);
    for model in rows(updated, "models") {
        let id = model["id"].as_str().expect("model ID");
        let existing = rows(current, "models")
            .iter()
            .any(|model| model["id"] == id);
        if !existing
            && (reserved.contains(id)
                || old_aliases.contains_key(id)
                || rows(current, "model_groups")
                    .iter()
                    .any(|model| model["id"] == id))
        {
            return Err(ChangeError::Invalid(INVALID_MODEL_ID.into()));
        }
    }
    let updated_aliases = client_route_aliases(updated);
    if updated_aliases
        .iter()
        .any(|(alias, id)| reserved.contains(alias.as_str()) && old_aliases.get(alias) != Some(id))
    {
        return Err(ChangeError::Invalid(INVALID_MODEL_ID.into()));
    }
    Ok(())
}

fn rows<'a>(config: &'a Value, name: &str) -> &'a [Value] {
    config[name]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}
