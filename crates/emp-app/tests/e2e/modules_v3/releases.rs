use super::{
    MODS, configure_side,
    fixture::{sideband, v2, v2_release, v3_release},
    install, save, status,
};
use crate::support::{
    Emp, Workspace,
    modules::{BuiltModule, Fault, ModuleRelease},
};
use serde_json::{Value, json};
use std::{fs, net::TcpListener};

fn launch(workspace: &Workspace, release: &ModuleRelease) -> (Emp, TcpListener) {
    let side = sideband();
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    configure_side(&mut command, &side);
    release.configure_command(&mut command);
    (Emp::spawn(command), side)
}

fn offer(emp: &Emp) -> Value {
    let response = emp.post(MODS, &json!({"action":"check_updates"}));
    assert_eq!(response.status, 200, "{}", response.text());
    let updates = response.json()["updates"].clone();
    assert_eq!(updates.as_array().unwrap().len(), 1, "{updates}");
    assert_eq!(updates[0]["id"], "gateway");
    updates[0].clone()
}

fn api3(workspace: &Workspace, mode: &str, version: &str) -> (BuiltModule, Value) {
    let artifact = v3_release(workspace, "gateway", mode, version);
    let digest = artifact["digest"].as_str().unwrap();
    let path = workspace
        .root
        .join(format!("state/modules/gateway-{digest}"));
    (
        BuiltModule::from_api3_binary(&path, "gateway", version),
        artifact,
    )
}

fn api2_update(workspace: &Workspace) -> BuiltModule {
    let artifact = v2_release(workspace, "gateway", false, "2.1.0");
    let digest = artifact["digest"].as_str().unwrap();
    BuiltModule::from_binary(
        &workspace
            .root
            .join(format!("state/modules/gateway-{digest}")),
        "gateway",
    )
}

fn installed(workspace: &Workspace) -> Value {
    let raw = fs::read(workspace.root.join("state/modules/modules.json")).unwrap();
    serde_json::from_slice::<Value>(&raw).unwrap()["gateway"].clone()
}

#[test]
fn serving_api3_quotes_api3_and_replaces_previous_with_the_serving_artifact() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    let (_, failed) = api3(&workspace, "missing-capability", "3.3.0");
    let (_, serving) = api3(&workspace, "valid", "3.1.0");
    let (next, artifact) = api3(&workspace, "valid", "3.2.0");
    let mut record = install(Some(&api2), Some(&failed));
    record["by_host_api"]["3"]["previous"] = serving.clone();
    save(&workspace, &json!({"gateway":record}));
    let release = ModuleRelease::start(&[next]);
    release.publish(&api2_update(&workspace), Fault::None);
    let (emp, _side) = launch(&workspace, &release);
    assert_eq!(
        status(&emp, "gateway")["active_revision"],
        serving["digest"]
    );
    let offer = offer(&emp);
    assert_eq!(offer["current_version"], "3.1.0");
    assert_eq!(offer["latest_version"], "3.2.0");
    assert_eq!(
        offer["revision"],
        format!(
            "emp-mod-gateway-api3-v3.2.0:{}",
            artifact["digest"].as_str().unwrap()
        )
    );
    let response = emp.post(
        MODS,
        &json!({"id":"gateway","action":"update","revision":offer["revision"]}),
    );
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(
        status(&emp, "gateway")["active_revision"],
        artifact["digest"]
    );
    let saved = installed(&workspace);
    assert_eq!(saved["artifact"], api2);
    assert_eq!(
        saved["by_host_api"]["3"],
        json!({"artifact":artifact,"previous":serving})
    );
    let response = emp.post(MODS, &json!({"action":"check_updates"}));
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(response.json()["updates"], json!([]));
    emp.stop();
}

#[test]
fn api2_quotes_and_installs_an_api3_migration_without_comparing_versions() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    save(&workspace, &json!({"gateway":install(Some(&api2), None)}));
    let (candidate, artifact) = api3(&Workspace::new(), "valid", "1.0.0");
    let release = ModuleRelease::start(&[candidate]);
    release.publish(&api2_update(&workspace), Fault::None);
    let (emp, _side) = launch(&workspace, &release);
    let offer = offer(&emp);
    assert_eq!(offer["current_version"], "2.0.0");
    assert_eq!(offer["latest_version"], "1.0.0");
    let response = emp.post(MODS, &json!({"id":"gateway","action":"install"}));
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(
        status(&emp, "gateway")["active_revision"],
        artifact["digest"]
    );
    let saved = installed(&workspace);
    assert_eq!(saved["artifact"], api2);
    assert_eq!(saved["by_host_api"]["3"], json!({"artifact":artifact}));
    assert_eq!(release.downloads(), 1);
    emp.stop();
}

