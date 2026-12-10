//! Selecting discovered models commits their config and generated catalog together.
use super::{
    CatalogOutcome, DiscoveryError,
    accounts::{CatalogPublication, Committed},
    generated_catalog_path, server_catalog_with_routes,
};
use crate::app::ServerState;
use crate::services::configuration::ChangeError;
use emp_state::discovery_merge::{SelectedModels, merge_model_selection};
use serde_json::Value;
use std::path::PathBuf;

pub(super) struct ModelSelection {
    pub(super) available: usize,
    pub(super) added: usize,
    pub(super) hidden: usize,
    pub(super) catalog_path: PathBuf,
    pub(super) model_count: usize,
}

pub(super) fn select_models(
    state: &ServerState,
    provider_id: &str,
    discovered: &[Value],
    selected: Option<Result<SelectedModels, emp_state::ConfigError>>,
    expected_provider: &Value,
) -> Result<ModelSelection, DiscoveryError> {
    let configuration = &state.backend.configuration;
    let selected = selected.transpose().map_err(ChangeError::invalid)?;
    let catalog_path = generated_catalog_path(state);
    for _ in 0..3 {
        let publication = CatalogPublication::begin(state)
            .filter(CatalogPublication::current)
            .ok_or(ChangeError::Unavailable)?;
        let snapshot = configuration
            .published()
            .map_err(|_| ChangeError::Unavailable)?;
        if !super::provider_models::unchanged(state, &snapshot, expected_provider) {
            return Err(DiscoveryError::Invalid(
                "Service changed; update the model list".into(),
            ));
        }
        let merged = merge_model_selection(
            &snapshot,
            provider_id,
            discovered,
            selected.as_ref(),
            &emp_state::observed_at_now(),
            configuration.official_models,
        )
        .map_err(ChangeError::invalid)?;
        let (catalog, routes) = server_catalog_with_routes(state, &merged.config);
        let mut config = configuration.edit().map_err(|_| ChangeError::Unavailable)?;
        match publication.commit(
            &catalog_path,
            catalog,
            routes,
            &snapshot,
            Some((&mut config, &snapshot, &merged.config)),
        )? {
            CatalogOutcome::Complete(Committed::Written(model_count, _)) => {
                return Ok(ModelSelection {
                    available: merged.available,
                    added: merged.added,
                    hidden: merged.hidden,
                    catalog_path,
                    model_count,
                });
            }
            CatalogOutcome::Pending | CatalogOutcome::Unavailable => {
                return Err(DiscoveryError::Unavailable);
            }
            CatalogOutcome::Complete(Committed::Expired | Committed::Superseded) => {}
        }
    }
    Err(DiscoveryError::CatalogConflict)
}
