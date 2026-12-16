use super::super::{catalog, message, report, response};
use super::{
    Deadline, ModuleEmp, Upstream, Value, Workspace, fs, inference_fixture, io_timeout, json,
    post_inference, start_aero, ws_event,
};
use crate::support::{NATIVE_TOKEN, WebSocket, http::send_request, modules::eventually};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use rusqlite::{Connection, OpenFlags};
use std::net::Shutdown;

const MODEL: &str = "aero/Inference";
const RESPONSES: &str = "/v1/responses";
const COMPACT: &str = "/v1/responses/compact";

fn complete(emp: &ModuleEmp, path: &str, session: &str, body: &Value) -> Value {
    let response = post_inference(emp, path, session, body);
    assert_eq!(response.status, 200, "{path}: {}", response.text());
    response.json()
}

fn call(name: &str, id: &str, arguments: Value) -> Value {
    json!({"type":"function_call","id":format!("fc_{id}"),"name":name,
        "call_id":id,"arguments":arguments.to_string(),"status":"completed"})
}

fn answer(text: &str) -> Value {
    response("resp_answer", message("msg_answer", text), 3, 2)
}

fn checkpoint(summary: &str) -> Value {
    json!({"id":"compact_fixture","object":"response.compaction",
        "output":[{"type":"compaction","encrypted_content":format!("emp1:{}", URL_SAFE.encode(summary))}]})
}

fn assert_answer(response: &Value, text: &str) {
    assert_eq!(
        response["output"][0]["content"][0]["text"], text,
        "{response}"
    );
}

fn tool_reply(name: &str, id: &str, arguments: Value) -> Value {
    response("resp_tool", call(name, id, arguments), 3, 2)
}

fn signed(mut response: Value, family: &str) -> Value {
    response["output"].as_array_mut().unwrap().push(json!({
        "type":"reasoning","id":"rs_fixture","summary":[{"type":"summary_text","text":format!("{family}-thought")}],
        "encrypted_content":format!("{family}-ciphertext"),"signature":format!("{family}-signature")
    }));
    response
}

fn role_history(upstream: &Upstream, marker: &str, foreign: &str) {
    let body = upstream.next_forwarded().body.unwrap();
    let wire = body.to_string();
    assert!(wire.contains(marker), "{body}");
    for secret in ["thought", "ciphertext", "signature"] {
        assert!(!wire.contains(&format!("{foreign}-{secret}")), "{body}");
    }
}

