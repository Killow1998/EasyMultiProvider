//! Refresh one subscription's entitlements, checking ownership before persistence.
use super::{DiscoveryError, generated_catalog_path, server_catalog_with_routes};
use crate::app::ServerState;
use crate::services::configuration::ConfigurationEdit;
use emp_state::filesystem::write_catalog_json;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

mod pipeline;
mod refresh_state;
mod worker;

pub(super) use pipeline::catalog_headers;
pub(crate) use pipeline::retry_catalog_publication;
use pipeline::{
    FetchAndPersistOutcome, PersistError, RefreshSource, fetch_and_persist, publish_pending_catalog,
};
use refresh_state::{CatalogRefreshState, CatalogTicket};
pub(crate) use worker::run_refresh_worker;

#[derive(Default)]
pub(crate) struct CatalogState {
    refresh: CatalogRefreshState,
    routes: Mutex<Option<Arc<BackendRoutes>>>,
}

pub(crate) struct BackendRoutes {
    pub(crate) config: Arc<Value>,
    pub(crate) generation: u64,
    pub(crate) catalog: Value,
    authorization: Option<String>,
    pub(crate) routes: crate::modules::catalog_hook::CatalogDelta,
}

impl CatalogState {
    pub(crate) fn backend_routes(&self) -> Option<Arc<BackendRoutes>> {
        self.routes.lock().ok()?.clone()
    }
}

impl BackendRoutes {
    pub(crate) fn is_current(&self, state: &ServerState) -> bool {
        self.generation == state.backend.modules.registry.catalog_generation() && self.valid(state)
    }

    pub(crate) fn valid(&self, state: &ServerState) -> bool {
        state.backend.configuration.read().is_ok_and(|config| {
            Arc::ptr_eq(config.published(), &self.config)
                && !self.routes.expired(state)
                && self.authorization
                    == crate::modules::legacy_policy(state).authorization_revision()
        })
    }
}

/// Returns the index a request should dispatch against, chosen under one
/// configuration read: the current published index, else this rebuild when
/// it still matches the configuration content and module generation.
pub(crate) fn refresh_backend_routes(state: &ServerState) -> Option<Arc<BackendRoutes>> {
    let registry = &state.backend.modules.registry;
    if !registry.has_inference_backends() {
        return None;
    }
    let generation = registry.catalog_generation();
    let previous = state.catalog.backend_routes();
    let retained = || {
        state
            .catalog
            .backend_routes()
            .filter(|routes| routes.valid(state))
    };
    if !registry.catalog_projection_current(generation) {
        return retained();
    }
    let authorization = crate::modules::legacy_policy(state).authorization_revision();
    let config = state.backend.configuration.published().ok()?;
    let (catalog, routes) = server_catalog_with_routes(state, &config);
    if routes.incomplete {
        state.catalog.refresh.mark_catalog_publication_pending();
        request_refresh(state, false);
        return retained();
    }
    let built = Arc::new(BackendRoutes {
        config: Arc::clone(&config),
        generation,
        catalog,
        authorization,
        routes,
    });
    let current = state.backend.configuration.read().ok()?;
    let mut cached = state.catalog.routes.lock().ok()?;
    let live = registry.catalog_generation();
    let built_is_current = registry.catalog_projection_current(generation)
        && !built.routes.expired(state)
        && built.authorization == crate::modules::legacy_policy(state).authorization_revision();
    if built_is_current
        && Arc::ptr_eq(current.published(), &config)
        && cached.as_ref().is_none_or(|published| {
            published.generation != generation
                || !Arc::ptr_eq(&published.config, &config)
                || previous
                    .as_ref()
                    .is_some_and(|previous| Arc::ptr_eq(previous, published))
        })
    {
        *cached = Some(Arc::clone(&built));
    }
    let published = cached.clone().filter(|routes| {
        !routes.routes.expired(state)
            && routes.generation == live
            && Arc::ptr_eq(&routes.config, current.published())
            && routes.authorization == crate::modules::legacy_policy(state).authorization_revision()
    });
    published.or_else(|| (built_is_current && current.published() == &config).then_some(built))
}

pub(crate) fn request_refresh(state: &ServerState, force: bool) {
    state.catalog.refresh.request(force);
}

pub(crate) fn request_publication(state: &ServerState) {
    state.backend.modules.registry.invalidate_catalog();
    state.catalog.refresh.mark_catalog_publication_pending();
    request_refresh(state, false);
}

