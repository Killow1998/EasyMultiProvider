use super::{
    account_public_snapshot, native_auth_document, notify_quota_update, quota_refresh_lock,
};
use crate::app::ServerState;
use crate::services::configuration::{CommittedChange, after_commit};
use emp_state::{
    FileTransaction, VaultStore, config::normalize_configuration_with_registry, normalize_account,
    validate_auth_json,
};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};

struct ResolvedImport {
    metadata: serde_json::Map<String, Value>,
    auth: Value,
    account_id: String,
    identity_only: bool,
}

enum ImportTarget {
    Explicit {
        id: String,
        metadata: serde_json::Map<String, Value>,
    },
    Identity(String),
}

pub(crate) struct AccountImport {
    auth: Value,
    target: ImportTarget,
}

impl AccountImport {
    pub(crate) fn parse(body: &Value) -> Result<Self, String> {
        let mut metadata = body
            .as_object()
            .cloned()
            .ok_or("account import body must be an object")?;
        let auth = metadata
            .remove("auth_json")
            .ok_or("auth_json is required")?;
        let auth = validate_auth_json(&auth).map_err(|error| error.to_string())?;
        let target = if let Some(id) = metadata.remove("id") {
            let id = id
                .as_str()
                .ok_or("account.id must be a safe single path segment")?
                .to_owned();
            ImportTarget::Explicit { id, metadata }
        } else {
            let name = metadata
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or("name is required")?;
            ImportTarget::Identity(name.to_owned())
        };
        Ok(Self { auth, target })
    }
}

fn resolve(state: &ServerState, input: AccountImport) -> Result<ResolvedImport, String> {
    let AccountImport { auth, target } = input;
    let name = match target {
        ImportTarget::Explicit { id, metadata } => {
            return Ok(ResolvedImport {
                metadata,
                auth,
                account_id: id,
                identity_only: false,
            });
        }
        ImportTarget::Identity(name) => name,
    };
    let config = state
        .backend
        .configuration
        .read()
        .map_err(|_| "internal server error")?;
    let existing = matching_account(&config, &state.backend.configuration.vault, &auth);
    let mut resolved = existing.cloned().unwrap_or_else(|| serde_json::json!({}));
    if existing.is_none() {
        let reserved = config["accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(config["providers"].as_array().into_iter().flatten());
        let used = reserved
            .flat_map(|record| [record["id"].as_str(), record["prefix"].as_str()])
            .flatten()
            .collect::<std::collections::BTreeSet<_>>();
        let id = loop {
            let candidate = format!(
                "account-{}",
                crate::util::random_hex(4).map_err(|_| "unable to allocate account reference")?
            );
            if !used.contains(candidate.as_str()) {
                break candidate;
            }
        };
        resolved["id"] = Value::String(id.clone());
        resolved["prefix"] = Value::String(id);
    }
    resolved["name"] = Value::String(name);
    if native_auth_document(&state.backend.codex.auth_path)
        .is_some_and(|native| emp_state::same_account_auth(&native, &auth))
    {
        resolved["hidden_models"] = config["native_hidden_models"].clone();
        resolved["model_context_windows"] = config["native_model_context_windows"].clone();
    }
    Ok(ResolvedImport {
        account_id: resolved["id"].as_str().unwrap().to_owned(),
        metadata: resolved.as_object().unwrap().clone(),
        auth,
        identity_only: true,
    })
}

pub(crate) fn matching_account<'a>(
    config: &'a Value,
    vault: &VaultStore,
    auth: &Value,
) -> Option<&'a Value> {
    config["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|account| {
            matches_retained(account, auth)
                || (account["workspace_shared"] != true
                    && account["auth_file"]
                        .as_str()
                        .and_then(|path| vault.read_encrypted_json(Path::new(path)).ok())
                        .is_some_and(|old| emp_state::same_account_auth(&old, auth)))
        })
}

fn matches_retained(account: &Value, auth: &Value) -> bool {
    account["retained_identity"]
        .as_str()
        .is_some_and(|identity| identity == emp_state::accounts::account_auth_identity(auth))
}

pub(crate) fn import_account_state(
    request_id: Option<&str>,
    state: &ServerState,
    body: &Value,
) -> Result<Value, String> {
    import_parsed_account(request_id, state, AccountImport::parse(body))
}

pub(crate) fn import_emp_login_account_state(
    state: &ServerState,
    body: &Value,
) -> Result<Value, String> {
    import_credentials(None, state, AccountImport::parse(body), Some("emp_login"))
}

pub(crate) fn import_parsed_account(
    request_id: Option<&str>,
    state: &ServerState,
    input: Result<AccountImport, String>,
) -> Result<Value, String> {
    import_credentials(request_id, state, input, None)
}