fn two_roles(planner: &Upstream, executor: &Upstream) -> Workspace {
    let workspace = Workspace::new();
    let roles = [("planner", planner), ("executor", executor)];
    let providers = roles.map(|(role, upstream)| {
        json!({
        "id":role,"protocol":"responses","auth_mode":"forward",
            "base_url":upstream.base_url()
        })
    });
    let models = roles.map(|(role, _)| json!({
        "id":format!("{role}/model"),"provider":role,"upstream_id":format!("{role}-family"),"enabled":true
    }));
    workspace.write_config(
        json!({"providers":providers,"models":models,"aero_profiles":[{
            "id":"aero/inference","name":"Inference",
            "planner":{"model":"planner/model"},"executor":{"model":"executor/model"}
        }]}),
    );
    workspace
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn interrupted_ws_resumes_through_http_compact_without_cross_family_reasoning() {
    let planner = Upstream::start();
    let executor = Upstream::start();
    let workspace = two_roles(&planner, &executor);
    let emp = start_aero(&workspace, true, false);
    let session = "interrupted-ws";
    let connect = || WebSocket::connect_with_thread(emp.port, &format!("thread-id: {session}\r\n"));
    let deadline = Deadline::after(io_timeout());
    let mut ws = connect();
    let tools = json!([{"type":"function","name":"shell_command","parameters":{"type":"object"}}]);
    let original = json!({"type":"response.create","model":MODEL,"tools":tools,
        "input":[{"role":"user","content":"Cross-entry compaction fixture"}]});
    planner.reply_response_script(&[signed(
        tool_reply(
            "exit_plan_mode",
            "plan",
            json!({"plan":"Check fixture and report"}),
        ),
        "planner",
    )]);
    executor.reply_response_script(&[signed(
        tool_reply("shell_command", "first", json!({"command":"fixture"})),
        "executor",
    )]);
    ws.send_json(&original, &deadline);
    let first = ws_event(&mut ws, "response.completed", &deadline)["response"].clone();
    assert_eq!(first["output"][0]["call_id"], "first");
    role_history(&planner, "Cross-entry compaction fixture", "executor");
    role_history(&executor, "Check fixture and report", "planner");

    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    let frames = [
        json!({"type":"response.output_item.added","output_index":0,
            "item":call("shell_command","uncommitted",json!({"command":"must not run"}))}),
        json!({"type":"response.output_item.added","output_index":1,
            "item":{"type":"image_generation_call","id":"img_progress","status":"in_progress"}}),
        json!({"type":"response.image_generation_call.partial_image","output_index":1,
            "item_id":"img_progress","partial_image_index":0,"partial_image_b64":png}),
    ]
    .map(|frame| format!("data: {frame}\n\n"))
    .concat();
    let gate = executor.gate_stream(frames, None);
    let result =
        json!({"type":"function_call_output","call_id":"first","output":"Fixture verified"});
    let mut delta = original.clone();
    delta["previous_response_id"] = first["id"].clone();
    delta["input"] = json!([result]);
    ws.send_json(&delta, &deadline);
    let interrupted = ws_event(&mut ws, "response.created", &deadline)["response"]["id"].clone();
    role_history(&executor, "Fixture verified", "planner");
    let closed = gate.observe_close(deadline);
    let cancelled = loop {
        let frame = ws.next_json(&deadline).unwrap().unwrap();
        assert!(!frame.to_string().contains("uncommitted"), "{frame}");
        assert!(
            !matches!(
                frame["type"].as_str(),
                Some("error" | "response.completed" | "response.failed")
            ),
            "{frame}"
        );
        if frame["type"] == "response.image_generation_call.partial_image" {
            assert_eq!(frame["partial_image_b64"], png);
            ws.send_json(
                &json!({"type":"response.interrupt","response_id":interrupted,
                    "mode":"discard_partial_items"}),
                &deadline,
            );
        }
        if frame["type"] == "response.incomplete" {
            break frame;
        }
    };
    assert_eq!(cancelled["response"]["id"], interrupted);
    assert_eq!(cancelled["response"]["output"], json!([]));
    closed.wait().unwrap();
    ws.close(&deadline);

    let mut ws = connect();
    let mut invalid = delta.clone();
    invalid["previous_response_id"] = interrupted;
    ws.send_json(&invalid, &deadline);
    let error = ws_event(&mut ws, "error", &deadline);
    assert_eq!(
        error["error"]["code"], "previous_response_not_found",
        "{error}"
    );

    executor.reply_response_script(&[signed(
        tool_reply("shell_command", "second", json!({"command":"next fixture"})),
        "executor",
    )]);
    ws.send_json(&delta, &deadline);
    let second = ws_event(&mut ws, "response.completed", &deadline)["response"].clone();
    assert_eq!(second["output"][0]["call_id"], "second");
    role_history(&executor, "Fixture verified", "planner");

    let summary = "Readable cross-family checkpoint";
    planner.reply_json(&checkpoint(summary));
    let compact = json!({"model":MODEL,"input":[original["input"][0],first["output"][0],result,second["output"][0]]});
    let checkpoint = complete(&emp, COMPACT, session, &compact);
    assert_eq!(checkpoint["output"][0]["type"], "compaction");
    role_history(&planner, "Fixture verified", "executor");
    assert_eq!(complete(&emp, COMPACT, session, &compact), checkpoint);
    planner.assert_no_request();

    executor.reply_response_script(&[signed(answer("Fixture is done"), "executor")]);
    planner.reply_response_script(&[answer("Resumed after HTTP compact")]);
    let mut resumed = original;
    resumed["input"] = json!([checkpoint["output"][0],
        {"type":"function_call_output","call_id":"second","output":"Second verification"}]);
    ws.send_json(&resumed, &deadline);
    let done = ws_event(&mut ws, "response.completed", &deadline);
    assert!(
        done.to_string().contains("Resumed after HTTP compact"),
        "{done}"
    );
    role_history(&executor, summary, "planner");
    role_history(&planner, "Fixture is done", "executor");
    ws.close(&deadline);
    emp.stop();
}

fn session_row(database: &Connection) -> rusqlite::Result<String> {
    database.query_row("SELECT state FROM sessions", [], |row| row.get(0))
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn disconnected_turns_leave_the_last_completed_row_and_id() {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let emp = start_aero(&workspace, true, false);
    let session = "cancel-after-success";
    upstream.reply_response_script(&[answer("Retained answer")]);
    let initial = json!({"model":MODEL,"input":"Initial turn"});
    let first = complete(&emp, RESPONSES, session, &initial);
    upstream.next_forwarded();
    let database = Connection::open_with_flags(
        workspace.root.join("aero/sessions.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let committed = session_row(&database).unwrap();
    let continuation = json!({"model":MODEL,"stream":true,"input":"Continue",
        "previous_response_id":first["id"]});
    for (stage, gate) in [
        ("headers", None),
        ("body", Some(String::new())),
        (
            "half SSE frame",
            Some(r#"data: {"type":"response.comp"#.into()),
        ),
    ] {
        let gate = match gate {
            None => upstream.gate_before_head(),
            Some(first) => upstream.gate_stream(first, None),
        };
        let deadline = Deadline::after(io_timeout());
        let parent = send_request(
            emp.port,
            "POST",
            RESPONSES,
            &[
                ("Authorization", &format!("Bearer {NATIVE_TOKEN}")),
                ("Content-Type", "application/json"),
                ("session-id", session),
            ],
            continuation.to_string().as_bytes(),
            &deadline,
        )
        .unwrap();
        upstream.next_forwarded();
        let closed = gate.observe_close(deadline);
        gate.wait_until_held(&deadline);
        parent.shutdown(Shutdown::Both).unwrap();
        closed.wait().unwrap();
        assert_eq!(session_row(&database).unwrap(), committed, "{stage}");
    }
    upstream.reply_response_script(&[answer("Continuation succeeded")]);
    let mut continuation = continuation;
    continuation["stream"] = json!(false);
    let resumed = complete(&emp, RESPONSES, session, &continuation);
    assert_answer(&resumed, "Continuation succeeded");
    let forwarded = upstream.next_forwarded().body.unwrap().to_string();
    assert!(forwarded.contains("Retained answer"), "{forwarded}");
    emp.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn committed_stream_replays_when_client_loses_completion() {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let emp = start_aero(&workspace, true, false);
    let mut ws = WebSocket::connect(emp.port);
    let deadline = Deadline::after(io_timeout());
    let body = json!({"type":"response.create","model":MODEL,"input":"Commit this turn once"});
    upstream.reply_response_script(&[answer("Durable answer")]);
    ws.send_json(&body, &deadline);
    let created = ws_event(&mut ws, "response.created", &deadline);
    upstream.next_forwarded();
    let database = workspace.root.join("aero/sessions.sqlite3");
    eventually(
        &deadline,
        "completed Aero row before reading terminal frame",
        || {
            let db =
                Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
            let row: Value = serde_json::from_str(&session_row(&db).ok()?).unwrap();
            (row["response"]["id"] == created["response"]["id"]
                && row["response"]["status"] == "completed")
                .then_some(())
        },
    );
    ws.reset();
    let mut ws = WebSocket::connect(emp.port);
    ws.send_json(&body, &deadline);
    let replayed = ws_event(&mut ws, "response.completed", &deadline);
    assert_eq!(replayed["response"]["id"], created["response"]["id"]);
    assert_answer(&replayed["response"], "Durable answer");
    upstream.assert_no_request();
    ws.close(&deadline);
    emp.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn legacy_opaque_checkpoint_resumes_and_replays_without_forwarding_ciphertext() {
    resume_legacy_opaque_checkpoint(false);
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn legacy_opaque_checkpoint_resumes_with_equal_routes_and_efforts() {
    resume_legacy_opaque_checkpoint(true);
}

fn resume_legacy_opaque_checkpoint(equal_efforts: bool) {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["aero_profiles"][0]["name"] = json!("Legacy pair");
    if !equal_efforts {
        config["aero_profiles"][0]["planner"]["effort"] = json!("high");
    }
    workspace.write_config(config);
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../emp-mod-aero-api3/tests/fixtures/legacy-compacted-session.json"
    ))
    .unwrap();
    let directory = workspace.root.join("aero");
    fs::create_dir(&directory).unwrap();
    let db = Connection::open(directory.join("sessions.sqlite3")).unwrap();
    db.execute(
        "CREATE TABLE sessions (id TEXT PRIMARY KEY, state TEXT NOT NULL)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sessions VALUES (?1, ?2)",
        [
            fixture["key"].as_str().unwrap(),
            &fixture["state"].to_string(),
        ],
    )
    .unwrap();
    drop(db);
    let emp = start_aero(&workspace, true, false);
    let status = emp.status("aero");
    let direct =
        equal_efforts && super::supports_direct(status["active_version"].as_str().unwrap());
    let mut script = Vec::new();
    if !direct {
        script.push(tool_reply(
            "enter_plan_mode",
            "legacy-review",
            json!({"reason":"Legacy final review"}),
        ));
    }
    script.push(answer("Legacy session continued"));
    upstream.reply_response_script(&script);
    let session = fixture["session"].as_str().unwrap();
    let request = &fixture["request"];
    let reply = complete(&emp, RESPONSES, session, request);
    assert_answer(&reply, "Legacy session continued");
    for _ in &script {
        let wire = upstream.next_forwarded().body.unwrap().to_string();
        assert!(wire.contains("LEGACY_CHECKPOINT"), "{wire}");
        assert_eq!(
            wire.contains(fixture["state"]["plan"].as_str().unwrap()),
            !direct,
            "{wire}"
        );
        assert_eq!(wire.contains("<aero_protocol>"), !direct, "{wire}");
        assert!(!wire.contains("native-fixture-opaque"), "{wire}");
    }
    emp.stop();
    let emp = start_aero(&workspace, true, false);
    assert_eq!(complete(&emp, RESPONSES, session, request), reply);
    upstream.assert_no_request();
    emp.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn code_mode_tool_chain_survives_restart_and_compacts() {
    let upstream = Upstream::start();
    let workspace = two_roles(&upstream, &upstream);
    let session = "long-code-mode-chain";
    let emp = start_aero(&workspace, true, false);
    let tools = json!([{"type":"custom","name":"exec","format":{"type":"text"}}]);
    let mut input = vec![json!({"role":"user","content":"Read each section"})];
    let mut restart_request = Value::Null;
    for turn in 0..=65 {
        let id = format!("read_{turn}");
        upstream.reply_response_script(&[tool_reply(
            "aero_read_file",
            &id,
            json!({"path":"fixture.txt","offset":turn+1,"limit":1}),
        )]);
        let reply = complete(
            &emp,
            RESPONSES,
            session,
            &json!({"model":MODEL,"tools":tools,"input":input}),
        );
        upstream.next_forwarded();
        assert_eq!(reply["output"][0]["type"], "custom_tool_call");
        assert_eq!(reply["output"][0]["name"], "exec");
        assert_eq!(reply["output"][0]["call_id"], id);
        input.push(reply["output"][0].clone());
        let result = json!({"type":"custom_tool_call_output","call_id":id,"output":format!("section {turn}")});
        restart_request = json!({"model":MODEL,"tools":tools,"input":[result],"previous_response_id":reply["id"]});
        input.push(result);
    }
    emp.stop();

    let emp = start_aero(&workspace, true, false);
    upstream.reply_response_script(&[answer("All sections read")]);
    let resumed = complete(&emp, RESPONSES, session, &restart_request);
    let forwarded = upstream.next_forwarded().body.unwrap();
    assert!(
        forwarded["input"].as_array().unwrap().contains(
            &json!({"type":"function_call_output","call_id":"read_65","output":"section 65"})
        ),
        "{forwarded}"
    );
    input.push(resumed["output"][0].clone());
    upstream.reply_json(&checkpoint("Long chain checkpoint"));
    let compact = complete(
        &emp,
        COMPACT,
        session,
        &json!({"model":MODEL,"input":input}),
    );
    assert_eq!(compact["output"][0]["type"], "compaction");
    assert!(
        upstream
            .next_forwarded()
            .body
            .unwrap()
            .to_string()
            .contains("All sections read")
    );
    emp.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn unavailable_pair_is_hidden_but_editable_and_does_not_fall_back() {
    let planner = Upstream::start();
    let executor = Upstream::start();
    let workspace = two_roles(&planner, &executor);
    let emp = start_aero(&workspace, true, false);
    let visible = || catalog(&emp).iter().any(|entry| entry["slug"] == MODEL);
    planner.reply_response_script(&[answer("Before route changes")]);
    assert!(visible());
    let initial = json!({"model":MODEL,"input":"Start"});
    let first = complete(&emp, RESPONSES, "hidden-pair", &initial);
    planner.next_forwarded();
    planner.reply_response_script(&[answer("Unexpected fallback")]);
    let path = "/api/config";
    let resume = json!({"model":MODEL,"input":"Continue","previous_response_id":first["id"]});
    let change_route = |route: &str, enabled: bool| {
        let mut config = report(&emp, path);
        let model = config["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["id"] == route)
            .unwrap();
        model["enabled"] = json!(enabled);
        let saved = emp.post(path, &config);
        assert_eq!(saved.status, 200, "{}", saved.text());
    };
    let current_pairing = || report(&emp, path)["aero_profiles"][0].clone();
    let save_pairing = |pairing: &Value| {
        let status = emp.status("aero");
        emp.post(
            "/api/modules/settings",
            &json!({
                "module":"aero","panel":"settings","generation":status["ui"]["panel"]["generation"],
                "id":pairing["id"],"value":pairing
            }),
        )
    };
    let original = current_pairing();
    let unknown_ws = json!({"type":"error","status":404,"error":{
        "code":"router_error","origin":"emp","summary":"EMP 请求处理出错",
        "message":"EMP 请求处理出错\n[EMP] unknown model: aero/Inference"
    }});
    let mut unknown_pair = json!({"error":unknown_ws["error"]});
    unknown_pair["error"]["type"] = json!("router_error");
    for (role, other, effort) in [
        ("planner", "executor", "low"),
        ("executor", "planner", "high"),
    ] {
        let route = original[role]["model"].as_str().unwrap();
        change_route(route, false);
        assert!(!visible(), "{route}");
        for path in [RESPONSES, COMPACT] {
            let error = post_inference(&emp, path, "hidden-pair", &resume);
            assert_eq!(error.status, 404, "{route} {path}: {}", error.text());
            assert_eq!(error.json(), unknown_pair, "{route} {path}");
        }
        let mut socket = WebSocket::connect_with_thread(emp.port, "thread-id: hidden-pair\r\n");
        let deadline = Deadline::after(io_timeout());
        let mut turn = resume.clone();
        turn["type"] = json!("response.create");
        socket.send_json(&turn, &deadline);
        assert_eq!(ws_event(&mut socket, "error", &deadline), unknown_ws);
        socket.close(&deadline);
        planner.assert_no_request();
        executor.assert_no_request();

        let mut edited = original.clone();
        edited[role]["effort"] = json!(effort);
        let rejected = save_pairing(&edited);
        assert_eq!(rejected.status, 400, "{}", rejected.text());
        assert_eq!(rejected.json()["error"]["message"], "aero.choose_models");
        assert_eq!(current_pairing(), original);

        change_route(route, true);
        assert!(visible(), "{route}");
        change_route(route, false);
        edited[role]["model"] = original[other]["model"].clone();
        let saved = save_pairing(&edited);
        assert_eq!(saved.status, 200, "{}", saved.text());
        assert_eq!(current_pairing(), edited);
        assert!(visible(), "{route}");
        change_route(route, true);
        let restored = save_pairing(&original);
        assert_eq!(restored.status, 200, "{}", restored.text());
    }
    let mut auto_review = original.clone();
    auto_review["id"] = json!("aero/auto-review");
    auto_review["name"] = json!("codex-auto-review");
    let saved = save_pairing(&auto_review);
    assert_eq!(saved.status, 200, "{}", saved.text());
    let route = original["planner"]["model"].as_str().unwrap();
    change_route(route, false);
    let hidden = json!({"model":"aero/codex-auto-review","input":"Hidden review name"});
    for path in [RESPONSES, COMPACT] {
        let error = post_inference(&emp, path, "hidden-auto-review", &hidden);
        assert_eq!(error.status, 404, "{path}: {}", error.text());
        assert_eq!(
            error.json()["error"]["message"],
            "EMP 请求处理出错\n[EMP] unknown model: aero/codex-auto-review"
        );
    }
    change_route(route, true);
    planner.assert_no_request();
    executor.assert_no_request();
    planner.reply_response_script(&[answer("After route restoration")]);
    let resumed = complete(&emp, RESPONSES, "hidden-pair", &resume);
    assert_answer(&resumed, "After route restoration");
    emp.stop();
}
