mod decision_plan;
mod fixture;

use crate::support::{
    Emp, PROVIDER_KEY, Response, SseClient, Upstream, Workspace, http, modules::eventually,
    write_file,
};
use emp_modules::handshake::OPERATION_HEADER;
use emp_test_support::{Deadline, OwnedChild, write_executable};
use fixture::{CALLBACK_BODY, CONTROL, DEVICE_TOKEN, Observation, deadline, sideband, v2, v3};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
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
    let mut first = Observation::next(&side, &wait);
    let initialize = &first.value["initialize"];
    assert_ne!(initialize["callback_port"], emp.port);
    assert_eq!(
        initialize["state_dir"],
        json!(workspace.root.join("state/modules/api3/aero"))
    );
    let aero = status(&emp, "aero");
    assert_eq!(aero["active_revision"], current["digest"]);
    assert_eq!(aero["active_version"], "3.1.0");
    assert_eq!(aero["ui"]["icon"], "module-aero");
    assert_eq!(aero["ui"]["copy_key"], "modules.aero");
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
    let _next = Observation::next(&side, &deadline());
    assert_eq!(emp.get(&format!("{RUNTIME}/aero/probe")).text(), "API3");
    assert!(!workspace.root.join("v2-aero.starts").exists());
    let saved: Value = serde_json::from_slice(
        &fs::read(workspace.root.join("state/modules/modules.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved, installs);
    emp.stop();
    release.assert_idle();
}

#[test]
fn m01_api3_rejected_candidate_leaves_a_working_pinned_api2() {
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
        api3["version"] = json!("3.2.0");
        let mut installs = json!({"gateway":install(Some(&api2),Some(&api3))});
        save(&workspace, &installs);
        let clients = workspace.root.join("state/gateway-clients.json");
        let original = json!([{"id":"retained","name":"Retained device","digest":"legacy-digest","created_at":1.0}]).to_string();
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
        assert_eq!(inference(&format!("Bearer {DEVICE_TOKEN}")).status, 400);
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
fn m01_api3_previous_is_tried_before_api2_and_exit_revokes_it() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let api2 = v2(&workspace, "gateway", true);
    let bad = v3(&workspace, "gateway", "wrong-id");
    let previous = v3(&workspace, "gateway", "control-only");
    save(
        &workspace,
        &json!({"gateway":{"enabled":true,"versions":{},"artifact":api2,
        "by_host_api":{"3":{"artifact":bad,"previous":previous}}}}),
    );
    let side = sideband();
    let emp = start(&workspace, &side, None, None);
    let mut bad_process = Observation::next(&side, &deadline());
    let mut active = Observation::next(&side, &deadline());
    assert_eq!(bad_process.read(&deadline()), None);
    let row = status(&emp, "gateway");
    assert_eq!(row["active_revision"], previous["digest"]);
    assert_eq!(row["error"], "module_update_rolled_back");
    assert_eq!(row["restart_required"], false);
    assert!(!workspace.root.join("v2-gateway.starts").exists());
    active.send(b'x', &deadline());
    eventually(&deadline(), "control-only API3 instance withdrawn", || {
        let row = status(&emp, "gateway");
        (row["active"] == false && row["error"] == "module_stopped").then_some(())
    });
    emp.stop();
}

#[test]
fn m01_api3_management_uses_previous_only_install_without_v2_updates() {
    let workspace = Workspace::new();
    let previous = v3(&workspace, "gateway", "valid");
    let decision = v2(&workspace, "decision", false);
    save(
        &workspace,
        &json!({"gateway":{"enabled":false,"versions":{},
        "artifact":{"version":"2.0.0","digest":"0".repeat(64)},
        "by_host_api":{"3":{"previous":previous}}},
        "decision":{"enabled":false,"versions":{},"previous":decision}}),
    );
    let side = sideband();
    let release = Upstream::start();
    let base = release.base_url();
    let tag = "emp-mod-gateway-api2-v9.9.0";
    let asset = format!(
        "EMP-mod-gateway-{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    release.reply_json(&json!([{"tag_name":tag,"draft":false,"prerelease":false,
        "assets":[{"name":asset,"size":1,"digest":format!("sha256:{}", "0".repeat(64)),
            "browser_download_url":format!("{base}/releases/download/{tag}/{asset}")}]}]));
    let emp = start(&workspace, &side, None, Some(&release));
    let updates = || {
        let response = emp.post(MODS, &json!({"action":"check_updates"}));
        (response.status, response.json())
    };
    let before = updates();
    let update = emp.post(MODS, &json!({"action":"update","id":"gateway"}));
    change(&emp, "gateway", "enable", 200);
    let mut active = Observation::next(&side, &deadline());
    change(&emp, "gateway", "disable", 200);
    assert_eq!(active.read(&deadline()), None);
    let after = updates();
    let installed = |id| status(&emp, id)["installed_version"].clone();
    assert_eq!(
        (
            before,
            update.json()["error"]["code"].clone(),
            after,
            installed("gateway"),
            installed("decision")
        ),
        (
            (200, json!({"updates":[]})),
            json!("module_busy"),
            (200, json!({"updates":[]})),
            previous["version"].clone(),
            decision["version"].clone()
        )
    );
    emp.stop();
    release.assert_idle();
}

