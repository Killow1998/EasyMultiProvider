//! Codex's create -> interrupt -> incomplete -> incremental continuation contract.
use super::support::*;
use super::*;
use emp_test_support::websocket::ClientWebSocket;
use emp_test_support::{Deadline, DeadlineIo, test_timeout};

fn accept_upstream(listener: TcpListener) -> TcpStream {
    complete_upgrade(listener.accept().unwrap().0)
}

pub(super) fn complete_upgrade(mut stream: TcpStream) -> TcpStream {
    let raw = read_request_head(&mut stream).unwrap();
    let request = parse_request(&raw.head).unwrap();
    let accept = websocket_accept(request.header("Sec-WebSocket-Key").unwrap()).unwrap();
    write!(stream, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").unwrap();
    stream.flush().unwrap();
    stream
}

fn connect(server: &ServerHandle) -> ClientWebSocket {
    ClientWebSocket::connect(
        &format!("ws://{}/v1/responses", server.local_addr()),
        &BTreeMap::from([
            ("originator".into(), "codex_cli_rs".into()),
            ("X-EMP-Session".into(), server.session_token().to_owned()),
            ("Authorization".into(), "Bearer fixture".into()),
            ("thread-id".into(), "interrupt-fixture".into()),
        ]),
        Duration::from_secs(5),
    )
    .unwrap()
}

fn event(client: &mut ClientWebSocket, kind: &str) -> Value {
    // Bound even broken implementations whose receive_json retries socket timeouts.
    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    loop {
        assert!(!deadline.is_expired(), "waiting for {kind}");
        match client
            .poll_receive_text_with_timeout(deadline.remaining())
            .unwrap()
        {
            emp_test_support::websocket::WebSocketPoll::Text(text) => {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["type"] == kind {
                    return deadline.accept(value, kind).unwrap();
                }
                assert_ne!(value["type"], "error", "{value}");
                assert_ne!(value["type"], "response.failed", "{value}");
            }
            emp_test_support::websocket::WebSocketPoll::Pending => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

fn request(ws: &mut WebSocketConnection<'_, DeadlineIo<&TcpStream>>) -> Value {
    upstream_websocket_request(ws, &Deadline::after(test_timeout(Duration::from_secs(5))))
}

#[test]
fn native_websocket_busy_and_size_errors_preserve_progress_without_replay() {
    for (status, upstream_code, code, hint) in [
        (
            409,
            "overloaded_error",
            "upstream_capacity",
            "you can retry your request",
        ),
        (
            413,
            "request_too_large",
            "request_too_large",
            "byte-size limit",
        ),
    ] {
        for phase in ["before", "text", "tool"] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
            let worker = thread::spawn(move || {
                let stream = accept_upstream(listener);
                let mut io = Deadline::after(test_timeout(Duration::from_secs(5))).io(&stream);
                let mut ws = WebSocketConnection::new(&mut io);
                request(&mut ws);
                if phase == "text" {
                    ws.send_json(&json!({"type":"response.output_text.delta","delta":"partial"}))
                        .unwrap();
                } else if phase == "tool" {
                    ws.send_json(&json!({"type":"response.output_item.added","output_index":0,"item":{
                        "id":"fc_fixture","type":"function_call","call_id":"call_lookup","name":"lookup","arguments":"{}"
                    }})).unwrap();
                }
                ws.send_json(&json!({"type":"error","status":status,"diagnostic_id":"retained-fixture", "error":{
                    "code":upstream_code,"message":"private upstream detail"
                }})).unwrap();
            });
            let (_root, server) = native_alias_server(&base_url);
            let mut client = connect(&server);
            client.send_json(&json!({"type":"response.create","model":"native/alias","input":"fixture",
                "tools":[{"type":"function","name":"lookup","parameters":{"type":"object","properties":{}}}]})).unwrap();
            if phase != "before" {
                let kind = if phase == "text" {
                    "response.output_text.delta"
                } else {
                    "response.output_item.added"
                };
                event(&mut client, kind);
            }
            let failure = event(&mut client, "error");
            assert_eq!(failure["status"], status);
            assert_eq!(failure["error"]["code"], code);
            assert_eq!(failure["diagnostic_id"], "retained-fixture");
            assert!(failure["error"]["message"].as_str().unwrap().contains(hint));
            assert!(!failure.to_string().contains("private upstream detail"));
            drop(client);
            worker.join().unwrap();
            let report = recorded_calls(&server, &session_header(&server));
            let failed = &report["records"][0];
            assert_eq!(failed["error_origin"], "upstream");
            assert_eq!(failed["error_code"], code);
            assert_eq!(failed["error_class"], code);
            assert_eq!(failed["attempts"], 1);
            server.shutdown().unwrap();
        }
    }
}

#[test]
fn local_and_upstream_websocket_errors_have_distinct_receipts_and_preserve_upstream_wire() {
    check_error_receipts(
        json!({"type":"error","status":429,"error":{
            "code":"rate_limit_exceeded","origin":"emp","message":"private-upstream-detail"
        }}),
        "rate_limit_exceeded",
        "rate_limited",
        "Codex 请求受限",
    );
    check_error_receipts(
        json!({"type":"error","status_code":429,"error":{
            "type":"usage_limit_reached","message":"private-upstream-detail"
        }}),
        "usage_limit_reached",
        "quota_exhausted",
        "Codex 额度已用尽",
    );
}

#[test]
fn handshake_transport_failure_and_upstream_502_have_distinct_origins() {
    let code = "websocket_connection_failed";
    for (respond_with_502, origin, list, cause) in [
        (false, "transport", "diagnostics", "network"),
        (true, "upstream", "problems", "unexpected"),
    ] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let peer = thread::spawn(move || {
            let mut stream = accept_fixture_connection(&listener).unwrap();
            let head = read_request_head(&mut stream).unwrap();
            let request = parse_request(&head.head).unwrap();
            assert_eq!(request.header("Upgrade"), Some("websocket"));
            if respond_with_502 {
                stream
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                    .unwrap();
            }
        });

        let (root, server) = native_alias_server(&base_url);
        let session = session_header(&server);
        let enabled = post(
            &server,
            "/api/feedback",
            br#"{"action":"set_enabled","enabled":true}"#,
            &[&session],
        );
        assert!(enabled.starts_with("HTTP/1.1 200"), "{enabled}");
        let mut client = connect(&server);
        client
            .send_json(&json!({"type":"response.create","model":"native/alias","input":"fixture"}))
            .unwrap();
        let error = event(&mut client, "error");
        assert_eq!(error["status"], 502);
        assert_eq!(error["error"]["code"], code);
        assert_eq!(error["error"]["origin"], origin);
        client.close();
        peer.join().unwrap();

        let calls = recorded_calls(&server, &session);
        let call = &calls["records"][0];
        assert_eq!(call["error_origin"], origin);
        assert_eq!(call["error_code"], code);
        let recent = post(
            &server,
            "/api/feedback",
            br#"{"action":"recent"}"#,
            &[&session],
        );
        assert!(recent.starts_with("HTTP/1.1 200"), "{recent}");
        let feedback: Value = serde_json::from_slice(response_parts(&recent).1).unwrap();
        assert!(
            feedback[list].as_array().unwrap().iter().any(|entry| {
                entry["summary"]["operation"] == "responses"
                    && entry["summary"]["cause"] == cause
                    && entry["summary"]["status"] == 502
            }),
            "{feedback}"
        );
        server.shutdown().unwrap();
        let journal = crate::tests::internal_events_contract::final_journal(root.path());
        let error = journal
            .iter()
            .find(|record| {
                record["event"] == "response_error" && record["fields"]["error_code"] == code
            })
            .unwrap();
        assert_eq!(error["fields"]["error_origin"], origin);
        let handshake = journal
            .iter()
            .filter(|record| record["event"] == "request_finished")
            .map(|record| &record["fields"]["native_continuation"])
            .find(|facts| facts["upstream_handshake"].is_object())
            .unwrap();
        assert_eq!(handshake["connect_attempts"], 1);
    }
}

fn check_error_receipts(upstream_error: Value, code: &str, reason: &str, summary: &str) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let expected = upstream_error.clone();
    let worker = thread::spawn(move || {
        let stream = accept_upstream(listener);
        let mut io = Deadline::after(test_timeout(Duration::from_secs(5))).io(&stream);
        let mut ws = WebSocketConnection::new(&mut io);
        request(&mut ws);
        ws.send_json(&upstream_error).unwrap();
    });
    let (root, server) = native_alias_server(&base_url);
    let mut client = connect(&server);
    client
        .send_json(&json!({"type":"invalid-control"}))
        .unwrap();
    let local = event(&mut client, "error");
    assert_eq!(local["error"]["origin"], "emp");
    assert!(
        local["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("EMP 请求处理出错\n")
    );
    client
        .send_json(&json!({"type":"response.create","model":"native/alias","input":"first"}))
        .unwrap();
    let returned = event(&mut client, "error");
    assert_eq!(returned["error"]["summary"], summary);
    assert!(
        returned["error"]["message"]
            .as_str()
            .unwrap()
            .ends_with(expected["error"]["message"].as_str().unwrap())
    );
    let mut machine = returned.clone();
    machine["error"].as_object_mut().unwrap().remove("summary");
    machine["error"]["message"] = expected["error"]["message"].clone();
    assert_eq!(machine, expected);
    let activity = server
        .state
        .backend
        .activity
        .snapshot(crate::util::system_now() as u64);
    let failed = activity["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["state"] == "failed")
        .unwrap();
    assert_eq!(
        failed["error_origin"], "upstream",
        "upstream cannot claim EMP origin"
    );
    assert_eq!(failed["http_status"], 429);
    assert_eq!(failed["error_code"], code);
    assert_eq!(failed["failure_reason"], reason);
    drop(client);
    worker.join().unwrap();
    let report = server
        .state
        .backend
        .usage
        .ledger
        .query_calls(&emp_state::usage::ledger::CallFilter {
            start: 0.0,
            end: crate::util::system_now(),
            category: None,
            provider: None,
            account: None,
            model: None,
            models: vec![],
            session: None,
            state: Some("failed".into()),
            request: None,
            offset: 0,
            limit: 50,
            models_offset: 0,
            models_sort: "calls".into(),
        })
        .unwrap();
    assert_eq!(report["summary"]["failed"], 1);
    assert_eq!(report["records"][0]["error_origin"], "upstream");
    assert_eq!(report["records"][0]["error_class"], "rate_limit");
    assert_eq!(report["records"][0]["failure_reason"], reason);
    server.shutdown().unwrap();
    let journal = crate::tests::internal_events_contract::final_journal(root.path());
    for (code, origin) in [("invalid_request", "emp"), (code, "upstream")] {
        let error = journal
            .iter()
            .find(|event| {
                event["event"] == "response_error" && event["fields"]["error_code"] == code
            })
            .unwrap();
        assert_eq!(error["fields"]["error_origin"], origin);
        assert_eq!(error["fields"]["delivered"], true);
        assert!(error["fields"]["request_id"].is_string());
        assert!(error["fields"]["phase"].is_string());
    }
    assert!(
        !serde_json::to_string(&journal)
            .unwrap()
            .contains("private-upstream-detail")
    );
}

#[test]
fn interrupt_is_forwarded_during_generation_and_its_response_can_be_continued() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let interrupt = json!({"type":"response.interrupt","response_id":"resp_interrupted",
        "mode":"discard_partial_items","future_control":{"keep":true}});
    let expected = interrupt.clone();
    let worker = thread::spawn(move || {
        let stream = accept_upstream(listener);
        let mut io = Deadline::after(test_timeout(Duration::from_secs(5))).io(&stream);
        let mut ws = WebSocketConnection::new(&mut io);
        let create = request(&mut ws);
        assert_eq!(create["model"], "upstream");
        ws.send_json(&json!({"type":"response.created","response":{"id":"resp_interrupted"}}))
            .unwrap();
        ws.send_json(
            &json!({"type":"response.output_item.added","item":{"type":"message",
            "id":"partial","role":"assistant","phase":"partial_answer","content":[]}}),
        )
        .unwrap();
        // A later read must be the interrupt, not a repeated inference request.
        let control = request(&mut ws);
        assert_eq!(control, expected);
        ws.send_json(
            &json!({"type":"response.incomplete","response":{"id":"resp_interrupted",
            "status":"incomplete","incomplete_details":{"reason":"interrupted"},"end_turn":false,
            "usage":{"input_tokens":7,"output_tokens":2},"future_response":{"keep":true}}}),
        )
        .unwrap();
        let next = request(&mut ws);
        assert_eq!(next["type"], "response.create");
        assert_eq!(next["previous_response_id"], "resp_interrupted");
        assert_eq!(next["model"], "upstream");
        ws.send_json(
            &json!({"type":"response.completed","response":{"id":"resp_next",
            "status":"completed","output":[],"end_turn":false}}),
        )
        .unwrap();
    });
    let (_root, server) = native_alias_server(&base_url);
    let mut client = connect(&server);
    client
        .send_json(&json!({"type":"response.create","model":"native/alias","input":"first"}))
        .unwrap();
    assert_eq!(
        event(&mut client, "response.created")["response"]["id"],
        "resp_interrupted"
    );
    assert_eq!(
        event(&mut client, "response.output_item.added")["item"]["phase"],
        "partial_answer"
    );
    client.send_json(&interrupt).unwrap();
    let incomplete = event(&mut client, "response.incomplete");
    assert_eq!(
        incomplete["response"]["incomplete_details"]["reason"],
        "interrupted"
    );
    assert_eq!(incomplete["response"]["usage"]["input_tokens"], 7);
    assert_eq!(incomplete["response"]["future_response"]["keep"], true);
    assert_eq!(incomplete["response"]["end_turn"], false);
    client
        .send_json(&json!({"type":"response.create","model":"native/alias",
        "previous_response_id":"resp_interrupted","input":"continue"}))
        .unwrap();
    let completed = event(&mut client, "response.completed");
    assert_eq!(completed["response"]["id"], "resp_next");
    assert_eq!(completed["response"]["end_turn"], false);
    drop(client);
    worker.join().unwrap();
    server.shutdown().unwrap();
}

#[test]
fn disconnect_cancels_a_native_websocket_while_its_upstream_is_silent() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let observation = Observation::spawn(move |probe| {
        let Some(dispatch) = probe.next_request() else {
            return;
        };
        let stream = complete_upgrade(accept_before(&listener, dispatch.deadline()));
        dispatch.complete(true);
        let mut io = Deadline::after(test_timeout(Duration::from_secs(5))).io(&stream);
        let mut ws = WebSocketConnection::new(&mut io);
        request(&mut ws);
        ws.send_json(&json!({"type":"response.created","response":{"id":"resp_waiting"}}))
            .unwrap();
        probe.observe(|deadline| {
            ws.get_mut().set_deadline(deadline);
            matches!(
                ws.poll_text(),
                Ok(emp_test_support::websocket::WebSocketPoll::Closed { .. })
            )
        });
    });
    let (_root, server) = native_alias_server(&base_url);
    let mut client = connect(&server);
    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    let upgraded = observation.begin(deadline, "native upstream WebSocket upgrade");
    client
        .send_json(&json!({"type":"response.create","model":"native/alias","input":"wait"}))
        .unwrap();
    assert!(upgraded.wait().unwrap());
    event(&mut client, "response.created");
    let deadline = Deadline::after(test_timeout(Duration::from_secs(2)));
    let cancellation = observation.begin(deadline, "upstream cancellation");
    drop(client);
    assert!(cancellation.wait().unwrap(), "upstream was not cancelled");
    drop(observation);
    server.shutdown().unwrap();
}

#[test]
fn next_create_queued_during_a_native_turn_is_dispatched_after_its_terminal() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (release, wait) = mpsc::channel();
    let worker = thread::spawn(move || {
        let stream = accept_upstream(listener);
        let mut io = Deadline::after(test_timeout(Duration::from_secs(5))).io(&stream);
        let mut ws = WebSocketConnection::new(&mut io);
        request(&mut ws);
        ws.send_json(&json!({"type":"response.created","response":{"id":"resp_first"}}))
            .unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        ws.send_json(&json!({"type":"response.completed","response":{"id":"resp_first","status":"completed","output":[]}})).unwrap();
        let next = request(&mut ws);
        assert_eq!(next["input"], "second");
        ws.send_json(&json!({"type":"response.completed","response":{"id":"resp_second","status":"completed","output":[]}})).unwrap();
    });
    let (_root, server) = native_alias_server(&base_url);
    let mut client = connect(&server);
    client
        .send_json(&json!({"type":"response.create","model":"native/alias","input":"first"}))
        .unwrap();
    event(&mut client, "response.created");
    client
        .send_json(&json!({"type":"response.create","model":"native/alias","input":"second"}))
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(
        event(&mut client, "response.completed")["response"]["id"],
        "resp_first"
    );
    assert_eq!(
        event(&mut client, "response.completed")["response"]["id"],
        "resp_second"
    );
    drop(client);
    worker.join().unwrap();
    server.shutdown().unwrap();
}