fn import_credentials(
    request_id: Option<&str>,
    state: &ServerState,
    input: Result<AccountImport, String>,
    credential_source: Option<&str>,
) -> Result<Value, String> {
    crate::services::observation::operation::observe(
        &state.backend.diagnostics,
        request_id,
        "account_import",
        |receipt| {
            let ResolvedImport {
                metadata,
                auth,
                account_id,
                identity_only,
            } = resolve(state, input?)?;
            let account_id = account_id.as_str();
            receipt.subject(account_id);
            let refresh_lock = quota_refresh_lock(state, account_id)
                .ok_or_else(|| "internal server error".to_owned())?;
            let _refresh_guard = refresh_lock
                .lock()
                .map_err(|_| "internal server error".to_owned())?;
            let mut config = state
                .backend
                .configuration
                .edit()
                .map_err(|_| "internal server error".to_owned())?;
            let previous_account = config["accounts"]
                .as_array()
                .expect("normalized accounts")
                .iter()
                .find(|record| record["id"] == account_id);
            if previous_account.is_some_and(|record| {
                record["workspace_shared"] == true && !matches_retained(record, &auth)
            }) {
                return Err(
                    "team subscription credentials are managed by workspace sync".to_owned(),
                );
            }
            if identity_only && let Some(existing) = previous_account {
                let same = existing["auth_file"]
                    .as_str()
                    .and_then(|path| {
                        state
                            .backend
                            .configuration
                            .vault
                            .read_encrypted_json(Path::new(path))
                            .ok()
                    })
                    .is_some_and(|old| emp_state::same_account_auth(&old, &auth));
                if !same && !matches_retained(existing, &auth) {
                    return Err(
                        "account identity changed during import; please import again".into(),
                    );
                }
            }
            let auth_path = emp_state::account_auth_path(
                &config,
                account_id,
                &state.backend.configuration.config_path,
            )
            .map_err(|error| error.to_string())?;
            let raw = serde_json::json!({
                "id":account_id,
                "name":metadata.get("name").cloned().unwrap_or_else(|| Value::String(account_id.to_owned())),
                "prefix":metadata.get("prefix").cloned().unwrap_or(Value::Null),
                "auth_file":auth_path.to_string_lossy(),
                "credential_status":"unknown",
                "credential_source":credential_source,
                "enabled":metadata.get("enabled").cloned().unwrap_or(Value::Bool(true)),
                "hidden_models":metadata.get("hidden_models").cloned().unwrap_or_else(|| Value::Array(Vec::new())),
                "model_context_windows":metadata.get("model_context_windows").cloned().unwrap_or_else(|| Value::Object(serde_json::Map::new())),
            });
            let account = normalize_account(&raw).map_err(|error| error.to_string())?;
            let prefix = account
                .get("prefix")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let existing = config
                .get("accounts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if existing.iter().any(|item| {
                item.get("id").and_then(Value::as_str) != Some(account_id)
                    && item.get("prefix").and_then(Value::as_str) == Some(prefix)
            }) {
                return Err(format!("account prefix is already in use: {prefix}"));
            }
            let mut accounts = existing
                .into_iter()
                .filter(|item| item.get("id").and_then(Value::as_str) != Some(account_id))
                .collect::<Vec<_>>();
            accounts.push(account);
            let mut updated = config.clone();
            updated["accounts"] = Value::Array(accounts);
            let mut updated = normalize_configuration_with_registry(
                Some(&updated),
                state.backend.configuration.official_models,
            )
            .map_err(|error| error.to_string())?;
            emp_state::config::preserve_service_route_names(&config, &mut updated);
            emp_state::config::validate_service_names(&config, &updated).map_err(str::to_owned)?;
            if config["accounts"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|account| account["id"] == account_id)
            {
                receipt
                    .step("settle_history", || {
                        crate::services::quota::settle_legacy_quota_history(
                            state, &config, account_id,
                        )
                    })
                    .map_err(|_| {
                        "quota history is unavailable; the account was not replaced".to_owned()
                    })?;
            }
            receipt.step("commit_account_and_configuration", || {
                let config_toml = auth_path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join("config.toml");
                let mut transaction = FileTransaction::new();
                transaction
                    .remember(&auth_path)
                    .map_err(|error| error.to_string())?;
                transaction
                    .remember(&config_toml)
                    .map_err(|error| error.to_string())?;
                state
                    .backend
                    .configuration
                    .vault
                    .write_encrypted_json(&auth_path, &auth)
                    .map_err(|error| error.to_string())?;
                emp_state::atomic_write_private_state(
                    &config_toml,
                    b"cli_auth_credentials_store = \"file\"\n",
                )
                .map_err(|error| error.to_string())?;
                config
                    .commit_files(&updated, transaction)
                    .map_err(|error| error.to_string())
            })?;
            receipt.check("account_and_configuration_committed", Some(true));
            state.backend.accounts.forget_pending_rotation(&auth_path);
            state.backend.quota.credentials_changed(account_id);
            if let Ok(mut cancellations) = state.backend.accounts.quota_refresh_cancellations.lock()
            {
                cancellations.insert(account_id.to_owned(), Arc::new(AtomicBool::new(false)));
            }
            let _ = after_commit(state, CommittedChange::AccountSource(account_id));
            drop(config);
            notify_quota_update(state, account_id, None);
            receipt.step("read_account_result", || {
                account_public_snapshot(state, account_id)
                    .ok_or_else(|| "account import failed".to_owned())
            })
        },
    )
}