pub(crate) fn account_source_changed(state: &ServerState, id: &str) {
    state.catalog.refresh.account_changed(id);
}

pub(crate) fn stop_refresh_worker(state: &ServerState) {
    state.catalog.refresh.stop();
}

pub(crate) fn refresh_catalog(state: &ServerState) -> Result<(PathBuf, usize), ()> {
    let publication = CatalogPublication::begin(state).ok_or(())?;
    let configuration = &state.backend.configuration;
    let snapshot = configuration.snapshot()?;
    let policy = crate::modules::legacy_policy(state);
    let started_at = state.lifecycle.test_hooks.catalog_now();
    let projection = policy.account_projection(&snapshot);
    let projection = projection.as_ref();
    let config = projection.map_or(&snapshot, |projection| &projection.effective);
    let (catalog, routes) = policy.execution_catalog(config, started_at, None);
    let current = configuration.read()?;
    if projection.map_or(*current != snapshot, |projection| {
        !projection.unchanged(state, &current)
    }) {
        return Err(());
    }
    let path = generated_catalog_path(state);
    let published = publication
        .commit(&path, catalog, routes, current.published(), None)
        .map_err(|_| ())?;
    drop(current);
    let count = match published {
        Committed::Written(count, changed) => {
            if changed {
                crate::services::runtime::mark_active_pending(state, "EMP model catalog changed");
            }
            count
        }
        Committed::Expired => return refresh_catalog(state),
        Committed::Superseded => read_catalog(&path).as_ref().map_or(0, model_count),
    };
    Ok((path, count))
}

/// Outcome of [`CatalogPublication::commit`].
pub(super) enum Committed {
    /// Written with its model count and whether the file changed.
    Written(usize, bool),
    /// A publication with a newer ticket already reached disk.
    Superseded,
    /// A grant in the projection expired; the caller re-projects.
    Expired,
}

pub(super) struct CatalogPublication<'a> {
    state: &'a ServerState,
    refresh: &'a CatalogRefreshState,
    ticket: CatalogTicket,
    generation: u64,
    authorization: Option<String>,
}

impl<'a> CatalogPublication<'a> {
    pub(super) fn begin(state: &'a ServerState) -> Option<Self> {
        let refresh = &state.catalog.refresh;
        let registry = &state.backend.modules.registry;
        let generation = registry.catalog_generation();
        if !registry.catalog_projection_current(generation) {
            return None;
        }
        Some(Self {
            state,
            refresh,
            ticket: refresh.begin_catalog_publication()?,
            generation,
            authorization: crate::modules::legacy_policy(state).authorization_revision(),
        })
    }

