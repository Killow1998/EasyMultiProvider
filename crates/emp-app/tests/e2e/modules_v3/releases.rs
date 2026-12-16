use super::{
    MODS, configure_side,
    fixture::{deadline, sideband, v2, v3_release},
    install, save, status,
};
use crate::support::{
    Emp, Workspace,
    modules::{BuiltModule, Fault, HeldResponse, ModuleRelease, eventually},
};
use emp_updater::release::{MODULE_COMPAT, api3_asset, api3_channel};
use serde_json::{Value, json};
use std::{
    fs,
    net::TcpListener,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

fn launch(workspace: &Workspace, release: &ModuleRelease) -> (Emp, TcpListener) {
    launch_with(workspace, |command| release.configure_command(command))
}

fn launch_with(workspace: &Workspace, configure: impl FnOnce(&mut Command)) -> (Emp, TcpListener) {
    let side = sideband();
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    configure_side(&mut command, &side);
    configure(&mut command);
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

fn no_offer(emp: &Emp) {
    let response = emp.post(MODS, &json!({"action":"check_updates"}));
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(response.json()["updates"], json!([]), "{}", response.text());
}

fn assert_waiting_for_migration(emp: &Emp) {
    let row = status(emp, "gateway");
    assert_eq!(row["active"], false, "{row}");
    assert_eq!(row["error"], "module_migration_pending", "{row}");
}

fn api3(workspace: &Workspace, mode: &str, version: &str) -> (BuiltModule, Value) {
    let artifact = v3_release(workspace, "gateway", mode, version);
    let digest = artifact["digest"].as_str().unwrap();
    let path = workspace
        .root
        .join(format!("state/modules/gateway-{digest}"));
    (BuiltModule::api3(&path, "gateway", version), artifact)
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
fn waiting_api2_quotes_and_installs_an_api3_migration_without_comparing_versions() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    save(&workspace, &json!({"gateway":install(Some(&api2), None)}));
    let (candidate, artifact) = api3(&Workspace::new(), "valid", "1.0.0");
    let release = ModuleRelease::start(&[candidate]);
    let background = release.hold_release_list();
    let (emp, _side) = launch(&workspace, &release);
    let mut background = HeldResponse::await_migration(background);
    assert_waiting_for_migration(&emp);
    assert_eq!(release.downloads(), 0);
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
    let deadline = emp_test_support::Deadline::after(crate::support::io_timeout());
    assert!(background.disconnected(&deadline).unwrap());
}

#[test]
fn api3_offer_requires_capabilities_and_a_supported_host_minor() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    save(&workspace, &json!({"gateway":install(Some(&api2), None)}));
    let (candidate, _) = api3(&workspace, "valid", "3.1.0");
    let release = ModuleRelease::start(&[]);
    let background = release.hold_release_list();
    let (emp, _side) = launch(&workspace, &release);
    let _background = HeldResponse::await_migration(background);
    for fault in [Fault::MissingCapability, Fault::RequiresNewerHost] {
        release.publish(&candidate, fault);
        no_offer(&emp);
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
    let background = release.hold_release_list();
    let (emp, _side) = launch(&workspace, &release);
    let _background = HeldResponse::await_migration(background);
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
fn api3_package_that_lied_about_capabilities_leaves_the_record_waiting() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    let record = install(Some(&api2), None);
    save(&workspace, &json!({"gateway":record}));
    let (candidate, artifact) = api3(&Workspace::new(), "missing-capability", "3.1.0");
    let release = ModuleRelease::start(&[candidate]);
    let background = release.hold_release_list();
    let (emp, _side) = launch(&workspace, &release);
    let _background = HeldResponse::await_migration(background);
    let quote = offer(&emp);
    let response = emp.post(
        MODS,
        &json!({"id":"gateway","action":"update","revision":quote["revision"]}),
    );
    assert_eq!(response.status, 409, "{}", response.text());
    assert_eq!(response.json()["error"]["code"], "incompatible_module");
    assert_eq!(release.downloads(), 1);
    assert_waiting_for_migration(&emp);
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

#[test]
fn s13cfix_cold_api3_failure_still_quotes_a_newer_api3() {
    let workspace = Workspace::new();
    let (_, failed) = api3(&workspace, "missing-capability", "3.2.0");
    save(&workspace, &json!({"gateway":install(None, Some(&failed))}));
    let (next, _) = api3(&workspace, "valid", "3.3.0");
    let release = ModuleRelease::start(&[next]);
    let (emp, _side) = launch(&workspace, &release);
    assert_eq!(status(&emp, "gateway")["active"], false);
    let quote = offer(&emp);
    assert_eq!(quote["current_version"], "3.2.0");
    assert_eq!(quote["latest_version"], "3.3.0");
    emp.stop();
}

#[test]
fn s13cfix_cold_api3_failure_cannot_reinstall_an_older_api3() {
    let workspace = Workspace::new();
    let (_, failed) = api3(&workspace, "missing-capability", "3.2.0");
    save(&workspace, &json!({"gateway":install(None, Some(&failed))}));
    let (older, _) = api3(&workspace, "valid", "3.1.0");
    let release = ModuleRelease::start(&[older]);
    let (emp, _side) = launch(&workspace, &release);
    assert_eq!(status(&emp, "gateway")["active"], false);
    let response = emp.post(MODS, &json!({"id":"gateway","action":"install"}));
    assert_eq!(response.status, 409, "{}", response.text());
    assert_eq!(
        installed(&workspace)["by_host_api"]["3"]["artifact"],
        failed
    );
    assert_eq!(release.downloads(), 0);
    emp.stop();
}

#[test]
fn s13cfix_dual_record_can_redownload_an_api3_missing_from_cache() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    let (candidate, artifact) = api3(&workspace, "valid", "3.1.0");
    fs::remove_file(
        workspace
            .root
            .join(format!("state/modules/gateway-{}", candidate.digest)),
    )
    .unwrap();
    save(
        &workspace,
        &json!({"gateway":install(Some(&api2), Some(&artifact))}),
    );
    let release = ModuleRelease::start(&[candidate]);
    let background = release.hold_release_list();
    let (emp, _side) = launch(&workspace, &release);
    let _background = HeldResponse::await_migration(background);
    assert_eq!(status(&emp, "gateway")["active"], false);
    let response = emp.post(MODS, &json!({"id":"gateway","action":"install"}));
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(
        status(&emp, "gateway")["active_revision"],
        artifact["digest"]
    );
    assert_eq!(release.downloads(), 1);
    emp.stop();
}

#[test]
fn migration_reinstalls_a_missing_api3_package() {
    for dual in [false, true] {
        let workspace = Workspace::new();
        let api2 = dual.then(|| v2(&workspace, "gateway", false));
        let (candidate, artifact) = api3(&Workspace::new(), "valid", "3.1.0");
        save(
            &workspace,
            &json!({"gateway":install(api2.as_ref(), Some(&artifact))}),
        );
        let release = ModuleRelease::start(&[candidate]);
        let (emp, _side) = launch(&workspace, &release);
        eventually(&deadline(), "missing package restored by migration", || {
            let row = status(&emp, "gateway");
            (row["active"] == true
                && row["active_revision"] == artifact["digest"]
                && row["error"].is_null())
            .then_some(())
        });
        emp.stop();
    }
}

#[test]
fn migration_preserves_the_registered_version_floor() {
    let workspace = Workspace::new();
    let source = Workspace::new();
    let older = v3_release(&source, "decision", "valid", "3.1.0");
    let modules = source.root.join("state/modules");
    let path = modules.join(format!("decision-{}", older["digest"].as_str().unwrap()));
    let older = BuiltModule::api3(&path, "decision", "3.1.0");
    let missing = v3_release(&source, "decision", "valid", "3.2.0");
    let (gateway, artifact) = api3(&source, "valid", "3.1.0");
    save(
        &workspace,
        &json!({"decision":install(None, Some(&missing)), "gateway":install(None, Some(&artifact))}),
    );
    let release = ModuleRelease::start(&[older, gateway]);
    let (emp, _side) = launch(&workspace, &release);
    eventually(&deadline(), "gateway reinstalled", || {
        (status(&emp, "gateway")["active_revision"] == artifact["digest"]).then_some(())
    });
    let decision = status(&emp, "decision");
    assert_eq!(decision["active"], false, "{decision}");
    assert_eq!(decision["installed_version"], "3.2.0", "{decision}");
    emp.stop();
}

#[test]
fn failed_api3_rollback_allows_reinstalling_the_missing_version() {
    let workspace = Workspace::new();
    let (_, previous) = api3(&workspace, "missing-capability", "3.1.0");
    let (candidate, missing) = api3(&Workspace::new(), "valid", "3.2.0");
    let mut record = install(None, Some(&missing));
    record["by_host_api"]["3"]["previous"] = previous;
    save(&workspace, &json!({"gateway":record}));
    let release = ModuleRelease::start(&[candidate]);
    let background = release.hold_release_list();
    let (emp, _side) = launch(&workspace, &release);
    let row = status(&emp, "gateway");
    assert_eq!(row["active"], false, "{row}");
    assert_eq!(row["error"], "module_artifact_missing", "{row}");
    let _background = HeldResponse::await_migration(background);
    let quote = offer(&emp);
    assert_eq!(quote["latest_version"], missing["version"]);
    let action = json!({"id":"gateway","action":"update","revision":quote["revision"]});
    let response = emp.post(MODS, &action);
    assert_eq!(response.status, 200, "{}", response.text());
    let row = status(&emp, "gateway");
    assert_eq!(row["active_revision"], missing["digest"], "{row}");
    emp.stop();
}

#[test]
fn failed_migration_offers_same_version_reinstall_for_a_missing_api3_package() {
    for dual in [false, true] {
        let workspace = Workspace::new();
        let api2 = dual.then(|| v2(&workspace, "gateway", false));
        let (candidate, artifact) = api3(&Workspace::new(), "valid", "3.1.0");
        save(
            &workspace,
            &json!({"gateway":install(api2.as_ref(), Some(&artifact))}),
        );
        let asset = api3_asset("gateway", std::env::consts::OS, std::env::consts::ARCH);
        let failed = Arc::new(AtomicBool::new(false));
        let failure = Arc::clone(&failed);
        let release = ModuleRelease::start_intercept(&[candidate], move |path| {
            (path.ends_with(&asset) && !failure.swap(true, Ordering::AcqRel)).then_some(404)
        });
        let (emp, _side) = launch(&workspace, &release);
        eventually(&deadline(), "background download failed", || {
            failed.load(Ordering::Acquire).then_some(())
        });
        let row = status(&emp, "gateway");
        assert_eq!(row["active"], false, "{row}");
        assert_eq!(row["error"], "module_artifact_missing", "{row}");
        let quote = offer(&emp);
        assert_eq!(quote["current_version"], "3.1.0", "{quote}");
        assert_eq!(quote["latest_version"], "3.1.0", "{quote}");
        let response = emp.post(
            MODS,
            &json!({
                "id":"gateway","action":"update","revision":quote["revision"]
            }),
        );
        assert_eq!(response.status, 200, "{}", response.text());
        let row = status(&emp, "gateway");
        assert_eq!(row["active_revision"], artifact["digest"], "{row}");
        assert!(row["error"].is_null(), "{row}");
        emp.stop();
    }
}

#[cfg(unix)]
#[test]
fn running_api3_that_lost_its_file_offers_same_version_reinstall() {
    let workspace = Workspace::new();
    let (_, artifact) = api3(&workspace, "valid", "3.1.0");
    let (candidate, published) = api3(&Workspace::new(), "valid", "3.1.0");
    assert_eq!(published["digest"], artifact["digest"]);
    save(
        &workspace,
        &json!({"gateway":install(None, Some(&artifact))}),
    );
    let release = ModuleRelease::start(&[candidate]);
    let (emp, _side) = launch(&workspace, &release);
    eventually(&deadline(), "registered package serving", || {
        let row = status(&emp, "gateway");
        (row["active_revision"] == artifact["digest"]).then_some(())
    });
    let digest = artifact["digest"].as_str().unwrap();
    fs::remove_file(
        workspace
            .root
            .join(format!("state/modules/gateway-{digest}")),
    )
    .unwrap();
    let row = status(&emp, "gateway");
    assert_eq!(row["active"], true, "{row}");
    assert_eq!(row["error"], "module_artifact_missing", "{row}");
    let quote = offer(&emp);
    assert_eq!(quote["current_version"], "3.1.0", "{quote}");
    assert_eq!(quote["latest_version"], "3.1.0", "{quote}");
    let action = json!({"id":"gateway","action":"update","revision":quote["revision"]});
    let response = emp.post(MODS, &action);
    assert_eq!(response.status, 200, "{}", response.text());
    let row = status(&emp, "gateway");
    assert_eq!(row["active_revision"], artifact["digest"], "{row}");
    assert!(row["error"].is_null(), "{row}");
    emp.stop();
}

#[test]
fn s13cfix_official_api3_checksum_failure_is_not_quoted_again() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    save(&workspace, &json!({"gateway":install(Some(&api2), None)}));
    let (candidate, _) = api3(&workspace, "valid", "3.1.0");
    let release = ModuleRelease::start(&[]);
    release.publish(&candidate, Fault::Digest);
    let background = release.hold_release_list();
    let (emp, _side) = launch(&workspace, &release);
    let _background = HeldResponse::await_migration(background);
    let quote = offer(&emp);
    assert_eq!(quote["latest_version"], "3.1.0");
    let response = emp.post(
        MODS,
        &json!({"id":"gateway","action":"update","revision":quote["revision"]}),
    );
    assert_eq!(response.status, 409, "{}", response.text());
    assert_eq!(response.json()["error"]["code"], "checksum_mismatch");
    assert_eq!(release.downloads(), 1);
    assert_waiting_for_migration(&emp);
    no_offer(&emp);
    assert_eq!(release.downloads(), 1);
    emp.stop();
    let background = release.hold_release_list();
    let (emp, _side) = launch(&workspace, &release);
    let _background = HeldResponse::await_migration(background);
    no_offer(&emp);
    assert_eq!(release.downloads(), 1);
    emp.stop();
}

#[test]
fn s13cfix_api3_confirmation_reports_a_temporary_manifest_failure() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    save(&workspace, &json!({"gateway":install(Some(&api2), None)}));
    let (candidate, _) = api3(&workspace, "valid", "3.1.0");
    let manifest = format!(
        "/releases/download/{}3.1.0/{MODULE_COMPAT}",
        api3_channel("gateway")
    );
    let unavailable = Arc::new(AtomicBool::new(false));
    let fail = Arc::clone(&unavailable);
    let release = ModuleRelease::start_intercept(&[candidate], move |path| {
        (path == manifest && fail.load(Ordering::Acquire)).then_some(503)
    });
    let background = release.hold_release_list();
    let (emp, _side) = launch(&workspace, &release);
    let _background = HeldResponse::await_migration(background);
    let quote = offer(&emp);
    unavailable.store(true, Ordering::Release);
    let confirm = || {
        emp.post(
            MODS,
            &json!({"id":"gateway","action":"update","revision":quote["revision"]}),
        )
    };
    let failed = confirm();
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert_eq!(failed.json()["error"]["code"], "check_failed");
    assert_eq!(release.downloads(), 0);
    unavailable.store(false, Ordering::Release);
    let recovered = confirm();
    assert_eq!(recovered.status, 200, "{}", recovered.text());
    emp.stop();
}
