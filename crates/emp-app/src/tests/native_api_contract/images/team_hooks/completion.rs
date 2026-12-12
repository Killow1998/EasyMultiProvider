use super::*;
use emp_modules::team_host::USAGE_READY;

const SUCCESS: &[u8] = br#"{"id":"fixture","object":"response","status":"completed","model":"gpt-6.1-sol","output":[],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}"#;
const FAILURE: &[u8] = br#"{"error":{"message":"synthetic upstream rejection"}}"#;
const BODY: &[u8] = br#"{"model":"selected/gpt-6.1-sol","input":"fixture","stream":false}"#;

fn completion_contract(
    server: &ServerHandle,
    root: &Path,
    scope: &str,
    generation: u64,
) -> ModuleProcess {
    install_contract(
        server,
        root,
        "team",
        generation,
        json!([
            {"type":"catalog"},
            {"type":"hook","phase":"project_accounts"},
            {"type":"hook","phase":"project_catalog"},
            {"type":"hook","phase":"check_access"},
            {"type":"hook","phase":"call_finished"}
        ]),
        json!({
            (HookPhase::ProjectAccounts.method()):project(json!({})),
            (HookPhase::CheckAccess.method()):claim(json!({"decision":"allow","usage_attachment":{"scope":scope,"share":SHARE}}))
        }),
        |_| Ok(Value::Null),
    )
}

fn notifications(process: &ModuleProcess) -> Vec<(String, Value)> {
    let receipts = process
        .connection()
        .call(
            "module.receipts",
            Value::Null,
            test_timeout(Duration::from_secs(5)).duration(),
        )
        .unwrap();
    serde_json::from_value::<Vec<(String, Value)>>(receipts)
        .unwrap()
        .into_iter()
        .filter(|(method, _)| method == HookPhase::CallFinished.method() || method == USAGE_READY)
        .collect()
}

fn call(server: &ServerHandle) -> String {
    post(server, "/v1/responses", BODY, &[&session_header(server)])
}

fn reply(stream: &mut TcpStream, status: u16, body: &[u8]) {
    write!(stream, "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", status_text(status), body.len()).unwrap();
    stream.write_all(body).unwrap();
}

fn completed(request: &str, state: &str, status: u16) -> (String, Value) {
    (
        HookPhase::CallFinished.method().into(),
        json!({"operation_id":request,"caller_id":null,"input":{
            "operation_id":request,"recorded":true,"outcome":{
                "state":state,"route":"responses","provider_id":"selected",
                "upstream_model":"gpt-6.1-sol","status":status,
            }
        }}),
    )
}

#[test]
fn call_finished_follows_the_admitted_generation_exactly_once_after_commit() {
    let upstream = Observation::with_worker(|probe| {
        let mut first = true;
        OneShotUpstream::serve(2, move |stream| {
            if first {
                first = false;
                probe.observe(|_| reply(stream, 200, SUCCESS));
            } else {
                reply(stream, 422, FAILURE);
            }
        })
    });
    let (root, server) = image_server_with(
        &upstream.worker().base_url(),
        "missing-test-codex",
        |root, _| {
            seed_profile(root, json!([]), json!({}));
        },
    );
    let scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
    let old = completion_contract(&server, root.path(), &scope, 1);
    let registry = &server.state.backend.modules.registry;
    let mut client = open_post_stream(&server, "/v1/responses", BODY, &[&session_header(&server)]);
    let (_, headers, original) = upstream.worker().observed();
    assert_eq!(headers["authorization"], "Bearer selected-fixture");
    assert_eq!(original["model"], "gpt-6.1-sol");
    registry.revoke("team", 1);
    let current = completion_contract(&server, root.path(), &scope, 2);
    upstream
        .begin(
            Deadline::after(test_timeout(Duration::from_secs(5))),
            "release completed upstream response",
        )
        .wait()
        .unwrap();
    let wire = complete_response(&mut client);
    assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
    let ledger = &server.state.backend.usage.ledger;
    let db = crate::tests::request_observation_contract::settlement_db(root.path(), &server);
    let request_id = |state| {
        db.query_row(
            "SELECT request_id FROM call_records WHERE operation='responses' AND state=?",
            [state],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    let first = request_id("completed");
    assert_eq!(notifications(&old), [completed(&first, "completed", 200)]);
    assert_eq!(notifications(&current), [(USAGE_READY.into(), Value::Null)]);
    let counts = || {
        db.query_row(
        "SELECT (SELECT COUNT(*) FROM call_records WHERE operation='responses'), (SELECT COUNT(*) FROM usage_events), (SELECT COUNT(*) FROM team_outbox)",
        [],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?,row.get::<_, i64>(2)?)),
    ).unwrap()
    };
    assert_eq!(counts(), (1, 1, 1));
    let events = ledger.team_events(&scope).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1["share"], SHARE);
    assert_eq!(events[0].1["model"], "gpt-6.1-sol");
    assert_eq!(events[0].1["input_tokens"], 3);
    assert_eq!(events[0].1["output_tokens"], 2);

    let wire = call(&server);
    assert!(wire.starts_with("HTTP/1.1 422"), "{wire}");
    upstream.worker().observed();
    let observed = notifications(&current);
    assert_eq!(
        observed
            .iter()
            .filter(|(method, _)| method == HookPhase::CallFinished.method())
            .collect::<Vec<_>>(),
        [&completed(&request_id("failed"), "failed", 422)]
    );
    assert_eq!(notifications(&old), [completed(&first, "completed", 200)]);
    server.shutdown().unwrap();
    drop((current, old));
}

