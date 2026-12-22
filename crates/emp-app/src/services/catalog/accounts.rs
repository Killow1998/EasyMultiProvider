//! Refresh one subscription's entitlements, checking ownership before persistence.
use super::{DiscoveryError, generated_catalog_path};
use crate::app::ServerState;
use crate::services::configuration::ConfigurationEdit;
use emp_state::filesystem::write_catalog_json;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

mod pipeline;
mod refresh_state;
mod worker;

pub(super) use pipeline::catalog_headers;
pub(crate) use pipeline::retry_catalog_publication;
use pipeline::{FetchAndPersistOutcome, PersistError, RefreshSource, fetch_and_persist};
use refresh_state::{CatalogRefreshState, CatalogTicket};
pub(crate) use worker::run_refresh_worker;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogOutcome<T = ()> {
    Complete(T),
    Pending,
    Unavailable,
}

impl Default for CatalogOutcome {
    fn default() -> Self {
        Self::Complete(())
    }
}

impl<T> CatalogOutcome<T> {
    pub(crate) fn complete(self) -> Option<T> {
        match self {
            Self::Complete(value) => Some(value),
            Self::Pending | Self::Unavailable => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct CatalogState {
    refresh: CatalogRefreshState,
    routes: Mutex<Option<Arc<BackendRoutes>>>,
    native_save_failed: AtomicBool,
}

pub(crate) struct BackendRoutes {
    pub(crate) config: Arc<Value>,
    pub(crate) generation: u64,
    pub(crate) catalog: Value,
    authorization: Option<String>,
    pub(crate) routes: crate::modules::catalog_hook::CatalogDelta,
    retained: Option<Arc<Self>>,
}

impl CatalogState {
    pub(crate) fn native_save_failed(&self) -> bool {
        self.native_save_failed.load(Ordering::Relaxed)
    }

    pub(crate) fn backend_routes(&self) -> Option<Arc<BackendRoutes>> {
        self.cached_view()?.published().cloned()
    }

    pub(crate) fn cached_view(&self) -> Option<Arc<BackendRoutes>> {
        self.routes.lock().ok()?.clone()
    }
}

pub(crate) fn preserve_native(
    state: &ServerState,
    config: &Value,
) -> Result<(), emp_state::FilesystemError> {
    let saved = if state.backend.integration.manager.home_is_current() {
        emp_codex::preserve_native_catalog(config)
    } else {
        Err(emp_state::FilesystemError::ManagedFileUnavailable)
    };
    match saved {
        Ok(false) => Ok(()),
        result => record_native_save(state, result.map(|_| ())),
    }
}

fn record_native_save(
    state: &ServerState,
    result: Result<(), emp_state::FilesystemError>,
) -> Result<(), emp_state::FilesystemError> {
    let failed = result.is_err();
    if state
        .catalog
        .native_save_failed
        .swap(failed, Ordering::Relaxed)
        != failed
    {
        state.backend.diagnostics.journal.event(
            if failed { "warning" } else { "info" },
            "native_catalog_save",
            &json!({"success": !failed, "reason": result.err().map(|error| error.to_string())}),
        );
        state
            .backend
            .management_events
            .publish(crate::services::management_events::Change::Integration);
    }
    result
}

impl BackendRoutes {
    pub(crate) fn incomplete(&self) -> bool {
        self.retained.is_some() || self.routes.outcome != CatalogOutcome::Complete(())
    }

    fn published(self: &Arc<Self>) -> Option<&Arc<Self>> {
        self.retained
            .as_ref()
            .or((self.routes.outcome == CatalogOutcome::Complete(())).then_some(self))
    }

    pub(crate) fn is_current(&self, state: &ServerState) -> bool {
        self.generation == state.backend.modules.registry.catalog_generation()
            && state.backend.configuration.read().is_ok_and(|config| {
                self.matches(
                    state,
                    config.published(),
                    &crate::modules::module_policy(state).authorization_revision(),
                )
            })
    }

    fn matches(
        &self,
        state: &ServerState,
        config: &Arc<Value>,
        authorization: &Option<String>,
    ) -> bool {
        Arc::ptr_eq(config, &self.config)
            && !self.routes.expired(state)
            && self.authorization == *authorization
    }
}

pub(crate) fn refresh_backend_routes(state: &ServerState) -> Option<Arc<BackendRoutes>> {
    if state.backend.modules.registry.has_inference_backends() {
        return effective_catalog(state).ok();
    }
    None
}

pub(crate) fn effective_catalog(state: &ServerState) -> Result<Arc<BackendRoutes>, ()> {
    effective_catalog_until(state, None)
}

pub(crate) fn effective_catalog_until(
    state: &ServerState,
    deadline: Option<Instant>,
) -> Result<Arc<BackendRoutes>, ()> {
    let registry = &state.backend.modules.registry;
    let cached_routes = &state.catalog.routes;
    let policy = crate::modules::module_policy(state);
    while deadline.is_none_or(|deadline| Instant::now() < deadline) {
        let generation = registry.catalog_generation();
        let previous = state.catalog.cached_view();
        let authorization = policy.authorization_revision();
        let config = state.backend.configuration.published()?;
        if !registry.catalog_projection_current(generation)
            && let Some(view) = previous
                .as_ref()
                .filter(|view| view.matches(state, &config, &authorization))
        {
            return Ok(view.clone());
        }
        let (catalog, routes) = policy.execution_catalog(
            &config,
            state.lifecycle.test_hooks.catalog_now(),
            None,
            deadline,
        );
        let mut built = BackendRoutes {
            config,
            generation,
            catalog,
            authorization,
            routes,
            retained: None,
        };
        let cache_routes = registry.has_inference_backends();
        let current = state.backend.configuration.read()?;
        let view = registry.probes.publish(cached_routes, "catalog", |cached| {
            let authorization = policy.authorization_revision();
            if !built.matches(state, current.published(), &authorization) {
                return None;
            }
            let published = cached.as_ref().and_then(BackendRoutes::published);
            let retained = published
                .filter(|routes| routes.matches(state, current.published(), &authorization));
            let current_generation = registry.catalog_projection_current(generation);
            if !current_generation {
                built.routes.outcome = CatalogOutcome::Unavailable;
            }
            if built.routes.outcome == CatalogOutcome::Complete(()) {
                if let Some(published) = retained
                    && published.generation == generation
                    && previous
                        .as_ref()
                        .and_then(BackendRoutes::published)
                        .is_none_or(|previous| !Arc::ptr_eq(previous, published))
                {
                    return Some(published.clone());
                }
            } else {
                state.catalog.refresh.mark_catalog_publication_pending();
                request_refresh(state, false);
                if let Some(retained) = retained {
                    built.catalog = retained.catalog.clone();
                    built.routes = built
                        .routes
                        .retain_published(&retained.routes, &mut built.catalog);
                } else {
                    built.routes.mark_unpublished(
                        published
                            .filter(|_| current_generation)
                            .map(|view| &view.routes),
                    );
                }
                built.retained = published.cloned();
            }
            let view = Arc::new(built);
            if cache_routes || view.retained.is_some() {
                *cached = Some(view.clone());
            }
            Some(view)
        });
        if let Some(view) = view {
            return Ok(view);
        }
    }
    Err(())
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
    publish_catalog(state)?.complete().ok_or(())
}

pub(crate) fn publish_after_commit(state: &ServerState) -> Result<Option<PathBuf>, ()> {
    let published = publish_catalog(state).map(|outcome| outcome.complete().map(|(path, _)| path));
    if !matches!(published, Ok(Some(_))) {
        request_refresh(state, false);
    }
    published
}

fn publish_catalog(state: &ServerState) -> Result<CatalogOutcome<(PathBuf, usize)>, ()> {
    let publication = CatalogPublication::begin(state).ok_or(())?;
    if !publication.current() {
        return Ok(CatalogOutcome::Unavailable);
    }
    let configuration = &state.backend.configuration;
    let snapshot = configuration.snapshot()?;
    let policy = crate::modules::module_policy(state);
    let started_at = state.lifecycle.test_hooks.catalog_now();
    let projection = policy.account_projection(&snapshot);
    let projection = projection.as_ref();
    let config = projection.map_or(&snapshot, |projection| &projection.effective);
    let (catalog, routes) = policy.execution_catalog(config, started_at, None, None);
    let current = configuration.read()?;
    if projection.map_or(*current != snapshot, |projection| {
        !projection.unchanged(state, &current)
    }) {
        return Ok(CatalogOutcome::Pending);
    }
    let path = generated_catalog_path(state);
    let published = publication
        .commit(&path, catalog, routes, current.published(), None)
        .map_err(|_| ())?;
    drop(current);
    let count = match published {
        CatalogOutcome::Complete(Committed::Written(count, changed)) => {
            if changed {
                crate::services::runtime::mark_active_pending(state, "EMP model catalog changed");
            }
            count
        }
        CatalogOutcome::Complete(Committed::Expired) => return publish_catalog(state),
        CatalogOutcome::Complete(Committed::Superseded) => {
            read_catalog(&path).as_ref().map_or(0, model_count)
        }
        CatalogOutcome::Pending => return Ok(CatalogOutcome::Pending),
        CatalogOutcome::Unavailable => return Ok(CatalogOutcome::Unavailable),
    };
    Ok(CatalogOutcome::Complete((path, count)))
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
    ticket: CatalogTicket,
    generation: u64,
    authorization: Option<String>,
}

impl<'a> CatalogPublication<'a> {
    pub(super) fn begin(state: &'a ServerState) -> Option<Self> {
        let refresh = &state.catalog.refresh;
        let registry = &state.backend.modules.registry;
        let generation = registry.catalog_generation();
        Some(Self {
            state,
            ticket: refresh.begin_catalog_publication()?,
            generation,
            authorization: crate::modules::module_policy(state).authorization_revision(),
        })
    }

    pub(super) fn current(&self) -> bool {
        self.state.backend.integration.manager.home_is_current()
            && self
                .state
                .backend
                .modules
                .registry
                .catalog_projection_current(self.generation)
    }

    pub(super) fn commit(
        self,
        path: &Path,
        catalog: Value,
        routes: crate::modules::catalog_hook::CatalogDelta,
        config: &Arc<Value>,
        selection: Option<(&mut ConfigurationEdit<'_>, &Value, &Value)>,
    ) -> Result<CatalogOutcome<Committed>, DiscoveryError> {
        let slot = self.state.catalog.refresh.publication_slot(self.ticket);
        let Some(slot) = slot.map_err(|_| DiscoveryError::Unavailable)? else {
            return Ok(CatalogOutcome::Complete(Committed::Superseded));
        };
        if !self.current() || routes.outcome == CatalogOutcome::Unavailable {
            return Ok(CatalogOutcome::Unavailable);
        }
        if routes.outcome == CatalogOutcome::Pending
            || self.authorization
                != crate::modules::module_policy(self.state).authorization_revision()
        {
            return Ok(CatalogOutcome::Pending);
        }
        if routes.expired(self.state) {
            request_refresh(self.state, false);
            return Ok(CatalogOutcome::Complete(Committed::Expired));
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
                    let catalog = super::codex_catalog(saved, catalog.clone());
                    transaction.remember(path)?;
                    write(&catalog)?;
                    Ok::<_, emp_state::ConfigError>((model_count(&catalog), true))
                })
                .map_err(|_| DiscoveryError::Unavailable)?;
            (result, edit.published())
        } else {
            let view = super::codex_catalog(config, catalog.clone());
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
                retained: None,
            }));
        }
        slot.succeeded(expires_at);
        Ok(CatalogOutcome::Complete(Committed::Written(
            result.0, result.1,
        )))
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
    NativeSave,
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
                let generation = state.catalog.refresh.account_generation(id);
                (current.clone(), generation)
            };
            let projection = crate::modules::module_policy(state).account_projection(&config);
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
            let (source, plan) = if id == "@native" {
                let auth =
                    crate::services::accounts::native_auth_document(&state.backend.codex.auth_path);
                (
                    RefreshSource::native(state, config, base, client_version),
                    super::sources::native_plan(state, auth.as_ref()),
                )
            } else {
                let account = config["accounts"]
                    .as_array()
                    .and_then(|accounts| accounts.iter().find(|account| account["id"] == id))
                    .ok_or(CatalogRefreshError::Invalid(
                        "Subscription account is unavailable",
                    ))?;
                let source = RefreshSource::account(
                    state,
                    config,
                    account,
                    base,
                    client_version,
                    generation,
                    false,
                );
                (source, super::subscription_plan(&account["quota"]))
            };
            let source = source.ok_or(CatalogRefreshError::Invalid(
                "Subscription credentials are unavailable",
            ))?;
            let mut persisted = receipt.step("fetch_and_persist", || {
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
                        PersistError::NativeSave => CatalogRefreshError::NativeSave,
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
            let published = receipt.step("publish_catalog", || retry_catalog_publication(state));
            receipt.check("catalog_published", Some(published.is_ok()));
            super::sources::apply_plan(&mut persisted, plan);
            Ok(
                json!({"models":emp_codex::management_views::subscription_model_options(&persisted, false)}),
            )
        },
    )
}

#[cfg(all(test, unix))]
pub(super) mod tests;
