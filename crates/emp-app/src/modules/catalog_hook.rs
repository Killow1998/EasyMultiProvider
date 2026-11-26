use super::{hooks::HookOperation, host::TEAM, planner};
use crate::app::ServerState;
use emp_codex::merged_catalog::CatalogOrigin;
use emp_modules::{
    manifest::HookPhase::ProjectCatalog,
    team_hooks::{CatalogEntry, CatalogProjection, CatalogSnapshot, CatalogSource},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(super) fn capture(state: &ServerState) -> Option<Arc<HookOperation>> {
    HookOperation::capture(
        &state.backend.modules.registry,
        &state.backend.diagnostics,
        None,
        None,
    )
    .filter(|operation| operation.has_phase(ProjectCatalog))
}

pub(super) fn project(
    state: &ServerState,
    operation: &HookOperation,
    config: &Value,
    catalog: &Value,
    origins: &BTreeMap<String, CatalogOrigin>,
) -> Option<(String, BTreeSet<String>, Vec<Value>)> {
    let models = catalog["models"].as_array().expect("catalog models");
    let profile = state.backend.team.profile().snapshot().ok();
    let shared_account = |id: &str| {
        emp_state::config::is_team_service_id(id)
            && config["accounts"]
                .as_array()
                .expect("accounts")
                .iter()
                .any(|account| account["id"] == id && account["workspace_shared"] == true)
    };
    let snapshot = CatalogSnapshot {
        entries: models
            .iter()
            .map(|model| {
                let id = model["slug"].as_str().expect("catalog slug");
                let mut stable_id = id;
                let (source, owned) = match origins.get(id) {
                    Some(CatalogOrigin::Native) => (CatalogSource::Native, false),
                    Some(CatalogOrigin::Account(id)) => {
                        (CatalogSource::Account(id.clone()), shared_account(id))
                    }
                    Some(CatalogOrigin::Provider(id)) => (
                        CatalogSource::Provider(id.clone()),
                        shared_account(id)
                            || (emp_state::config::is_team_service_id(id)
                                && profile
                                    .as_ref()
                                    .is_some_and(|profile| profile.imported.contains_key(id))),
                    ),
                    Some(CatalogOrigin::Aggregate) => (CatalogSource::Aggregate, false),
                    None => {
                        let name = id.strip_prefix("aero/").expect("Aero route");
                        let profile = config["aero_profiles"]
                            .as_array()
                            .expect("Aero profiles")
                            .iter()
                            .find(|profile| profile["name"] == name)
                            .expect("Aero route profile");
                        stable_id = profile["id"].as_str().expect("Aero profile id");
                        (CatalogSource::Aero, false)
                    }
                };
                CatalogEntry {
                    id: stable_id.into(),
                    source,
                    owner: owned.then(|| TEAM.into()),
                }
            })
            .collect(),
    };
    let ids: BTreeMap<_, _> = snapshot
        .entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry.owner.as_deref()))
        .collect();
    operation
        .dispatch(
            ProjectCatalog,
            || json!(snapshot),
            |module, reply: Value| {
                let CatalogProjection { hide, add } = planner::decode(reply).map_err(|_| ())?;
                let owner = module.id.as_ref();
                if !module.catalog
                    || ids.len() != models.len()
                    || hide
                        .iter()
                        .any(|id| ids.get(id.as_str()) != Some(&Some(owner)))
                {
                    return Err(());
                }
                let hide: BTreeSet<_> = hide.into_iter().collect();
                let mut used_ids: BTreeSet<_> = ids.keys().copied().collect();
                let mut added = Vec::new();
                for entry in &add {
                    if entry.owner != owner
                        || entry.id.trim().is_empty()
                        || !used_ids.insert(&entry.id)
                    {
                        return Err(());
                    }
                    let mut model = entry.model.clone();
                    model.insert("slug".into(), json!(entry.id));
                    added.push(Value::Object(model));
                }
                let retained: Vec<_> = models
                    .iter()
                    .filter(|model| !hide.contains(model["slug"].as_str().expect("catalog slug")))
                    .chain(&added)
                    .collect();
                let client = emp_state::config::client_catalog(config, json!({"models":retained}));
                let mut aliases = BTreeSet::new();
                for (index, model) in client["models"]
                    .as_array()
                    .expect("client models")
                    .iter()
                    .enumerate()
                {
                    if !aliases.insert(model["slug"].as_str().expect("client slug"))
                        && index >= retained.len() - added.len()
                    {
                        return Err(());
                    }
                }
                Ok(Some((owner.to_owned(), hide, added)))
            },
        )
        .ok()
        .flatten()
}
