use super::{hooks::HookOperation, host::TEAM, legacy_v2::aero, planner};
use crate::app::ServerState;
use emp_codex::{management_views::api_visible, merged_catalog::CatalogOrigin};
use emp_modules::manifest::{
    HookPhase::ProjectCatalog,
    catalog::{
        CatalogAddition, CatalogEntry, CatalogInput, CatalogProjection, CatalogSnapshot,
        CatalogSource, ManagedRoute,
    },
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

#[derive(Default)]
pub(crate) struct CatalogDelta {
    hidden: BTreeSet<String>,
    added: Vec<CatalogAddition>,
    routes: BTreeMap<String, usize>,
    backends: BTreeMap<Arc<str>, (Arc<super::registry::ActiveModule>, Option<Value>)>,
}

impl CatalogDelta {
    pub(crate) fn resolve<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        match self.route(name) {
            Some(entry) if entry.backend_route_id.is_some() => {
                entry.model.as_ref().map(|_| entry.id.as_str())
            }
            _ => Some(name),
        }
    }

    pub(super) fn route(&self, name: &str) -> Option<&CatalogAddition> {
        self.routes.get(name).map(|index| &self.added[*index])
    }

    pub(super) fn backend(
        &self,
        owner: &str,
    ) -> Option<(&super::registry::ActiveModule, Option<&Value>)> {
        let (module, settings) = self.backends.get(owner)?;
        Some((module, settings.as_ref()))
    }

    pub(super) fn apply(&self, catalog: &mut Value) {
        let models = catalog["models"].as_array_mut().expect("catalog models");
        models.retain(|model| {
            model["slug"]
                .as_str()
                .is_none_or(|slug| !self.hidden.contains(slug))
        });
        models.extend(
            self.added
                .iter()
                .filter_map(|entry| entry.model.clone().map(Value::Object)),
        );
    }

    pub(super) fn apply_management(
        &self,
        config: &Value,
        public: &mut Value,
        catalog: &mut Value,
        projected: bool,
    ) {
        for entry in &self.added {
            if let (Some(family), Some(view)) = (&entry.family_id, &entry.management)
                && (!projected || entry.model.is_some())
            {
                append_managed_route(
                    public,
                    &entry.owner,
                    family,
                    &entry.id,
                    view,
                    json!(entry.source_ids),
                );
            }
        }
        if projected {
            self.apply(catalog);
            let ordinary = self
                .added
                .iter()
                .filter(|entry| entry.backend_route_id.is_none())
                .filter_map(|entry| {
                    Some((entry.owner.clone(), Value::Object(entry.model.clone()?)))
                })
                .collect::<Vec<_>>();
            emp_codex::management_views::project_catalog(
                config,
                public,
                catalog,
                &self.hidden,
                &ordinary,
            );
        }
    }
}

pub(super) fn append_managed_route(
    public: &mut Value,
    owner: &str,
    family: &str,
    id: &str,
    view: &ManagedRoute,
    sources: Value,
) {
    let ManagedRoute {
        display_name,
        context_window,
    } = view;
    public["catalog_models"]
        .as_array_mut()
        .expect("model views")
        .push(json!({
            "id":id,"family_id":family,"source_id":family,"source_type":owner,
            "display_name":display_name,"default_display_name":display_name,
            "context_window":context_window,"reasoning_levels":[],"family_verified":true,
            "ultra_reasoning_levels":[],"ultra_default_effort":null,
        }));
    public["catalog_families"].as_array_mut().expect("family views").push(json!({
        "id":family,"display_name":display_name,"default_display_name":display_name,
        "context_window":context_window,"routes":[{"id":id,"source_id":family,"source_type":owner,"sources":sources}],
        "presentation":{"catalog_alias":"","show_context":true,"reasoning_summary":"auto"},
    }));
}

