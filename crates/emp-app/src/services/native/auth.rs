//! Native credential selection; imported-account rotation stays in the quota owner.
use crate::app::ServerState;
use crate::modules::callbacks::CallbackCancel;
use crate::modules::gateway;
use crate::services::accounts::account_allows_refresh;
use crate::services::accounts::native_auth_document;
use crate::services::quota::refresh_account_serialized;
use emp_codex::account_auth_headers;
use emp_domain::ResolvedRoute;
use emp_router::native_http::NativeHttpError;
use emp_router::native_request::{NativeAuth, request_headers};
use emp_transport::bearer_token;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

fn account_headers(
    state: &ServerState,
    account: &Map<String, Value>,
) -> Result<(BTreeMap<String, String>, String), NativeHttpError> {
    let path = account
        .get("auth_file")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            NativeHttpError::router(
                503,
                format!(
                    "credentials are not configured for account: {}",
                    account
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                ),
            )
        })?;
    if std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(NativeHttpError::router(
            503,
            "stored account credentials cannot be a symlink",
        ));
    }
    let auth = state
        .backend
        .configuration
        .vault
        .read_encrypted_json(Path::new(path))
        .map_err(|_| NativeHttpError::router(503, "stored encrypted auth.json is invalid"))?;
    let auth = emp_state::validate_auth_json(&auth)
        .map_err(|error| NativeHttpError::router(503, error.to_string()))?;
    account_auth_headers(&auth)
        .map(|headers| (headers, emp_state::accounts::account_auth_identity(&auth)))
        .ok_or_else(|| NativeHttpError::router(503, "stored auth.json has no access token"))
}

pub(super) struct ResolvedHeaders {
    pub headers: BTreeMap<String, String>,
    pub identity: Option<String>,
}

pub(super) fn check_cancelled(cancel: Option<&CallbackCancel>) -> Result<(), NativeHttpError> {
    if cancel.is_some_and(CallbackCancel::is_cancelled) {
        return Err(NativeHttpError::router(499, "client disconnected"));
    }
    Ok(())
}

pub(super) fn refreshable_account<'a>(
    state: &ServerState,
    account: &'a Map<String, Value>,
) -> Result<&'a str, NativeHttpError> {
    let id = account
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !account_allows_refresh(state, id)
        || account
            .get("_emp_shared_source")
            .is_some_and(Value::is_string)
    {
        return Err(NativeHttpError::router(
            401,
            "Codex account needs sign-in; sign in again and re-import the account",
        ));
    }
    Ok(id)
}

pub(super) fn resolve_headers(
    state: &ServerState,
    route: &ResolvedRoute,
    incoming: &BTreeMap<String, String>,
    stream: bool,
    refresh: bool,
    cancel: Option<&CallbackCancel>,
) -> Result<ResolvedHeaders, NativeHttpError> {
    check_cancelled(cancel)?;
    let provider = route.provider.value();
    let selected;
    let mut identity = None;
    let auth = if provider.get("auth_mode").and_then(Value::as_str) == Some("account") {
        let account = provider
            .get("account")
            .and_then(Value::as_object)
            .ok_or_else(|| NativeHttpError::router(503, "stored encrypted auth.json is invalid"))?;
        if refresh {
            let id = refreshable_account(state, account)?;
            refresh_account_serialized(state, id)
                .map_err(|error| NativeHttpError::router(503, error.to_string()))?;
            check_cancelled(cancel)?;
        }
        let (headers, account_identity) = account_headers(state, account)?;
        identity = Some(account_identity);
        selected = Some(headers);
        NativeAuth::Account(selected.as_ref().expect("account headers"))
    } else if provider.get("implicit_native") == Some(&Value::Bool(true)) {
        let document = native_auth_document(&state.backend.codex.auth_path);
        if document
            .as_ref()
            .is_some_and(emp_codex::configuration::local_auth::is_local)
        {
            return Err(NativeHttpError::router(
                503,
                "Sign in to a Codex subscription or select an external service model",
            ));
        }
        selected = document.and_then(|auth| {
            emp_state::validate_auth_json(&auth)
                .ok()
                .and_then(|auth| {
                    let headers = account_auth_headers(&auth)?;
                    identity = Some(emp_state::accounts::account_auth_identity(&auth));
                    Some(headers)
                })
                .or_else(|| {
                    auth["OPENAI_API_KEY"]
                        .as_str()
                        .map(|key| key.trim_matches([' ', '\t']))
                        .filter(|key| {
                            !key.is_empty()
                                && key.bytes().all(|byte| byte.is_ascii_graphic())
                                && !gateway::is_local_key(state, key)
                        })
                        .map(|key| {
                            BTreeMap::from([("Authorization".to_owned(), format!("Bearer {key}"))])
                        })
                })
        });
        NativeAuth::Implicit(selected.as_ref())
    } else {
        NativeAuth::Forward
    };
    let mut headers = request_headers(auth, incoming, stream)
        .map_err(|error| NativeHttpError::router(error.status(), error.to_string()))?;
    if headers
        .get("Authorization")
        .and_then(|value| bearer_token(value))
        .is_some_and(|token| gateway::owns_device_key(state, token))
    {
        return Err(NativeHttpError::router(
            401,
            "native Codex login credentials are unavailable",
        ));
    }
    if let Some(hint) = headers.get_mut("x-codex-routing-hint") {
        let suffix = hint.find(';').map(|index| &hint[index..]).unwrap_or("");
        *hint = format!(
            "model={}{suffix}",
            emp_state::config::client_model_id(&route.upstream_model)
        );
    }
    crate::services::usage::identities::remember(state, route, &headers);
    Ok(ResolvedHeaders { headers, identity })
}