    pub(super) fn commit(
        self,
        path: &Path,
        catalog: Value,
        routes: crate::modules::catalog_hook::CatalogDelta,
        config: &Arc<Value>,
        selection: Option<(&mut ConfigurationEdit<'_>, &Value, &Value)>,
    ) -> Result<Committed, DiscoveryError> {
        let slot = self.refresh.publication_slot(self.ticket);
        let Some(slot) = slot.map_err(|_| DiscoveryError::Unavailable)? else {
            return Ok(Committed::Superseded);
        };
        if routes.incomplete
            || self.authorization
                != crate::modules::legacy_policy(self.state).authorization_revision()
            || !self
                .state
                .backend
                .modules
                .registry
                .catalog_projection_current(self.generation)
        {
            return Err(DiscoveryError::Unavailable);
        }
        if routes.expired(self.state) {
            request_refresh(self.state, false);
            return Ok(Committed::Expired);
        }
        let write = |catalog: &Value| write_catalog_json(path, catalog);
        let (result, config) = if let Some((edit, baseline, selection)) = selection {
            if **edit != *baseline {
                return Err(DiscoveryError::Invalid(
                    "Service changed; update the model list".into(),
                ));
            }
            let result = edit
                .commit_with(selection, |saved, transaction| {
                    let catalog = super::selected_client_view(self.state, saved, catalog.clone());
                    transaction.remember(path)?;
                    write(&catalog)?;
                    Ok::<_, emp_state::ConfigError>((model_count(&catalog), true))
                })
                .map_err(|_| DiscoveryError::Unavailable)?;
            (result, edit.published())
        } else {
            let view = super::selected_client_view(self.state, config, catalog.clone());
            let changed = read_catalog(path).as_ref() != Some(&view);
            if changed {
                write(&view).map_err(|_| DiscoveryError::Unavailable)?;
            }
            ((model_count(&view), changed), config)
        };
        let expires_at = routes.expires_at;
        if let Ok(mut cached) = self.state.catalog.routes.lock()
            && self.generation == self.state.backend.modules.registry.catalog_generation()
        {
            *cached = Some(Arc::new(BackendRoutes {
                config: config.clone(),
                generation: self.generation,
                authorization: self.authorization,
                catalog,
                routes,
            }));
        }
        slot.succeeded(expires_at);
        Ok(Committed::Written(result.0, result.1))
    }
}

fn read_catalog(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn model_count(catalog: &Value) -> usize {
    catalog["models"].as_array().map_or(0, Vec::len)
}

#[derive(Debug)]
pub(crate) enum CatalogRefreshError {
    Invalid(&'static str),
    Internal,
    Upstream(emp_router::RouterError),
}
pub(crate) fn refresh_subscription(
    request_id: Option<&str>,
    state: &ServerState,
    id: &str,
) -> Result<Value, CatalogRefreshError> {
    crate::services::observation::operation::observe(
        &state.backend.diagnostics,
        request_id,
        "subscription_catalog_refresh",
        |receipt| {
            receipt.subject(id);
            receipt.check("runtime_catalog_matches_target", None);
            let _poll = state
                .catalog
                .refresh
                .poll_gate()
                .ok_or(CatalogRefreshError::Internal)?;
            let (config, generation) = {
                let current = state
                    .backend
                    .configuration
                    .read()
                    .map_err(|_| CatalogRefreshError::Internal)?;
                let generation = if id == "@native" {
                    0
                } else {
                    state.catalog.refresh.account_generation(id)
                };
                (current.clone(), generation)
            };
            let projection = crate::modules::legacy_policy(state).account_projection(&config);
            let config = projection
                .as_ref()
                .map_or(&config, |projection| &projection.effective);
            receipt.number("source_generation", generation);
            let base = config["codex_base_url"]
                .as_str()
                .filter(|base| !base.is_empty())
                .ok_or(CatalogRefreshError::Invalid(
                    "Subscription backend is unavailable",
                ))?;
            let client_version = state
                .backend
                .integration
                .inventory
                .observe_selected_version()
                .ok_or(CatalogRefreshError::Invalid(
                    "Codex engine version is unavailable; model refresh was not started",
                ))?;
            let source = (if id == "@native" {
                RefreshSource::native(state, config, base, client_version)
            } else {
                let account = config["accounts"]
                    .as_array()
                    .and_then(|accounts| accounts.iter().find(|account| account["id"] == id))
                    .ok_or(CatalogRefreshError::Invalid(
                        "Subscription account is unavailable",
                    ))?;
                RefreshSource::account(
                    state,
                    config,
                    account,
                    base,
                    client_version,
                    generation,
                    false,
                )
            })
            .ok_or(CatalogRefreshError::Invalid(
                "Subscription credentials are unavailable",
            ))?;
            let persisted = receipt.step("fetch_and_persist", || {
                match fetch_and_persist(state, &source, projection.as_ref()) {
                    FetchAndPersistOutcome::Persisted(persisted) => Ok(persisted),
                    FetchAndPersistOutcome::UpstreamError(error) => {
                        Err(CatalogRefreshError::Upstream(error))
                    }
                    FetchAndPersistOutcome::PersistenceError(error) => Err(match error {
                        PersistError::RuntimeChanged => CatalogRefreshError::Invalid(
                            "Codex runtime changed during model refresh; retry",
                        ),
                        PersistError::SourceChanged => CatalogRefreshError::Invalid(
                            "Subscription changed during model refresh; retry",
                        ),
                        PersistError::Internal => CatalogRefreshError::Internal,
                    }),
                    FetchAndPersistOutcome::Stopped => Err(CatalogRefreshError::Internal),
                }
            })?;
            receipt.check("account_catalog_persisted", Some(true));
            state.catalog.refresh.mark_fresh(
                &source.id,
                &source.fingerprint(),
                source.generation,
                Instant::now(),
            );
            receipt
                .step("publish_catalog", || publish_pending_catalog(state))
                .map_err(|_| CatalogRefreshError::Internal)?;
            receipt.check("catalog_published", Some(true));
            Ok(
                json!({"models":emp_codex::management_views::subscription_model_options(&persisted, false)}),
            )
        },
    )
}

#[cfg(all(test, unix))]
pub(super) mod tests;
