use crate::{INTERNAL_ERROR, rpc_error};
use emp_domain::model_values::is_concrete_reasoning_effort;
use emp_modules::{
    handshake::LegacyAeroPair,
    manifest::{
        catalog::ManagedRoute,
        settings::{NormalizeSettings, NormalizedSettings},
    },
    peer::ResponseError,
    team_hooks::HookInput,
};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Deserialize, Serialize)]
pub(crate) struct Profile {
    id: String,
    name: String,
    pub planner: Role,
    pub executor: Role,
    route_names: Vec<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Role {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

fn role(choice: &Value) -> Result<Role, ResponseError> {
    let model = choice["model"]
        .as_str()
        .filter(|model| !model.is_empty() && !model.starts_with("aero/"))
        .ok_or_else(|| rpc_error(400, "aero.choose_models"))?;
    let effort = match choice.get("effort") {
        None => None,
        Some(Value::String(effort)) if is_concrete_reasoning_effort(effort) => Some(effort.clone()),
        Some(_) => return Err(rpc_error(400, "aero.invalid_effort")),
    };
    Ok(Role {
        model: model.into(),
        effort,
    })
}

impl Profile {
    pub fn direct(&self) -> bool {
        self.planner.model == self.executor.model && self.planner.effort == self.executor.effort
    }

    pub fn matches(&self, model: &str) -> bool {
        self.routes()
            .any(|route| route == model || encoded(&route) == model)
    }

    fn routes(&self) -> impl Iterator<Item = String> + '_ {
        std::iter::once(format!("aero/{}", self.name)).chain(self.route_names.iter().cloned())
    }
}

pub(crate) fn legacy_pairs(profiles: Vec<Profile>) -> Vec<LegacyAeroPair> {
    profiles
        .into_iter()
        .filter(Profile::direct)
        .map(|Profile { id, name, .. }| LegacyAeroPair { id, name })
        .collect()
}

fn encoded(route: &str) -> String {
    const HEADER_ESCAPE: &AsciiSet = &CONTROLS.add(b'%');
    utf8_percent_encode(route, HEADER_ESCAPE).to_string()
}

fn owners(profiles: &[Profile], encode: bool) -> HashMap<String, HashSet<&str>> {
    let mut owners = HashMap::<_, HashSet<_>>::new();
    for profile in profiles {
        for route in profile.routes() {
            if encode {
                let name = encoded(&route);
                owners.entry(name).or_default().insert(profile.id.as_str());
            }
            owners.entry(route).or_default().insert(profile.id.as_str());
        }
    }
    owners
}

pub fn normalize(input: NormalizeSettings) -> Result<NormalizedSettings, ResponseError> {
    let raw = input
        .proposed
        .as_array()
        .ok_or_else(|| rpc_error(400, "aero_profiles must be a list"))?;
    let before: Vec<Profile> = serde_json::from_value(input.before)
        .map_err(|_| rpc_error(INTERNAL_ERROR, "Internal error"))?;
    let old: HashMap<_, _> = before
        .iter()
        .map(|profile| (profile.id.as_str(), profile))
        .collect();
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    let duplicate = || rpc_error(400, "aero.duplicate_name");
    let mut profiles = Vec::with_capacity(raw.len());
    for profile in raw {
        let id = profile["id"]
            .as_str()
            .filter(|id| id.starts_with("aero/") && (6..=128).contains(&id.len()))
            .ok_or_else(|| rpc_error(400, "Invalid aero profile ID"))?;
        let raw_name = profile["name"].as_str().unwrap_or_default();
        let name = raw_name.trim();
        if name.is_empty()
            || name.len() > 128
            || name.contains('/')
            || name.chars().any(char::is_control)
        {
            return Err(rpc_error(400, "aero.invalid_name"));
        }
        if !ids.insert(id) || !names.insert(name) {
            return Err(duplicate());
        }
        let planner = role(&profile["planner"])?;
        let executor = role(&profile["executor"])?;
        let mut route_names = match (old.get(id), profile.get("route_names")) {
            (Some(existing), _) => {
                let mut routes = existing.route_names.clone();
                if existing.name != raw_name {
                    routes.push(format!("aero/{}", existing.name));
                }
                routes
            }
            (None, Some(retained)) => serde_json::from_value(retained.clone()).map_err(|_| {
                if retained.is_array() {
                    rpc_error(400, "Invalid aero retained route")
                } else {
                    rpc_error(400, "aero route_names must be a list")
                }
            })?,
            (None, None) => Vec::new(),
        };
        if route_names
            .iter()
            .any(|route| !route.starts_with("aero/") || route.len() > 256)
        {
            return Err(rpc_error(400, "Invalid aero retained route"));
        }
        let mut seen = HashSet::new();
        route_names.retain(|route| seen.insert(route.clone()));
        profiles.push(Profile {
            id: id.into(),
            name: name.into(),
            planner,
            executor,
            route_names,
        });
    }
    if owners(&profiles, false).values().any(|ids| ids.len() > 1) {
        return Err(duplicate());
    }
    let previous = owners(&before, true);
    if owners(&profiles, true).iter().any(|(name, ids)| {
        ids.len() > 1 && !previous.get(name).is_some_and(|old| ids.is_subset(old))
    }) {
        return Err(duplicate());
    }
    Ok(NormalizedSettings {
        value: json!(profiles),
    })
}

#[derive(Deserialize)]
pub struct ProjectionInput {
    #[serde(default)]
    sources: Vec<Value>,
    own_settings: Option<Vec<Profile>>,
}

pub fn project(request: HookInput<ProjectionInput>) -> Value {
    let models: HashMap<_, _> = request
        .input
        .sources
        .iter()
        .filter_map(|model| Some((model["id"].as_str()?, model)))
        .collect();
    let add: Vec<_> = request.input.own_settings.unwrap_or_default().into_iter().map(|profile| {
        let id = format!("aero/{}", profile.name);
        let mut seen = HashSet::from([id.clone()]);
        let aliases: Vec<_> = profile.routes().flat_map(|route| {
            let encoded = encoded(&route);
            [route, encoded]
        }).filter(|alias| seen.insert(alias.clone())).collect();
        let sources = [profile.planner.model.as_str(), profile.executor.model.as_str()];
        let (model, management) = match sources.map(|source| models.get(source)) {
            [Some(planner), Some(executor)] => {
                let management = ManagedRoute {
                    display_name: format!("aero · {}", profile.name),
                    context_window: [planner, executor].into_iter()
                        .filter_map(|model| model["context_window"].as_u64()).min().unwrap_or(128000),
                };
                (Some(pair_model(&management, planner, executor)), Some(management))
            }
            _ => (None, None),
        };
        json!({
            "id": id, "owner": "aero", "model": model, "family_id": profile.id,
            "source_ids": sources, "aliases": aliases, "backend_route_id": profile.id, "management": management
        })
    }).collect();
    json!({"status": "claimed", "value": {"hide": [], "add": add}})
}

fn pair_model(management: &ManagedRoute, planner: &Value, executor: &Value) -> Value {
    let text = [json!("text")];
    let planner = planner["input_modalities"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&text);
    let executor = executor["input_modalities"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&text);
    let modalities: Vec<_> = planner
        .iter()
        .filter(|value| executor.contains(value))
        .collect();
    json!({
        "display_name": management.display_name,
        "description": "Orchestrator and executor through aero",
        "visibility": "list",
        "supported_in_api": true,
        "default_reasoning_level": null,
        "supported_reasoning_levels": [],
        "supports_reasoning_effort_updates": false,
        "supports_reasoning_summaries": false,
        "supports_reasoning_summary_parameter": false,
        "prefer_websockets": true,
        "use_responses_lite": false,
        "context_window": management.context_window,
        "max_context_window": management.context_window,
        "auto_compact_token_limit": null,
        "input_modalities": modalities,
        "service_tiers": [],
        "additional_speed_tiers": [],
        "upgrade": null,
        "availability_nux": null
    })
}
