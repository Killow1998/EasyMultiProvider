use serde_json::{Value, json};

pub(super) fn entry(module: &str, panel: Option<Value>) -> Value {
    let (copy_key, icon, toolbar) = match module {
        "decision" => ("modules.decision_api", "module-decision", None),
        "gateway" => ("modules.device_gateway", "module-gateway", None),
        "aggregate" => (
            "modules.aggregate_routing",
            "module-aggregate",
            Some((
                "model-routes",
                "catalog_aggregate_open",
                "aggregate.title",
                "aggregate",
            )),
        ),
        "team" => (
            "modules.team_workspace",
            "module-team",
            Some((
                "workspace",
                "team_workspace_open",
                "modules.team_workspace",
                "user",
            )),
        ),
        "aero" => (
            "modules.aero",
            "module-aero",
            Some(("model-routes", "aero_open", "modules.aero", "module-aero")),
        ),
        _ => unreachable!("official module"),
    };
    let descriptor = panel.as_ref().unwrap_or(&Value::Null);
    let toolbar = descriptor["toolbar"].as_str().map(|slot| {
        let id = format!("{}_open", module);
        let (_, id, label, icon) = toolbar.unwrap_or(("", &id, copy_key, icon));
        json!({"slot":slot,"id":id,"label":label,"icon":icon})
    });
    let model_editor = descriptor["catalog_edit"] == true;
    let uninstall_impact = if module == "team" {
        "signs_out_and_removes_synced_credentials"
    } else {
        "keeps_data"
    };
    json!({"copy_key":copy_key,"icon":icon,"toolbar":toolbar,
        "uninstall_impact":uninstall_impact,"refresh_config":matches!(module, "aggregate" | "team" | "aero"),
        "panel":panel,"model_editor":model_editor})
}
