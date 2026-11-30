use super::{
    MODS, configure_side,
    fixture::{sideband, v2, v2_release, v3_release},
    install, save, status,
};
use crate::support::{
    Emp, Upstream, Workspace,
    modules::{BuiltModule, Fault, ModuleRelease},
};
use axum::{
    Router,
    http::{StatusCode, Uri},
};
use emp_updater::release::{MODULE_COMPAT, api3_asset, api3_channel};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    net::TcpListener,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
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

fn api2_with_missing_previous(api2: &Value) -> Value {
    let mut record = install(Some(api2), None);
    record["by_host_api"]["3"]["previous"] = json!({"version":"1.0.0","digest":"0".repeat(64)});
    record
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
    save(
        &workspace,
        &json!({"gateway":api2_with_missing_previous(&api2)}),
    );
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
    save(
        &workspace,
        &json!({"gateway":api2_with_missing_previous(&api2)}),
    );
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
    save(
        &workspace,
        &json!({"gateway":api2_with_missing_previous(&api2)}),
    );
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
    let record = api2_with_missing_previous(&api2);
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
fn s13cfix_api2_fallback_can_redownload_an_api3_missing_from_cache() {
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
    let (emp, _side) = launch(&workspace, &release);
    assert_eq!(status(&emp, "gateway")["active_revision"], api2["digest"]);
    let response = emp.post(MODS, &json!({"id":"gateway","action":"install"}));
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(
        status(&emp, "gateway")["active_revision"],
        artifact["digest"]
    );
    assert_eq!(release.downloads(), 1);
    emp.stop();
}

fn release_record(base: &str, tag: &str, assets: &[(&str, usize, Option<&str>)]) -> Value {
    let assets: Vec<_> = assets
        .iter()
        .map(|&(name, size, digest)| {
            json!({"name":name,"size":size,"digest":digest.map(|hash| format!("sha256:{hash}")),
            "browser_download_url":format!("{base}/releases/download/{tag}/{name}")})
        })
        .collect();
    json!({"tag_name":tag,"draft":false,"prerelease":false,"assets":assets})
}

fn api2_record(base: &str, id: &str, version: &str, digest: &str) -> Value {
    use std::env::consts::{ARCH, OS};
    let tag = format!("emp-mod-{id}-api2-v{version}");
    let name = format!("EMP-mod-{id}-{OS}-{ARCH}");
    release_record(base, &tag, &[(&name, 1, Some(digest))])
}

struct Api3Release {
    base: String,
    unavailable: Arc<AtomicBool>,
    downloads: Arc<AtomicUsize>,
}

impl Api3Release {
    async fn start(workspace: &Workspace, wrong_digest: bool) -> Self {
        use std::env::consts::{ARCH, OS};
        let artifact = v3_release(workspace, "gateway", "valid", "3.1.0");
        let actual = artifact["digest"].as_str().unwrap();
        let package = fs::read(
            workspace
                .root
                .join(format!("state/modules/gateway-{actual}")),
        )
        .unwrap();
        let digest = if wrong_digest {
            "0".repeat(64)
        } else {
            actual.into()
        };
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let tag = format!("{}3.1.0", api3_channel("gateway"));
        let name = api3_asset("gateway", OS, ARCH);
        let capabilities: BTreeMap<_, _> = emp_modules::handshake::required_capabilities("gateway")
            .iter()
            .copied()
            .collect();
        let manifest = json!({"schema":1,"release_tag":tag,"assets":[{
            "id":"gateway","module_version":"3.1.0","host_api":{"major":3,"min_minor":0},
            "capabilities":capabilities,"os":OS,"arch":ARCH,"name":name,"size":package.len(),"sha256":digest
        }]}).to_string().into_bytes();
        let metadata = json!([
            release_record(
                &base,
                &tag,
                &[
                    (&name, package.len(), Some(&digest)),
                    (
                        MODULE_COMPAT,
                        manifest.len(),
                        Some(&format!("{:x}", Sha256::digest(&manifest)))
                    ),
                ]
            ),
            api2_record(&base, "gateway", "2.1.0", &digest),
        ])
        .to_string()
        .into_bytes();
        let manifest_path = format!("/releases/download/{tag}/{MODULE_COMPAT}");
        let package_path = format!("/releases/download/{tag}/{name}");
        let unavailable = Arc::new(AtomicBool::new(false));
        let downloads = Arc::new(AtomicUsize::new(0));
        let manifest_unavailable = Arc::clone(&unavailable);
        let package_requests = Arc::clone(&downloads);
        let router = Router::new().fallback(move |uri: Uri| {
            let response = match uri.path() {
                "/releases" => (StatusCode::OK, metadata.clone()),
                path if path == manifest_path && manifest_unavailable.load(Ordering::Acquire) => {
                    (StatusCode::SERVICE_UNAVAILABLE, Vec::new())
                }
                path if path == manifest_path => (StatusCode::OK, manifest.clone()),
                path if path == package_path => {
                    package_requests.fetch_add(1, Ordering::Relaxed);
                    (StatusCode::OK, package.clone())
                }
                _ => (StatusCode::NOT_FOUND, Vec::new()),
            };
            async move { response }
        });
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            base,
            unavailable,
            downloads,
        }
    }

    fn launch(&self, workspace: &Workspace) -> (Emp, TcpListener) {
        launch_with(workspace, |command| {
            command
                .env("EMP_UPDATE_TEST_REPOSITORY_URL", &self.base)
                .env("EMP_UPDATE_TEST_API_URL", format!("{}/releases", self.base));
        })
    }

    fn downloads(&self) -> usize {
        self.downloads.load(Ordering::Relaxed)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s13cfix_official_api3_checksum_failure_exposes_the_api2_update() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    save(
        &workspace,
        &json!({"gateway":api2_with_missing_previous(&api2)}),
    );
    let release = Api3Release::start(&workspace, true).await;
    let (emp, _side) = release.launch(&workspace);
    let quote = offer(&emp);
    assert_eq!(quote["latest_version"], "3.1.0");
    let response = emp.post(
        MODS,
        &json!({"id":"gateway","action":"update","revision":quote["revision"]}),
    );
    assert_eq!(response.status, 409, "{}", response.text());
    assert_eq!(response.json()["error"]["code"], "checksum_mismatch");
    assert_eq!(release.downloads(), 1);
    assert_eq!(status(&emp, "gateway")["active_revision"], api2["digest"]);
    assert_eq!(offer(&emp)["latest_version"], "2.1.0");
    assert_eq!(release.downloads(), 1);
    emp.stop();
    let (emp, _side) = release.launch(&workspace);
    assert_eq!(offer(&emp)["latest_version"], "2.1.0");
    assert_eq!(release.downloads(), 1);
    emp.stop();
}

#[test]
fn s13cfix_invalid_api3_asset_leaves_other_quotes_available() {
    let workspace = Workspace::new();
    let gateway = v2(&workspace, "gateway", false);
    let decision = v2(&workspace, "decision", false);
    save(
        &workspace,
        &json!({
            "gateway":api2_with_missing_previous(&gateway),
            "decision":api2_with_missing_previous(&decision),
        }),
    );
    use std::env::consts::{ARCH, OS};
    let release = Upstream::start();
    let base = release.base_url();
    let digest = "0".repeat(64);
    release.reply_json(&json!([
        release_record(
            &base,
            "emp-mod-gateway-api3-v3.2.0",
            &[(&api3_asset("gateway", OS, ARCH), 1, None)]
        ),
        api2_record(&base, "gateway", "2.1.0", &digest),
        api2_record(&base, "decision", "2.2.0", &digest),
    ]));
    let side = sideband();
    let emp = super::start(&workspace, &side, None, Some(&release));
    let response = emp.post(MODS, &json!({"action":"check_updates"}));
    assert_eq!(response.status, 200, "{}", response.text());
    let updates = response.json()["updates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|offer| {
            (
                offer["id"].as_str().unwrap().to_owned(),
                offer["latest_version"].as_str().unwrap().to_owned(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        updates,
        [
            ("decision".into(), "2.2.0".into()),
            ("gateway".into(), "2.1.0".into())
        ]
        .into()
    );
    emp.stop();
}

#[test]
fn an_older_api2_release_without_a_digest_does_not_block_other_quotes() {
    let workspace = Workspace::new();
    let gateway = v2(&workspace, "gateway", false);
    let decision = v2(&workspace, "decision", false);
    save(
        &workspace,
        &json!({
            "gateway":api2_with_missing_previous(&gateway),
            "decision":api2_with_missing_previous(&decision),
        }),
    );
    use std::env::consts::{ARCH, OS};
    let release = Upstream::start();
    let base = release.base_url();
    let digest = "0".repeat(64);
    release.reply_json(&json!([
        api2_record(&base, "gateway", "2.0.0", &digest),
        release_record(
            &base,
            "emp-mod-gateway-api2-v1.9.0",
            &[(&format!("EMP-mod-gateway-{OS}-{ARCH}"), 1, None)]
        ),
        api2_record(&base, "decision", "2.2.0", &digest),
    ]));
    let side = sideband();
    let emp = super::start(&workspace, &side, None, Some(&release));
    let response = emp.post(MODS, &json!({"action":"check_updates"}));
    assert_eq!(response.status, 200, "{}", response.text());
    let updates: Vec<_> = response.json()["updates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|offer| offer["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(updates, ["decision"]);
    emp.stop();
}

#[test]
fn s13cfix_update_without_revision_downloads_the_quoted_protocol() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    let (same, api3) = api3(&workspace, "valid", "3.1.0");
    let mut record = install(Some(&api2), Some(&api3));
    record["enabled"] = json!(false);
    save(&workspace, &json!({"gateway":record}));
    let release = ModuleRelease::start(&[same]);
    release.publish(&api2_update(&workspace), Fault::None);
    let (emp, _side) = launch(&workspace, &release);
    assert_eq!(offer(&emp)["latest_version"], "2.1.0");
    let update = || emp.post(MODS, &json!({"id":"gateway","action":"update"}));
    let response = update();
    assert_eq!(response.status, 200, "{}", response.text());
    let saved = installed(&workspace);
    assert_eq!(saved["artifact"]["version"], "2.1.0");
    assert_eq!(saved["by_host_api"]["3"]["artifact"], api3);
    assert_eq!(saved["enabled"], false);
    assert_eq!(update().status, 409);
    assert_eq!(release.downloads(), 1);
    emp.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s13cfix_api3_confirmation_reports_a_temporary_manifest_failure() {
    let workspace = Workspace::new();
    let api2 = v2(&workspace, "gateway", false);
    save(
        &workspace,
        &json!({"gateway":api2_with_missing_previous(&api2)}),
    );
    let release = Api3Release::start(&workspace, false).await;
    let (emp, _side) = release.launch(&workspace);
    let quote = offer(&emp);
    release.unavailable.store(true, Ordering::Release);
    let confirm = || {
        emp.post(
            MODS,
            &json!({"id":"gateway","action":"update","revision":quote["revision"]}),
        )
    };
    let unavailable = confirm();
    assert_eq!(unavailable.status, 409, "{}", unavailable.text());
    assert_eq!(unavailable.json()["error"]["code"], "check_failed");
    assert_eq!(release.downloads(), 0);
    release.unavailable.store(false, Ordering::Release);
    let recovered = confirm();
    assert_eq!(recovered.status, 200, "{}", recovered.text());
    emp.stop();
}
