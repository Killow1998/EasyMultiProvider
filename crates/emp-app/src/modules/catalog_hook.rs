use super::{aero_routes as aero, hooks::HookOperation, host::TEAM, planner};
use crate::{app::ServerState, services::catalog::CatalogOutcome};
use emp_codex::{management_views::api_visible, merged_catalog::CatalogOrigin};
use emp_modules::manifest::catalog::{
    CatalogAddition, CatalogEntry, CatalogInput, CatalogProjection, CatalogSnapshot, CatalogSource,
    ManagedRoute,
};
use emp_state::config::{client_catalog, resolve_client_model};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Clone, Default)]
pub(crate) struct CatalogDelta {
    hidden: BTreeSet<String>,
    added: Arc<[CatalogAddition]>,
    ordinary: usize,
    pub(crate) expires_at: Option<i64>,
    pub(crate) outcome: CatalogOutcome,
    routes: BTreeMap<String, usize>,
    unpublished: BTreeSet<String>,
    backends: BTreeMap<Arc<str>, (Arc<super::registry::ActiveModule>, Option<Value>)>,
}

impl CatalogDelta {
    pub(crate) fn expired(&self, state: &ServerState) -> bool {
        self.expires_at
            .is_some_and(|expiry| expiry as f64 <= state.lifecycle.test_hooks.catalog_now())
    }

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

    pub(crate) fn unpublished_backend(&self, name: &str) -> bool {
        self.unpublished.contains(name)
    }

    pub(crate) fn mark_unpublished(&mut self, published: Option<&Self>) {
        self.unpublished = self
            .routes
            .iter()
            .filter_map(|(name, index)| {
                let entry = &self.added[*index];
                entry.backend_route_id.as_ref()?;
                let prior = published.and_then(|published| {
                    let route = published.route(name)?;
                    let (old, _) = published.backend(&route.owner)?;
                    let (current, _) = self.backend(&entry.owner)?;
                    (std::ptr::eq(old, current) && route.model.is_some()).then_some(route)
                });
                let confirmed = entry.model.is_some()
                    && prior.is_some_and(|route| {
                        entry.backend_route_id == route.backend_route_id
                            && entry.source_ids == route.source_ids
                    });
                (!confirmed).then(|| name.clone())
            })
            .collect();
    }

    pub(crate) fn retain_published(self, published: &Self, catalog: &mut Value) -> Self {
        let mut retained = published.clone();
        let hidden = |entry: &CatalogAddition| {
            self.hidden.contains(&entry.id)
                || entry.source_ids.iter().any(|id| self.hidden.contains(id))
        };
        retained
            .routes
            .retain(|_, index| !hidden(&published.added[*index]));
        catalog["models"]
            .as_array_mut()
            .expect("catalog models")
            .retain(|model| {
                model["slug"].as_str().is_none_or(|slug| {
                    !self.hidden.contains(slug)
                        && published.route(slug).is_none_or(|entry| !hidden(entry))
                })
            });
        let mut unpublished = self.routes;
        unpublished.retain(|name, index| {
            self.added[*index].backend_route_id.is_some() && !retained.routes.contains_key(name)
        });
        retained.unpublished = unpublished.into_keys().collect();
        retained
    }

    fn additions(&self) -> impl Iterator<Item = &CatalogAddition> {
        let (ordinary, aero) = self.added.split_at(self.ordinary);
        aero.iter().chain(ordinary)
    }

    pub(crate) fn apply(&self, catalog: &mut Value) {
        let models = catalog["models"].as_array_mut().expect("catalog models");
        models.extend(
            self.additions()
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
        for entry in self.additions() {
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
    initial: (&Value, &BTreeMap<String, CatalogOrigin>),
    (permissions, management, team_projection): (&Value, Option<&Value>, bool),
    mut rebuild: impl FnMut(&BTreeSet<String>) -> Value,
    deadline: Option<std::time::Instant>,
) -> (Option<Value>, CatalogDelta) {
    let (catalog, origins) = initial;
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
    let mut catalog_additions = Vec::new();
    let mut team_accepted = false;
    let mut rebuilt = None;
    for settings in [false, true] {
        if settings {
            if team_projection && !team_accepted {
                let unavailable = profile.unavailable_providers(true, config);
                delta
                    .hidden
                    .extend(snapshot.entries.iter().filter_map(|entry| {
                        let (CatalogSource::Account(id) | CatalogSource::Provider(id)) =
                            &entry.source
                        else {
                            return None;
                        };
                        (unavailable.contains(&id.as_str())
                            || permissions
                                .get(id)
                                .is_some_and(|permission| permission["available"] != true))
                        .then(|| entry.id.clone())
                    }));
            }
            rebuilt = (!delta.hidden.is_empty()).then(|| rebuild(&delta.hidden));
            delta.ordinary = catalog_additions.len();
        }
        let result = operation.collect(
            settings,
            deadline,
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
                            None => rebuilt.as_ref().unwrap_or(catalog)["models"].as_array().expect("catalog models")
                                .iter().filter(|model| model["slug"].is_string())
                                .map(|model| source(model, "slug")).collect(),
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
                let conflicts = |name: &str| {
                    ids.contains_key(name)
                        || (module.settings.is_none() && aero::profile(config, name).is_some())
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
                        let index = catalog_additions.len() + additions.len();
                        names.extend(reserved.into_iter().map(|name| (name, index)));
                        additions.push(entry);
                    }
                }
                if owner == TEAM {
                    team_accepted = true;
                }
                delta.hidden.extend(hide.into_iter().map(str::to_owned));
                delta.routes.extend(names);
                catalog_additions.extend(additions);
                if !module.backends.is_empty() {
                    delta.backends.insert(module.id.clone(), (
                        operation.generation(owner).expect("projecting module").clone(),
                        module.settings.map(|section| section.value(config)),
                    ));
                }
                Ok(())
            },
        );
        match result {
            Err(super::hooks::Failure::Unavailable) => delta.outcome = CatalogOutcome::Unavailable,
            Err(_) if delta.outcome == CatalogOutcome::Complete(()) => {
                delta.outcome = CatalogOutcome::Pending
            }
            _ => {}
        }
    }
    if management.is_some() {
        delta.added = catalog_additions.into();
        return (rebuilt, delta);
    }
    let sources = rebuilt.as_ref().unwrap_or(catalog)["models"]
        .as_array()
        .expect("catalog models");
    let source = |id: &str| {
        let slug = &ids.get(id)?.0["slug"];
        sources.iter().find(|model| model["slug"] == *slug)
    };
    for entry in &mut catalog_additions {
        let model = entry.model.take();
        if entry.source_ids.iter().any(|id| source(id).is_none()) {
            entry.management = None;
            continue;
        }
        if let Some(fields) = model {
            let mut model = entry
                .source_ids
                .first()
                .map_or_else(serde_json::Map::new, |id| {
                    source(id)
                        .expect("validated source")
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
    delta.added = catalog_additions.into();
    (rebuilt, delta)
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
