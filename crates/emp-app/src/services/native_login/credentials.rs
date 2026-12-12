use super::*;
use crate::services::configuration::{CommittedChange, after_commit};

pub(super) enum Source {
    ApiKey(String),
    Account(String),
    LocalKey { keep_account: bool },
}

pub(super) fn switch(state: &ServerState, source: Source) -> Result<Value, &'static str> {
    let auth = match source {
        Source::LocalKey { keep_account } => return use_local_key(state, keep_account),
        Source::ApiKey(key) => json!({"auth_mode":"apikey","OPENAI_API_KEY":key}),
        Source::Account(id) => {
            if crate::modules::legacy_policy(state).shared_subscription(&id) {
                return Err("login_account_required");
            }
            let config = state
                .backend
                .configuration
                .read()
                .map_err(|_| "login_storage_failed")?;
            let account = config["accounts"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|account| account["id"] == id)
                .ok_or("login_account_required")?;
            let path = account["auth_file"]
                .as_str()
                .ok_or("login_credentials_missing")?;
            let stored = state
                .backend
                .configuration
                .vault
                .read_encrypted_json(std::path::Path::new(path))
                .map_err(|_| "login_credentials_missing")?;
            emp_state::validate_auth_json(&stored).map_err(|_| "login_credentials_invalid")?
        }
    };
    let expected =
        local_auth::read(&state.backend.codex.auth_path).map_err(|_| "login_auth_unreadable")?;
    install(state, &expected, &auth)
}

pub(super) fn install(
    state: &ServerState,
    expected: &Option<Value>,
    auth: &Value,
) -> Result<Value, &'static str> {
    let manager = &state.backend.integration.manager;
    let _operation = manager.operation_lock().map_err(|_| "login_busy")?;
    if state
        .lifecycle
        .shutdown
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Err("login_cancelled");
    }
    if !local_auth::install(&state.backend.codex.auth_path, expected, auth)
        .map_err(|_| "login_storage_failed")?
    {
        return Err("login_auth_changed");
    }
    let _ = state.backend.quota.set_native_quota(None);
    let active = manager.status().map_err(|_| "login_busy")?.relation == "applied";
    let integration_updated = !active
        || crate::services::integration::enable::apply(state).is_ok_and(|result| result.ok());
    let _ = after_commit(state, CommittedChange::NativeLogin);
    Ok(
        json!({"status":"completed","restart_required":true,"integration_updated":integration_updated}),
    )
}
fn use_local_key(state: &ServerState, keep_account: bool) -> Result<Value, &'static str> {
    let manager = &state.backend.integration.manager;
    let _operation = manager.operation_lock().map_err(|_| "login_busy")?;
    let path = &state.backend.codex.auth_path;
    let auth = local_auth::read(path)
        .map_err(|_| "login_auth_unreadable")?
        .ok_or("login_auth_unreadable")?;
    let active = manager.status().map_err(|_| "login_busy")?.relation == "applied";
    let retained = if keep_account {
        retained::import_native(state, &auth)?
    } else {
        retained::Selection::Removed
    };
    let mut files = emp_state::FileTransaction::new();
    files
        .remember(&retained::path(state))
        .map_err(|_| "login_storage_failed")?;
    retained.save(state).map_err(|_| "login_storage_failed")?;
    if !local_auth::replace_with_local(path, &auth, &state.backend.gateway_key)
        .map_err(|_| "login_storage_failed")?
    {
        return Err("login_auth_changed");
    }
    files.commit();
    let _ = state.backend.quota.set_native_quota(None);
    let integration_updated = !active
        || (manager.restore().is_ok_and(|result| result.ok())
            && crate::services::integration::enable::apply(state).is_ok_and(|result| result.ok()));
    let _ = after_commit(state, CommittedChange::NativeLogin);
    Ok(
        json!({"status":"completed", "restart_required":true, "integration_updated":integration_updated}),
    )
}