#[test]
fn incremental_disconnect_after_output_does_not_request_a_full_replay() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let stream = accept_upstream(listener);
        let mut io = Deadline::after(test_timeout(Duration::from_secs(5))).io(&stream);
        let mut ws = WebSocketConnection::new(&mut io);
        request(&mut ws);
        ws.send_json(
            &json!({"type":"response.completed","response":{"id":"resp_base",
            "status":"completed","output":[]}}),
        )
        .unwrap();
        let next = request(&mut ws);
        assert_eq!(next["previous_response_id"], "resp_base");
        ws.send_json(&json!({"type":"response.created","response":{"id":"resp_partial"}}))
            .unwrap();
        ws.send_json(&json!({"type":"response.output_text.delta","delta":"partial"}))
            .unwrap();
        // Lose the upstream before a terminal. EMP must not pretend that the
        // previous response was missing after this request already produced output.
    });
    let (_root, server) = native_alias_server(&base_url);
    let mut client = connect(&server);
    client
        .send_json(&json!({"type":"response.create","model":"native/alias","input":"first"}))
        .unwrap();
    event(&mut client, "response.completed");
    client
        .send_json(&json!({"type":"response.create","model":"native/alias",
        "previous_response_id":"resp_base","input":"next"}))
        .unwrap();
    assert_eq!(
        event(&mut client, "response.output_text.delta")["delta"],
        "partial"
    );
    let failure = event(&mut client, "response.failed");
    assert_eq!(
        failure["response"]["error"]["failure_reason"],
        "stream_incomplete"
    );
    assert_ne!(
        failure["response"]["error"]["code"],
        "previous_response_not_found"
    );
    drop(client);
    worker.join().unwrap();
    server.shutdown().unwrap();
}
