use crate::support::modules::{
    BuiltModule, Fault, HeldResponse, IDS, ModuleEmp, ModuleRelease, eventually,
};
use crate::support::{
    Emp, NATIVE_TOKEN, Response, Upstream, UpstreamRequest, Workspace, http, write_file,
};
use emp_test_support::{
    Deadline, test_timeout,
    websocket::{ClientWebSocket, WebSocketPoll},
};
#[cfg(target_os = "linux")]
use emp_updater::worker::UPDATE_READY_WAIT;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::PathBuf, time::Duration};
#[cfg(target_os = "linux")]
use std::{path::Path, process::Command, thread};

const OLD_DEVICE_KEY: &str = "old-device-key";

fn old_gateway_client() -> Value {
    json!({"id":"old-device", "name":"Existing device", "created_at":1.0,
        "digest":format!("{:x}", Sha256::digest(OLD_DEVICE_KEY.as_bytes()))})
}

fn built_modules() -> Vec<BuiltModule> {
    IDS.into_iter().map(BuiltModule::current).collect()
}

struct Routes {
    first: Upstream,
    second: Upstream,
}

impl Routes {
    fn new() -> Self {
        let routes = Self {
            first: Upstream::start(),
            second: Upstream::start(),
        };
        for (id, upstream) in [("first", &routes.first), ("second", &routes.second)] {
            upstream.reply_json(&json!({"id":format!("resp-{id}"), "object":"response",
                "status":"completed", "model":"upstream-model", "output":[],
                "usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}}));
        }
        routes
    }

    fn config(&self) -> Value {
        json!({"codex_base_url":self.first.base_url(), "auto_enable_on_start":false,
            "providers":[
                {"id":"first", "base_url":self.first.base_url(), "protocol":"responses",
                    "auth_mode":"api_key", "api_key":"first-api-key"},
                {"id":"second", "base_url":self.second.base_url(), "protocol":"responses",
                    "auth_mode":"api_key", "api_key":"second-api-key"}],
            "models":[
                {"id":"first/model", "provider":"first", "upstream_id":"upstream-model", "enabled":true},
                {"id":"second/model", "provider":"second", "upstream_id":"upstream-model", "enabled":true}]})
    }

    fn configured_workspace(&self, policy: &str) -> Workspace {
        let workspace = Workspace::new();
        let mut config = self.config();
        config["decision_provider"] = json!("first");
        for (index, id) in ["first", "second"].iter().enumerate() {
            config["providers"][index]["decision_api"] =
                json!({"protocol":"openai", "model":format!("{id}-decision")});
        }
        config["model_groups"] = json!([{"id":"auto/probe", "name_prefix":"auto",
            "policy":policy, "sources":["first/model","second/model"]}]);
        workspace.write_config(config);
        workspace
    }

    fn k2_workspace(&self, settings: &[&str]) -> Workspace {
        let workspace = Workspace::new();
        let mut config = self.config();
        let clients = workspace.root.join("state/gateway-clients.json");
        for setting in settings {
            match *setting {
                "decision_provider" => config["decision_provider"] = json!("first"),
                "decision_api" => {
                    config["providers"][0]["decision_api"] =
                        json!({"protocol":"openai","model":"first-decision"});
                }
                "gateway" => write_file(&clients, &json!([old_gateway_client()]).to_string()),
                #[cfg(target_os = "linux")]
                "gateway_encrypted" => {
                    let state = workspace.root.join("state");
                    emp_state::filesystem::create_private_directory(&state).unwrap();
                    let vault =
                        emp_state::VaultStore::from_sources(None, &state.join("master.key"))
                            .unwrap();
                    let mut client = old_gateway_client();
                    client["api_key"] = json!(OLD_DEVICE_KEY);
                    vault
                        .write_encrypted_json(&clients, &json!([client]))
                        .unwrap();
                }
                "aggregate" => {
                    config["model_groups"] = json!([{"id":"auto/probe",
                        "sources":["first/model","second/model"], "policy":"priority"}]);
                }
                "empty" => {
                    config["decision_provider"] = json!("");
                    config["model_groups"] = json!([]);
                    write_file(&clients, "[]");
                }
                _ => unreachable!("unknown K2 fixture setting {setting}"),
            }
        }
        workspace.write_config(config);
        workspace
    }

    fn assert_forwarded(&self, selected: &str, path: &str, model: &str) -> UpstreamRequest {
        let (upstream, other) = match selected {
            "first" => (&self.first, &self.second),
            "second" => (&self.second, &self.first),
            _ => panic!("unknown fixture provider {selected}"),
        };
        let forwarded = upstream.next_forwarded();
        assert_eq!(forwarded.method, "POST");
        assert_eq!(forwarded.path, path);
        assert_eq!(
            forwarded.headers["authorization"],
            format!("Bearer {selected}-api-key")
        );
        assert_eq!(
            forwarded.body.as_ref().expect("forwarded body")["model"],
            model
        );
        upstream.assert_idle();
        other.assert_idle();
        forwarded
    }

    fn assert_idle(&self) {
        self.first.assert_idle();
        self.second.assert_idle();
    }
}

fn routed(emp: &Emp, key: &str, model: &str, session: &str) -> Response {
    http(
        emp.port,
        "POST",
        "/v1/responses",
        &[
            ("Authorization", &format!("Bearer {key}")),
            ("Content-Type", "application/json"),
            ("session-id", session),
        ],
        json!({"model":model,"input":"module process fixture","stream":false})
            .to_string()
            .as_bytes(),
    )
}

fn report(emp: &Emp, path: &str) -> Value {
    let response = emp.get(path);
    assert_eq!(response.status, 200, "{path}: {}", response.text());
    response.json()
}

fn assert_ok(response: &Response, selected: &str) {
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(response.json()["id"], format!("resp-{selected}"));
}

fn exercise(emp: &Emp, module: &str, routes: &Routes) {
    match module {
        "decision" => {
            let response = emp.codex(
                "POST",
                "/v1/decisions",
                Some(&json!({"state":"lifecycle", "questions":{}})),
            );
            assert_ok(&response, "first");
            routes.assert_forwarded("first", "/v1/decisions", "first-decision");
        }
        "gateway" => {
            let client = emp.post("/api/gateway/clients", &json!({"name":"Lifecycle device"}));
            assert_eq!(client.status, 200, "{}", client.text());
            let client = client.json();
            assert_ok(
                &routed(
                    emp,
                    client["api_key"].as_str().expect("device key"),
                    "first/model",
                    "lifecycle-device",
                ),
                "first",
            );
            routes.assert_forwarded("first", "/v1/responses", "upstream-model");
        }
        "aggregate" => {
            assert_ok(
                &routed(emp, NATIVE_TOKEN, "auto/probe", "lifecycle-aggregate"),
                "first",
            );
            routes.assert_forwarded("first", "/v1/responses", "upstream-model");
        }
        _ => panic!("unknown module {module}"),
    }
}

fn assert_unavailable(emp: &Emp, module: &str, routes: &Routes) {
    let response = match module {
        "decision" => emp.codex("POST", "/v1/decisions", Some(&json!({"questions":{}}))),
        "gateway" => emp.get("/api/gateway/clients"),
        "aggregate" => routed(emp, NATIVE_TOKEN, "auto/probe", "lifecycle-aggregate"),
        _ => panic!("unknown module {module}"),
    };
    if module == "aggregate" {
        assert_eq!(response.status, 503, "{}", response.text());
        assert!(
            !report(emp, "/v1/models?client_version=0.169.0")["models"]
                .as_array()
                .expect("catalog")
                .iter()
                .any(|row| row["slug"] == "auto/probe")
        );
    } else {
        assert_eq!(response.status, 404, "{}", response.text());
        assert_eq!(response.json()["error"]["code"], "module_disabled");
    }
    routes.assert_idle();
}

#[test]
fn empty_module_runtime_keeps_legacy_module_gates() {
    let workspace = Workspace::new();
    workspace.write_config(json!({"auto_enable_on_start": false}));
    let emp = workspace.start();
    for path in [
        "/api/module-runtime/team/",
        "/api/module-runtime/gateway/clients",
    ] {
        assert_eq!(emp.anonymous("GET", path).status, 404);
    }
    for (method, path) in [
        ("GET", "/api/team/status"),
        ("GET", "/api/gateway/clients"),
        ("GET", "/api/decisions/connection"),
        ("POST", "/v1/decisions"),
    ] {
        let response = emp.anonymous(method, path);
        assert_eq!(response.status, 404, "{path}: {}", response.text());
        assert_eq!(response.json()["error"]["code"], "module_disabled");
    }
    for method in ["PUT", "PATCH"] {
        assert_eq!(emp.api(method, "/api/gateway/clients", None).status, 400);
    }
}

#[test]
#[ignore = "needs current and next-version module binaries; see tests/support/modules.rs"]
fn m01_real_modules_install_update_preserve_on_failure_and_uninstall() {
    let mut modules = built_modules();
    let next: Vec<_> = IDS.into_iter().map(BuiltModule::next).collect();
    for (current, next) in modules.iter().zip(&next) {
        assert_ne!(
            current.version, next.version,
            "M01 needs a higher-version {} build",
            current.id
        );
        assert_ne!(
            current.digest, next.digest,
            "M01 needs different real artifacts"
        );
    }
    let release = ModuleRelease::start(&modules);
    let routes = Routes::new();
    let workspace = routes.configured_workspace("priority");
    let emp = release.start_emp(&workspace);
    let core_pid = emp.pid();
    for module in &modules {
        emp.change(&module.id, "install");
        let pid = emp.active(module);
        emp.change(&module.id, "enable");
        assert_eq!(emp.active(module), pid);
        exercise(&emp, &module.id, &routes);
    }
    for (index, candidate) in next.into_iter().enumerate() {
        let before: Vec<_> = modules.iter().map(|module| emp.active(module)).collect();
        release.publish(&candidate, Fault::None);
        let updates = emp.post("/api/modules", &json!({"action":"check_updates"}));
        assert_eq!(updates.status, 200, "{}", updates.text());
        let updates = updates.json();
        let offer = updates["updates"]
            .as_array()
            .expect("update offers")
            .iter()
            .find(|row| row["id"] == candidate.id)
            .expect("EMP_E2E_MODULE_NEXT_DIR must contain a higher-version build");
        assert_eq!(offer["latest_version"], candidate.version);
        let downloads = release.downloads();
        let updated = emp.post(
            "/api/modules",
            &json!({"id":candidate.id,
            "action":"update", "revision":offer["revision"]}),
        );
        assert_eq!(updated.status, 200, "{}", updated.text());
        assert!(
            release.downloads() > downloads,
            "update must download its real asset"
        );
        let replacement_pid = emp.active(&candidate);
        assert_ne!(replacement_pid, before[index]);
        emp.assert_gone(before[index]);
        modules[index] = candidate.clone();
        for (sibling, module) in modules
            .iter()
            .enumerate()
            .filter(|(sibling, _)| *sibling != index)
        {
            assert_eq!(
                emp.active(module),
                before[sibling],
                "unrelated worker changed"
            );
        }
        assert_eq!(emp.pid(), core_pid);
        exercise(&emp, &candidate.id, &routes);
        for (fault, code) in [
            (Fault::Digest, "checksum_mismatch"),
            (Fault::Executable, "module_start_failed"),
        ] {
            release.publish(&candidate, fault);
            let downloads = release.downloads();
            let failed = emp.post(
                "/api/modules",
                &json!({"id":candidate.id,"action":"install"}),
            );
            assert_eq!(failed.status, 409, "{}", failed.text());
            assert_eq!(failed.json()["error"]["code"], code);
            assert!(
                release.downloads() > downloads,
                "failure must reach the asset boundary"
            );
            assert_eq!(
                emp.active(&candidate),
                replacement_pid,
                "failed update displaced the working process"
            );
            for (sibling, module) in modules
                .iter()
                .enumerate()
                .filter(|(sibling, _)| *sibling != index)
            {
                assert_eq!(
                    emp.active(module),
                    before[sibling],
                    "failed update changed an unrelated worker"
                );
            }
            exercise(&emp, &candidate.id, &routes);
        }
        release.publish(&candidate, Fault::None);
    }
    for module in &modules {
        let pid = emp.active(module);
        let blocked = emp.post(
            "/api/modules",
            &json!({"id":module.id,"action":"uninstall"}),
        );
        assert_eq!(blocked.status, 409, "{}", blocked.text());
        assert_eq!(
            blocked.json()["error"]["code"],
            "module_disable_before_uninstall"
        );
        assert_eq!(emp.active(module), pid);
        emp.change(&module.id, "disable");
        emp.assert_gone(pid);
        assert_unavailable(&emp, &module.id, &routes);
        emp.change(&module.id, "uninstall");
        let row = emp.status(&module.id);
        assert_eq!(row["active"], false, "{row}");
        assert_eq!(row["enabled"], false, "{row}");
        assert!(row["installed_version"].is_null(), "{row}");
        assert_unavailable(&emp, &module.id, &routes);
    }
    assert_eq!(emp.pid(), core_pid);
    assert_ok(
        &routed(&emp, NATIVE_TOKEN, "first/model", "core-after-uninstall"),
        "first",
    );
    routes.assert_forwarded("first", "/v1/responses", "upstream-model");
    emp.stop();
    release
        .finish()
        .expect("module release server worker panicked");
}

#[test]
#[ignore = "needs current and next-version module binaries; see tests/support/modules.rs"]
fn m01_k2_normal_start_requires_install_and_restores_installed_modules_with_or_without_settings() {
    let modules = built_modules();
    let release = ModuleRelease::start(&modules);
    let routes = Routes::new();
    for settings in [
        &[][..],
        &["decision_provider"],
        &["decision_api"],
        &["gateway"],
        &["aggregate"],
    ] {
        let workspace = routes.k2_workspace(settings);
        let emp = release.start_emp(&workspace);
        for id in ["decision", "gateway", "aggregate", "team", "aero"] {
            let row = emp.status(id);
            assert_eq!(row["active"], false, "settings={settings:?}: {row}");
            assert_eq!(row["enabled"], false, "settings={settings:?}: {row}");
            assert!(
                row["installed_version"].is_null(),
                "settings={settings:?}: {row}"
            );
        }
        assert_ok(
            &routed(&emp, NATIVE_TOKEN, "first/model", "core-only"),
            "first",
        );
        routes.assert_forwarded("first", "/v1/responses", "upstream-model");
        for module in &modules {
            emp.change(&module.id, "install");
            emp.active(module);
        }
        if settings == ["gateway"] {
            assert_eq!(
                report(&emp, "/api/gateway/clients")["clients"][0]["id"],
                "old-device"
            );
            assert_ok(
                &routed(&emp, OLD_DEVICE_KEY, "first/model", "old-device"),
                "first",
            );
            routes.assert_forwarded("first", "/v1/responses", "upstream-model");
        }
        emp.stop();
        let restored = release.start_emp(&workspace);
        for module in &modules {
            restored.active(module);
        }
        for id in ["team", "aero"] {
            assert_eq!(restored.status(id)["active"], false);
        }
        restored.stop();
    }
    release
        .finish()
        .expect("module release server worker panicked");
}

#[cfg(target_os = "linux")]
fn spawn_bundled_upgrade(
    workspace: &Workspace,
    command: Command,
    job: &Path,
    version: &str,
    nonce: &str,
) -> ModuleEmp {
    thread::scope(|scope| {
        let (emp, receipt) = ModuleEmp::spawn_with(workspace, command, || {
            let deadline = Deadline::after(UPDATE_READY_WAIT.into());
            scope.spawn(move || {
                let ready = job.join("ready.json");
                let expected = json!({"version":version,"nonce":nonce});
                eventually(
                    &deadline,
                    "candidate Core did not acknowledge the update",
                    || {
                        let value: Value = serde_json::from_slice(&fs::read(&ready).ok()?).ok()?;
                        (value == expected).then_some(())
                    },
                );
                fs::write(job.join("success"), []).unwrap();
            })
        });
        receipt.join().expect("confirm candidate Core startup");
        emp
    })
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs embedded transition payloads and current and next Team builds; run cargo xtask module-e2e"]
fn m01_k2_bundled_update_restores_configured_or_enabled_modules() {
    #[derive(PartialEq, Eq)]
    enum TeamStart {
        Absent,
        Selected,
        Previous,
        MissingPrevious,
    }

    let modules = built_modules();
    let team = BuiltModule::current("team");
    let next_team = BuiltModule::next("team");
    let release = ModuleRelease::start(&modules);
    release.publish(&next_team, Fault::None);
    let routes = Routes::new();
    let installation = Workspace::new();
    let built_core = Path::new(env!("CARGO_BIN_EXE_EMP"));
    let executable = installation.root.join("EMP");
    fs::copy(built_core, &executable).expect("copy packaged Core");
    let version = env!("CARGO_PKG_VERSION");
    assert_ne!(team.version, version, "Team must have its own version");
    assert_eq!(UPDATE_READY_WAIT.get(), Duration::from_secs(60));

    let cases: &[(&[&str], &[&str])] = &[
        (&[], &[]),
        (&["empty"], &[]),
        (&["decision_provider"], &["decision"]),
        (&["decision_api"], &["decision"]),
        (&["gateway"], &["gateway"]),
        (&["aggregate"], &["aggregate"]),
        (&["decision_api", "aggregate"], &["decision", "aggregate"]),
        (
            &[
                "decision_provider",
                "decision_api",
                "gateway_encrypted",
                "aggregate",
            ],
            &["decision", "gateway", "aggregate"],
        ),
    ];
    let legacy_install = |enabled| {
        json!({"enabled":enabled, "versions":{"0.14.2":"0".repeat(64)},
            "previous":{"version":"0.14.1", "digest":"1".repeat(64)}})
    };
    let decision = &modules[0];
    let enable_without_package_change = (
        &["decision_api"][..],
        &["decision"][..],
        json!({"decision":{"enabled":false,"versions":{(version):decision.digest},
            "artifact":{"digest":decision.digest,"version":decision.version}}}),
        false,
        TeamStart::Absent,
    );
    let configured_cases = cases
        .iter()
        .map(|&(settings, expected)| (settings, expected, json!({}), false, TeamStart::Absent));
    let cases = std::iter::once(enable_without_package_change)
        .chain(configured_cases)
        .chain([
            (
                &["aggregate"][..],
                &["decision", "gateway", "aggregate"][..],
                json!({"decision":legacy_install(true), "gateway":legacy_install(true),
                    "aggregate":legacy_install(true), "team":{"enabled":true,
                        "versions":{"0.14.2":"0".repeat(64)},
                        "previous":{"digest":team.digest,"version":team.version}}}),
                false,
                TeamStart::Previous,
            ),
            (
                &["aggregate"][..],
                &["decision", "gateway", "aggregate"][..],
                json!({"decision":legacy_install(true), "gateway":legacy_install(true),
                    "aggregate":legacy_install(true), "team":legacy_install(true)}),
                false,
                TeamStart::MissingPrevious,
            ),
            (
                &[][..],
                &[][..],
                json!({"team":{"enabled":true,"versions":{(version):team.digest}}}),
                false,
                TeamStart::Selected,
            ),
            (
                &[][..],
                &[][..],
                json!({"decision":legacy_install(false)}),
                false,
                TeamStart::Absent,
            ),
            (
                &["gateway_encrypted"][..],
                &["gateway"][..],
                json!({}),
                true,
                TeamStart::Absent,
            ),
        ]);
    for (index, (settings, expected, mut expected_registry, damage_gateway, team_start)) in
        cases.enumerate()
    {
        let workspace = routes.k2_workspace(settings);
        let directory = workspace.root.join("state/modules");
        let registry_path = directory.join("modules.json");
        if expected_registry != json!({}) {
            write_file(&registry_path, &expected_registry.to_string());
        }
        let team_active = matches!(team_start, TeamStart::Selected | TeamStart::Previous);
        if team_active {
            fs::copy(
                built_core.with_file_name("empmod-team"),
                directory.join(format!("team-{}", team.digest)),
            )
            .expect("stage the installed Team artifact");
        }
        let clients = workspace.root.join("state/gateway-clients.json");
        let saved_clients = damage_gateway.then(|| {
            let saved = fs::read(&clients).unwrap();
            write_file(&clients, "{");
            saved
        });
        let job = installation.root.join(format!(".emp-update-m01-{index}"));
        let args = workspace.serve_arguments();
        let nonce = format!("m01-{index}");
        write_file(
            &job.join("plan.json"),
            &json!({"target":executable,"candidate":job.join("candidate"),"relative_binary":"",
                "parents":[],"args":args,"version":version,"nonce":nonce})
            .to_string(),
        );
        let ready = job.join("ready.json");
        let mut command = workspace.command_for(&executable);
        command.args(&args).env("EMP_UPDATE_READY", &ready);
        release.configure_command(&mut command);
        let emp = spawn_bundled_upgrade(&workspace, command, &job, version, &nonce);

        let registry_bytes = fs::read(&registry_path).unwrap();
        let registry: Value = serde_json::from_slice(&registry_bytes).unwrap();
        let artifacts: Vec<_> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "modules.json")
            .collect();
        assert_eq!(
            artifacts.len(),
            expected.len() + usize::from(team_active),
            "settings={settings:?}: {artifacts:?}"
        );
        for module in &modules {
            if expected.contains(&module.id.as_str()) {
                if damage_gateway && module.id == "gateway" {
                    let row = emp.status("gateway");
                    assert_eq!(row["enabled"], true, "{row}");
                    assert_eq!(row["active"], false, "{row}");
                    assert_eq!(row["installed_version"], module.version, "{row}");
                    assert_eq!(row["error"], "invalid_gateway_clients", "{row}");
                } else {
                    emp.active(module);
                }
                let install = expected_registry
                    .as_object_mut()
                    .unwrap()
                    .entry(module.id.clone())
                    .or_insert_with(|| json!({"versions":{}}));
                install["enabled"] = json!(true);
                install["versions"][version] = json!(module.digest);
                install["artifact"] = json!({"digest":module.digest,"version":module.version});
            } else {
                let row = emp.status(&module.id);
                assert_eq!(row["active"], false, "{row}");
                assert_eq!(row["enabled"], false, "{row}");
                if expected_registry.get(&module.id).is_none() {
                    assert!(row["installed_version"].is_null(), "{row}");
                }
            }
        }
        assert_eq!(registry, expected_registry, "settings={settings:?}");
        let team_status = emp.status("team");
        let team_error = match team_start {
            TeamStart::MissingPrevious => Some("incompatible_module"),
            TeamStart::Absent | TeamStart::Selected | TeamStart::Previous => None,
        };
        assert_eq!(
            team_status["enabled"],
            team_start != TeamStart::Absent,
            "{team_status}"
        );
        assert_eq!(team_status["active"], team_active, "{team_status}");
        assert_eq!(team_status["error"], json!(team_error), "{team_status}");
        assert_eq!(emp.status("aero")["active"], false);
        if team_active {
            assert_eq!(team_status["restart_required"], false, "{team_status}");
            assert_eq!(
                team_status["installed_version"], team.version,
                "{team_status}"
            );
            assert_eq!(team_status["active_version"], team.version, "{team_status}");
            assert_eq!(team_status["active_revision"], team.digest, "{team_status}");
            let panel = emp.get("/assets/module-team.js");
            assert_eq!(panel.status, 200, "{}", panel.text());
            let updates = emp.post("/api/modules", &json!({"action":"check_updates"}));
            assert_eq!(updates.status, 200, "{}", updates.text());
            let updates = updates.json();
            let offer = updates["updates"]
                .as_array()
                .expect("update offers")
                .iter()
                .find(|row| row["id"] == "team")
                .expect("higher-version Team offer");
            assert_eq!(offer["current_version"], team.version);
            assert_eq!(offer["latest_version"], next_team.version);
        }
        if team_start == TeamStart::Previous {
            emp.change("team", "disable");
            let disabled = emp.status("team");
            assert_eq!(disabled["enabled"], false, "{disabled}");
            assert_eq!(disabled["active"], false, "{disabled}");
            let mut disabled_registry = expected_registry.clone();
            disabled_registry["team"]["enabled"] = json!(false);
            let saved: Value = serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap();
            assert_eq!(saved, disabled_registry);

            emp.change("team", "enable");
            let enabled = emp.status("team");
            assert_eq!(enabled["enabled"], true, "{enabled}");
            assert_eq!(enabled["active"], true, "{enabled}");
            assert_eq!(enabled["active_revision"], team.digest, "{enabled}");
            assert!(enabled["error"].is_null(), "{enabled}");
            assert_eq!(enabled["restart_required"], false, "{enabled}");
            assert_eq!(fs::read(&registry_path).unwrap(), registry_bytes);
        }
        if expected.is_empty() {
            assert_ok(
                &routed(&emp, NATIVE_TOKEN, "first/model", "core-only"),
                "first",
            );
            routes.assert_forwarded("first", "/v1/responses", "upstream-model");
        }
        if expected.contains(&"aggregate") {
            exercise(&emp, "aggregate", &routes);
        }
        if settings.contains(&"decision_provider") && settings.contains(&"decision_api") {
            exercise(&emp, "decision", &routes);
        }
        let emp = if let Some(saved) = saved_clients {
            assert_eq!(fs::read(&clients).unwrap(), b"{");
            emp.stop();
            fs::write(clients, saved).unwrap();
            let mut command = workspace.command_for(&executable);
            command.args(workspace.serve_arguments());
            let restarted = ModuleEmp::spawn(&workspace, command);
            restarted.active(
                modules
                    .iter()
                    .find(|module| module.id == "gateway")
                    .unwrap(),
            );
            restarted
        } else {
            emp
        };
        if settings.contains(&"gateway") || settings.contains(&"gateway_encrypted") {
            assert_ok(
                &routed(&emp, OLD_DEVICE_KEY, "first/model", "old-device"),
                "first",
            );
            routes.assert_forwarded("first", "/v1/responses", "upstream-model");
        }
        emp.stop();
    }
    release
        .finish()
        .expect("module release server worker panicked");
}

#[test]
#[ignore = "needs current and next-version module binaries; see tests/support/modules.rs"]
fn m02_decision_routes_to_default_and_overridden_real_services() {
    let module = BuiltModule::current("decision");
    let release = ModuleRelease::start(std::slice::from_ref(&module));
    let routes = Routes::new();
    let workspace = routes.configured_workspace("priority");
    let emp = release.start_emp(&workspace);
    emp.change("decision", "install");
    let pid = emp.active(&module);
    assert_decision_panel(&emp, &module.digest);
    exercise_decision_services(&emp, &routes);
    emp.change("decision", "disable");
    emp.assert_gone(pid);
    assert_unavailable(&emp, "decision", &routes);
    emp.change("decision", "enable");
    emp.active(&module);
    let connection = report(&emp, "/api/decisions/connection");
    let local_key = connection["api_key"].as_str().unwrap();
    routes.second.reply_json(&json!({"id":"resp-second"}));
    let reply = http(
        emp.port,
        "POST",
        "/v1/systemone",
        &[
            ("Authorization", &format!("Bearer {local_key}")),
            ("Content-Type", "application/json"),
        ],
        b"{}",
    );
    assert_ok(&reply, "second");
    let forwarded = routes.assert_forwarded("second", "/v1/systemone", "saved-decision");
    assert_decision_credential(&forwarded, local_key);
    emp.stop();
    release
        .finish()
        .expect("module release server worker panicked");
}

#[test]
#[ignore = "needs both real Decision binaries; run cargo xtask module-e2e"]
fn m02_decision_api3_cold_start_uses_one_worker_and_serves_the_legacy_urls() {
    let mut api2 = BuiltModule::current("decision");
    let mut api3 = BuiltModule::decision_api3();
    let routes = Routes::new();
    let workspace = routes.configured_workspace("priority");
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let (legacy, api2_starts) = api2.stage_with_start_log(&directory);
    let (current, api3_starts) = api3.stage_with_start_log(&directory);
    let installs = json!({"decision":{"enabled":true,"versions":{},
        "artifact":legacy,"by_host_api":{"3":{"artifact":current}}}});
    write_file(&directory.join("modules.json"), &installs.to_string());
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    let emp = ModuleEmp::spawn(&workspace, command);
    let pid = emp.active(&api3);
    emp.assert_not_running(&api2);
    assert_esm_panel(&emp, &api3);
    exercise_decision_services(&emp, &routes);
    assert_eq!(emp.active(&api3), pid);
    emp.assert_not_running(&api2);
    emp.stop();
    assert_eq!(fs::read_to_string(api2_starts).unwrap(), "");
    assert_eq!(fs::read_to_string(api3_starts).unwrap(), format!("{pid}\n"));
}

fn assert_esm_panel(emp: &ModuleEmp, module: &BuiltModule) {
    let status = emp.status(&module.id);
    let panel = &status["ui"]["panel"];
    assert_eq!(panel["format"], "esm", "{status}");
    assert_eq!(panel["id"], "settings");
    assert_eq!(panel["settings"], true);
    assert_eq!(panel["digest"], module.digest);
    assert_eq!(panel["revision"], module.version);
    if module.id == "aggregate" {
        assert_eq!(status["ui"]["toolbar"]["slot"], "model-routes");
        assert_eq!(status["ui"]["toolbar"]["id"], "catalog_aggregate_open");
    } else {
        assert!(status["ui"]["toolbar"].is_null(), "{status}");
    }
    assert_eq!(status["ui"]["model_editor"], false, "{status}");
    let path = format!("/assets/module-{}.js", module.id);
    let asset = panel["url"].as_str().unwrap();
    let expected = format!(
        "{path}?digest={}&panel=settings&revision={}",
        module.digest, module.version
    );
    assert_eq!(asset, expected);
    let response = emp.get(asset);
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(
        response.header("Content-Type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(response.header("Cache-Control"), Some("no-store"));
    let source = match module.id.as_str() {
        "gateway" => include_str!("../../../emp-mod-gateway-api3/web/panel.js"),
        "decision" => include_str!("../../../emp-mod-decision-api3/web/panel.js"),
        "aggregate" => include_str!("../../../emp-mod-aggregate-api3/web/panel.js"),
        _ => unreachable!(),
    };
    assert_eq!(response.body, source.as_bytes());
    assert_eq!(
        http(
            emp.port,
            "GET",
            asset,
            &[("Origin", "http://foreign.invalid")],
            b""
        )
        .status,
        404
    );
    for url in [
        format!("{path}?revision={}", module.digest),
        path,
        asset.replace(&format!("revision={}", module.version), "revision=old"),
    ] {
        let response = emp.get(&url);
        assert_eq!(response.status, 404, "{url}: {}", response.text());
    }
}

fn assert_decision_panel(emp: &ModuleEmp, digest: &str) {
    assert_eq!(
        emp.status("decision")["ui"]["factory"],
        "createDecisionSettings"
    );
    let path = "/assets/module-decision.js";
    let source = include_bytes!("../../../emp-mod-decision/web/decision-settings.js");
    for url in [path.into(), format!("{path}?revision={digest}")] {
        let response = emp.get(&url);
        assert_eq!(response.status, 200, "{url}: {}", response.text());
        assert_eq!(
            response.header("Content-Type"),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(response.header("Cache-Control"), Some("no-store"));
        assert_eq!(response.body, source);
    }
    let stale = emp.get(&format!("{path}?revision=stale"));
    assert_eq!(stale.status, 404);
    assert_eq!(stale.header("Content-Type"), Some("text/plain"));
    assert!(stale.body.is_empty());
}

fn assert_decision_credential(request: &UpstreamRequest, local_key: &str) {
    assert_eq!(
        request
            .raw_headers
            .iter()
            .filter(|(name, _)| name == "authorization")
            .count(),
        1,
        "forwarded Authorization field count"
    );
    assert!(
        request
            .raw_headers
            .iter()
            .all(|(_, value)| !value.contains(local_key)),
        "a forwarded header contains the local Decision key"
    );
}

fn exercise_decision_services(emp: &Emp, routes: &Routes) {
    let connection = report(emp, "/api/decisions/connection");
    let local_key = connection["api_key"].as_str().unwrap();
    let bearer = format!("Bearer {local_key}");
    let mut expected_calls = Vec::new();
    for (provider, explicit, selected, expected_model) in [
        (None, None, "first", "first-decision"),
        (Some("second"), None, "second", "second-decision"),
        (
            Some("first"),
            Some("explicit-decision"),
            "first",
            "explicit-decision",
        ),
    ] {
        let mut headers = vec![
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
            ("TypeSafe-Danger-Zone-Long-Context", "yes"),
            ("TypeSafe-Danger-Zone-Images", "enabled"),
            ("X-Unrelated", "private"),
            ("thread-id", expected_model),
        ];
        if let Some(provider) = provider {
            headers.push(("X-EMP-Provider", provider));
        }
        let mut body = json!({"state":"routing fixture","questions":{}});
        if let Some(model) = explicit {
            body["model"] = json!(model);
        }
        let response = http(
            emp.port,
            "POST",
            "/v1/decisions",
            &headers,
            body.to_string().as_bytes(),
        );
        assert_ok(&response, selected);
        let forwarded = routes.assert_forwarded(selected, "/v1/decisions", expected_model);
        assert_decision_credential(&forwarded, local_key);
        assert_eq!(
            forwarded.headers["typesafe-danger-zone-long-context"],
            "yes"
        );
        assert_eq!(forwarded.headers["typesafe-danger-zone-images"], "enabled");
        assert!(!forwarded.headers.contains_key("x-unrelated"));
        assert!(!forwarded.headers.contains_key("x-emp-provider"));
        expected_calls.push((expected_model, selected, 200));
    }
    let mut config = report(emp, "/api/config");
    let preference = json!({"protocol":"systemone","model":"saved-decision"});
    config["decision_provider"] = json!("second");
    config["providers"][1]["decision_api"] = preference.clone();
    let saved = emp.post("/api/config", &config);
    assert_eq!(saved.status, 200, "{}", saved.text());
    let persisted = report(emp, "/api/config");
    assert_eq!(persisted["decision_provider"], "second");
    assert_eq!(persisted["providers"][1]["decision_api"], preference);
    let mut config = persisted;
    config["decision_provider"] = json!("first");
    config["providers"][1]["decision_api"]["protocol"] = json!("invalid");
    let rejected = emp.post("/api/config", &config);
    assert_eq!(rejected.status, 400, "{}", rejected.text());
    let persisted = report(emp, "/api/config");
    assert_eq!(persisted["decision_provider"], "second");
    assert_eq!(persisted["providers"][1]["decision_api"], preference);

    let body = br#"{"error":{"message":"second decision busy"}}"#;
    routes.second.configure_with_headers(
        429,
        "application/problem+json",
        body.as_slice(),
        &[("Retry-After", "12")],
    );
    let reply = http(
        emp.port,
        "POST",
        "/v1/systemone",
        &[
            ("Authorization", &bearer),
            ("Content-Type", "application/json"),
            ("thread-id", "saved-decision"),
        ],
        b"{}",
    );
    assert_eq!(reply.status, 429, "{}", reply.text());
    assert_eq!(
        reply.header("Content-Type"),
        Some("application/problem+json")
    );
    assert_eq!(reply.header("Retry-After"), Some("12"));
    assert_eq!(reply.body, body);
    let forwarded = routes.assert_forwarded("second", "/v1/systemone", "saved-decision");
    assert_decision_credential(&forwarded, local_key);
    expected_calls.push(("saved-decision", "second", 429));

    routes.second.reply_json(&json!({"data":[
        {"id":"z-decision","name":"Zulu","architecture":{"output_modalities":["decisions"]}},
        {"id":"text-only","name":"Text","architecture":{"output_modalities":["text"]}},
        {"id":"gpt-6-luna","name":"Luna"},
        {"id":"a-decision","name":"Alpha","architecture":{"output_modalities":["text","decisions"]}}
    ]}));
    for (protocol, path, models) in [
        (
            "openrouter",
            "/v1/models?output_modalities=decisions",
            json!([
                {"id":"a-decision","name":"Alpha"},{"id":"z-decision","name":"Zulu"}
            ]),
        ),
        (
            "openai",
            "/v1/models",
            json!([
                {"id":"a-decision","name":"Alpha"},{"id":"gpt-6-luna","name":"Luna"},
                {"id":"z-decision","name":"Zulu"}
            ]),
        ),
    ] {
        let discovered = emp.post(
            "/api/decisions/models",
            &json!({"provider":"second","protocol":protocol}),
        );
        assert_eq!(discovered.status, 200, "{}", discovered.text());
        let forwarded = routes.second.next_request();
        assert_eq!(forwarded.method, "GET");
        assert_eq!(forwarded.path, path);
        assert_eq!(forwarded.headers["authorization"], "Bearer second-api-key");
        assert_decision_credential(&forwarded, local_key);
        assert_eq!(discovered.json(), json!({"models":models}));
    }
    routes.assert_idle();

    let calls = report(emp, "/api/calls?start=0&end=4102444800");
    let records = calls["records"].as_array().unwrap();
    assert_eq!(records.len(), expected_calls.len(), "{calls}");
    for (model, provider, status) in expected_calls {
        let row = records
            .iter()
            .find(|row| row["parent_thread_id"] == model)
            .expect("Decision call receipt");
        assert_eq!(row["route"], "decisions", "{row}");
        assert_eq!(row["model_id"], model, "{row}");
        assert_eq!(row["provider_id"], provider, "{row}");
        assert_eq!(row["status"], status, "{row}");
    }
}

const GATEWAY_CLIENTS: &str = "/api/gateway/clients";
const REPORT_CALLS: &str = "/api/calls?start=0&end=4102444800";
const SHARED_GATEWAY_KEY: &str =
    "emp-local-0000000000000000000000000000000000000000000000000000000000000001";

fn start_gateway(
    workspace: &Workspace,
    api2: &mut BuiltModule,
    api3: Option<&mut BuiltModule>,
) -> (ModuleEmp, PathBuf, Option<PathBuf>) {
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let (decision, _) = BuiltModule::current("decision").stage_with_start_log(&directory);
    let (legacy, api2_starts) = api2.stage_with_start_log(&directory);
    let mut installs = json!({
        "decision":{"enabled":true,"versions":{},"artifact":decision},
        "gateway":{"enabled":true,"versions":{},"artifact":legacy}
    });
    let api3_starts = api3.map(|api3| {
        let (current, starts) = api3.stage_with_start_log(&directory);
        installs["gateway"]["by_host_api"] = json!({"3":{"artifact":current}});
        starts
    });
    write_file(&directory.join("modules.json"), &installs.to_string());
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    (
        ModuleEmp::spawn(workspace, command),
        api2_starts,
        api3_starts,
    )
}

#[test]
#[ignore = "needs both real Gateway binaries; run cargo xtask module-e2e"]
fn m02_gateway_api2_and_api3_enforce_the_same_device_contract() {
    for v3 in [false, true] {
        let mut api2 = BuiltModule::current("gateway");
        let mut api3 = v3.then(BuiltModule::gateway_api3);
        let routes = Routes::new();
        let workspace = Workspace::new();
        workspace.write_config(gateway_fixture_config(&routes));
        write_file(
            &workspace.root.join("state/gateway-key"),
            SHARED_GATEWAY_KEY,
        );
        write_file(
            &workspace.root.join("state/gateway-clients.json"),
            &json!([{"id":"same-key-device","name":"Same key device","created_at":1.0,
                "digest":format!("{:x}", Sha256::digest(SHARED_GATEWAY_KEY.as_bytes()))}])
            .to_string(),
        );
        let (emp, api2_starts, api3_starts) = start_gateway(&workspace, &mut api2, api3.as_mut());
        let module = api3.as_ref().unwrap_or(&api2);
        let pid = emp.active(module);
        if v3 {
            emp.assert_not_running(&api2);
        }

        if v3 {
            assert_esm_panel(&emp, module);
        } else {
            let panel = emp.get(&format!(
                "/assets/module-gateway.js?revision={}",
                module.digest
            ));
            assert_eq!(panel.status, 200);
            assert_eq!(
                panel.body,
                include_bytes!("../../../emp-mod-gateway/web/gateway-settings.js")
            );
            assert_eq!(
                emp.status("gateway")["ui"]["factory"],
                "createGatewaySettings"
            );
        }
        let device = gateway_client(&emp, &json!({"name":"  Desktop  "}));
        let remaining = gateway_client(&emp, &json!({"name":"Laptop"}));
        assert_eq!(device["name"], "Desktop");
        assert_eq!(remaining["name"], "Laptop");
        let device_key = device["api_key"].as_str().unwrap();
        for (key, id, name) in [
            (SHARED_GATEWAY_KEY, "shared", ""),
            (device_key, device["id"].as_str().unwrap(), "Desktop"),
            (
                remaining["api_key"].as_str().unwrap(),
                remaining["id"].as_str().unwrap(),
                "Laptop",
            ),
        ] {
            assert_ok(&routed(&emp, key, "first/model", "gateway-http"), "first");
            let forwarded = routes.assert_forwarded("first", "/v1/responses", "upstream-model");
            assert_gateway_caller(&emp, &forwarded, id, name);
        }
        let usage = report(
            &emp,
            "/api/gateway/usage?group=device&start=0&end=4102444800",
        );
        let rows = usage["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "{usage}");
        for client in [&device, &remaining] {
            let row = rows
                .iter()
                .find(|row| row["caller_id"] == client["id"])
                .unwrap();
            assert_eq!(row["caller_name"], client["name"]);
            assert_eq!(row["calls"], 1, "{row}");
            assert_eq!(row["completed"], 1, "{row}");
            assert_eq!(row["input_tokens"], 7, "{row}");
            assert_eq!(row["output_tokens"], 3, "{row}");
            assert_eq!(row["models"][0]["model"], "upstream-model", "{row}");
        }
        let denied = routed(&emp, device_key, "second/model", "gateway-forward");
        assert_eq!(denied.status, 401, "{}", denied.text());
        assert!(
            denied
                .text()
                .contains("forward provider requires an incoming Authorization header")
        );
        routes.assert_idle();
        assert_ok(
            &routed(&emp, NATIVE_TOKEN, "second/model", "forward-control"),
            "second",
        );
        let forwarded = routes.second.next_forwarded();
        assert_eq!(
            forwarded.headers["authorization"],
            format!("Bearer {NATIVE_TOKEN}")
        );
        assert_eq!(emp.active(module), pid);
        if v3 {
            emp.assert_not_running(&api2);
        }

        for (method, body, message) in [
            (
                "POST",
                json!({"name":"   "}),
                "Caller name must contain 1–64 characters",
            ),
            ("POST", json!({"id":""}), "A device key ID is required"),
            ("DELETE", json!({}), "A device key ID is required"),
            ("POST", json!({"id":"missing"}), "Device key was not found"),
        ] {
            let reply = emp.api(method, GATEWAY_CLIENTS, Some(&body));
            assert_eq!(reply.status, 400, "{}", reply.text());
            assert_eq!(reply.json()["error"]["message"], message);
        }
        let absent = emp.api("DELETE", GATEWAY_CLIENTS, Some(&json!({"id":"missing"})));
        assert_eq!(absent.json(), json!({"ok":true}));
        let replacement = gateway_client(&emp, &json!({"id":device["id"]}));
        assert_eq!(replacement["id"], device["id"]);
        assert_eq!(replacement["name"], device["name"]);
        assert_ne!(replacement["api_key"], device["api_key"]);
        assert_eq!(
            routed(&emp, device_key, "first/model", "superseded").status,
            401
        );
        routes.assert_idle();

        gateway_websocket(&emp, &routes, &replacement);
        assert_eq!(
            routed(
                &emp,
                replacement["api_key"].as_str().unwrap(),
                "first/model",
                "revoked"
            )
            .status,
            401
        );
        routes.assert_idle();
        assert_device_history(&emp, &replacement, &remaining);
        let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
        let mut forward = gateway_socket(&emp, remaining["api_key"].as_str().unwrap(), &deadline);
        forward.send_json_before(
            &json!({"type":"response.create","model":"second/model","input":"Gateway WS forward"}),
            &deadline,
        ).unwrap();
        let frame = forward
            .poll_receive_text_with_timeout(deadline.remaining())
            .unwrap();
        let WebSocketPoll::Text(text) = frame else {
            panic!("unexpected Gateway WS forward frame: {frame:?}");
        };
        let event: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(event["type"], "error", "{event}");
        assert_eq!(event["status"], denied.status, "{event}");
        assert_eq!(
            event["error"]["message"],
            denied.json()["error"]["message"],
            "{event}"
        );
        routes.assert_idle();
        forward.close();
        emp.change("gateway", "disable");
        emp.assert_gone(pid);
        assert_unavailable(&emp, "gateway", &routes);
        assert_eq!(
            routed(
                &emp,
                remaining["api_key"].as_str().unwrap(),
                "first/model",
                "disabled"
            )
            .status,
            401
        );
        let local = http(
            emp.port,
            "POST",
            "/v1/decisions",
            &[
                ("Authorization", &format!("Bearer {SHARED_GATEWAY_KEY}")),
                ("Content-Type", "application/json"),
            ],
            br#"{"questions":{}}"#,
        );
        assert_ok(&local, "first");
        routes.assert_forwarded("first", "/v1/decisions", "first-decision");
        emp.stop();
        if let Some(api3_starts) = api3_starts {
            assert_eq!(fs::read_to_string(api2_starts).unwrap(), "");
            assert_eq!(fs::read_to_string(api3_starts).unwrap(), format!("{pid}\n"));
        }
    }
}

fn gateway_fixture_config(routes: &Routes) -> Value {
    let mut config = routes.config();
    config["providers"][1]["auth_mode"] = json!("forward");
    config["decision_provider"] = json!("first");
    config["providers"][0]["decision_api"] = json!({"protocol":"openai","model":"first-decision"});
    config
}

fn gateway_client(emp: &Emp, body: &Value) -> Value {
    let reply = emp.post(GATEWAY_CLIENTS, body);
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()
}

fn assert_gateway_caller(emp: &Emp, forwarded: &UpstreamRequest, id: &str, name: &str) {
    let request = &forwarded.headers["x-emp-request-id"];
    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    let matching = eventually(&deadline, "Gateway call receipt", || {
        let calls = report(emp, REPORT_CALLS);
        let records: Vec<_> = calls["records"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["request_id"] == *request)
            .cloned()
            .collect();
        (!records.is_empty()).then_some(records)
    });
    assert_eq!(matching.len(), 1, "{matching:?}");
    assert_eq!(matching[0]["caller_id"], id, "{matching:?}");
    assert_eq!(matching[0]["provider_id"], "first", "{matching:?}");
    assert_eq!(
        matching[0]["caller_name"].as_str().unwrap_or_default(),
        name
    );
}

fn gateway_socket(emp: &Emp, key: &str, deadline: &Deadline) -> ClientWebSocket {
    ClientWebSocket::connect(
        &format!("ws://127.0.0.1:{}/v1/responses", emp.port),
        &BTreeMap::from([("Authorization".into(), format!("Bearer {key}"))]),
        deadline.remaining(),
    )
    .unwrap()
}

fn gateway_websocket(emp: &Emp, routes: &Routes, client: &Value) {
    routes.first.reply_response_script(&[1, 2, 3].map(|turn| {
        json!({"id":format!("resp-device-{turn}"),"object":"response","status":"completed",
            "model":"upstream-model","output":[],"usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}})
    }));
    let budget = test_timeout(Duration::from_secs(5));
    let key = client["api_key"].as_str().unwrap();
    let connect = || gateway_socket(emp, key, &Deadline::after(budget));
    let mut two_turns = connect();
    let mut revoked = connect();
    let body = json!({"type":"response.create","model":"first/model","input":"Gateway WS"});
    let mut requests = Vec::new();
    for turn in 1..=3 {
        let socket = if turn == 3 {
            &mut revoked
        } else {
            &mut two_turns
        };
        let deadline = Deadline::after(budget);
        socket.send_json_before(&body, &deadline).unwrap();
        loop {
            let frame = socket
                .poll_receive_text_with_timeout(deadline.remaining())
                .unwrap();
            let WebSocketPoll::Text(payload) = frame else {
                panic!("unexpected Gateway WS frame: {frame:?}")
            };
            let event: Value = serde_json::from_str(&payload).unwrap();
            assert_ne!(event["type"], "error", "{event}");
            if event["type"] == "response.completed" {
                assert_eq!(event["response"]["status"], "completed", "{event}");
                break;
            }
            deadline.accept((), "Gateway WS completion").unwrap();
        }
        requests.push(routes.assert_forwarded("first", "/v1/responses", "upstream-model"));
    }
    assert_ne!(
        requests[0].headers["x-emp-request-id"],
        requests[1].headers["x-emp-request-id"]
    );
    for request in &requests {
        assert_gateway_caller(emp, request, client["id"].as_str().unwrap(), "Desktop");
    }
    let usage = report(
        emp,
        "/api/gateway/usage?group=device&start=0&end=4102444800",
    );
    let device = usage["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["caller_id"] == client["id"])
        .unwrap();
    assert_eq!(device["calls"], 5, "{device}");
    assert_eq!(device["completed"], 4, "{device}");
    assert_eq!(device["input_tokens"], 28, "{device}");
    assert_eq!(device["output_tokens"], 12, "{device}");

    let removed = emp.api("DELETE", GATEWAY_CLIENTS, Some(&json!({"id":client["id"]})));
    assert_eq!(removed.status, 200, "{}", removed.text());
    assert_eq!(removed.json(), json!({"ok":true}));
    let exhausted = Deadline::after(budget);
    revoked.send_json_before(&body, &exhausted).unwrap();
    assert_eq!(
        revoked
            .poll_receive_text_with_timeout(exhausted.remaining())
            .unwrap(),
        WebSocketPoll::Closed { code: Some(1008) }
    );
    routes.assert_idle();
    two_turns.close();
}

/// Per-device call history; checked after every rejection a revoked key can
/// still reach, so a rejected call that is recorded fails it.
fn assert_device_history(emp: &Emp, revoked: &Value, remaining: &Value) {
    let history = report(emp, "/api/gateway/usage?start=0&end=4102444800");
    for (id, count) in [(&revoked["id"], 5), (&remaining["id"], 1)] {
        let recorded: u64 = history["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["caller_id"] == *id)
            .map(|row| row["calls"].as_u64().unwrap())
            .sum();
        assert_eq!(recorded, count, "{history}");
    }
}

#[test]
#[ignore = "needs both real Gateway binaries; run cargo xtask module-e2e"]
fn m02_gateway_api2_and_api3_preserve_a_bad_device_file() {
    for v3 in [false, true] {
        let mut api2 = BuiltModule::current("gateway");
        let mut api3 = v3.then(BuiltModule::gateway_api3);
        let routes = Routes::new();
        let workspace = routes.configured_workspace("priority");
        let path = workspace.root.join("state/gateway-clients.json");
        let bytes = format!("[{},", old_gateway_client());
        write_file(&path, &bytes);
        write_file(
            &workspace.root.join("state/gateway-key"),
            SHARED_GATEWAY_KEY,
        );
        let (emp, _, _) = start_gateway(&workspace, &mut api2, api3.as_mut());
        let rejected = || {
            assert_eq!(emp.status("gateway")["error"], "invalid_gateway_clients");
            assert_unavailable(&emp, "gateway", &routes);
            for key in [OLD_DEVICE_KEY, SHARED_GATEWAY_KEY] {
                assert_eq!(
                    routed(&emp, key, "first/model", "bad-device-store").status,
                    401
                );
            }
            for (method, body) in [
                ("POST", json!({"name":"new device"})),
                ("POST", json!({"id":"old-device"})),
                ("DELETE", json!({"id":"old-device"})),
            ] {
                let reply = emp.api(method, GATEWAY_CLIENTS, Some(&body));
                assert_eq!(reply.status, 404, "{}", reply.text());
                assert_eq!(reply.json()["error"]["code"], "module_disabled");
            }
            routes.assert_idle();
            assert_eq!(fs::read(&path).unwrap(), bytes.as_bytes());
        };
        rejected();
        emp.change("gateway", "disable");
        let enabled = emp.post("/api/modules", &json!({"id":"gateway","action":"enable"}));
        assert_eq!(enabled.status, 409, "{}", enabled.text());
        assert_eq!(enabled.json()["error"]["code"], "invalid_gateway_clients");
        rejected();
        emp.stop();
        assert_eq!(fs::read(&path).unwrap(), bytes.as_bytes());
    }
}

#[test]
#[ignore = "needs both real Aggregate binaries; run cargo xtask module-e2e"]
fn m02_aggregate_api2_and_api3_enforce_the_same_routing_contract() {
    for use_api3 in [false, true] {
        let routes = Routes::new();
        let workspace = aggregate_workspace(&routes);
        let directory = workspace.root.join("state/modules");
        fs::create_dir_all(&directory).unwrap();
        let mut api2 = BuiltModule::current("aggregate");
        let (legacy, api2_starts) = api2.stage_with_start_log(&directory);
        let mut installs = json!({"aggregate":{"enabled":true,"versions":{},"artifact":legacy}});
        let api3 = use_api3.then(|| {
            let mut module = BuiltModule::aggregate_api3();
            let (artifact, starts) = module.stage_with_start_log(&directory);
            installs["aggregate"]["by_host_api"] = json!({"3":{"artifact":artifact}});
            (module, starts)
        });
        write_file(&directory.join("modules.json"), &installs.to_string());
        let mut command = workspace.command();
        command.args(workspace.serve_arguments());
        let emp = ModuleEmp::spawn(&workspace, command);
        let module = api3.as_ref().map_or(&api2, |(module, _)| module);
        let pid = emp.active(module);
        if use_api3 {
            assert_esm_panel(&emp, module);
        } else {
            let panel = emp.get(&format!(
                "/assets/module-aggregate.js?revision={}",
                module.digest
            ));
            assert_eq!(panel.status, 200, "{}", panel.text());
            assert_eq!(
                panel.body,
                include_bytes!("../../../emp-mod-aggregate/web/aggregate-settings.js")
            );
        }
        assert_aggregate_catalog(&emp, true);

        for (group, thread, session, account) in [
            ("probe", "priority", "window", "a"),
            ("balanced", "balanced", "window", "b"),
            ("rotate", "thread-a", "window-1", "a"),
            ("rotate", "thread-a", "window-2", "a"),
            ("rotate", "thread-b", "window-2", "b"),
            ("rotate", "thread-a", "window-3", "a"),
            ("exhausted", "exhausted", "window", "a"),
            ("local", "local", "window", "b"),
        ] {
            let reply = aggregate_request(&emp, group, thread, session);
            assert_ok(&reply, "first");
            assert_aggregate_account(&routes, account);
        }
        let mixed = aggregate_request(&emp, "mixed", "mixed", "window");
        assert_eq!(mixed.status, 503, "{}", mixed.text());
        assert_eq!(
            mixed.json()["error"]["message"],
            "EMP 请求处理出错\n[EMP] provider for model is missing or disabled: auto/mixed: quota balance requires accounts on the same subscription plan"
        );
        routes.assert_idle();

        assert_eq!(emp.active(module), pid);
        if let Some((_, starts)) = &api3 {
            emp.assert_not_running(&api2);
            assert_eq!(fs::read_to_string(&api2_starts).unwrap(), "");
            assert_eq!(fs::read_to_string(starts).unwrap(), format!("{pid}\n"));
        }
        emp.change("aggregate", "disable");
        emp.assert_gone(pid);
        assert_aggregate_catalog(&emp, false);
        let disabled = aggregate_request(&emp, "probe", "cooled", "window");
        assert_eq!(disabled.status, 503, "{}", disabled.text());
        assert_eq!(
            disabled.json()["error"]["message"],
            "EMP 请求处理出错\n[EMP] provider for model is missing or disabled: auto/probe: Aggregate Routing is disabled"
        );
        routes.assert_idle();
        assert_ok(
            &routed(&emp, SHARED_GATEWAY_KEY, "first/model", "direct-route"),
            "first",
        );
        routes.assert_forwarded("first", "/v1/responses", "upstream-model");
        emp.change("aggregate", "enable");
        emp.active(module);
        assert_ok(
            &aggregate_request(&emp, "rotate", "thread-b", "window-3"),
            "first",
        );
        assert_aggregate_account(&routes, "b");

        for (session, account) in [
            ("session-a", "a"),
            ("session-b", "b"),
            ("session-a", "a"),
            ("session-b", "b"),
        ] {
            let reply = routed(&emp, SHARED_GATEWAY_KEY, "auto/rotate", session);
            assert_ok(&reply, "first");
            assert_aggregate_account(&routes, account);
        }

        routes.first.configure(
            429,
            "application/json",
            br#"{"error":{"code":"rate_limit_exceeded","message":"fixture rate limit"}}"#,
        );
        let limited = aggregate_request(&emp, "probe", "cooled", "window");
        assert_eq!(limited.status, 429, "{}", limited.text());
        assert_aggregate_account(&routes, "a");
        routes
            .first
            .reply_json(&json!({"id":"resp-first","object":"response",
            "status":"completed","model":"upstream-model","output":[]}));
        assert_ok(
            &aggregate_request(&emp, "probe", "cooled", "window"),
            "first",
        );
        assert_aggregate_account(&routes, "b");
        emp.stop();
    }
}

fn aggregate_workspace(routes: &Routes) -> Workspace {
    let workspace = Workspace::new();
    write_file(
        &workspace.codex_home.join("auth.json"),
        &json!({
            "auth_mode":"apikey","OPENAI_API_KEY":SHARED_GATEWAY_KEY,"emp_local_connection":true
        })
        .to_string(),
    );
    write_file(
        &workspace.root.join("native.json"),
        &json!({"models":[{
            "slug":"upstream-model","supported_in_api":true,"context_window":128000
        }]})
        .to_string(),
    );
    let state = workspace.root.join("state");
    emp_state::filesystem::create_private_directory(&state).unwrap();
    let vault = emp_state::VaultStore::from_sources(None, &state.join("master.key")).unwrap();
    let mut config = routes.config();
    config["accounts"] = json!(
        [
            ("a", "pro", 80),
            ("b", "pro", 10),
            ("zero", "pro", 100),
            ("other", "plus", 30)
        ]
        .map(|(id, plan, used)| {
            let path = emp_state::account_auth_path(&config, id, &workspace.config_path).unwrap();
            vault
                .write_encrypted_json(
                    &path,
                    &json!({"tokens":{
                        "access_token":format!("{id}-token"),"account_id":format!("{id}-owner")
                    }}),
                )
                .unwrap();
            json!({"id":id,"prefix":id,"auth_file":path,"quota":{
                "plan_type":plan,"rate_limits":{"primary":{"usedPercent":used}}
            }})
        })
    );
    config["model_groups"] = json!([
        ("probe", "priority", ["a/upstream-model", "b/upstream-model"]),
        ("balanced", "balanced", ["a/upstream-model", "b/upstream-model"]),
        ("rotate", "round_robin", ["a/upstream-model", "b/upstream-model"]),
        ("exhausted", "priority", ["zero/upstream-model", "a/upstream-model"]),
        ("local", "priority", ["upstream-model", "b/upstream-model"]),
        ("mixed", "balanced", ["a/upstream-model", "other/upstream-model"]),
    ].map(|(id, policy, sources)| json!({"id":format!("auto/{id}"),"name":id,"policy":policy,"sources":sources})));
    workspace.write_config(config);
    workspace
}

fn assert_aggregate_catalog(emp: &Emp, visible: bool) {
    let catalog = http(
        emp.port,
        "GET",
        "/v1/models?client_version=0.169.0",
        &[("Authorization", &format!("Bearer {SHARED_GATEWAY_KEY}"))],
        b"",
    );
    assert_eq!(catalog.status, 200, "{}", catalog.text());
    assert_eq!(
        catalog.json()["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["slug"] == "auto/probe"),
        visible
    );
}

fn aggregate_request(emp: &Emp, group: &str, thread: &str, session: &str) -> Response {
    http(
        emp.port,
        "POST",
        "/v1/responses",
        &[
            ("Authorization", &format!("Bearer {SHARED_GATEWAY_KEY}")),
            ("Content-Type", "application/json"),
            ("thread-id", thread),
            ("session-id", session),
        ],
        json!({"model":format!("auto/{group}"),"input":"aggregate fixture","stream":false})
            .to_string()
            .as_bytes(),
    )
}

fn assert_aggregate_account(routes: &Routes, account: &str) {
    let forwarded = routes.first.next_forwarded();
    assert_eq!(forwarded.path, "/v1/responses");
    assert_eq!(
        forwarded.headers["authorization"],
        format!("Bearer {account}-token")
    );
    assert_eq!(
        forwarded.headers["chatgpt-account-id"],
        format!("{account}-owner")
    );
    assert_eq!(forwarded.body.unwrap()["model"], "upstream-model");
    routes.assert_idle();
}

#[test]
#[ignore = "needs both real Gateway binaries; run cargo xtask module-e2e"]
fn m02_gateway_switches_protocol_without_rewriting_the_device_store() {
    let old = BuiltModule::current("gateway");
    let next = BuiltModule::gateway_api3();
    let release = ModuleRelease::start(std::slice::from_ref(&next));
    let background = release.hold_release_list();
    let routes = Routes::new();
    let workspace = routes.configured_workspace("priority");
    let path = workspace.root.join("state/modules/modules.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let legacy = old.stage(path.parent().unwrap());
    let before = json!({"gateway":{"enabled":true,"artifact":legacy,"previous":legacy,
        "versions":{"0.14.2":old.digest},"module_versions":{"0.14.2":old.version}}});
    fs::write(&path, before.to_string()).unwrap();
    let emp = release.start_emp(&workspace);
    let mut background = HeldResponse::await_migration(background);
    let core = emp.pid();
    let pid = emp.active(&old);
    let device = gateway_client(&emp, &json!({"name":"Carry device through update"}));
    let key = device["api_key"].as_str().unwrap();
    let credentials = workspace.root.join("state/gateway-clients.json");
    let bytes = fs::read(&credentials).unwrap();
    let verify = || {
        assert_ok(
            &routed(&emp, key, "first/model", "gateway-handoff"),
            "first",
        );
        let forwarded = routes.assert_forwarded("first", "/v1/responses", "upstream-model");
        assert_gateway_caller(
            &emp,
            &forwarded,
            device["id"].as_str().unwrap(),
            device["name"].as_str().unwrap(),
        );
    };
    verify();
    emp.change("gateway", "update");
    assert_eq!(emp.pid(), core);
    assert_ne!(emp.active(&next), pid);
    emp.assert_gone(pid);
    assert_eq!(fs::read(&credentials).unwrap(), bytes);
    verify();
    let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        after["gateway"]["by_host_api"]["3"]["artifact"]["digest"],
        next.digest
    );
    for field in ["artifact", "previous", "versions", "module_versions"] {
        assert_eq!(after["gateway"][field], before["gateway"][field]);
    }
    assert_eq!(release.downloads(), 1);
    emp.stop();
    assert!(
        background
            .disconnected(&Deadline::after(crate::support::io_timeout()))
            .unwrap()
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs the packaged Core and two real Gateway API2 versions; run cargo xtask module-e2e"]
fn bundled_upgrade_preserves_every_legacy_field_in_a_dual_gateway_record() {
    let previous = BuiltModule::current("gateway");
    let selected = BuiltModule::next("gateway");
    let routes = Routes::new();
    let workspace = routes.k2_workspace(&["gateway_encrypted"]);
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let selected_record = selected.stage(&directory);
    let previous_record = previous.stage(&directory);
    let before = json!({"gateway":{"enabled":true,"artifact":selected_record,"previous":previous_record,
        "versions":{"0.14.2":previous.digest},"module_versions":{"0.14.2":previous.version},
        "by_host_api":{"3":{"artifact":{"version":"3.0.0","digest":"0".repeat(64)}}}}});
    let path = directory.join("modules.json");
    fs::write(&path, before.to_string()).unwrap();
    let installation = Workspace::new();
    let executable = installation.root.join("EMP");
    fs::copy(env!("CARGO_BIN_EXE_EMP"), &executable).unwrap();
    let job = installation.root.join(".emp-update-dual-gateway");
    let args = workspace.serve_arguments();
    let nonce = "dual-gateway";
    let version = env!("CARGO_PKG_VERSION");
    write_file(
        &job.join("plan.json"),
        &json!({"target":executable,
        "candidate":job.join("candidate"),"relative_binary":"","parents":[],
        "args":args,"version":version,"nonce":nonce})
        .to_string(),
    );
    let ready = job.join("ready.json");
    // The recorded API3 file was never staged: Gateway keeps serving API2 and
    // asks for a reinstall, which the empty local catalog cannot satisfy.
    let release = ModuleRelease::start(&[]);
    let mut command = workspace.command_for(&executable);
    command.args(&args).env("EMP_UPDATE_READY", &ready);
    release.configure_command(&mut command);
    let emp = spawn_bundled_upgrade(&workspace, command, &job, version, nonce);
    emp.active_reporting(&selected, Some("module_artifact_missing"));
    let after = fs::read_to_string(&path).unwrap();
    for field in ["artifact", "previous", "versions", "module_versions"] {
        let raw = format!("{}:{}", json!(field), before["gateway"][field]);
        assert!(after.contains(&raw), "{field}: {after}");
    }
    assert_ok(
        &routed(&emp, OLD_DEVICE_KEY, "first/model", "dual-record"),
        "first",
    );
    routes.assert_forwarded("first", "/v1/responses", "upstream-model");
    emp.stop();
}