#[test]
fn m01_api3_required_candidate_failure_does_not_write_ready_receipt() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let api2 = v2(&workspace, "gateway", false);
    let api3 = v3(&workspace, "gateway", "wrong-id");
    save(
        &workspace,
        &json!({"gateway":install(Some(&api2),Some(&api3))}),
    );
    let side = sideband();
    let (command, ready) = update_command(&workspace, &side);
    let output = OwnedChild::output(command, deadline()).unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("Open in browser:"),
        "{output:?}"
    );
    assert!(!ready.exists());
    assert!(!workspace.root.join("v2-gateway.starts").exists());
    let mut failed = Observation::next(&side, &deadline());
    assert_eq!(failed.read(&deadline()), None);
}

fn update_command(workspace: &Workspace, side: &TcpListener) -> (Command, std::path::PathBuf) {
    let binary = workspace.root.join("EMP");
    fs::copy(env!("CARGO_BIN_EXE_EMP"), &binary).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    let args = workspace.serve_arguments();
    let job = workspace.root.join(".emp-update-m01");
    write_file(
        &job.join("plan.json"),
        &json!({
            "target":binary,"candidate":job.join("candidate"),"relative_binary":"",
            "parents":[],"args":args,"version":version,"nonce":"m01","modules_prepared":true
        })
        .to_string(),
    );
    let ready = job.join("ready.json");
    let mut command = workspace.command_for(&binary);
    configure_side(&mut command, side);
    command.args(args).env("EMP_UPDATE_READY", &ready);
    (command, ready)
}

#[test]
fn m01_api3_required_generation_exit_prevents_ready_receipt() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let decision = v3(&workspace, "decision", "control-only");
    let gateway = v3(&workspace, "gateway", "gated-start");
    save(
        &workspace,
        &json!({"decision":install(None,Some(&decision)),
        "gateway":install(None,Some(&gateway))}),
    );
    let side = sideband();
    let (mut command, ready) = update_command(&workspace, &side);
    let wait = deadline();
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut core = OwnedChild::spawn(command).unwrap();
    let mut required = Observation::next(&side, &wait);
    let mut later = Observation::next(&side, &wait);
    let pid =
        rustix::process::Pid::from_raw(required.value["pid"].as_i64().unwrap().try_into().unwrap())
            .unwrap();
    required.send(b'x', &wait);
    eventually(
        &wait,
        "required process reaped before later handshake",
        || (rustix::process::test_kill_process(pid) == Err(rustix::io::Errno::SRCH)).then_some(()),
    );
    later.send(b'g', &wait);
    let first = core.stdout_line(wait).unwrap();
    assert!(!ready.exists(), "{first:?}");
    let output = core.wait_until(wait).unwrap();
    assert!(!output.status.success(), "{output:?}");
}

fn request(emp: &Emp, key: &str, suffix: &str, wait: &Deadline) -> TcpStream {
    let socket = wait.connect(([127, 0, 0, 1], emp.port).into()).unwrap();
    let method = if suffix == "/stream" { "GET" } else { "POST" };
    let mut io = wait.io(&socket);
    write!(io, "{method} {V3}{suffix} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {key}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", emp.port).unwrap();
    socket
}

fn public_key(workspace: &Workspace) -> String {
    format!(
        "Bearer {}",
        fs::read_to_string(workspace.root.join("state/gateway-key")).unwrap()
    )
}

fn stream(emp: &Emp, key: &str, side: &TcpListener, wait: &Deadline) -> (SseClient, Observation) {
    let socket = request(emp, key, "/stream", wait);
    read_stream(socket, side, wait)
}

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
    let mut first = Observation::next(&side, &deadline());
    let old = first.value["initialize"].clone();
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
                let attempt = request(&emp, &key, "/stream", &wait);
                match wait.io(&attempt).peek(&mut [0]) {
                    Ok(0) => None,
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => None,
                    Err(error) => panic!("public slot probe: {error}"),
                    Ok(_) => Some(attempt),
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
    change(&emp, "gateway", "disable", 200);
    drop(held_parent);
    assert_eq!(first.read(&deadline()), None);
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