#[test]
fn api2_fallback_quotes_api2_after_the_api3_revision_failed() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    let (failed, artifact) = api3(&workspace, "missing-capability", "3.1.0");
    save(
        &workspace,
        &json!({"gateway":install(Some(&api2), Some(&artifact))}),
    );
    let release = ModuleRelease::start(&[failed]);
    let api2_update = api2_update(&workspace);
    release.publish(&api2_update, Fault::None);
    let (emp, _side) = launch(&workspace, &release);
    assert_eq!(status(&emp, "gateway")["active_revision"], api2["digest"]);
    let offer = offer(&emp);
    assert_eq!(offer["current_version"], "2.0.0");
    assert_eq!(offer["latest_version"], "2.1.0");
    assert!(
        offer["revision"]
            .as_str()
            .unwrap()
            .starts_with("emp-mod-gateway-api2-v2.1.0:")
    );
    let (api3, _) = api3(&Workspace::new(), "valid", "3.2.0");
    release.publish(&api3, Fault::None);
    let response = emp.post(
        MODS,
        &json!({"id":"gateway","action":"update","revision":offer["revision"]}),
    );
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(
        status(&emp, "gateway")["active_revision"],
        api2_update.digest
    );
    emp.stop();
}

#[test]
fn api3_offer_requires_capabilities_and_a_supported_host_minor() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    save(&workspace, &json!({"gateway":install(Some(&api2), None)}));
    let (candidate, _) = api3(&workspace, "valid", "3.1.0");
    let release = ModuleRelease::start(&[]);
    release.publish(&api2_update(&workspace), Fault::None);
    let (emp, _side) = launch(&workspace, &release);
    for fault in [Fault::MissingCapability, Fault::RequiresNewerHost] {
        release.publish(&candidate, fault);
        assert_eq!(offer(&emp)["latest_version"], "2.1.0");
    }
    assert_eq!(release.downloads(), 0);
    emp.stop();
}

#[test]
fn changed_api3_revision_is_rejected_before_download() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    save(&workspace, &json!({"gateway":install(Some(&api2), None)}));
    let (candidate, _) = api3(&workspace, "valid", "3.1.0");
    let release = ModuleRelease::start(std::slice::from_ref(&candidate));
    let (emp, _side) = launch(&workspace, &release);
    let quote = offer(&emp);
    release.publish(&candidate, Fault::Executable);
    assert_ne!(offer(&emp)["revision"], quote["revision"]);
    let response = emp.post(
        MODS,
        &json!({"id":"gateway","action":"update","revision":quote["revision"]}),
    );
    assert_eq!(response.status, 409, "{}", response.text());
    assert_eq!(response.json()["error"]["code"], "module_update_changed");
    assert_eq!(release.downloads(), 0);
    emp.stop();
}

#[test]
fn disabled_api3_update_saves_the_candidate_without_publishing() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    let mut record = install(Some(&api2), None);
    record["enabled"] = json!(false);
    save(&workspace, &json!({"gateway":record}));
    let (candidate, artifact) = api3(&Workspace::new(), "valid", "3.1.0");
    let release = ModuleRelease::start(&[candidate]);
    let (emp, _side) = launch(&workspace, &release);
    let response = emp.post(MODS, &json!({"id":"gateway","action":"update"}));
    assert_eq!(response.status, 200, "{}", response.text());
    let saved = installed(&workspace);
    assert_eq!(saved["enabled"], false);
    assert_eq!(saved["by_host_api"]["3"]["artifact"], artifact);
    assert_eq!(status(&emp, "gateway")["active"], false);
    emp.stop();
}

#[test]
fn api3_package_that_lied_about_capabilities_leaves_the_old_worker_serving() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    let record = install(Some(&api2), None);
    save(&workspace, &json!({"gateway":record}));
    let (candidate, artifact) = api3(&Workspace::new(), "missing-capability", "3.1.0");
    let release = ModuleRelease::start(&[candidate]);
    let (emp, _side) = launch(&workspace, &release);
    let quote = offer(&emp);
    let response = emp.post(
        MODS,
        &json!({"id":"gateway","action":"update","revision":quote["revision"]}),
    );
    assert_eq!(response.status, 409, "{}", response.text());
    assert_eq!(response.json()["error"]["code"], "incompatible_module");
    assert_eq!(release.downloads(), 1);
    assert_eq!(status(&emp, "gateway")["active_revision"], api2["digest"]);
    assert_eq!(installed(&workspace), record);
    let digest = artifact["digest"].as_str().unwrap();
    assert!(
        workspace
            .root
            .join(format!("state/modules/gateway-{digest}"))
            .is_file()
    );
    emp.stop();
}
