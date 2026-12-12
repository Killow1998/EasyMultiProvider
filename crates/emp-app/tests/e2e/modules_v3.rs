mod aggregate_plan;
mod decision_plan;
pub(super) mod fixture;
mod releases;

use crate::support::http::send_request;
use crate::support::{
    Emp, PROVIDER_KEY, Response, SseClient, Upstream, Workspace, http, modules::eventually,
    write_file,
};
use emp_modules::handshake::OPERATION_HEADER;
use emp_test_support::{
    Deadline,
    websocket::{ClientWebSocket, WebSocketPoll},
    write_executable,
};
use fixture::{CALLBACK_BODY, CONTROL, DEVICE_TOKEN, Observation, deadline, sideband, v2, v3};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    process::Command,
};

const MODS: &str = "/api/modules";
const RUNTIME: &str = "/api/module-runtime";
const V3: &str = "/api/module-runtime/gateway";

fn save(workspace: &Workspace, modules: &Value) {
    write_file(
        &workspace.root.join("state/modules/modules.json"),
        &modules.to_string(),
    );
}

pub(super) fn install_catalog_probe(workspace: &Workspace) {
    let path = workspace.root.join("state/modules/modules.json");
    let mut modules: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let contributor = v3(workspace, "aggregate", "m03-catalog");
    let aero = v2(workspace, "aero", false);
    modules["aggregate"] = install(None, Some(&contributor));
    modules["aero"] = install(Some(&aero), None);
    save(workspace, &modules);
}

fn install(api2: Option<&Value>, api3: Option<&Value>) -> Value {
    let mut install = json!({"enabled":true,"versions":{}});
    if let Some(api2) = api2 {
        install["artifact"] = api2.clone();
    }
    if let Some(api3) = api3 {
        install["by_host_api"] = json!({"3":{"artifact":api3}});
    }
    install
}

fn start(
    workspace: &Workspace,
    side: &TcpListener,
    admission: Option<usize>,
    release: Option<&Upstream>,
) -> Emp {
    let mut command = if let Some(slots) = admission {
        let cap = 64 + slots * 8;
        let launcher = workspace.root.join("limited-emp");
        write_executable(
            &launcher,
            &format!("#!/bin/sh\nulimit -Sn {cap} && ulimit -Hn {cap} || exit 1\nexec \"$@\"\n"),
        );
        let mut command = workspace.command_for(&launcher);
        command.arg(env!("CARGO_BIN_EXE_EMP"));
        command
    } else {
        workspace.command()
    };
    if let Some(release) = release {
        let base = release.base_url();
        command
            .env("EMP_UPDATE_TEST_REPOSITORY_URL", &base)
            .env("EMP_UPDATE_TEST_API_URL", format!("{base}/releases"));
    }
    command.args(workspace.serve_arguments());
    configure_side(&mut command, side);
    Emp::spawn(command)
}

fn configure_side(command: &mut Command, side: &TcpListener) {
    command.env(CONTROL, side.local_addr().unwrap().to_string());
}

