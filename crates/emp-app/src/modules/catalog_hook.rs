use super::{hooks::HookOperation, host::TEAM, planner};
use crate::app::ServerState;
use emp_codex::{management_views::api_visible, merged_catalog::CatalogOrigin};
use emp_modules::{
    manifest::HookPhase::ProjectCatalog,
    team_hooks::{CatalogEntry, CatalogProjection, CatalogSnapshot, CatalogSource},
};
use emp_state::config::{client_catalog, resolve_client_model};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(super) fn capture(state: &ServerState) -> Option<Arc<HookOperation>> {
    HookOperation::from_snapshot(
        state.backend.modules.registry.hooks().0,
        &state.backend.diagnostics,
        None,
        None,
    )
    .filter(|operation| operation.has_phase(ProjectCatalog))
}

pub(super) fn team_projects(operation: &HookOperation) -> bool {
    operation
        .module(TEAM)
        .is_some_and(|module| module.catalog && module.hooks.contains(&ProjectCatalog))
}

pub(super) fn project<'a>(
    state: &ServerState,
    operation: &HookOperation,
    config: &'a Value,
    permissions: &Value,
    catalog: &Value,
    origins: &BTreeMap<String, CatalogOrigin>,
    unavailable: impl FnOnce() -> Vec<&'a str>,
) -> (BTreeSet<String>, Vec<(String, Value)>) {
    let models = catalog["models"].as_array().expect("catalog models");
    let profile = state.backend.team.profile();
    let stored = profile.snapshot().ok();
    let shared = |id: &str| {
        emp_state::config::is_team_service_id(id)
            && (profile.configured_shares.contains(id)
                || config["accounts"]
                    .as_array()
                    .expect("accounts")
                    .iter()
                    .any(|account| account["id"] == id && account["workspace_shared"] == true)
                || stored
                    .as_ref()
                    .is_some_and(|profile| profile.imported.contains_key(id)))
    };
    let valid: Vec<_> = models
        .iter()
        .filter(|model| model["slug"].is_string())
        .collect();
    if valid.len() != models.len() {
        state.backend.diagnostics.journal.event(
            "warning",
            "catalog_invalid_slug",
            &json!({"count": models.len() - valid.len()}),
        );
    }
    let mut ids = BTreeMap::new();
    let snapshot = CatalogSnapshot {
        entries: valid.iter().map(|model| {
            let slug = model["slug"].as_str().expect("validated catalog slug");
            let (id, source) = match origins.get(slug) {
                Some(CatalogOrigin::Native) => (slug, CatalogSource::Native),
                Some(CatalogOrigin::Account(id)) => (slug, CatalogSource::Account(id.clone())),
                Some(CatalogOrigin::Provider(id)) => (slug, CatalogSource::Provider(id.clone())),
                Some(CatalogOrigin::Aggregate) => (slug, CatalogSource::Aggregate),
                None => {
                    let name = slug.strip_prefix("aero/").expect("Aero route");
                    let profile = config["aero_profiles"]
                        .as_array()
                        .expect("Aero profiles")
                        .iter()
                        .find(|profile| profile["name"] == name)
                        .expect("Aero route profile");
                    (profile["id"].as_str().expect("Aero profile id"), CatalogSource::Aero)
                }
            };
            let owner = matches!(&source, CatalogSource::Account(id) | CatalogSource::Provider(id) if shared(id))
                .then_some(TEAM);
            ids.insert(id, (slug, owner));
            CatalogEntry { id: id.into(), source, owner: owner.map(str::to_owned) }
        }).collect(),
    };
    let client = client_catalog(config, json!({"models":valid}));
    let base_aliases: Vec<_> = valid
        .iter()
        .zip(client["models"].as_array().expect("client models"))
        .filter_map(|(model, client)| Some((model["slug"].as_str()?, client["slug"].as_str()?)))
        .collect();
    let mut hidden = BTreeSet::new();
    let mut added = Vec::new();
    let mut contributed_ids = BTreeSet::new();
    let mut contributed_aliases = BTreeSet::new();
    let mut team_projected = false;
    operation.collect(
        ProjectCatalog,
        || json!(snapshot),
        |module, reply: Value| {
            let CatalogProjection { hide, add } = planner::decode(reply).map_err(|_| ())?;
            let owner = module.id.as_ref();
            if !module.catalog
                || ids.len() != snapshot.entries.len()
                || hide
                    .iter()
                    .any(|id| !matches!(ids.get(id.as_str()), Some((_, Some(entry_owner))) if *entry_owner == owner))
            {
                return Err(());
            }
            let hide: BTreeSet<_> = hide.iter().map(|id| ids[id.as_str()].0).collect();
            let mut delta_ids = BTreeSet::new();
            let mut additions = Vec::new();
            for entry in add {
                if entry.owner != owner
                    || entry.id.trim().is_empty()
                    || ids.contains_key(entry.id.as_str())
                    || contributed_ids.contains(&entry.id)
                    || !delta_ids.insert(entry.id.clone())
                {
                    return Err(());
                }
                let mut model = entry.model;
                model.insert("slug".into(), json!(entry.id));
                additions.push(Value::Object(model));
            }
            let client = client_catalog(config, json!({"models":additions}));
            let mut delta_aliases = BTreeSet::new();
            for (model, client) in additions
                .iter()
                .zip(client["models"].as_array().expect("client models"))
            {
                let alias = client["slug"].as_str().expect("validated client slug");
                let slug = model["slug"].as_str().expect("validated catalog slug");
                if resolve_client_model(config, alias).is_some_and(|id| slug != id)
                    || super::legacy_v2::aero::profile(config, alias).is_some()
                    || (slug != alias && super::legacy_v2::aero::profile(config, slug).is_some())
                    || contributed_aliases.contains(alias)
                    || base_aliases.iter().any(|(slug, name)| {
                        *name == alias && !hide.contains(slug) && !hidden.contains(*slug)
                    })
                    || !delta_aliases.insert(alias.to_owned())
                {
                    return Err(());
                }
            }
            team_projected |= owner == TEAM;
            hidden.extend(hide.into_iter().map(str::to_owned));
            contributed_ids.extend(delta_ids);
            contributed_aliases.extend(delta_aliases);
            added.extend(
                additions
                    .into_iter()
                    .filter(api_visible)
                    .map(|model| (owner.to_owned(), model)),
            );
            Ok(())
        },
    );
    if team_projects(operation) && !team_projected {
        let unavailable = unavailable();
        hidden.extend(
            snapshot
                .entries
                .iter()
                .zip(&valid)
                .filter_map(|(entry, model)| {
                    let (CatalogSource::Account(id) | CatalogSource::Provider(id)) = &entry.source
                    else {
                        return None;
                    };
                    let denied = unavailable.contains(&id.as_str())
                        || permissions
                            .get(id)
                            .is_some_and(|permission| permission["available"] != true);
                    denied.then(|| {
                        model["slug"]
                            .as_str()
                            .expect("validated catalog slug")
                            .to_owned()
                    })
                }),
        );
    }
    (hidden, added)
}
