use super::*;
use crate::support::{
    Emp,
    modules::{BuiltModule, Fault, ModuleRelease},
};
use emp_modules::{
    aggregate_plan, gateway_plan,
    handshake::INITIALIZE,
    peer::{Handlers, Peer, Side},
};
use std::time::Instant;

mod pause;

const MODULES: &str = "/api/modules";

#[test]
fn api3_fixture() {
    let Ok(id) = std::env::var("EMP_TEST_MIGRATION_MODULE") else {
        return;
    };
    let version = std::env::var("EMP_TEST_MIGRATION_VERSION").unwrap();
    if id == "team" {
        let output = fs::OpenOptions::new()
            .write(true)
            .open("/dev/fd/3")
            .unwrap();
        return emp_mod_team_api3::run(BufReader::new(std::io::stdin()), output).unwrap();
    }
    let contribution = if id == "gateway" {
        "gateway_plan"
    } else {
        "aggregate_plan"
    };
    let host_ready = std::env::var_os("EMP_TEST_MIGRATION_HOST_READY").map(PathBuf::from);
    let mut handlers = Handlers::default();
    handlers.register(INITIALIZE, move |_, _, _| {
        if host_ready.as_ref().is_some_and(|ready| !ready.exists()) {
            return Err(emp_modules::peer::ResponseError {
                code: emp_modules::peer::ErrorCode::InternalError as i32,
                message: "management port unavailable".into(),
                data: None,
            });
        }
        Ok(json!({"manifest":{
            "id":id,"module_version":version,"host_api":{"major":3,"min_minor":0},
            "capabilities":{"lifecycle":1},"contributions":[{"type":contribution}]
        }}))
    });
    handlers.register(gateway_plan::PLAN, |params, _, _| {
        let reply = emp_mod_gateway::plan(serde_json::from_value(params).unwrap());
        Ok(json!(reply))
    });
    handlers.register(aggregate_plan::PLAN, |params, _, _| {
        let request: aggregate_plan::Request = serde_json::from_value(params).unwrap();
        let (indexed, ids) = request.into_indexed();
        let reply =
            emp_mod_aggregate::binding_plan(indexed).map(|plan| plan.resolve_ids(&ids).unwrap());
        Ok(json!(reply))
    });
    let output = fs::OpenOptions::new()
        .write(true)
        .open("/dev/fd/3")
        .unwrap();
    Peer::connect(
        Side::Module,
        BufReader::new(std::io::stdin()),
        output,
        handlers,
    )
    .unwrap()
    .wait()
    .unwrap();
}

fn package(root: &Path, id: &str, version: &str, bad: bool) -> BuiltModule {
    package_with(root, id, version, bad, "")
}

fn package_with(root: &Path, id: &str, version: &str, bad: bool, env: &str) -> BuiltModule {
    let executable = std::env::current_exe().unwrap();
    let executable = shlex::try_quote(executable.to_str().unwrap()).unwrap();
    let work = if bad {
        "printf 'broken handshake\\n'".into()
    } else {
        format!(
            "{env} EMP_TEST_MIGRATION_MODULE={id} EMP_TEST_MIGRATION_VERSION={version} exec {executable} --exact startup_commit::migration::api3_fixture --nocapture 3>&1 1>&2"
        )
    };
    let path = root.join(format!("{id}-{version}"));
    emp_test_support::write_executable(&path, &format!("#!/bin/sh\n{work}\n"));
    BuiltModule::from_api3_binary(&path, id, version)
}

pub(super) fn seed(workspace: Workspace, aggregate: bool) -> (UpdateFixture, Value) {
    write_file(
        &workspace.root.join("state/gateway-clients.json"),
        &json!([{"id":"device","name":"Migration fixture","created_at":1.0,
            "digest":format!("{:x}", Sha256::digest(DEVICE_KEY))}])
        .to_string(),
    );
    let mut fixture = UpdateFixture::new(workspace);
    let gateway = fixture.stage("gateway", false);
    let mut saved = json!({"gateway":{"enabled":true,"versions":{},"artifact":gateway}});
    if aggregate {
        saved["aggregate"] =
            json!({"enabled":true,"versions":{},"artifact":fixture.stage("aggregate", false)});
    }
    fixture.required.clear();
    save_installs(&fixture, &saved);
    (fixture, saved)
}