fn status(emp: &Emp, id: &str) -> Value {
    let response = emp.get(MODS);
    assert_eq!(response.status, 200, "{}", response.text());
    response.json()["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
        .clone()
}

fn change(emp: &Emp, id: &str, action: &str, expected: u16) {
    let response = emp.post(MODS, &json!({"id":id,"action":action}));
    assert_eq!(
        response.status,
        expected,
        "{id} {action}: {}",
        response.text()
    );
}

#[test]
fn gateway_v3_requires_a_declared_and_valid_plan() {
    for (mode, active) in [("control-only", true), ("gateway-wrong-plan", false)] {
        let workspace = Workspace::new();
        let artifact = v3(&workspace, "gateway", mode);
        save(
            &workspace,
            &json!({"gateway":install(None,Some(&artifact))}),
        );
        let side = sideband();
        let emp = start(&workspace, &side, None, None);
        let _started = Observation::next(&side, &deadline());
        let row = status(&emp, "gateway");
        assert_eq!(row["active"], active, "{mode}: {row}");
        if !active {
            assert_eq!(row["error"], "incompatible_module", "{row}");
        }
        let reply = emp.get("/api/gateway/clients");
        assert_eq!(reply.status, 404, "{mode}: {}", reply.text());
        assert_eq!(reply.json()["error"]["code"], "module_disabled");
        emp.stop();
    }
}

#[test]
fn gateway_rechecks_http_identification_after_revocation() {
    gateway_delayed_identification("gateway-gated-http", "DELETE");
}

#[test]
fn gateway_rechecks_websocket_identification_after_rotation() {
    gateway_delayed_identification("gateway-gated-ws", "POST");
}

const LOCAL_KEY: &str =
    "emp-local-0000000000000000000000000000000000000000000000000000000000000001";

fn credential_gateway(workspace: &Workspace, active: bool) -> Emp {
    let artifact = v2(workspace, "gateway", false);
    save(workspace, &json!({"gateway":install(Some(&artifact),None)}));
    let state = workspace.root.join("state");
    let clients = [DEVICE_TOKEN, LOCAL_KEY].map(|key| {
        json!({
            "id":key,"name":"Fixture device","created_at":1.0,
            "digest":format!("{:x}", Sha256::digest(key.as_bytes()))
        })
    });
    let clients_path = state.join("gateway-clients.json");
    write_file(&clients_path, &json!(clients).to_string());
    write_file(&state.join("gateway-key"), LOCAL_KEY);
    let emp = if active {
        workspace.start_without_path_cli()
    } else {
        let executable = workspace.root.join("EMP.app/Contents/MacOS/EMP");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_EMP"), &executable).unwrap();
        let (target, relative) = emp_updater::worker::installation_target(&executable).unwrap();
        let job = target.parent().unwrap().join(".emp-update-credentials");
        let args = workspace.serve_arguments();
        let plan = json!({
            "target":target,"candidate":job.join("candidate"),"relative_binary":relative,
            "args":args,"parents":[],"version":env!("CARGO_PKG_VERSION"),"nonce":"credentials",
            "module_preparation":{"required":[],"pending_restore":["gateway"]}
        });
        write_file(&job.join("plan.json"), &plan.to_string());
        write_file(&job.join("success"), "");
        let mut command = workspace.command_for(&executable);
        command
            .args(args)
            .env("EMP_UPDATE_READY", job.join("ready.json"));
        Emp::spawn(command)
    };
    let gateway = status(&emp, "gateway");
    assert_eq!(gateway["active"], active, "{gateway}");
    if !active {
        assert_eq!(gateway["error"], "module_migration_pending", "{gateway}");
    }
    emp
}

fn credential_ws(emp: &Emp, header: (&str, &str), model: &str) -> (u16, Value) {
    let wait = deadline();
    let mut socket = match ClientWebSocket::connect(
        &format!("ws://127.0.0.1:{}/v1/responses", emp.port),
        &BTreeMap::from([(header.0.into(), header.1.into())]),
        wait.remaining(),
    ) {
        Ok(socket) => socket,
        Err(error) if error.is_upgrade_rejection() => return (error.status(), Value::Null),
        Err(error) => panic!("Responses upgrade: {error}"),
    };
    let turn = json!({"type":"response.create","model":model,"input":"credential fixture"});
    socket.send_json_before(&turn, &wait).unwrap();
    loop {
        let frame = socket
            .poll_receive_text_with_timeout(wait.remaining())
            .unwrap();
        let WebSocketPoll::Text(payload) = frame else {
            panic!("Responses frame: {frame:?}")
        };
        let event: Value = serde_json::from_str(&payload).unwrap();
        match event["type"].as_str() {
            Some("response.completed") => return (200, event),
            Some("error") => return (event["status"].as_u64().unwrap().try_into().unwrap(), event),
            _ => wait.accept((), "Responses completion").unwrap(),
        }
    }
}

#[test]
fn gateway_bearer_variants_share_credential_ownership() {
    let upstream = Upstream::start();
    let response = json!({"id":"resp-device","object":"response","status":"completed","model":"upstream-model","output":[]});
    let provider = format!("Bearer {PROVIDER_KEY}");
    let body = br#"{"model":"responses/model","input":"credential fixture"}"#;
    upstream.reply_json(&response);
    for active in [false, true] {
        let workspace = Workspace::with_routes(&upstream);
        write_file(
            &workspace.codex_home.join("auth.json"),
            &json!({"OPENAI_API_KEY":DEVICE_TOKEN}).to_string(),
        );
        let emp = credential_gateway(&workspace, active);
        let device_status = if active { 200 } else { 401 };
        for (bearer, expected) in [
            (format!("Bearer \u{a0}{DEVICE_TOKEN}"), 401),
            (format!("bearer {DEVICE_TOKEN}"), device_status),
            (format!("Bearer  {DEVICE_TOKEN}"), device_status),
            (format!("Bearer {LOCAL_KEY}"), device_status),
        ] {
            let header = ("Authorization", bearer.as_str());
            let headers = [header, ("Content-Type", "application/json")];
            let reply = http(emp.port, "POST", "/v1/responses", &headers, body);
            if expected == 200 {
                upstream.reply_response_script(std::slice::from_ref(&response));
            }
            let (ws, event) = credential_ws(&emp, header, "responses/model");
            assert_eq!([reply.status, ws], [expected; 2], "{bearer:?}: {event}");
            for _ in 0..if expected == 200 { 2 } else { 0 } {
                assert_eq!(upstream.next_forwarded().headers["authorization"], provider);
            }
            upstream.assert_idle();
        }
        emp.stop();
    }
}

#[test]
fn gateway_blocks_implicit_native_device_credentials() {
    let upstream = Upstream::start();
    upstream.reply_json(&json!({"id":"resp-native","object":"response","status":"completed","model":"native-model","output":[]}));
    let workspace = Workspace::new();
    workspace
        .write_config(json!({"codex_base_url":upstream.base_url(),"providers":[],"models":[]}));
    write_file(&workspace.root.join("native.json"), &json!({"models":[{"slug":"native-model","display_name":"Native fixture","supported_in_api":true,"visibility":"list","context_window":256000}]}).to_string());
    let auth = workspace.codex_home.join("auth.json");
    let set_key = |key: &str| write_file(&auth, &json!({"OPENAI_API_KEY":key}).to_string());
    set_key(DEVICE_TOKEN);
    let emp = credential_gateway(&workspace, true);
    let body = json!({"model":"native-model","input":"credential fixture"});
    let response = emp.post("/v1/responses", &body);
    let (ws, event) = credential_ws(&emp, ("X-EMP-Session", &emp.session), "native-model");
    assert_eq!([response.status, ws], [401; 2], "{event}");
    upstream.assert_idle();
    for padded_key in [format!("{DEVICE_TOKEN}\u{a0}"), format!(" {LOCAL_KEY}")] {
        set_key(&padded_key);
        let padded = emp.post("/v1/responses", &body);
        assert_ne!(padded.status, 200, "{padded_key:?}: {}", padded.text());
        upstream.assert_idle();
    }
    let native = crate::support::NATIVE_TOKEN;
    let spaced_native_key = format!(" {native}\t");
    for key in [native, spaced_native_key.as_str()] {
        set_key(key);
        let reply = emp.post("/v1/responses", &body);
        assert_eq!(reply.status, 200, "{key:?}: {}", reply.text());
        assert_eq!(
            upstream.next_forwarded().headers["authorization"],
            format!("Bearer {native}")
        );
    }
    emp.stop();
}

fn gateway_delayed_identification(mode: &str, method: &str) {
    let upstream = Upstream::start();
    upstream.reply_json(&json!({"id":"resp-stale-device","object":"response",
        "status":"completed","model":"upstream-model","output":[]}));
    let workspace = Workspace::with_routes(&upstream);
    write_file(
        &workspace.root.join("state/gateway-clients.json"),
        &json!([{"id":"device","name":"Desktop","created_at":1.0,
            "digest":format!("{:x}", Sha256::digest(DEVICE_TOKEN.as_bytes()))}])
        .to_string(),
    );
    let artifact = v3(&workspace, "gateway", mode);
    save(
        &workspace,
        &json!({"gateway":install(None,Some(&artifact))}),
    );
    let side = sideband();
    let emp = start(&workspace, &side, None, None);
    let wait = deadline();
    let mut control = Observation::next(&side, &wait);
    let auth = format!("Bearer {DEVICE_TOKEN}");
    let mut socket = (method == "POST").then(|| {
        ClientWebSocket::connect(
            &format!("ws://127.0.0.1:{}/v1/responses", emp.port),
            &BTreeMap::from([("Authorization".into(), auth.clone())]),
            wait.remaining(),
        )
        .unwrap()
    });
    let body = json!({"model":"responses/model","input":"stale device"});
    let stream = if let Some(socket) = socket.as_mut() {
        let mut body = body;
        body["type"] = json!("response.create");
        socket.send_json_before(&body, &wait).unwrap();
        None
    } else {
        Some(
            send_request(
                emp.port,
                "POST",
                "/v1/responses",
                &[
                    ("Authorization", &auth),
                    ("Content-Type", "application/json"),
                ],
                body.to_string().as_bytes(),
                &wait,
            )
            .unwrap(),
        )
    };
    assert_eq!(control.read(&wait), Some(b'?'));
    let updated = emp.api(
        method,
        "/api/gateway/clients",
        Some(&json!({"id":"device"})),
    );
    assert_eq!(updated.status, 200, "{}", updated.text());
    control.send(b'!', &wait);
    if let Some(stream) = stream {
        let reply = Response::read_before(stream, &wait).unwrap();
        assert_eq!(reply.status, 401, "{}", reply.text());
    } else {
        assert_eq!(
            socket
                .unwrap()
                .poll_receive_text_with_timeout(wait.remaining())
                .unwrap(),
            WebSocketPoll::Closed { code: Some(1008) }
        );
    }
    upstream.assert_idle();
    emp.stop();
}

#[test]
fn m01_api3_mixed_offline_start_uses_only_one_protocol_per_id() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    workspace.write_config(json!({
        "models":[{"id":"responses/model","provider":"responses","upstream_id":"upstream-model","enabled":true}],
        "decision_provider":"responses",
        "providers":[{"id":"responses","base_url":upstream.base_url(),"protocol":"responses","auth_mode":"api_key","api_key":PROVIDER_KEY,"decision_api":{"protocol":"openai","model":"m01-decision-model"}}],
        "aero_profiles":[{"id":"aero/legacy","name":"Legacy","planner":{"model":"responses/model"},"executor":{"model":"responses/model"}}]
    }));
    let old = v2(&workspace, "aero", false);
    let current = v3(&workspace, "aero", "valid");
    let decision = v2(&workspace, "decision", false);
    let installs =
        json!({"aero":install(Some(&old),Some(&current)),"decision":install(Some(&decision),None)});
    save(&workspace, &installs);
    let side = sideband();
    let release = Upstream::start();
    release.configure(503, "text/plain", "unavailable");
    let emp = start(&workspace, &side, None, Some(&release));
    let wait = deadline();
    assert_eq!(release.next_request().path, "/v1/releases");
    let mut first = Observation::next(&side, &wait);
    let initialize = &first.value["initialize"];
    assert_ne!(initialize["callback_port"], emp.port);
    assert_ne!(initialize["state_dir"], json!(workspace.root.join("aero")));
    assert_eq!(first.value["state_dir"], json!(workspace.root.join("aero")));
    let aero = status(&emp, "aero");
    assert_eq!(aero["active_revision"], current["digest"]);
    assert_eq!(aero["active_version"], "3.1.0");
    assert_eq!(aero["ui"]["icon"], "module-aero");
    assert_eq!(aero["ui"]["copy_key"], "modules.aero");
    assert!(aero["ui"]["panel"].is_null());
    assert!(aero["ui"]["toolbar"].is_null());
    assert!(aero["ui"]["factory"].is_null());
    assert_eq!(aero["ui"]["model_editor"], false);
    assert_eq!(emp.get(&format!("{RUNTIME}/aero/probe")).text(), "API3");
    upstream.reply_json(&json!({"decision":"m01 worker plan"}));
    let decision_reply = emp.codex("POST", "/v1/decisions", Some(&json!({"input":"choose"})));
    assert_eq!(decision_reply.status, 200, "{}", decision_reply.text());
    assert_eq!(decision_reply.json()["decision"], "m01 worker plan");
    let request = upstream.next_forwarded();
    assert_eq!(request.path, "/v1/systemone");
    assert_eq!(request.body.unwrap()["model"], "m01-decision-model");
    assert_eq!(
        status(&emp, "decision")["active_revision"],
        decision["digest"]
    );
    let legacy = emp.codex(
        "POST",
        "/v1/responses",
        Some(&json!({"model":"aero/Legacy","input":"legacy"})),
    );
    assert_ne!(legacy.status, 200, "{}", legacy.text());
    let catalog = emp.codex("GET", "/v1/models?client_version=0.169.0", None);
    assert_eq!(catalog.status, 200, "{}", catalog.text());
    let catalog = catalog.json();
    let models = catalog["models"].as_array().unwrap();
    assert!(
        models
            .iter()
            .any(|model| model["slug"] == "responses/model"),
        "{catalog}"
    );
    assert!(
        !models.iter().any(|model| model["slug"] == "aero/Legacy"),
        "{catalog}"
    );

    change(&emp, "aero", "disable", 200);
    assert_eq!(first.read(&deadline()), None);
    assert_eq!(emp.get(&format!("{RUNTIME}/aero/probe")).status, 404);
    change(&emp, "aero", "update", 409);
    change(&emp, "aero", "enable", 200);
    let next_active = Observation::next(&side, &deadline());
    assert_eq!(
        next_active.value["state_dir"],
        json!(workspace.root.join("aero"))
    );
    assert_eq!(emp.get(&format!("{RUNTIME}/aero/probe")).text(), "API3");
    assert!(!workspace.root.join("v2-aero.starts").exists());
    let saved: Value = serde_json::from_slice(
        &fs::read(workspace.root.join("state/modules/modules.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved, installs);
    emp.stop();
}

#[test]
fn m01_api3_rejected_current_uses_api2_and_keeps_device_credentials() {
    for fault in ["digest", "wrong-id"] {
        let workspace = Workspace::new();
        workspace.write_config(json!({}));
        let api2 = v2(&workspace, "gateway", fault == "wrong-id");
        let mut api3 = v3(&workspace, "gateway", fault);
        let artifact = workspace.root.join(format!(
            "state/modules/gateway-{}",
            api3["digest"].as_str().unwrap()
        ));
        let original_artifact = fs::read(&artifact).unwrap();
        if fault == "digest" {
            fs::write(
                &artifact,
                [original_artifact.as_slice(), b"# checksum drift\n"].concat(),
            )
            .unwrap();
        }
        let previous = v3(&workspace, "gateway", "valid");
        let previous_path = workspace.root.join(format!(
            "state/modules/gateway-{}",
            previous["digest"].as_str().unwrap(),
        ));
        let previous_bytes = fs::read(&previous_path).unwrap();
        fs::write(&previous_path, b"corrupt previous artifact").unwrap();
        api3["version"] = json!("3.2.0");
        let mut installs = json!({"gateway":install(Some(&api2),Some(&api3))});
        installs["gateway"]["by_host_api"]["3"]["previous"] = previous.clone();
        save(&workspace, &installs);
        let clients = workspace.root.join("state/gateway-clients.json");
        let digest = format!("{:x}", Sha256::digest(DEVICE_TOKEN));
        let original = json!([{
            "id":"retained","name":"Retained device","digest":digest,"created_at":1.0
        }])
        .to_string();
        write_file(&clients, &original);
        let side = sideband();
        let emp = start(&workspace, &side, None, None);
        if fault == "wrong-id" {
            let mut failed = Observation::next(&side, &deadline());
            assert_eq!(failed.read(&deadline()), None);
        } else {
            assert!(
                side.accept()
                    .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
            );
        }
        let assert_gateway = || {
            let response = emp.get("/api/gateway/clients");
            assert_eq!(response.status, 200);
            assert_eq!(response.json()["clients"][0]["id"], "retained");
            assert_eq!(status(&emp, "gateway")["active_revision"], api2["digest"]);
            assert_eq!(emp.get(&format!("{V3}/probe")).status, 404);
        };
        assert_gateway();
        let inference = |token| {
            http(
                emp.port,
                "POST",
                "/v1/responses",
                &[
                    ("Authorization", token),
                    ("Content-Type", "application/json"),
                ],
                b"{}",
            )
        };
        assert_eq!(inference("Bearer unknown-device").status, 401);
        let device = inference(&format!("Bearer {DEVICE_TOKEN}"));
        assert_eq!(device.status, 400, "{}", device.text());
        change(&emp, "gateway", "disable", 200);

        let old = api3["digest"].as_str().unwrap();
        let valid = previous["digest"].as_str().unwrap();
        let dir = workspace.root.join("state/modules");
        assert!(dir.join(format!("gateway-{old}")).exists());
        assert!(dir.join(format!("gateway-{valid}")).exists());
        if fault == "digest" {
            assert_ne!(fs::read(&artifact).unwrap(), original_artifact);
            fs::write(&artifact, original_artifact).unwrap();
        }
        change(&emp, "gateway", "enable", 200);
        assert_gateway();
        assert!(
            side.accept()
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        );
        assert_eq!(fs::read_to_string(clients).unwrap(), original);
        let saved: Value =
            serde_json::from_slice(&fs::read(dir.join("modules.json")).unwrap()).unwrap();
        assert_eq!(saved, installs);

        fs::write(previous_path, previous_bytes).unwrap();
        installs["gateway"]["by_host_api"]["3"]["artifact"] = previous;
        save(&workspace, &installs);
        emp.stop();
        let restarted = start(&workspace, &side, None, None);
        let _active = Observation::next(&side, &deadline());
        assert_eq!(restarted.get(&format!("{V3}/probe")).text(), "API3");
        assert_eq!(restarted.get("/api/gateway/clients").status, 404);
        restarted.stop();
    }
}

#[test]
fn private_gateway_and_team_damage_preserves_files_and_other_inference() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let state = workspace.root.join("state");
    emp_state::filesystem::create_private_directory(&state).unwrap();
    let vault = emp_state::VaultStore::from_sources(None, &state.join("master.key")).unwrap();
    let key = state.join("secrets/responses.key.enc");
    vault.write_encrypted_text(&key, PROVIDER_KEY).unwrap();
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    let provider = config["providers"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["id"] == "responses")
        .unwrap();
    provider.as_object_mut().unwrap().remove("api_key");
    provider["api_key_file"] = json!(key);
    provider["decision_api"] = json!({"protocol":"openai","model":"m01-decision-model"});
    config["decision_provider"] = json!("responses");
    workspace.write_config(config);
    let gateway = v2(&workspace, "gateway", false);
    let team = v2(&workspace, "team", false);
    let decision = v2(&workspace, "decision", false);
    save(
        &workspace,
        &json!({"gateway":install(Some(&gateway),None),"team":install(Some(&team),None),
                "decision":install(Some(&decision),None)}),
    );
    let gateway_path = state.join("gateway-clients.json");
    let team_path = state.join("team-profile.json");
    let mut damaged = emp_state::vault::VAULT_MAGIC.to_vec();
    damaged.extend_from_slice(b"damaged-fixture");
    fs::write(&gateway_path, &damaged).unwrap();
    vault
        .write_encrypted_json(&team_path, &json!({"imported":false}))
        .unwrap();
    let team_bytes = fs::read(&team_path).unwrap();
    let side = sideband();
    let emp = start(&workspace, &side, None, None);
    for (id, error) in [
        ("gateway", "invalid_gateway_clients"),
        ("team", "workspace_local_storage_unavailable"),
    ] {
        let status = status(&emp, id);
        assert_eq!(status["active"], false, "{status}");
        assert_eq!(status["error"], error);
    }
    assert_eq!(
        emp.post("/api/gateway/clients", &json!({"name":"should be refused"}))
            .status,
        404
    );
    upstream.reply_json(&json!({"decision":"independent route"}));
    let response = emp.codex(
        "POST",
        "/v1/decisions",
        Some(&json!({"input":"usable route"})),
    );
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(response.json()["decision"], "independent route");
    let forwarded = upstream.next_forwarded();
    assert_eq!(forwarded.path, "/v1/systemone");
    assert_eq!(
        forwarded.headers["authorization"],
        format!("Bearer {PROVIDER_KEY}")
    );
    emp.stop();
    assert_eq!(fs::read(&gateway_path).unwrap(), damaged);
    assert_eq!(fs::read(&team_path).unwrap(), team_bytes);
    fs::remove_file(gateway_path).unwrap();
    fs::remove_file(team_path).unwrap();
    let restarted = start(&workspace, &side, None, None);
    for id in ["gateway", "team"] {
        let status = status(&restarted, id);
        assert_eq!(status["active"], true, "{status}");
    }
    restarted.stop();
}

#[test]
fn m01_api2_versions_drive_release_offers_for_disabled_ids() {
    let workspace = Workspace::new();
    let gateway = v3(&workspace, "gateway", "valid");
    let aero = v3(&workspace, "aero", "valid");
    let digest = "0".repeat(64);
    save(
        &workspace,
        &json!({
            "gateway": install(Some(&json!({"version":"2.2.0","digest":digest})), Some(&gateway)),
            "decision": {"enabled":false,"versions":{},"previous":{"version":"2.0.0","digest":digest}},
            "aggregate": {"enabled":false,"versions":{"0.1.0":digest}},
            "team": {"enabled":false,"versions":{"0.1.0":digest},"module_versions":{"0.1.0":"1.0.0"}},
            "aero": {"enabled":false,"versions":{},"artifact":{"version":"2.1.0","digest":digest},
                "by_host_api":{"3":{"artifact":aero}}}
        }),
    );
    let side = sideband();
    let release = Upstream::start();
    let base = release.base_url();
    let releases: Vec<_> = ["gateway", "decision", "aggregate", "team", "aero"]
        .map(|id| {
            let tag = format!("emp-mod-{id}-api2-v9.9.0");
            let asset = format!(
                "EMP-mod-{id}-{}-{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            );
            json!({"tag_name":tag,"draft":false,"prerelease":false,
                "assets":[{"name":asset,"size":1,"digest":format!("sha256:{digest}"),
                    "browser_download_url":format!("{base}/releases/download/{tag}/{asset}")}]})
        })
        .into();
    release.reply_json(&json!(releases));
    let emp = start(&workspace, &side, None, Some(&release));
    change(&emp, "gateway", "disable", 200);
    let response = emp.post(MODS, &json!({"action":"check_updates"}));
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(release.next_request().path, "/v1/releases");
    let updates = response.json();
    let offers: Vec<_> = updates["updates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|offer| {
            assert_eq!(offer["latest_version"], "9.9.0");
            (
                offer["id"].as_str().unwrap(),
                offer["current_version"].as_str().unwrap(),
            )
        })
        .collect();
    let installed = |id| status(&emp, id).get("installed_version").cloned();
    assert_eq!(
        (
            offers,
            ["decision", "aggregate", "team", "gateway", "aero"].map(installed)
        ),
        (
            vec![
                ("gateway", "2.2.0"),
                ("aggregate", "0.1.0"),
                ("team", "1.0.0"),
                ("aero", "2.1.0")
            ],
            [
                Some(Value::Null),
                Some(json!("0.1.0")),
                Some(json!("1.0.0")),
                Some(gateway["version"].clone()),
                Some(aero["version"].clone())
            ]
        )
    );
    emp.stop();
}

fn request(emp: &Emp, key: &str, suffix: &str, wait: &Deadline) -> TcpStream {
    try_request(emp, key, suffix, wait).unwrap()
}

fn try_request(emp: &Emp, key: &str, suffix: &str, wait: &Deadline) -> io::Result<TcpStream> {
    let socket = wait.connect(([127, 0, 0, 1], emp.port).into())?;
    let method = if suffix == "/stream" { "GET" } else { "POST" };
    let mut io = wait.io(&socket);
    write!(
        io,
        "{method} {V3}{suffix} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {key}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        emp.port
    )?;
    Ok(socket)
}

fn public_key(workspace: &Workspace) -> String {
    format!(
        "Bearer {}",
        fs::read_to_string(workspace.root.join("state/gateway-key")).unwrap()
    )
}

#[track_caller]
fn stream(emp: &Emp, key: &str, side: &TcpListener, wait: &Deadline) -> (SseClient, Observation) {
    let socket = request(emp, key, "/stream", wait);
    read_stream(socket, side, wait)
}

#[track_caller]
fn read_stream(socket: TcpStream, side: &TcpListener, wait: &Deadline) -> (SseClient, Observation) {
    let observed = Observation::next(side, wait);
    assert_eq!(observed.value["target"], "/stream");
    let mut stream = SseClient::read_head(socket, wait);
    assert_eq!(stream.next_event(wait).unwrap(), Some(json!("first")));
    (stream, observed)
}

fn finish((mut stream, mut observed): (SseClient, Observation), wait: &Deadline) {
    observed.send(b'f', wait);
    assert_eq!(stream.next_event(wait).unwrap(), Some(json!("tail")));
    assert_eq!(stream.next_event(wait).unwrap(), None);
    stream.expect_eof(wait).unwrap();
}

#[test]
fn updating_api3_aero_times_out_and_ignores_the_old_drain_reply() {
    use crate::support::{
        http::http_before,
        modules::{BuiltModule, ModuleRelease},
    };
    use emp_test_support::test_timeout;
    use std::time::Duration;

    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let old = v3(&workspace, "aero", "history-drain-gate");
    let candidate = fixture::v3_release(&workspace, "aero", "valid", "3.2.0");
    let directory = workspace.root.join("state/modules");
    let candidate = BuiltModule::from_api3_binary(
        &directory.join(format!("aero-{}", candidate["digest"].as_str().unwrap())),
        "aero",
        "3.2.0",
    );
    let release = ModuleRelease::start(&[candidate]);
    save(&workspace, &json!({"aero":install(None, Some(&old))}));
    let path = directory.join("modules.json");
    let original = fs::read(&path).unwrap();
    let side = sideband();
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    configure_side(&mut command, &side);
    release.configure_command(&mut command);
    let emp = Emp::spawn(command);
    let initial = Observation::next(&side, &deadline());
    let open_stream = |wait: &Deadline| {
        let socket = wait.connect(([127, 0, 0, 1], emp.port).into()).unwrap();
        write!(wait.io(&socket), "GET {RUNTIME}/aero/stream HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {}\r\nConnection: close\r\n\r\n", emp.port, public_key(&workspace)).unwrap();
        read_stream(socket, &side, wait)
    };
    let old_stream = open_stream(&deadline());
    std::thread::scope(|scope| {
        let wait = Deadline::after(test_timeout(Duration::from_secs(50)));
        let running = &emp;
        let update = scope.spawn(move || {
            http_before(
                running.port,
                "POST",
                MODS,
                &[
                    ("X-EMP-Session", &running.session),
                    ("Content-Type", "application/json"),
                ],
                br#"{"id":"aero","action":"update"}"#,
                &wait,
            )
        });
        eventually(&deadline(), "old Aero closed admission", || {
            (status(&emp, "aero")["draining"] == true).then_some(())
        });
        finish(old_stream, &deadline());
        let mut late = Observation::next(&side, &wait);
        assert_eq!(late.value["draining"], initial.value["pid"]);
        let response = update.join().unwrap();
        assert_eq!(response.status, 409, "{}", response.text());
        assert_eq!(response.json()["error"]["code"], "module_busy");
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(status(&emp, "aero")["active_revision"], old["digest"]);
        late.send(b'r', &wait);
        assert_eq!(late.read(&wait), Some(b'd'));
        let wait = deadline();
        finish(open_stream(&wait), &wait);
    });
    emp.stop();
}

#[test]
fn api2_release_install_ignores_an_unusable_api3_state_directory() {
    use crate::support::modules::{BuiltModule, ModuleRelease};
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let artifact = v2(&workspace, "gateway", false);
    let root = workspace.root.join("state/modules");
    let state = root.join("api3/gateway");
    fs::create_dir(root.join("api3")).unwrap();
    fs::write(&state, "occupied").unwrap();
    let module = BuiltModule::from_binary(
        &root.join(format!("gateway-{}", artifact["digest"].as_str().unwrap())),
        "gateway",
    );
    let release = ModuleRelease::start(&[module]);
    let emp = release.start_emp(&workspace);
    let response = emp.post(MODS, &json!({"id":"gateway","action":"install"}));
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(
        status(&emp, "gateway")["active_revision"],
        artifact["digest"]
    );
    assert_eq!(fs::read(state).unwrap(), b"occupied");
    emp.stop();
}

fn callback_frames() -> (String, Option<String>) {
    let first = json!({"type":"response.output_text.delta","item_id":"msg-m01",
        "output_index":0,"content_index":0,"delta":"callback first"});
    let tail = json!({"type":"response.completed","response":{"id":"resp-m01",
        "object":"response","status":"completed","model":"upstream-model","output":[],
        "usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}});
    (
        format!("data: {first}\n\n"),
        Some(format!("data: {tail}\n\n")),
    )
}

fn assert_callback_arrived(upstream: &Upstream) {
    let forwarded = upstream.next_forwarded();
    assert_eq!(forwarded.path, "/v1/responses");
    assert_eq!(forwarded.body.as_ref().unwrap()["model"], "upstream-model");
    assert_eq!(forwarded.body.as_ref().unwrap()["input"], "M01 callback");
}

fn assert_slots_full(emp: &Emp, wait: &Deadline) {
    let socket = wait.connect(([127, 0, 0, 1], emp.port).into()).unwrap();
    let _ = std::io::Write::write_all(
        &mut wait.io(&socket),
        b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    let rejected = wait.io(socket).read(&mut [0]);
    assert!(
        matches!(rejected, Ok(0))
            || rejected.is_err_and(|error| error.kind() == io::ErrorKind::ConnectionReset)
    );
}

#[test]
fn m01_api3_independent_streams_and_callbacks_when_public_slots_are_full() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let api3 = v3(&workspace, "gateway", "valid");
    save(&workspace, &json!({"gateway":install(None,Some(&api3))}));
    let side = sideband();
    let emp = start(&workspace, &side, Some(3), None);
    let _active = Observation::next(&side, &deadline());
    let key = public_key(&workspace);
    let wait = deadline();
    let first = stream(&emp, &key, &side, &wait);
    let second = stream(&emp, &key, &side, &wait);

    let (first_frame, tail) = callback_frames();
    let gate = upstream.gate_stream(first_frame, tail);
    let socket = request(&emp, &key, "/callback", &wait);
    let mut callback = Observation::next(&side, &wait);
    assert_slots_full(&emp, &wait);
    callback.send(b'c', &wait);
    assert_callback_arrived(&upstream);
    assert_slots_full(&emp, &wait);
    gate.finish();
    let response = Response::read_before(socket, &wait).unwrap();
    assert_eq!(response.status, 200, "{}", response.text());
    assert!(response.sse_events().iter().any(
        |event| event["type"] == "response.completed" && event["response"]["id"] == "resp-m01"
    ));
    finish(second, &wait);
    finish(first, &wait);
    emp.stop();
}

fn private_request(initialize: &Value, bearer: &Value, operation: &Value) -> Response {
    let key = format!("Bearer {}", bearer.as_str().unwrap());
    http(
        initialize["callback_port"]
            .as_u64()
            .unwrap()
            .try_into()
            .unwrap(),
        "POST",
        "/v1/responses",
        &[
            ("Authorization", &key),
            (OPERATION_HEADER, operation.as_str().unwrap()),
            ("Content-Type", "application/json"),
        ],
        CALLBACK_BODY,
    )
}

#[test]
fn m01_api3_disconnect_releases_slots_and_enable_replaces_credentials() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let api3 = v3(&workspace, "gateway", "valid");
    save(&workspace, &json!({"gateway":install(None,Some(&api3))}));
    let side = sideband();
    let emp = start(&workspace, &side, Some(3), None);
    let active = Observation::next(&side, &deadline());
    let key = public_key(&workspace);
    let wait = deadline();
    let held = stream(&emp, &key, &side, &wait);
    let pending = ["/callback?wait", "/callback"].map(|suffix| {
        let (first_frame, tail) = callback_frames();
        let gate = upstream.gate_stream(first_frame, tail);
        let socket = request(&emp, &key, suffix, &wait);
        let mut observed = Observation::next(&side, &wait);
        assert!(
            observed.value["operation"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        observed.send(b'c', &wait);
        assert_callback_arrived(&upstream);
        (socket, observed, gate)
    });
    assert_slots_full(&emp, &wait);
    let [
        (before_headers, mut before, before_gate),
        (during_sse, mut during, during_gate),
    ] = pending;
    let before_closed = before_gate.observe_close(wait);
    let during_closed = during_gate.observe_close(wait);
    let mut sse = SseClient::read_head(during_sse, &wait);
    assert_eq!(
        sse.next_event(&wait).unwrap().unwrap()["delta"],
        "callback first"
    );
    sse.stop_at_chunk_boundary().unwrap();
    drop(sse);
    before_headers.shutdown(std::net::Shutdown::Both).unwrap();
    assert_eq!(before.read(&wait), Some(b'x'));
    assert_eq!(during.read(&wait), Some(b'x'));
    before_closed.wait().unwrap();
    during_closed.wait().unwrap();

    let resumed = [(); 2].map(|()| {
        let socket = eventually(
            &wait,
            "cancelled parent released its public connection slot",
            || {
                let attempt = try_request(&emp, &key, "/stream", &wait);
                match attempt.and_then(|attempt| {
                    let read = wait.io(&attempt).peek(&mut [0])?;
                    Ok((read, attempt))
                }) {
                    Ok((0, _)) => None,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                        ) =>
                    {
                        None
                    }
                    Err(error) => panic!("public slot probe: {error}"),
                    Ok((_, attempt)) => Some(attempt),
                }
            },
        );
        read_stream(socket, &side, &wait)
    });
    assert_slots_full(&emp, &wait);
    for active in resumed {
        finish(active, &wait);
    }
    finish(held, &wait);
    emp.stop();
    drop(active);

    let side = sideband();
    let emp = start(&workspace, &side, Some(3), None);
    let mut first = Observation::next(&side, &wait);
    let old = first.value["initialize"].clone();
    let key = public_key(&workspace);
    let held_parent = request(&emp, &key, "/callback", &wait);
    let held_operation = Observation::next(&side, &wait);
    let old_operation = held_operation.value["operation"].clone();
    let (first_frame, tail) = callback_frames();
    upstream.configure(200, "text/event-stream", first_frame + &tail.unwrap());
    assert_eq!(
        private_request(&old, &old["core_bearer"], &old_operation).status,
        200
    );
    assert_callback_arrived(&upstream);
    first.send(b'x', &wait);
    assert_eq!(first.read(&wait), None);
    drop(held_parent);
    change(&emp, "gateway", "disable", 200);
    assert_eq!(emp.get(&format!("{V3}/probe")).status, 404);
    assert_eq!(
        private_request(&old, &old["core_bearer"], &old_operation).status,
        401
    );
    change(&emp, "gateway", "enable", 200);
    let next = Observation::next(&side, &deadline());
    let new = &next.value["initialize"];
    assert_eq!(new["callback_port"], old["callback_port"]);
    assert_ne!(new["core_bearer"], old["core_bearer"]);
    assert_ne!(new["module_bearer"], old["module_bearer"]);
    assert_eq!(
        private_request(new, &new["core_bearer"], &old_operation).status,
        403
    );
    assert_eq!(emp.get(&format!("{V3}/probe")).text(), "API3");
    let (first_frame, tail) = callback_frames();
    let gate = upstream.gate_stream(first_frame, tail);
    let wait = deadline();
    let socket = request(&emp, &key, "/callback", &wait);
    let mut callback = Observation::next(&side, &wait);
    assert_ne!(callback.value["operation"], old_operation);
    callback.send(b'c', &wait);
    assert_callback_arrived(&upstream);
    gate.finish();
    assert_eq!(Response::read_before(socket, &wait).unwrap().status, 200);
    emp.stop();
}

pub(super) fn aero_callback_boundaries(workspace: &Workspace, aero: &Value) {
    let gateway = v3(workspace, "gateway", "history-backend");
    save(
        workspace,
        &json!({"gateway":install(None, Some(&gateway)), "aero":aero}),
    );
    let side = sideband();
    let emp = start(workspace, &side, None, None);
    let wait = deadline();
    let active = Observation::next(&side, &wait);
    let generation = &active.value["initialize"];
    let key = public_key(workspace);
    let parent = request(&emp, &key, "/callback", &wait);
    let first = Observation::next(&side, &wait);
    let operation = &first.value["operation"];
    let bearer = &generation["core_bearer"];

    let callback_port = generation["callback_port"]
        .as_u64()
        .unwrap()
        .try_into()
        .unwrap();
    let send = |port, path: &str, model: &str, bearer: &Value, operation: &Value| {
        http(
            port,
            "POST",
            path,
            &[
                (
                    "Authorization",
                    &format!("Bearer {}", bearer.as_str().unwrap()),
                ),
                (OPERATION_HEADER, operation.as_str().unwrap()),
                ("Content-Type", "application/json"),
            ],
            json!({"model":model,"input":"verify private route","prompt_cache_key":"boundary"})
                .to_string()
                .as_bytes(),
        )
    };
    for model in ["aero/Inference", "aero/Retained"] {
        let rejected = send(callback_port, "/v1/responses", model, bearer, operation);
        assert_eq!(rejected.status, 403, "{}", rejected.text());
        assert_eq!(rejected.json()["error"]["code"], "aero_recursive_route");
    }
    let status = |port, path: &str, bearer: &Value, operation: &Value| {
        send(port, path, "aero/Inference", bearer, operation).status
    };
    assert_eq!(
        status(callback_port, "/context/materialize", bearer, operation),
        403
    );
    assert_eq!(
        status(callback_port, "/v1/responses", bearer, &json!("forged")),
        403
    );
    assert_eq!(status(emp.port, "/v1/responses", bearer, operation), 401);

    use base64::{Engine as _, engine::general_purpose::URL_SAFE};
    let history_parents = ["parent alpha checkpoint", "parent beta checkpoint"].map(|marker| {
        let checkpoint = URL_SAFE.encode(marker);
        let body = json!({"model":"fixture-history/model","input":[
            {"type":"compaction","encrypted_content":format!("emp1:{checkpoint}")},
        ]});
        let stream = send_request(
            emp.port,
            "POST",
            "/v1/responses",
            &[
                (
                    "Authorization",
                    &format!("Bearer {}", crate::support::NATIVE_TOKEN),
                ),
                ("Content-Type", "application/json"),
            ],
            body.to_string().as_bytes(),
            &wait,
        )
        .unwrap();
        let observed = Observation::next(&side, &wait);
        assert_eq!(observed.value["target"], "/inference");
        (stream, observed, body)
    });
    for (index, (_, observed, _)) in history_parents.iter().enumerate() {
        let other = 1 - index;
        let replaced = http(
            callback_port,
            "POST",
            "/context/materialize",
            &[
                (
                    "Authorization",
                    &format!("Bearer {}", bearer.as_str().unwrap()),
                ),
                (
                    OPERATION_HEADER,
                    observed.value["operation"].as_str().unwrap(),
                ),
                ("Content-Type", "application/json"),
                ("thread-id", "not-the-parent-thread"),
            ],
            history_parents[other].2.to_string().as_bytes(),
        );
        assert_eq!(replaced.status, 200, "{}", replaced.text());
        let input = replaced.json()["input"].to_string();
        let markers = ["parent alpha checkpoint", "parent beta checkpoint"];
        assert!(input.contains(markers[index]), "{input}");
        assert!(!input.contains(markers[other]), "{input}");
    }
    for (stream, mut observed, _) in history_parents {
        observed.send(b'f', &wait);
        assert_eq!(Response::read_before(stream, &wait).unwrap().status, 200);
    }

    parent.shutdown(std::net::Shutdown::Both).unwrap();
    change(&emp, "gateway", "disable", 200);
    change(&emp, "gateway", "enable", 200);
    let next_active = Observation::next(&side, &wait);
    let next = &next_active.value["initialize"];
    let next_parent = request(&emp, &key, "/callback", &wait);
    let second = Observation::next(&side, &wait);
    assert_ne!(second.value["operation"], *operation);
    assert_eq!(
        status(
            callback_port,
            "/v1/responses",
            &next["core_bearer"],
            operation
        ),
        403
    );
    assert_eq!(
        status(
            callback_port,
            "/v1/responses",
            bearer,
            &second.value["operation"]
        ),
        401
    );
    assert_eq!(
        status(
            callback_port,
            "/v1/responses",
            &next["core_bearer"],
            &second.value["operation"]
        ),
        403
    );
    drop(next_parent);
    emp.stop();
}
