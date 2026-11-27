use super::{super::legacy_v2::panel_factory, Module};
use serde_json::{Value, json};

pub(super) fn entry(module: Module, panel: Option<Value>) -> Value {
    let (copy_key, icon, toolbar) = match module {
        Module::Decision => ("modules.decision_api", "module-decision", None),
        Module::Gateway => ("modules.device_gateway", "module-gateway", None),
        Module::Aggregate => (
            "modules.aggregate_routing",
            "module-aggregate",
            Some((
                "model-routes",
                "catalog_aggregate_open",
                "aggregate.title",
                "aggregate",
            )),
        ),
        Module::Team => (
            "modules.team_workspace",
            "module-team",
            Some((
                "workspace",
                "team_workspace_open",
                "modules.team_workspace",
                "user",
            )),
        ),
        Module::Aero => (
            "modules.aero",
            "module-aero",
            Some(("model-routes", "aero_open", "modules.aero", "module-aero")),
        ),
    };
    let descriptor = panel.as_ref().unwrap_or(&Value::Null);
    let legacy = descriptor["format"] == "api2";
    let slot = if legacy {
        toolbar.map(|entry| entry.0)
    } else {
        descriptor["toolbar"].as_str()
    };
    let toolbar = slot.map(|slot| {
        let id = format!("{}_open", module.id());
        let (_, id, label, icon) = toolbar.unwrap_or(("", &id, copy_key, icon));
        json!({"slot":slot,"id":id,"label":label,"icon":icon})
    });
    let factory = if legacy { panel_factory(module) } else { None };
    let model_editor = descriptor["catalog_edit"] == true;
    let uninstall_impact = if module == Module::Team {
        "signs_out_and_removes_synced_credentials"
    } else {
        "keeps_data"
    };
    json!({"copy_key":copy_key,"icon":icon,"toolbar":toolbar,"factory":factory,
        "uninstall_impact":uninstall_impact,"refresh_config":matches!(module, Module::Aggregate | Module::Team | Module::Aero),
        "panel":panel,"model_editor":model_editor})
}
