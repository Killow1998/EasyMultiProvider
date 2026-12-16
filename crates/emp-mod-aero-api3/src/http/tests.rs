use super::*;
use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, Uri},
};
use emp_test_support::fixture_dir;
use rusqlite::Connection;
use std::{collections::VecDeque, io, path::PathBuf, process::Command, sync::Mutex};
use tokio::sync::mpsc;
use tower::ServiceExt;

const MODEL: &str = "aero/Pair";
const SESSION: &str = "session";

struct FakeCore {
    app: Router,
    calls: mpsc::UnboundedReceiver<(String, HeaderMap, Value)>,
    state: tempfile::TempDir,
}

impl FakeCore {
    async fn start(replies: impl IntoIterator<Item = Response>) -> Self {
        let (send, calls) = mpsc::unbounded_channel();
        let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
        let route = post(move |uri: Uri, headers: HeaderMap, body: Bytes| {
            let body = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            send.send((uri.path().into(), headers, body)).unwrap();
            let response = replies.lock().unwrap().pop_front();
            async { response.unwrap_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response()) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = NonZeroU16::new(listener.local_addr().unwrap().port());
        let core = Router::new()
            .route(RESPONSES, route.clone())
            .route(COMPACT, route.clone())
            .route(MATERIALIZE, route);
        tokio::spawn(async move { axum::serve(listener, core).await.unwrap() });
        let state = fixture_dir().unwrap();
        let store = Store::check(state.path()).unwrap();
        let app = router(store, port, "module".into(), "core".into());
        Self { app, calls, state }
    }

    async fn send(&self, envelope: Value, expected: StatusCode) -> Value {
        self.send_at(RESPONSES, envelope, expected).await
    }

    async fn send_at(&self, path: &str, envelope: Value, expected: StatusCode) -> Value {
        let response = self.respond_at(path, envelope).await;
        let (parts, body) = response.into_parts();
        let payload = to_bytes(body, BODY_LIMIT).await.unwrap();
        let output: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(parts.status, expected, "{output}");
        output
    }

    async fn respond(&self, envelope: Value) -> Response {
        self.respond_at(RESPONSES, envelope).await
    }

    async fn respond_at(&self, path: &str, envelope: Value) -> Response {
        let request = axum::http::Request::post(path)
            .header("authorization", "Bearer module")
            .header("x-emp-operation", "operation")
            .body(Body::from(envelope.to_string()))
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }

    fn database(&self) -> PathBuf {
        self.state.path().join("sessions.sqlite3")
    }
}

fn request(body: Value) -> Value {
    json!({
        "body":body, "caller_id":"local", "thread_id":SESSION, "route_id":"aero/pair",
        "headers":{"session-id":"overridden","x-codex-thread-id":"codex","authorization":"private"},
        "settings":[{"id":"aero/pair","name":"Pair","route_names":["aero/old"],
            "planner":{"model":"plan","effort":"high"},"executor":{"model":"exec","effort":"low"}}]
    })
}

fn completed(output: Value) -> Value {
    json!({"status":"completed","output":output,"usage":{"input_tokens":5,"total_tokens":5}})
}

fn reply(output: Value) -> Response {
    Json(completed(output)).into_response()
}

fn stream(data: Value) -> Response {
    let data = format!("data: {data}");
    ([(header::CONTENT_TYPE, "text/event-stream")], data).into_response()
}

fn text(value: &str) -> Value {
    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":value}]})
}

fn tool(name: &str, args: Value) -> Value {
    json!({"type":"function_call","name":name,"call_id":name,"arguments":args.to_string()})
}

fn exit_plan() -> Value {
    tool("exit_plan_mode", json!({"plan":"inspect"}))
}

#[tokio::test]
async fn regression_private_responses_close_the_connection() {
    let core = FakeCore::start([reply(json!([text("done")]))]).await;
    let input = request(json!({"model":MODEL,"input":"start"}));
    let missing = request(json!({"model":"unknown","input":"start"}));
    for (envelope, expected) in [
        (input.clone(), StatusCode::OK),
        (input, StatusCode::OK),
        (missing, StatusCode::NOT_FOUND),
    ] {
        let response = core.respond(envelope).await;
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()[header::CONNECTION], "close");
    }
}

#[tokio::test]
async fn regression_incomplete_executor_tool_calls_do_not_commit() {
    let core = FakeCore::start([
        reply(json!([text("saved")])),
        reply(json!([exit_plan()])),
        reply(json!([{"type":"function_call","name":"exec_command","call_id":"cmd"}])),
        reply(json!([exit_plan()])),
        reply(json!([{"type":"custom_tool_call","name":"exec","call_id":"code"}])),
    ])
    .await;
    let first = request(json!({"model":MODEL,"input":"start"}));
    let first = core.send(first, StatusCode::OK).await;
    let db = Connection::open(core.database()).unwrap();
    let saved = || {
        db.query_row("SELECT state FROM sessions", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
    };
    let before = saved();
    for (kind, name) in [("function", "exec_command"), ("custom", "exec")] {
        let next = request(
            json!({"model":MODEL,"previous_response_id":first["id"],"input":"next",
            "tools":[{"type":kind,"name":name}]}),
        );
        core.send(next, StatusCode::BAD_GATEWAY).await;
        assert_eq!(saved(), before);
    }
}

#[tokio::test]
async fn regression_server_tool_search_needs_no_client_call_id() {
    let search =
        json!({"type":"tool_search_call","execution":"server","arguments":{"query":"weather"}});
    let result = json!({"type":"tool_search_output","execution":"server","status":"completed",
        "tools":[{"type":"function","name":"weather"}]});
    let core = FakeCore::start([
        reply(json!([exit_plan()])),
        reply(json!([search, result, text("found")])),
    ])
    .await;
    let input = request(json!({
        "model":MODEL,"input":"find a tool","tools":[{"type":"tool_search"}]
    }));
    let output = core.send(input, StatusCode::OK).await;
    let output = engine::normalize(output["output"].clone());
    assert_eq!(output.len(), 3);
    assert!(output.contains(&search));
    assert!(output.contains(&result));
    assert!(output.contains(&text("found")));
}

#[tokio::test]
async fn regression_orchestration_writes_python_diagnostic_events() {
    let mut planned = completed(json!([exit_plan()]));
    planned["model"] = json!("actual-plan");
    planned["usage"]["attribution"] = json!({"account":"private"});
    let core = FakeCore::start([
        Json(planned).into_response(),
        reply(json!([text("report")])),
        reply(json!([text("done")])),
    ])
    .await;
    let mut input = request(json!({"model":MODEL,"input":"start"}));
    input["request_id"] = json!("original");
    let first = core.send(input.clone(), StatusCode::OK).await;
    input["request_id"] = json!("retry");
    assert_eq!(core.send(input, StatusCode::OK).await, first);
    let stale = request(json!({"model":MODEL,"previous_response_id":"stale","input":"later"}));
    core.send(stale, StatusCode::BAD_REQUEST).await;

    let log = std::fs::read_to_string(core.state.path().join("events.jsonl")).unwrap();
    let session = session_key("local", SESSION, MODEL);
    let mut events: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for event in &mut events {
        let fields = event.as_object_mut().unwrap();
        let kind = fields["kind"].as_str().unwrap();
        if kind == "request_failed" {
            continue;
        }
        let request_id = if kind == "replay" {
            "retry"
        } else {
            "original"
        };
        if kind == "model_done" {
            let seconds = fields.remove("seconds").unwrap();
            assert!(seconds.as_f64().unwrap() >= 0.0);
        }
        assert_eq!(fields.remove("session").unwrap(), &session[..12]);
        assert_eq!(fields.remove("request_id").unwrap(), request_id);
    }
    let start =
        |role, model| json!({"kind":"model_start","role":role,"model":model,"review_due":false});
    let done = |role, model| {
        json!({"kind":"model_done","role":role,"model":model,
        "usage":{"input_tokens":5,"total_tokens":5}})
    };
    assert_eq!(
        events,
        [
            start("planner", "plan"),
            done("planner", "actual-plan"),
            json!({"kind":"handoff","from":"planner","to":"executor"}),
            start("executor", "exec"),
            done("executor", "exec"),
            json!({"kind":"handoff","from":"executor","to":"planner","automatic":true}),
            start("planner", "plan"),
            done("planner", "plan"),
            json!({"kind":"replay"}),
            json!({"kind":"request_failed","status":400,"error":"The previous response is not the latest completed response for this session and model"}),
        ]
    );
}

#[tokio::test]
async fn handoffs_hide_internal_tools_and_delegate_with_role_settings() {
    let enter = tool("enter_plan_mode", json!({"reason":"verified"}));
    let mut core = FakeCore::start([
        reply(json!([tool("spawn_agent", json!({}))])),
        reply(json!([exit_plan()])),
        reply(json!([enter])),
        stream(json!({"type":"response.completed","response":completed(json!([text("done")]))})),
    ])
    .await;
    let input = request(json!({
        "model":MODEL,"input":"start","stream":false,"reasoning":{"effort":"max"},"include":["reasoning.encrypted_content"]
    }));
    let output = core.send(input, StatusCode::OK).await;
    assert_eq!(output["output"].as_array().unwrap().len(), 1);
    assert_eq!(output["output"][0]["content"][0]["text"], "done");
    assert_eq!(output["usage"]["total_tokens"], 20);

    let key = session_key("local", SESSION, MODEL);
    for (model, role, effort, receipt) in [
        ("plan", "planner", "high", ""),
        ("plan", "planner", "high", "spawn_agent"),
        ("exec", "executor", "low", "exit_plan_mode"),
        ("plan", "planner", "high", "enter_plan_mode"),
    ] {
        let (_, headers, body) = core.calls.try_recv().unwrap();
        assert_eq!(body["model"], model);
        assert_eq!(body["reasoning"], json!({"effort":effort}));
        assert!(body.get("include").is_none());
        if !receipt.is_empty() {
            assert!(engine::items(&body["input"]).iter().any(|item| {
                item["type"] == "function_call_output" && item["call_id"] == receipt
            }));
        }
        for (name, expected) in [
            ("authorization", "Bearer core"),
            ("x-emp-operation", "operation"),
            ("x-emp-client", "aero"),
            ("user-agent", "aero/0.1"),
            ("x-codex-thread-id", "codex"),
        ] {
            assert_eq!(headers[name], expected);
        }
        let model = digest(&to_raw_value(model).unwrap()).unwrap();
        let role = digest(&to_raw_value(&(&key, role)).unwrap()).unwrap();
        assert_eq!(headers["session-id"], format!("{SESSION}:{}", &model[..12]));
        assert_eq!(headers["x-emp-aero-role-session"], role);
    }
}

#[tokio::test]
async fn malformed_handoffs_are_rejected() {
    let read = tool("aero_list_files", json!({"path":"."}));
    let core = FakeCore::start([
        reply(json!([tool("exit_plan_mode", json!({"plan":"  "}))])),
        reply(json!([exit_plan(), read])),
    ])
    .await;
    for input in ["empty", "multiple"] {
        let envelope = request(json!({"model":MODEL,"input":input}));
        core.send(envelope, StatusCode::BAD_GATEWAY).await;
    }
}

#[tokio::test]
async fn planner_read_uses_the_latest_discovered_tool_and_restores_the_result_type() {
    let mut read = tool("aero_list_files", json!({"path":"src dir"}));
    read["call_id"] = json!("read-42");
    let mut core =
        FakeCore::start([reply(json!([read])), reply(json!([text("read verified")]))]).await;
    let initial = request(json!({"model":MODEL,
        "tools":[{"type":"namespace","name":"mcp","tools":[{"type":"function","name":"shell_command"}]}],
        "input":[{"role":"user","content":"read"},{"type":"additional_tools","tools":[
            {"type":"namespace","name":"mcp","tools":[{"type":"custom","name":"exec"}]}
        ]}]
    }));
    let first = core.send(initial, StatusCode::OK).await;
    let call = &first["output"][0];
    assert_eq!(call["type"], "custom_tool_call");
    assert_eq!(call["name"], "mcp.exec");
    assert_eq!(call["call_id"], "read-42");
    let code = call["input"].as_str().unwrap();
    assert!(code.contains("rg --files --hidden -g '!.git' -- 'src dir'"));
    let next = request(json!({"model":MODEL,"previous_response_id":first["id"],
        "input":[{"type":"custom_tool_call_output","call_id":"read-42","output":"README"}]
    }));
    core.send(next, StatusCode::OK).await;
    core.calls.try_recv().unwrap();
    let (_, _, callback) = core.calls.try_recv().unwrap();
    let restored = json!({"type":"function_call_output","call_id":"read-42","output":"README"});
    assert!(engine::items(&callback["input"]).contains(&restored));
}

#[tokio::test]
async fn continuation_requires_the_latest_id_in_scope_and_replay_does_not_delegate() {
    let mut core =
        FakeCore::start([reply(json!([text("first")])), reply(json!([text("next")]))]).await;
    let first = request(json!({"model":MODEL,"input":"first"}));
    let first = core.send(first, StatusCode::OK).await;
    let next = request(json!({"model":MODEL,"previous_response_id":first["id"],"input":"next"}));
    let next = core.send(next, StatusCode::OK).await;
    core.calls.try_recv().unwrap();
    let (_, _, callback) = core.calls.try_recv().unwrap();
    assert!(callback.get("previous_response_id").is_none());
    assert_eq!(callback["input"][0]["content"][0]["text"], "first");
    assert_eq!(callback["input"][2]["content"][0]["text"], "next");
    let replay = request(json!({"model":MODEL,"input":[
        {"role":"user","content":"first"}, text("first"), {"role":"user","content":"next"}
    ]}));
    assert_eq!(core.send(replay, StatusCode::OK).await, next);
    for (caller, session, model, id) in [
        ("local", SESSION, MODEL, &first["id"]),
        ("another", SESSION, MODEL, &next["id"]),
        ("local", "another", MODEL, &next["id"]),
        ("local", SESSION, "aero/old", &next["id"]),
    ] {
        let mut input = request(json!({"model":model,"previous_response_id":id,"input":"later"}));
        input["caller_id"] = json!(caller);
        input["thread_id"] = json!(session);
        let error = core.send(input, StatusCode::BAD_REQUEST).await;
        assert_eq!(error["error"]["code"], "previous_response_not_found");
    }
    assert!(core.calls.try_recv().is_err());
}

#[tokio::test]
async fn executor_failure_does_not_commit_or_fall_back_to_planner() {
    let detail = json!({"error":{"code":"workspace_denied","message":"denied"}});
    let core = FakeCore::start([
        reply(json!([text("saved")])),
        reply(json!([exit_plan()])),
        StatusCode::SERVICE_UNAVAILABLE.into_response(),
        reply(json!([exit_plan()])),
        (StatusCode::FORBIDDEN, Json(detail.clone())).into_response(),
    ])
    .await;
    let first = request(json!({"model":MODEL,"input":"first"}));
    let first = core.send(first, StatusCode::OK).await;
    let db = Connection::open(core.database()).unwrap();
    let saved = || -> rusqlite::Result<String> {
        db.query_row("SELECT state FROM sessions", [], |row| row.get(0))
    };
    let before = saved().unwrap();
    let next = request(json!({"model":MODEL,"previous_response_id":first["id"],"input":"next"}));
    core.send(next.clone(), StatusCode::BAD_GATEWAY).await;
    assert_eq!(saved().unwrap(), before);
    assert_eq!(core.send(next, StatusCode::FORBIDDEN).await, detail);
    assert_eq!(saved().unwrap(), before);
    assert_eq!(core.calls.len(), 5);
}

#[tokio::test]
async fn python_reads_a_legacy_session_after_rust_continues_it() {
    let fixture = include_str!("../../../../modules/aero/fixtures/legacy-compacted-session.json");
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let mut core = FakeCore::start([
        reply(json!([text("executor report")])),
        reply(json!([text("reviewed")])),
    ])
    .await;
    let db = Connection::open(core.database()).unwrap();
    let key = fixture["key"].as_str().unwrap();
    let state = fixture["state"].to_string();
    let create = "CREATE TABLE sessions (id TEXT PRIMARY KEY, state TEXT NOT NULL)";
    db.execute(create, []).unwrap();
    db.execute("INSERT INTO sessions VALUES (?, ?)", [key, &state])
        .unwrap();
    drop(db);
    let mut input = request(fixture["request"].clone());
    input["thread_id"] = fixture["session"].clone();
    input["settings"] = json!([{"id":"aero/legacy","name":"Legacy pair","route_names":[],
        "planner":fixture["profile"]["planner"],"executor":fixture["profile"]["executor"]}]);
    let response = core.send(input, StatusCode::OK).await;
    let (_, _, executor) = core.calls.try_recv().unwrap();
    assert_eq!(executor["model"], "executor-fixture");
    assert!(executor.get("reasoning").is_none());
    assert_eq!(executor["input"][0], fixture["state"]["history"][0]);
    let script = r#"
import json, sqlite3, sys
key, before, response = (json.loads(arg) for arg in sys.argv[2:])
with sqlite3.connect(sys.argv[1]) as db:
    [(actual, encoded)] = db.execute("SELECT id, state FROM sessions")
state = json.loads(encoded)
assert actual == key and state["response"] == response
assert state["role"] == "planner" and state["finished"] is True
assert state["executor_calls"] == 2 and state["review_due"] == "" and state["pending"] == {}
assert state["history"][:1] == before["history"] and state["public"][:1] == before["public"]
assert isinstance(state["request"], str)
for name in ("users", "plan", "compact_request", "compact_response"):
    assert state[name] == before[name], name
"#;
    let result = Command::new("python3")
        .args(["-I", "-c", script])
        .arg(core.database())
        .args([fixture["key"].to_string(), state, response.to_string()])
        .output();
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipping Python state read: python3 not found")
        }
        result => {
            let output = result.unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stderr}");
        }
    }
}

mod compact;
mod direct;
mod streaming;