pub(super) fn project(
    state: &ServerState,
    operation: &HookOperation,
    config: &Value,
    permissions: &Value,
    catalog: &Value,
    origins: &BTreeMap<String, CatalogOrigin>,
    management: Option<&Value>,
) -> CatalogDelta {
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
                    let profile = config["aero_profiles"].as_array().expect("Aero profiles")
                        .iter().find(|profile| profile["name"] == name).expect("Aero route profile");
                    (profile["id"].as_str().expect("Aero profile id"), CatalogSource::Aero)
                }
            };
            let owner = matches!(&source, CatalogSource::Account(id) | CatalogSource::Provider(id) if shared(id))
                .then_some(TEAM);
            ids.insert(id, (*model, owner));
            CatalogEntry { id: id.into(), source, owner: owner.map(str::to_owned) }
        }).collect(),
    };
    let client = client_catalog(
        config,
        json!({"models":valid.iter().map(|model|
        json!({"slug":model["slug"]})).collect::<Vec<_>>()}),
    );
    let base_aliases: Vec<_> = valid
        .iter()
        .zip(client["models"].as_array().expect("client models"))
        .filter_map(|(model, client)| Some((model["slug"].as_str()?, client["slug"].as_str()?)))
        .collect();
    let mut delta = CatalogDelta::default();
    let mut team_projected = false;
    let mut aero_projected = false;
    operation.collect(
        ProjectCatalog,
        |module| {
            json!(CatalogInput {
                snapshot: snapshot.clone(),
                sources: if module.settings.is_some() {
                    let source = |model: &Value, key: &str| json!({
                        "id":model[key],
                        "context_window":model["context_window"],
                        "input_modalities":model["input_modalities"],
                    });
                    match management {
                        Some(views) => views.as_array().expect("model views")
                            .iter().map(|view| source(view, "id")).collect(),
                        None => valid.iter().map(|model| source(model, "slug")).collect(),
                    }
                } else {
                    Vec::new()
                },
                own_settings: module.settings.map(|settings| settings.value(config)),
            })
        },
        |module, reply: Value| {
            let CatalogProjection { hide, add } = planner::decode(reply).map_err(|_| ())?;
            let owner = module.id.as_ref();
            if !module.catalog
                || ids.len() != snapshot.entries.len()
                || hide
                    .iter()
                    .any(|id| !matches!(ids.get(id.as_str()), Some((_, Some(entry_owner))) if *entry_owner == owner))
                || add.iter().any(|entry| entry.owner != owner)
            {
                return Err(());
            }
            let hide: BTreeSet<_> = hide.iter().map(|id|
                ids[id.as_str()].0["slug"].as_str().expect("validated catalog slug")).collect();
            let mut names = BTreeMap::new();
            let mut additions = Vec::new();
            let occupied = |name: &str| {
                ids.contains_key(name) || !aero::route_available(config, name)
                    || base_aliases.iter().any(|(slug, alias)| *slug == name || *alias == name)
            };
            let legacy_names = !aero_projected && module.settings.is_none();
            let conflicts = |name: &str| {
                ids.contains_key(name)
                    || (legacy_names && aero::profile(config, name).is_some())
                    || delta.routes.contains_key(name)
                    || base_aliases.iter().any(|(slug, alias)| {
                        *alias == name && !hide.contains(slug) && !delta.hidden.contains(*slug)
                    })
            };
            for mut entry in add {
                let canonical_exists = ids.contains_key(entry.id.as_str());
                let (reserved, conflict) = reserve_addition(
                    &mut entry, config, &names, canonical_exists, occupied, conflicts,
                )?;
                if let Some(name) = conflict {
                    state.backend.diagnostics.journal.event(
                        "warning", "catalog_name_conflict",
                        &json!({"module_id":owner,"id":entry.id,"name":name}),
                    );
                }
                if !reserved.is_empty() {
                    let index = delta.added.len() + additions.len();
                    names.extend(reserved.into_iter().map(|name| (name, index)));
                    additions.push(entry);
                }
            }
            team_projected |= owner == TEAM;
            aero_projected |= module.settings.is_some();
            delta.hidden.extend(hide.into_iter().map(str::to_owned));
            delta.routes.extend(names);
            delta.added.extend(additions);
            if !module.backends.is_empty() {
                delta.backends.insert(module.id.clone(), (
                    operation.generation(owner).expect("projecting module").clone(),
                    module.settings.map(|section| section.value(config)),
                ));
            }
            Ok(())
        },
    );
    if team_projects(operation) && !team_projected {
        let unavailable = profile.unavailable_providers(true, config);
        delta.hidden.extend(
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
    if management.is_some() {
        return delta;
    }
    for entry in &mut delta.added {
        let model = entry.model.take();
        if entry
            .source_ids
            .iter()
            .any(|id| delta.hidden.contains(id) || !ids.contains_key(id.as_str()))
        {
            continue;
        }
        if let Some(fields) = model {
            let mut model = entry
                .source_ids
                .first()
                .map_or_else(serde_json::Map::new, |id| {
                    ids[id.as_str()]
                        .0
                        .as_object()
                        .expect("catalog model")
                        .clone()
                });
            model.extend(fields);
            model.insert("slug".into(), json!(entry.id));
            let model = Value::Object(model);
            if api_visible(&model) {
                let Value::Object(model) = model else {
                    unreachable!()
                };
                entry.model = Some(model);
            }
        }
    }
    delta
}

fn reserved_names(entry: &CatalogAddition, config: &Value) -> BTreeSet<String> {
    let client = client_catalog(config, json!({"models":[{"slug":entry.id}]}));
    let alias = client["models"][0]["slug"].as_str().expect("client slug");
    std::iter::once(entry.id.clone())
        .chain(std::iter::once(alias.to_owned()))
        .chain(entry.aliases.iter().cloned())
        .collect()
}

/// An ordinary contribution that collides rejects its module's whole
/// projection. An executable contribution degrades on its own: a taken route
/// keeps only its free retained names, so one legacy name ambiguity cannot
/// remove the module's unrelated routes.
fn reserve_addition(
    entry: &mut CatalogAddition,
    config: &Value,
    pending: &BTreeMap<String, usize>,
    canonical_exists: bool,
    occupied: impl Fn(&str) -> bool,
    conflicts: impl Fn(&str) -> bool,
) -> Result<(BTreeSet<String>, Option<String>), ()> {
    let mut names = reserved_names(entry, config);
    let clashes = |name: &str| {
        conflicts(name) || resolve_client_model(config, name).is_some_and(|id| entry.id != id)
    };
    if entry.backend_route_id.is_none() {
        if canonical_exists
            || names
                .iter()
                .any(|name| clashes(name) || pending.contains_key(name))
        {
            return Err(());
        }
        return Ok((names, None));
    }
    if canonical_exists || occupied(&entry.id) || pending.contains_key(&entry.id) {
        entry.model = None;
        entry.management = None;
    }
    names.retain(|name| !occupied(name));
    if let Some(name) = names.iter().find(|name| clashes(name)) {
        return Ok((BTreeSet::new(), Some(name.clone())));
    }
    let mut conflict = canonical_exists.then(|| entry.id.clone());
    names.retain(|name| {
        let taken = pending.contains_key(name);
        if taken {
            conflict.get_or_insert_with(|| name.clone());
        }
        !taken
    });
    Ok((names, conflict))
}
