//! Recover only an integration lease that targets this actual listener/catalog.
use crate::app::ServerState;
use crate::services::accounts::native_subscription_headers;
use crate::services::catalog::{self, generated_catalog_path};
use crate::services::integration::{
    enable::{EnableError, with_local_auth},
    endpoint::is_previous_loopback_url,
};
use crate::services::runtime::mark_pending;
use emp_codex::configuration::{IMAGE_MCP_FIELD, REALTIME_SIDEBAND_FIELD};
use std::sync::atomic::Ordering;

pub(crate) fn reconcile(state: &ServerState) -> Result<(), ()> {
    reconcile_with_base_url(state, &state.base_url)
}

pub(crate) fn reconcile_with_base_url(state: &ServerState, base_url: &str) -> Result<(), ()> {
    let integration = &state.backend.integration;
    let manager = &integration.manager;
    let _operation = manager.operation_lock().map_err(|_| ())?;
    if state.lifecycle.shutdown.load(Ordering::Acquire) {
        return Ok(());
    }
    let status = manager.status().map_err(|_| ())?;
    let catalog = generated_catalog_path(state);
    let catalog = emp_state::config::resolve_user_path(&catalog);
    if let Some(lease) = &status.lease
        && lease.status != "restored"
        && status.relation == "applied"
    {
        let mut conflicts = Vec::new();
        let previous = lease.fields["openai_base_url"].applied.value.as_deref();
        if previous != Some(base_url) && !is_previous_loopback_url(previous, base_url) {
            conflicts.push("listener_mismatch".to_owned());
        }
        if lease.fields["model_catalog_json"]
            .applied
            .value
            .as_deref()
            .is_some_and(|path| path != catalog.to_string_lossy())
        {
            conflicts.push("catalog_mismatch".to_owned());
        }
        if !conflicts.is_empty() {
            *integration.startup_conflicts.lock().map_err(|_| ())? = conflicts;
            return Ok(());
        }
    }
    let result = manager.recover(true, true).map_err(|_| ())?;
    if result.action == "re_adopted"
        && let Some(lease) = result.lease.as_ref()
    {
        integration.owned.store(true, Ordering::Release);
        crate::services::integration::sync_features(state)?;
        integration
            .startup_conflicts
            .lock()
            .map_err(|_| ())?
            .clear();
        mark_pending(
            state,
            "emp",
            "EMP restarted; runtime catalog was not assumed",
        )?;
        let previous_base = lease.fields["openai_base_url"].applied.value.as_deref();
        let previous_sideband = &lease.fields[REALTIME_SIDEBAND_FIELD].applied;
        let previous_catalog = &lease.fields["model_catalog_json"].applied;
        let mut migrate = false;
        let adopted = with_local_auth(state, |_, image_mcp| {
            let dynamic = native_subscription_headers(&state.backend.codex.auth_path).is_some();
            migrate = is_previous_loopback_url(previous_base, base_url)
                || if dynamic {
                    previous_catalog.present || previous_sideband.value.as_deref() != Some(base_url)
                } else {
                    !previous_catalog.present
                };
            let unavailable = |_| EnableError::Unavailable(409);
            if migrate {
                let restored = manager.restore().map_err(unavailable)?;
                if !restored.ok() {
                    return Ok(restored);
                }
            }
            if migrate || image_mcp.is_some() || lease.fields[IMAGE_MCP_FIELD].applied.present {
                let catalog = (!dynamic).then(|| {
                    previous_catalog
                        .value
                        .as_deref()
                        .unwrap_or(&catalog.to_string_lossy())
                        .to_owned()
                });
                let sideband = (dynamic
                    || is_previous_loopback_url(previous_sideband.value.as_deref(), base_url))
                .then_some(base_url);
                manager
                    .enable_with_options(base_url, catalog.as_deref(), true, sideband, image_mcp)
                    .map_err(unavailable)
            } else {
                Ok(result.clone())
            }
        })
        .map_err(|_| ())?;
        if !adopted.ok() {
            return Err(());
        }
        if migrate {
            mark_pending(state, "emp", "EMP configuration applied")?;
        }
        let _ = catalog::retry_catalog_publication(state);
    }
    let auto_enable = state
        .backend
        .configuration
        .read()
        .map_err(|_| ())?
        .get("auto_enable_on_start")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    let current = manager.status().map_err(|_| ())?;
    if auto_enable
        && result.ok()
        && matches!(current.state.as_str(), "native" | "restored")
        && matches!(current.relation.as_str(), "unleased" | "original")
    {
        let enabled = match super::integration::enable::apply(state) {
            Ok(enabled) => enabled,
            Err(super::integration::enable::EnableError::EmptyCatalog) => return Ok(()),
            Err(super::integration::enable::EnableError::Unavailable(_)) => return Err(()),
        };
        if !enabled.ok() {
            return Err(());
        }
        integration.owned.store(true, Ordering::Release);
        if super::integration::sync_features(state).is_err() {
            if manager.restore().is_ok_and(|result| result.ok()) {
                let _ =
                    emp_codex::configuration::local_auth::restore(&state.backend.codex.auth_path);
            }
            return Err(());
        }
        mark_pending(state, "emp", "EMP configuration applied")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
