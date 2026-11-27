use emp_modules::Module;
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Serialize)]
struct Toolbar {
    slot: &'static str,
    id: &'static str,
    label: &'static str,
    icon: &'static str,
}

pub(crate) fn entry(module: Module, panel: Option<Value>) -> Value {
    let (copy_key, icon, toolbar, factory) = match module {
        Module::Decision => (
            "modules.decision_api",
            "module-decision",
            None,
            Some("createDecisionSettings"),
        ),
        Module::Gateway => (
            "modules.device_gateway",
            "module-gateway",
            None,
            Some("createGatewaySettings"),
        ),
        Module::Aggregate => (
            "modules.aggregate_routing",
            "module-aggregate",
            Some(Toolbar {
                slot: "model-routes",
                id: "catalog_aggregate_open",
                label: "aggregate.title",
                icon: "aggregate",
            }),
            Some("createAggregateSettings"),
        ),
        Module::Team => (
            "modules.team_workspace",
            "module-team",
            Some(Toolbar {
                slot: "workspace",
                id: "team_workspace_open",
                label: "modules.team_workspace",
                icon: "user",
            }),
            None,
        ),
        Module::Aero => (
            "modules.aero",
            "module-aero",
            Some(Toolbar {
                slot: "model-routes",
                id: "aero_open",
                label: "modules.aero",
                icon: "module-aero",
            }),
            Some("createAeroSettings"),
        ),
    };
    let descriptor = panel.as_ref().unwrap_or(&Value::Null);
    let legacy = descriptor["format"] == "api2";
    let toolbar = if legacy {
        json!(toolbar)
    } else if let Some(slot) = descriptor["toolbar"].as_str() {
        let mut entry = toolbar.map_or_else(
            || json!({"id":format!("{}_open",module.id()),"label":copy_key,"icon":icon}),
            |entry| json!(entry),
        );
        entry["slot"] = json!(slot);
        entry
    } else {
        Value::Null
    };
    let factory = factory.filter(|_| legacy);
    let model_editor = descriptor["catalog_edit"] == true;
    json!({"copy_key":copy_key,"icon":icon,"toolbar":toolbar,"factory":factory,
        "panel":panel,"model_editor":model_editor})
}