fn save_installs(fixture: &UpdateFixture, saved: &Value) {
    write_file(&fixture.modules.join("modules.json"), &saved.to_string());
}

fn cold(fixture: &UpdateFixture, release: &ModuleRelease) -> Emp {
    let mut command = fixture.workspace.command();
    command.args(fixture.workspace.serve_arguments());
    release.configure_command(&mut command);
    let core = Emp::spawn(command);
    fixture.port.set(Some(core.port));
    core
}

pub(super) fn status_row(port: u16, session: &str, id: &str) -> Value {
    let response = request(port, "GET", MODULES, Some(session), None);
    assert_eq!(status(&response), 200);
    body_json(&response)["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
        .clone()
}

fn wait_for_artifact(fixture: &UpdateFixture, artifact: &BuiltModule, deadline: &Deadline) {
    let session = fixture.session();
    eventually(deadline, "official API3 revision in service", || {
        let row = status_row(fixture.port(), &session, &artifact.id);
        (row["active_revision"] == artifact.digest).then_some(())
    });
}

fn deadline() -> Deadline {
    Deadline::after(test_timeout(Duration::from_secs(15)))
}

fn empty_workspace() -> Workspace {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    workspace
}

struct DownloadGate {
    reached: mpsc::Receiver<()>,
    resume: mpsc::Sender<()>,
    next_module: mpsc::Receiver<()>,
}

fn gated_gateway(artifact: &BuiltModule, deadline: Deadline) -> (ModuleRelease, DownloadGate) {
    let (observed, reached) = mpsc::channel();
    let (resume, released) = mpsc::channel();
    let (next, next_module) = mpsc::channel();
    let mut sent = false;
    let release = ModuleRelease::start_intercept(std::slice::from_ref(artifact), move |path| {
        if path.contains("/EMP-mod-gateway-api3-") {
            let _ = observed.send(());
            let _ = released.recv_timeout(deadline.remaining());
            sent = true;
        } else if sent && path == "/releases?per_page=100" {
            let _ = next.send(());
        }
        None
    });
    (
        release,
        DownloadGate {
            reached,
            resume,
            next_module,
        },
    )
}

#[test]
fn migration_keeps_gateway_device_and_pid_during_download_and_after_cutover() {
    let upstream = Upstream::start();
    let (fixture, before) = seed(Workspace::with_routes(&upstream), false);
    let gateway = package(&fixture.workspace.root, "gateway", "3.1.0", false);
    let deadline = deadline();
    let (release, gate) = gated_gateway(&gateway, deadline);
    let core = cold(&fixture, &release);
    gate.reached
        .recv_timeout(deadline.remaining())
        .expect("background API3 download");
    let pid = core.pid();
    let device_request = |response_id: &str| {
        upstream.reply_json(&json!({"id":response_id,"object":"response","status":"completed","model":"upstream-model","output":[]}));
        let response = fixture.inference(DEVICE_KEY, "responses/model");
        assert_eq!(response.status, 200, "{}", response.text());
        assert_eq!(response.json()["id"], response_id);
        assert_eq!(upstream.next_request().path, "/v1/responses");
    };
    assert_eq!(
        status_row(core.port, &core.session, "gateway")["active_revision"],
        before["gateway"]["artifact"]["digest"]
    );
    device_request("resp_api2");
    gate.resume.send(()).unwrap();
    wait_for_artifact(&fixture, &gateway, &deadline);
    device_request("resp_api3");
    assert_eq!(release.downloads(), 1);
    core.stop();
    let starts: Vec<_> = fs::read_dir(fixture.workspace.root.join("state/logs"))
        .unwrap()
        .flat_map(|file| {
            fs::read_to_string(file.unwrap().path())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|entry| entry["event"] == "process_start")
                .map(|entry| entry["fields"]["pid"].clone())
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(starts, [json!(pid)]);
}

#[test]
fn migration_takes_pending_restore_after_worker_success() {
    let (mut fixture, mut saved) = seed(empty_workspace(), false);
    saved["gateway"]["by_host_api"] = json!({"3":{"artifact":{
        "version":"3.0.0","digest":"0".repeat(64)
    }}});
    save_installs(&fixture, &saved);
    fixture.pending.push("gateway");
    let gateway = package(&fixture.workspace.root, "gateway", "3.1.0", false);
    let release = ModuleRelease::start(std::slice::from_ref(&gateway));
    let mut core = fixture.start_candidate_with(|command| release.configure_command(command));
    let deadline = deadline();
    fixture.validated_ready(&deadline);
    let waiting = status_row(fixture.port(), &fixture.session(), "gateway");
    assert_eq!(waiting["active"], false);
    assert_eq!(release.downloads(), 0);
    fs::write(fixture.job.join("success"), []).unwrap();
    wait_for_artifact(&fixture, &gateway, &deadline);
    assert!(core.0.try_wait().unwrap().is_none());
    assert_eq!(release.downloads(), 1);
}

#[test]
fn migration_does_not_reenable_gateway_after_user_disables_during_download() {
    let (fixture, _) = seed(empty_workspace(), true);
    let gateway = package(&fixture.workspace.root, "gateway", "3.1.0", false);
    let deadline = deadline();
    let (release, gate) = gated_gateway(&gateway, deadline);
    let core = cold(&fixture, &release);
    gate.reached
        .recv_timeout(deadline.remaining())
        .expect("Gateway download held");
    let disabled = core.post(MODULES, &json!({"id":"gateway","action":"disable"}));
    assert_eq!(disabled.status, 200, "{}", disabled.text());
    gate.resume.send(()).unwrap();
    gate.next_module
        .recv_timeout(deadline.remaining())
        .expect("background moved past Gateway");
    let row = status_row(core.port, &core.session, "gateway");
    assert_eq!(row["enabled"], false);
    assert_eq!(row["active"], false);
    assert!(row["api3_version"].is_null(), "{row}");
    let cache = fixture.modules.join(format!("gateway-{}", gateway.digest));
    assert_eq!(
        format!("{:x}", Sha256::digest(fs::read(cache).unwrap())),
        gateway.digest
    );
    core.stop();
}

#[test]
fn migration_retries_a_transient_official_release_error_after_backoff() {
    let (fixture, _) = seed(empty_workspace(), false);
    let gateway = package(&fixture.workspace.root, "gateway", "3.1.0", false);
    let mut failed = None;
    let (observed, retried) = mpsc::channel();
    let release = ModuleRelease::start_intercept(std::slice::from_ref(&gateway), move |path| {
        if path != "/releases?per_page=100" {
            return None;
        }
        if let Some(first) = failed {
            let _ = observed.send(Instant::now() - first);
            None
        } else {
            failed = Some(Instant::now());
            Some(503)
        }
    });
    let core = cold(&fixture, &release);
    let deadline = deadline();
    assert!(
        retried
            .recv_timeout(deadline.remaining())
            .expect("network retry")
            >= NETWORK_RETRY_BACKOFF[0].get()
    );
    wait_for_artifact(&fixture, &gateway, &deadline);
    core.stop();
}

#[test]
fn migration_rejection_survives_restart_and_does_not_block_other_modules_or_new_revision() {
    let (fixture, saved) = seed(empty_workspace(), true);
    let bad = package(&fixture.workspace.root, "gateway", "3.1.0", true);
    let aggregate = package(&fixture.workspace.root, "aggregate", "3.1.0", false);
    let release = ModuleRelease::start(&[bad.clone(), aggregate.clone()]);
    let core = cold(&fixture, &release);
    wait_for_artifact(&fixture, &aggregate, &deadline());
    assert_eq!(
        status_row(core.port, &core.session, "gateway")["active_revision"],
        saved["gateway"]["artifact"]["digest"]
    );
    let rejection: Value =
        serde_json::from_slice(&fs::read(fixture.modules.join("rejected-api3.json")).unwrap())
            .unwrap();
    assert_eq!(
        rejection["modules"]["gateway"],
        json!([{
            "version":bad.version,"digest":bad.digest,"reason":"incompatible_module"
        }])
    );
    assert_eq!(release.downloads(), 2);
    core.stop();

    fs::remove_file(fixture.modules.join(format!("gateway-{}", bad.digest))).unwrap();
    save_installs(&fixture, &saved);
    let core = cold(&fixture, &release);
    wait_for_artifact(&fixture, &aggregate, &deadline());
    let quotes = core.post(MODULES, &json!({"action":"check_updates"}));
    assert_eq!(quotes.status, 200, "{}", quotes.text());
    assert_eq!(quotes.json()["updates"], json!([]));
    assert_eq!(
        release.downloads(),
        2,
        "bad Gateway is skipped and verified Aggregate is reused"
    );
    core.stop();

    let fresh = package(&fixture.workspace.root, "gateway", "3.2.0", false);
    release.publish(&fresh, Fault::None);
    let core = cold(&fixture, &release);
    wait_for_artifact(&fixture, &fresh, &deadline());
    assert_eq!(release.downloads(), 3);
    core.stop();
}

#[test]
fn host_resource_failures_during_initialize_are_retried_after_restart() {
    let (fixture, saved) = seed(empty_workspace(), true);
    let ready = fixture.workspace.root.join("gateway-host-ready");
    let env = format!(
        "EMP_TEST_MIGRATION_HOST_READY={}",
        shlex::try_quote(ready.to_str().unwrap()).unwrap()
    );
    let gateway = package_with(&fixture.workspace.root, "gateway", "3.1.0", false, &env);
    let aggregate = package(&fixture.workspace.root, "aggregate", "3.1.0", false);
    let release = ModuleRelease::start(&[gateway.clone(), aggregate.clone()]);
    let core = cold(&fixture, &release);
    wait_for_artifact(&fixture, &aggregate, &deadline());
    assert_eq!(
        status_row(core.port, &core.session, "gateway")["active_revision"],
        saved["gateway"]["artifact"]["digest"]
    );
    core.stop();
    let rejections = fs::read(fixture.modules.join("rejected-api3.json"))
        .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap())
        .unwrap_or_default();
    assert!(
        rejections["modules"]["gateway"].is_null(),
        "a host resource failure was recorded against the artifact: {rejections}"
    );

    fs::write(&ready, "").unwrap();
    let core = cold(&fixture, &release);
    wait_for_artifact(&fixture, &gateway, &deadline());
    core.stop();
}

struct RestartedCore(PathBuf);

impl Drop for RestartedCore {
    fn drop(&mut self) {
        let Some(pid) = fs::read_to_string(&self.0)
            .ok()
            .and_then(|pid| pid.parse::<i32>().ok())
        else {
            return;
        };
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
}

fn core_package(root: &Path, restarted: &RestartedCore) -> Vec<u8> {
    let stage = root.join("stage");
    let executable = stage.join("EMP/EMP");
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    let binary = shlex::try_quote(env!("CARGO_BIN_EXE_EMP")).unwrap();
    let pid_file = shlex::try_quote(restarted.0.to_str().unwrap()).unwrap();
    let version = candidate_version();
    emp_test_support::write_executable(
        &executable,
        &format!(
            r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "--version" ]; then printf 'EMP {version}\n'; exit 0; fi
job="${{EMP_UPDATE_READY%/ready.json}}"
nonce=$(sed -n 's/.*"nonce":"\([^"]*\)".*/\1/p' "$job/plan.json")
printf '%s' "$$" > {pid_file}
printf '{{"version":"{version}","nonce":"%s"}}\n' "$nonce" > "$EMP_UPDATE_READY"
unset EMP_UPDATE_READY
exec {binary} "$@"
"#
        ),
    );
    let archive = root.join("candidate.tar.gz");
    let packed = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(stage)
        .arg("EMP")
        .status()
        .unwrap();
    assert!(packed.success());
    fs::read(archive).unwrap()
}

fn start_updatable(fixture: &UpdateFixture, release: &ModuleRelease, fail_ready: bool) -> Emp {
    fs::rename(fixture.job.join("candidate"), &fixture.target).unwrap();
    let mut command = fixture.workspace.command_for(&fixture.target);
    command.args(fixture.workspace.serve_arguments());
    release.configure_command(&mut command);
    if fail_ready {
        command.env("EMP_UPDATE_TEST_WORKER_FAIL_READY", "1");
    }
    let core = Emp::spawn(command);
    fixture.port.set(Some(core.port));
    core
}

fn start_update(core: &Emp, deadline: &Deadline) {
    for (action, expected) in [("check", "available"), ("install", "downloading")] {
        let reply = core.post(&format!("/api/updates/{action}"), &json!({}));
        assert_eq!(reply.status, 202, "{}", reply.text());
        if action == "check" {
            let snapshot = wait_for_state(core.port, &core.session, expected, deadline);
            assert_eq!(snapshot["latest_version"], candidate_version());
        }
    }
}

fn finish_update(
    fixture: &UpdateFixture,
    mut old: Emp,
    restarted: &RestartedCore,
    deadline: &Deadline,
) {
    let old_pid = old.pid();
    let port = old.port;
    assert_eq!(old.wait_exit_before(deadline), Some(0));
    eventually(
        deadline,
        "update worker launched a healthy replacement Core",
        || {
            let pid = fs::read_to_string(&restarted.0).ok()?.parse::<i32>().ok()?;
            let health = try_request_before(port, "GET", "/healthz", None, None, deadline).ok()?;
            (pid != old_pid && status(&health) == 200).then_some(())
        },
    );
    eventually(deadline, "update worker confirmed the replacement", || {
        fs::read_dir(&fixture.workspace.root)
            .ok()?
            .filter_map(Result::ok)
            .any(|entry| entry.path().join("success").is_file())
            .then_some(())
    });
    assert!(
        !fixture
            .workspace
            .root
            .join("state/update-last-error.json")
            .exists()
    );
}

#[test]
fn migration_cancels_an_incomplete_http_body_during_core_update() {
    cancel_held_migration_during_core_update(true);
}

#[test]
fn migration_cancels_an_incomplete_release_list_during_core_update() {
    cancel_held_migration_during_core_update(false);
}

fn cancel_held_migration_during_core_update(hold_package: bool) {
    let (fixture, _) = seed(empty_workspace(), false);
    let gateway = package(&fixture.workspace.root, "gateway", "3.1.0", false);
    let release = ModuleRelease::start(std::slice::from_ref(&gateway));
    let restarted = RestartedCore(fixture.workspace.root.join("replacement.pid"));
    release.publish_core(
        &candidate_version(),
        core_package(&fixture.workspace.root, &restarted),
    );
    let held = if hold_package {
        release.hold_module_download(&gateway)
    } else {
        release.hold_release_list()
    };
    let old = start_updatable(&fixture, &release, false);
    let deadline = deadline();
    let mut held = held.recv_timeout(deadline.remaining()).unwrap();
    if hold_package {
        eventually(
            &deadline,
            "background downloader wrote the incomplete body",
            || {
                fs::read_dir(&fixture.modules)
                    .ok()?
                    .filter_map(Result::ok)
                    .any(|entry| {
                        entry
                            .path()
                            .join("module")
                            .metadata()
                            .is_ok_and(|file| file.len() > 0)
                    })
                    .then_some(())
            },
        );
    }
    start_update(&old, &deadline);
    assert!(
        held.disconnected(&deadline)
            .expect("shutdown cancelled an active body read")
    );
    finish_update(&fixture, old, &restarted, &deadline);
}

fn migration_during_core_preflight(fail_ready: bool) {
    let (fixture, saved) = seed(empty_workspace(), true);
    let gateway = package(&fixture.workspace.root, "gateway", "3.1.0", false);
    let aggregate = package(&fixture.workspace.root, "aggregate", "3.1.0", false);
    let (reached, next_module) = mpsc::channel();
    let release = ModuleRelease::start_intercept(&[gateway.clone(), aggregate], move |path| {
        path.contains("/EMP-mod-aggregate-api3-").then(|| {
            let _ = reached.send(());
            404
        })
    });
    let restarted = RestartedCore(fixture.workspace.root.join("replacement.pid"));
    let core_path = release.publish_core(
        &candidate_version(),
        core_package(&fixture.workspace.root, &restarted),
    );
    let core_hold = release.hold_response(core_path);
    let gateway_hold = release.hold_module_download(&gateway);
    let old = start_updatable(&fixture, &release, fail_ready);
    let deadline = deadline();
    let gateway_hold = gateway_hold.recv_timeout(deadline.remaining()).unwrap();
    start_update(&old, &deadline);
    let core_hold = core_hold.recv_timeout(deadline.remaining()).unwrap();
    gateway_hold.resume();
    next_module.recv_timeout(deadline.remaining()).unwrap();
    assert_eq!(
        status_row(old.port, &old.session, "gateway")["active_revision"],
        saved["gateway"]["artifact"]["digest"],
        "Gateway must preserve the install table observed by the Core update preflight"
    );
    assert!(
        fixture
            .modules
            .join(format!("gateway-{}", gateway.digest))
            .is_file()
    );
    core_hold.resume();
    if fail_ready {
        wait_for_error(old.port, &old.session, "worker_failed", &deadline);
        let deadline = Deadline::after(
            test_timeout(Duration::from_secs(15))
                .with_product_wait(*NETWORK_RETRY_BACKOFF.last().unwrap()),
        );
        wait_for_artifact(&fixture, &gateway, &deadline);
        assert_eq!(release.downloads(), 1);
        assert_eq!(old.get("/healthz").status, 200);
        old.stop();
    } else {
        finish_update(&fixture, old, &restarted, &deadline);
    }
}

#[test]
fn migration_defers_gateway_until_core_update_handoff() {
    migration_during_core_preflight(false);
}

#[test]
fn migration_resumes_the_staged_gateway_after_failed_core_handoff() {
    migration_during_core_preflight(true);
}

#[test]
fn migration_publishes_the_generated_catalog_after_aggregate_recovers() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["model_groups"] = json!([{"id":"auto/recovered","name":"Recovered Aggregate",
        "policy":"priority","sources":["responses/model","native/model"]}]);
    workspace.write_config(config);
    let (fixture, saved) = seed(workspace, true);
    let missing = saved["aggregate"]["artifact"]["digest"].as_str().unwrap();
    fs::remove_file(fixture.modules.join(format!("aggregate-{missing}"))).unwrap();
    let aggregate = package(&fixture.workspace.root, "aggregate", "3.1.0", false);
    let release = ModuleRelease::start(std::slice::from_ref(&aggregate));
    let held = release.hold_module_download(&aggregate);
    let core = cold(&fixture, &release);
    let deadline = deadline();
    let held = held.recv_timeout(deadline.remaining()).unwrap();
    let catalog = emp_state::generated_catalog_path(Some(&fixture.workspace.codex_home));
    let has_model = || {
        let catalog: Value = serde_json::from_slice(&fs::read(&catalog).ok()?).ok()?;
        Some(
            catalog["models"]
                .as_array()?
                .iter()
                .any(|model| model["slug"] == "auto/recovered"),
        )
    };
    assert!(!eventually(
        &deadline,
        "initial generated catalog",
        has_model
    ));
    held.resume();
    wait_for_artifact(&fixture, &aggregate, &deadline);
    eventually(
        &deadline,
        "generated catalog contains the restored Aggregate model",
        || has_model()?.then_some(()),
    );
    core.stop();
}

#[test]
fn migration_can_use_a_cached_revision_after_restoring_execute_permission() {
    let (fixture, saved) = seed(empty_workspace(), true);
    let gateway = package(&fixture.workspace.root, "gateway", "3.1.0", false);
    let aggregate = package(&fixture.workspace.root, "aggregate", "3.1.0", false);
    let cache = fixture.modules.join(format!("gateway-{}", gateway.digest));
    gateway.stage(&fixture.modules);
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o600)).unwrap();
    let release = ModuleRelease::start(&[gateway.clone(), aggregate.clone()]);
    let core = cold(&fixture, &release);
    wait_for_artifact(&fixture, &aggregate, &deadline());
    assert_eq!(
        status_row(core.port, &core.session, "gateway")["active_revision"],
        saved["gateway"]["artifact"]["digest"]
    );
    core.stop();

    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).unwrap();
    let core = cold(&fixture, &release);
    wait_for_artifact(&fixture, &gateway, &deadline());
    assert_eq!(release.downloads(), 1, "the repaired artifact was reused");
    core.stop();
}