#[test]
fn call_finished_and_ready_are_suppressed_when_outbox_commit_fails() {
    let upstream = OneShotUpstream::serve(1, |stream| reply(stream, 200, SUCCESS));
    let (root, server) =
        image_server_with(&upstream.base_url(), "missing-test-codex", |root, _| {
            seed_profile(root, json!([]), json!({}));
        });
    let scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
    let module = completion_contract(&server, root.path(), &scope, 1);
    let db = crate::tests::request_observation_contract::settlement_db(root.path(), &server);
    db.execute_batch(
        "CREATE TRIGGER reject_pending BEFORE INSERT ON team_outbox
        BEGIN SELECT RAISE(ABORT, 'fixture rejected pending'); END;",
    )
    .unwrap();
    let wire = call(&server);
    assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
    upstream.observed();
    assert!(notifications(&module).is_empty());
    for table in ["usage_events", "call_records", "team_outbox"] {
        let rows: i64 = db
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }
    let journal =
        crate::tests::internal_events_contract::flushed_journal(root.path(), &server.state);
    let request = journal
        .iter()
        .find(|event| {
            event["event"] == "model_operation_started" && event["fields"]["route"] == "responses"
        })
        .unwrap();
    assert!(
        journal
            .iter()
            .any(|event| event["event"] == "call_record_save_failed"
                && event["fields"]["request_id"] == request["fields"]["request_id"]),
        "{journal:?}"
    );
    server.shutdown().unwrap();
    drop(module);
}

#[test]
fn websocket_completion_uses_access_generation_even_during_upstream_handshake() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let upstream = Observation::spawn(move |probe| {
        let Some(connect) = probe.next_request() else {
            return;
        };
        let socket = accept_before(&listener, connect.deadline());
        let mut io = connect.deadline().io(&socket);
        let raw = read_request_head_with(|buffer| io.read(buffer)).unwrap();
        let head = parse_request(&raw.head).unwrap();
        let accept = websocket_accept(head.header("Sec-WebSocket-Key").unwrap()).unwrap();
        assert_eq!(
            head.header("Authorization"),
            Some("Bearer selected-fixture")
        );
        connect.complete(());
        probe.observe(|deadline| {
            let mut io = deadline.io(&socket);
            write!(io, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").unwrap();
            io.flush().unwrap();
            let mut websocket = WebSocketConnection::new(&mut io);
            let request = receive_upstream_websocket_text(&mut websocket, deadline).unwrap().unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["model"], "gpt-6.1-sol");
            websocket.send_json(&json!({"type":"response.completed","response":serde_json::from_slice::<Value>(SUCCESS).unwrap()})).unwrap();
        });
    });
    let (root, server) = image_server_with(&base, "missing-test-codex", |root, _| {
        seed_profile(root, json!([]), json!({}));
    });
    let scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
    let old = completion_contract(&server, root.path(), &scope, 1);
    let mut client = image_socket(&server);
    let connecting = upstream.begin(
        Deadline::after(test_timeout(Duration::from_secs(5))),
        "upstream WebSocket handshake",
    );
    send_masked_websocket_text(
        &mut client,
        &json!({
            "type":"response.create","model":"selected/gpt-6.1-sol","input":"fixture"
        }),
    );
    connecting.wait().unwrap();
    server.state.backend.modules.registry.revoke("team", 1);
    let current = completion_contract(&server, root.path(), &scope, 2);
    let completed = upstream.begin(
        Deadline::after(test_timeout(Duration::from_secs(5))),
        "release upstream WebSocket handshake",
    );
    loop {
        let event = receive_websocket_json(&mut client);
        assert_ne!(event["type"], "error", "{event}");
        if event["type"] == "response.completed" {
            break;
        }
    }
    completed.wait().unwrap();
    let frames = notifications(&old);
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0].0, HookPhase::CallFinished.method());
    assert_eq!(frames[0].1["input"]["outcome"]["state"], "completed");
    assert_eq!(frames[0].1["input"]["recorded"], true);
    assert_eq!(notifications(&current), [(USAGE_READY.into(), Value::Null)]);
    drop(client);
    server.shutdown().unwrap();
    drop((current, old));
}
