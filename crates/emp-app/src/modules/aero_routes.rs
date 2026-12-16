use serde_json::Value;

fn route_name(profile: &Value) -> String {
    format!(
        "aero/{}",
        profile["name"].as_str().expect("normalized aero name")
    )
}

pub(in crate::modules) fn profile<'a>(config: &'a Value, model: &str) -> Option<&'a Value> {
    let matches =
        |route: &str| route == model || emp_state::config::client_model_id(route).as_ref() == model;
    let profile = config["aero_profiles"].as_array()?.iter().find(|profile| {
        matches(&route_name(profile))
            || profile["route_names"]
                .as_array()
                .expect("normalized aero aliases")
                .iter()
                .any(|route| matches(route.as_str().expect("normalized aero alias")))
    })?;
    route_available(config, model).then_some(profile)
}

pub(in crate::modules) fn route_available(config: &Value, model: &str) -> bool {
    let existing = emp_state::config::resolve_client_model(config, model);
    let existing = existing.as_deref().unwrap_or(model);
    matches!(
        emp_domain::resolve_route_without_catalog(config, existing),
        Err(emp_domain::RouteResolutionError::UnknownModel(_))
    ) && !config["model_groups"]
        .as_array()
        .is_some_and(|groups| groups.iter().any(|group| group["id"] == existing))
}

pub(super) fn validate_update(
    previous: &Value,
    updated: &Value,
    read_catalog: impl FnOnce() -> Value,
) -> Result<(), String> {
    let Some(profiles) = updated["aero_profiles"]
        .as_array()
        .filter(|profiles| !profiles.is_empty())
    else {
        return Ok(());
    };
    let catalog = read_catalog();
    let visible_catalog = emp_state::config::client_catalog(updated, catalog.clone());
    for profile in profiles {
        let previous = previous["aero_profiles"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|old| old["id"] == profile["id"]);
        for role in ["planner", "executor"] {
            if previous.is_some_and(|old| old[role] == profile[role]) {
                continue;
            }
            if !catalog["models"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|model| model["slug"] == profile[role]["model"])
            {
                return Err("aero.choose_models".into());
            }
        }
        if catalog["models"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(visible_catalog["models"].as_array().into_iter().flatten())
            .any(|model| {
                model["slug"] == route_name(profile)
                    || profile["route_names"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|route| model["slug"] == *route)
            })
        {
            return Err("aero.duplicate_name".into());
        }
    }
    Ok(())
}
