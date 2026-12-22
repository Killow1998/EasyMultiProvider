use super::pipeline::{
    FetchAndPersistOutcome, PersistError, RefreshSource, fetch_and_persist, publish_pending_catalog,
};
use super::refresh_state::Work;
use crate::services::accounts::duplicate_accounts;
use crate::{app::ServerState, modules::ProjectedAccounts};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::time::Instant;

pub(crate) fn run_refresh_worker(state: &ServerState) {
    loop {
        let Some(work) = state.catalog.refresh.wait_for_work(
            || state.lifecycle.shutdown.load(Ordering::Acquire),
            || state.lifecycle.test_hooks.before_catalog_wait(),
            || state.lifecycle.test_hooks.catalog_now(),
        ) else {
            return;
        };
        match work {
            Work::Refresh(force) => refresh_due_sources(state, force),
            Work::Publish => {
                let _ = publish_pending_catalog(state);
            }
        }
        state.catalog.refresh.finish_pass();
    }
}

fn refresh_due_sources(state: &ServerState, force: bool) {
    let Some(_poll) = state.catalog.refresh.poll_gate() else {
        return;
    };
    let (sources, projection) = refresh_sources(state);
    let present = sources
        .iter()
        .map(|source| source.id.clone())
        .collect::<BTreeSet<_>>();
    for source in sources {
        if state.lifecycle.shutdown.load(Ordering::Acquire) {
            return;
        }
        let fingerprint = source.fingerprint();
        if !state.catalog.refresh.due(
            &source.id,
            &fingerprint,
            source.generation,
            force,
            Instant::now(),
        ) {
            continue;
        }
        match fetch_and_persist(state, &source, projection.as_ref()) {
            FetchAndPersistOutcome::Persisted(_) => {
                state
                    .catalog
                    .refresh
                    .completed(&source.id, true, false, Instant::now());
            }
            FetchAndPersistOutcome::UpstreamError(error) => {
                state.catalog.refresh.completed(
                    &source.id,
                    false,
                    matches!(error.status(), 401 | 403),
                    Instant::now(),
                );
            }
            FetchAndPersistOutcome::Stopped => return,
            FetchAndPersistOutcome::PersistenceError(
                PersistError::RuntimeChanged | PersistError::SourceChanged,
            ) => {}
            FetchAndPersistOutcome::PersistenceError(
                PersistError::Internal | PersistError::NativeSave,
            ) => {
                state
                    .catalog
                    .refresh
                    .completed(&source.id, false, false, Instant::now());
            }
        }
    }
    state.catalog.refresh.retain_sources(&present);

    let generated_catalog = super::generated_catalog_path(state);
    if !generated_catalog.is_file() {
        state.catalog.refresh.mark_catalog_publication_pending();
    }
    let _ = publish_pending_catalog(state);
}

fn refresh_sources(state: &ServerState) -> (Vec<RefreshSource>, Option<ProjectedAccounts>) {
    let (config, generations) = match state.backend.configuration.read() {
        Ok(config) => {
            let config = config.clone();
            let generations = config
                .get("accounts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|account| account.get("id")?.as_str())
                .map(|id| (id.to_owned(), state.catalog.refresh.account_generation(id)))
                .collect::<BTreeMap<_, _>>();
            (config, generations)
        }
        Err(_) => return (Vec::new(), None),
    };
    let Some(base) = config
        .get("codex_base_url")
        .and_then(Value::as_str)
        .filter(|base| !base.is_empty())
    else {
        return (Vec::new(), None);
    };
    let Some(client_version) = state
        .backend
        .integration
        .inventory
        .observe_selected_version()
    else {
        return (Vec::new(), None);
    };
    let mut sources = Vec::new();
    if let Some(source) = RefreshSource::native(state, &config, base, client_version.clone()) {
        sources.push(source);
    }

    let duplicates = duplicate_accounts(
        &config,
        &state.backend.configuration.vault,
        &state.backend.codex.auth_path,
    );
    let projection = crate::modules::module_policy(state).account_projection(&config);
    let config = projection
        .as_ref()
        .map_or(&config, |projection| &projection.effective);
    let accounts = config["accounts"].as_array().map_or(&[][..], Vec::as_slice);
    let mut counts = BTreeMap::new();
    for account in accounts {
        if let Some(id) = account.get("id").and_then(Value::as_str) {
            *counts.entry(id).or_insert(0) += 1;
        }
    }
    for account in accounts {
        if account.get("enabled") == Some(&Value::Bool(false)) {
            continue;
        }
        let Some(id) = account.get("id").and_then(Value::as_str) else {
            continue;
        };
        if counts.get(id) != Some(&1) || duplicates.contains_key(id) {
            continue;
        }
        let generation = generations.get(id).copied().unwrap_or_default();
        if let Some(source) = RefreshSource::account(
            state,
            config,
            account,
            base,
            client_version.clone(),
            generation,
            true,
        ) {
            sources.push(source);
        }
    }
    (sources, projection)
}
