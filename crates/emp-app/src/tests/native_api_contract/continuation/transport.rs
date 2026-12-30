use super::super::support::upstream_websocket_request;
use super::*;
use emp_test_support::websocket::{ClientWebSocket, WebSocketPoll};

#[test]
fn native_idle_ping_keeps_the_same_socket_and_only_uploads_the_delta() {
    for after_notices in [false, true] {
        check_idle_ping(after_notices);
    }
}

fn check_idle_ping(after_notices: bool) {
    let upstream = Upstream::with_fault(10 * 1024 * 1024, Fault::IdlePing { after_notices });
    let (directory, server, model) = server(&upstream, true);
    let mut client = connect(&server, "11111111-1111-4111-8111-111111111111");
    let mut first = small_request(&model, None, "window");
    first["input"][0]["content"] = json!("fixture history ".repeat(4_096));
    let response = turn(&mut client, &first);
    assert_eq!(
        response["response"]["output"][0]["content"][0]["text"],
        "OK"
    );
    let response = completed(response);
    let pong = upstream
        .idle_pong
        .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
        .expect("the fixture did not finish its idle Ping");
    let delta = small_request(&model, Some(&response), "window");
    let expected_notices: &[u64] = if after_notices { &[12, 25] } else { &[] };
    let mut notices = Vec::new();
    let mut saw_created = false;
    let second = turn_observing(&mut client, &delta, |event| match event["type"].as_str() {
        Some("codex.rate_limits") => {
            notices.push(
                event["rate_limits"]["primary"]["used_percent"]
                    .as_u64()
                    .unwrap(),
            );
        }
        Some("response.created") => {
            assert_eq!(notices, expected_notices);
            saw_created = true;
        }
        _ => {}
    });
    assert!(
        pong,
        "EMP failed to reply to idle Ping, after_notices={after_notices}: {second}"
    );
    assert!(saw_created);
    assert_eq!(notices, expected_notices);
    assert_eq!(second["response"]["output"][0]["content"][0]["text"], "OK");
    completed(second);
    client.close();
    server.shutdown().unwrap();
    let stats = upstream.traffic.lock().unwrap();
    assert_eq!(stats.ws_connections, 1);
    assert_eq!(stats.http_requests, 0);
    let mut hash = Sha256::new();
    append_input(&mut hash, &first);
    assert_eq!(
        stats.generated_hashes[0],
        format!("{:x}", hash.clone().finalize())
    );
    append_input(&mut hash, &delta);
    assert_eq!(stats.generated_hashes[1], format!("{:x}", hash.finalize()));
    let journal = crate::tests::internal_events_contract::final_journal(directory.path());
    let receipts = receipts(&journal);
    assert_eq!(receipts.len(), 2);
    let handshake = &receipts[0]["upstream_handshake"];
    assert_eq!(receipts[0]["handshake_status"], 101);
    assert!(handshake["tcp_ms"].is_u64(), "{handshake}");
    assert!(handshake["upgrade_ms"].is_u64(), "{handshake}");
    assert!(handshake["proxy_connect_ms"].is_null());
    assert!(handshake["failed_stage"].is_null());
    assert_eq!(receipts[1]["connection_reused"], true);
    assert!(receipts[1].get("upstream_handshake").is_none());
    assert_eq!(receipts[1]["has_prior"], true);
    let initial_bytes = receipts[0]["upstream_encoded_bytes_sent"].as_u64().unwrap();
    let delta_bytes = receipts[1]["upstream_encoded_bytes_sent"].as_u64().unwrap();
    assert!(
        delta_bytes * 10 < initial_bytes,
        "first={initial_bytes}, delta={delta_bytes}"
    );
    eprintln!(
        "Idle Ping: after_notices={after_notices}, notices={notices:?}, encoded bytes first={initial_bytes}, delta={delta_bytes}"
    );
}

#[test]
fn closing_codex_releases_a_blocked_upload_without_waiting_for_the_peer() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (_directory, server, model) = server_at(listener.local_addr().unwrap(), true);
    let mut client = connect(&server, "cancel-upload");
    let mut full = small_request(&model, None, "window");
    full["input"][0]["content"] = json!("x".repeat(12 * 1024 * 1024));
    let deadline = Deadline::after(large_context_turn());
    client.send_json_before(&full, &deadline).unwrap();
    let mut peer = super::super::interrupt::complete_upgrade(accept_before(&listener, &deadline));
    deadline.io(&mut peer).read_exact(&mut [0u8; 1]).unwrap();
    let admission = &server.state.lifecycle.admission;
    assert_eq!(admission.active_websockets(), 1);
    client.close();
    assert!(
        admission.wait_for_websocket_release(0, test_timeout(Duration::from_secs(5)).duration())
    );
    drop(peer);
    server.shutdown().unwrap();
}

#[test]
fn native_prewarm_close_during_the_next_upload_leaves_recovery_to_codex() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (directory, server, model) = server_at(listener.local_addr().unwrap(), true);
    let mut client = connect(&server, "close-during-prewarm-continuation-upload");
    let mut request = small_request(&model, None, "window");
    let mut prewarm = request.clone();
    prewarm["generate"] = false.into();
    let deadline = Deadline::after(large_context_turn());
    client.send_json_before(&prewarm, &deadline).unwrap();
    let old = super::super::interrupt::complete_upgrade(accept_before(&listener, &deadline));
    let mut old_io = deadline.io(&old);
    {
        let mut websocket = WebSocketConnection::new(&mut old_io);
        let received = upstream_websocket_request(&mut websocket, &deadline);
        assert_eq!(received["generate"], false);
        websocket.send_json(&json!({"type":"response.completed","response":{"id":"warmup","status":"completed","output":[]}})).unwrap();
    }
    assert_eq!(
        completed(next_test_terminal(&mut client, &deadline)),
        "warmup"
    );
    request["previous_response_id"] = "warmup".into();
    request["input"][0]["content"] = json!("x".repeat(12 * 1024 * 1024));
    client.send_json_before(&request, &deadline).unwrap();
    let mut first_frame = [0; 14];
    old_io.read_exact(&mut first_frame).unwrap();
    assert_eq!(first_frame[..2], [0x01, 0xff]);
    let mut prefix = [0; 4096];
    old_io.read_exact(&mut prefix).unwrap();
    {
        let mut websocket = WebSocketConnection::new(&mut old_io);
        websocket
            .send_json(&json!({"type":"codex.rate_limits","rate_limits":null}))
            .unwrap();
        websocket.close(1000, "synthetic private close reason");
    }
    let recovery = Deadline::after(test_timeout(Duration::from_secs(3)));
    let terminal = next_test_terminal(&mut client, &recovery);
    assert_eq!(terminal["error"]["code"], "previous_response_not_found");
    assert!(
        !server
            .state
            .backend
            .native_websocket_connections
            .take_http_fallback_notice()
    );
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );

    request
        .as_object_mut()
        .unwrap()
        .remove("previous_response_id");
    client.send_json_before(&request, &deadline).unwrap();
    let new = super::super::interrupt::complete_upgrade(accept_before(&listener, &deadline));
    let mut new_io = deadline.io(&new);
    let mut socket = WebSocketConnection::new(&mut new_io);
    socket
        .set_max_message_bytes(emp_transport::MAX_RESPONSES_WEBSOCKET_BYTES)
        .unwrap();
    let received = upstream_websocket_request(&mut socket, &deadline);
    assert!(received.get("previous_response_id").is_none());
    assert_eq!(received["input"], request["input"]);
    socket.send_json(&json!({"type":"response.completed","response":{"id":"recovered","status":"completed","output":[
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}
    ]}})).unwrap();
    let output = next_test_terminal(&mut client, &deadline);
    assert_eq!(output["response"]["output"][0]["content"][0]["text"], "OK");
    client.close();
    drop(new);
    drop(old);
    server.shutdown().unwrap();
    let journal = crate::tests::internal_events_contract::final_journal(directory.path());
    let receipts = receipts(&journal);
    let interrupted = receipts
        .iter()
        .find(|event| event["peer_close_code"] == 1000)
        .unwrap();
    assert_eq!(interrupted["upstream_response_event_seen"], false);
    assert_eq!(interrupted["upstream_control_events"], 1);
    assert_eq!(interrupted["upstream_close_phase"], "during_upload");
    assert_eq!(
        interrupted["upstream_controls_during_upload"]["rate_limits"],
        1
    );
    assert_eq!(interrupted["peer_close_has_reason"], true);
    assert!(
        !json!(journal)
            .to_string()
            .contains("synthetic private close reason")
    );
    assert!(interrupted["upstream_decoded_bytes_sent"].is_null());
}

fn next_test_terminal(client: &mut ClientWebSocket, deadline: &Deadline) -> Value {
    loop {
        assert!(!deadline.is_expired(), "waiting for terminal event");
        match client
            .poll_receive_text_with_timeout(deadline.remaining())
            .unwrap()
        {
            WebSocketPoll::Text(text) => {
                let event: Value = serde_json::from_str(&text).unwrap();
                if crate::services::events::terminal_stream_event(&event) {
                    return event;
                }
            }
            WebSocketPoll::Pending => {}
            event => panic!("unexpected websocket frame: {event:?}"),
        }
    }
}

#[test]
fn failed_upload_does_not_force_another_session_or_retry_to_http() {
    for imported in [false, true] {
        let upstream = Upstream::with_fault(10 * 1024 * 1024, Fault::DisconnectFullOnce);
        let (directory, server, model) = server(&upstream, imported);
        let notices = &server.state.backend.native_websocket_connections;
        let thread = "11111111-1111-4111-8111-111111111111";
        let mut full = small_request(&model, None, "window");
        full["input"] = json!([{"role":"user","content":"x".repeat(600*1024)}]);
        let mut client = connect(&server, thread);
        let first = turn(&mut client, &full);
        assert_eq!(first["response"]["error"]["status"], 502, "{first}");
        assert!(!notices.take_http_fallback_notice());
        client.close();
        let mut other = connect(&server, "22222222-2222-4222-8222-222222222222");
        assert!(!completed(turn(&mut other, &small_request(&model, None, "window"))).is_empty());
        other.close();
        let mut client = connect(&server, thread);
        let id = completed(turn(&mut client, &full));
        assert!(!id.is_empty());
        completed(turn(
            &mut client,
            &small_request(&model, Some(&id), "window"),
        ));
        assert!(!notices.take_http_fallback_notice());
        client.close();
        server.shutdown().unwrap();
        let stats = upstream.traffic.lock().unwrap();
        assert_eq!((stats.ws_connections, stats.http_requests), (3, 0));
        assert_eq!(stats.generated_hashes.len(), 3);
        let mut hash = Sha256::new();
        append_input(&mut hash, &full);
        assert_eq!(stats.generated_hashes[1], format!("{:x}", hash.finalize()));
        let journal = crate::tests::internal_events_contract::final_journal(directory.path());
        let receipts = receipts(&journal);
        assert!(receipts.iter().any(|r| r["peer_close_code"] == 1011));
        let delta = receipts.last().unwrap();
        assert_eq!(delta["connection_reused"], true);
        assert!(delta["upload_ms"].is_number());
        assert!(delta["upstream_encoded_bytes_sent"].as_u64().unwrap() < 4096);
        assert_private(&journal);
    }
}

#[test]
fn idle_close_reaches_the_client_before_it_can_reuse_a_dead_prewarm() {
    let upstream = Upstream::with_fault(1024 * 1024, Fault::IdleClose);
    let (directory, server, model) = server(&upstream, false);
    let mut client = connect(&server, "idle-close");
    let mut warm = small_request(&model, None, "window");
    warm["generate"] = json!(false);
    completed(turn(&mut client, &warm));
    let frame = client
        .poll_receive_text_with_timeout(test_timeout(Duration::from_secs(5)).duration())
        .unwrap();
    assert_eq!(frame, WebSocketPoll::Closed { code: Some(1012) });
    client.close();
    server.shutdown().unwrap();
    let journal = crate::tests::internal_events_contract::final_journal(directory.path());
    let close = journal
        .iter()
        .find(|row| row["event"] == "websocket_upstream_idle_close")
        .unwrap();
    assert_eq!(close["fields"]["upstream_close_phase"], "before_upload");
    assert_eq!(close["fields"]["prior_was_prewarm"], true);
    assert_eq!(close["fields"]["peer_close_code"], 1012);
    assert_eq!(close["fields"]["peer_close_has_reason"], true);
    assert!(!json!(journal).to_string().contains("fixture restarting"));
}

#[test]
fn prewarm_disconnect_after_a_rate_limit_event_requests_full_history() {
    let upstream = Upstream::with_fault(1024 * 1024, Fault::DisconnectIncrementalAfterControl);
    let (directory, server, model) = server(&upstream, false);
    let mut client = connect(&server, "prewarm-control-fixture");
    let mut warm = small_request(&model, None, "window");
    warm["generate"] = json!(false);
    let prior = completed(turn(&mut client, &warm));
    let result = turn(&mut client, &small_request(&model, Some(&prior), "window"));
    assert_eq!(result["error"]["code"], "previous_response_not_found");
    assert_eq!(result["error"]["failure_reason"], "upstream_disconnected");
    assert!(
        !server
            .state
            .backend
            .native_websocket_connections
            .take_http_fallback_notice()
    );
    {
        let traffic = upstream.traffic.lock().unwrap();
        assert_eq!(
            (
                traffic.ws_connections,
                traffic.http_requests,
                traffic.warmups
            ),
            (1, 0, 1)
        );
        assert!(traffic.generated_hashes.is_empty());
    }
    completed(turn(&mut client, &small_request(&model, None, "window")));
    client.close();
    server.shutdown().unwrap();
    let traffic = upstream.traffic.lock().unwrap();
    assert_eq!(
        (
            traffic.ws_connections,
            traffic.http_requests,
            traffic.generated_hashes.len()
        ),
        (2, 0, 1)
    );
    let journal = crate::tests::internal_events_contract::final_journal(directory.path());
    let receipts = receipts(&journal);
    let failed = receipts
        .iter()
        .find(|receipt| receipt["peer_close_code"] == 1000)
        .unwrap();
    assert_eq!(failed["prior_was_prewarm"], true);
    assert_eq!(failed["upstream_control_events"], 2);
    assert_eq!(failed["upstream_control_types"]["rate_limits"], 1);
    assert_eq!(failed["upstream_control_types"]["keepalive"], 1);
    assert_eq!(failed["upstream_close_phase"], "awaiting_response_event");
    assert_eq!(failed["peer_close_has_reason"], false);
    assert_eq!(failed["upstream_response_event_seen"], false);
    assert_private(&journal);
}

#[test]
fn prewarm_close_after_a_model_event_reports_the_phase_without_the_close_text() {
    let upstream = Upstream::with_fault(1024 * 1024, Fault::DisconnectIncrementalAfterResponse);
    let (directory, server, model) = server(&upstream, false);
    let mut client = connect(&server, "model-event-close");
    let mut warm = small_request(&model, None, "window");
    warm["generate"] = json!(false);
    let prior = completed(turn(&mut client, &warm));
    let result = turn(&mut client, &small_request(&model, Some(&prior), "window"));
    assert_eq!(result["type"], "response.failed");
    assert_eq!(
        result["response"]["error"]["failure_reason"],
        "stream_incomplete"
    );
    client.close();
    server.shutdown().unwrap();
    let journal = crate::tests::internal_events_contract::final_journal(directory.path());
    let receipts = receipts(&journal);
    let close = receipts
        .iter()
        .find(|receipt| receipt["peer_close_code"] == 1012)
        .unwrap();
    assert_eq!(close["upstream_close_phase"], "after_response_event");
    assert_eq!(close["upstream_response_event_seen"], true);
    assert_eq!(close["peer_close_has_reason"], true);
    assert!(
        !json!(journal)
            .to_string()
            .contains("synthetic private close reason")
    );
}

#[test]
fn native_small_and_large_write_disconnects_wait_for_client_websocket_retry() {
    for large in [false, true] {
        let upstream = Upstream::with_fault(20 * 1024 * 1024, Fault::ResetConnection);
        let (directory, server, model) = server(&upstream, true);
        let mut input = initial_input();
        if !large {
            input.truncate(4);
        }
        let full = json!({"type":"response.create","model":model,"input":input});
        let mut client = connect(&server, "reset-upload-fixture");
        let failed = turn(&mut client, &full);
        assert_eq!(failed["type"], "response.failed", "{failed}");
        assert_eq!(upstream.traffic.lock().unwrap().http_requests, 0);
        client.close();
        client = connect(&server, "reset-upload-fixture");
        completed(turn(&mut client, &full));
        client.close();
        server.shutdown().unwrap();
        let stats = upstream.traffic.lock().unwrap();
        assert_eq!(stats.ws_connections, 2, "large={large}");
        assert_eq!(stats.http_requests, 0, "large={large}");
        let mut hash = Sha256::new();
        append_input(&mut hash, &full);
        assert_eq!(stats.generated_hashes, [format!("{:x}", hash.finalize())]);
        let journal = crate::tests::internal_events_contract::final_journal(directory.path());
        assert!(
            receipts(&journal)
                .iter()
                .any(|receipt| receipt["transport_error"].is_string())
        );
        assert_private(&journal);
    }
}

#[test]
fn native_size_rejection_reaches_codex_without_http_replay() {
    use emp_test_support::websocket::WebSocketPoll;
    let upstream = Upstream::with_fault(4096, Fault::None);
    let (_directory, server, model) = server(&upstream, false);
    let mut client = connect(&server, "size-fixture");
    let mut full = small_request(&model, None, "window");
    full["input"] = json!([{"role":"user","content":"x".repeat(600*1024)}]);
    let deadline = Deadline::after(large_context_turn());
    client.send_json_before(&full, &deadline).unwrap();
    loop {
        assert!(!deadline.is_expired());
        match client
            .poll_receive_text_with_timeout(deadline.remaining())
            .unwrap()
        {
            WebSocketPoll::Text(text) => assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap()["type"],
                "codex.response.metadata"
            ),
            WebSocketPoll::Closed { code } => {
                assert_eq!(code, Some(1009));
                break;
            }
            WebSocketPoll::Pending => continue,
            other => panic!("{other:?}"),
        }
    }
    let mut client = connect(&server, "size-fixture");
    let id = completed(turn(&mut client, &small_request(&model, None, "window")));
    assert!(!id.is_empty());
    completed(turn(
        &mut client,
        &small_request(&model, Some(&id), "window"),
    ));
    let stats = upstream.traffic.lock().unwrap();
    assert_eq!((stats.ws_connections, stats.http_requests), (2, 0));
    assert_eq!(stats.generated_hashes.len(), 2);
}

#[test]
fn native_connection_expiry_discards_the_old_socket_and_keeps_new_connections_native() {
    let upstream = Upstream::with_fault(10 * 1024 * 1024, Fault::ExpireIncremental);
    let (_directory, server, model) = server(&upstream, false);
    let mut client = connect(&server, "expired-connection-fixture");
    let original = completed(turn(&mut client, &small_request(&model, None, "window")));
    let expired = turn(
        &mut client,
        &small_request(&model, Some(&original), "window"),
    );
    assert_eq!(
        expired["error"]["code"],
        "websocket_connection_limit_reached"
    );
    let stale = turn(
        &mut client,
        &small_request(&model, Some(&original), "window"),
    );
    assert_eq!(stale["error"]["code"], "previous_response_not_found");
    let recovered = completed(turn(&mut client, &small_request(&model, None, "window")));
    completed(turn(
        &mut client,
        &small_request(&model, Some(&recovered), "window"),
    ));
    client.close();
    server.shutdown().unwrap();
    let stats = upstream.traffic.lock().unwrap();
    assert_eq!(stats.ws_connections, 2);
    assert_eq!(stats.http_requests, 0);
    assert_eq!(stats.generated_hashes.len(), 3);
}

#[test]
#[ignore = "requires an explicitly selected installed Codex and isolated loopback access"]
fn installed_codex_recovers_a_failed_native_upload_then_resumes_websocket() {
    check_installed_recovery(Fault::DisconnectFullOnce);
    check_installed_recovery(Fault::DisconnectFull);
}

fn check_installed_recovery(fault: Fault) {
    use super::super::installed_codex::Codex;
    assert!(std::env::var_os("EMP_TEST_CODEX_CLI").is_some());
    let upstream = Upstream::with_fault(10 * 1024 * 1024, fault);
    let (directory, server, model) = server(&upstream, true);
    let home = directory.path().canonicalize().unwrap().join("runtime");
    std::fs::create_dir(&home).unwrap();
    let config = json!({"providers":[{"id":"fixture","base_url":"http://127.0.0.1:1/v1",
        "protocol":"responses","api_key":"fixture-only"}],
        "models":[{"id":"fixture/model","provider":"fixture","upstream_id":"upstream","enabled":true}]});
    let mut catalog = emp_codex::merged_catalog::build_catalog(
        &config,
        &json!({"models":[]}),
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    catalog["models"][0]["slug"] = json!(model);
    catalog["models"][0]["context_window"] = json!(272000);
    let path = home.join("catalog.json");
    std::fs::write(&path, serde_json::to_vec(&catalog).unwrap()).unwrap();
    let settings = format!(
        "model = {}\nmodel_provider = \"fixture\"\nmodel_catalog_json = {}\napproval_policy = \"never\"\nsandbox_mode = \"read-only\"\nweb_search = \"disabled\"\n[features]\nplugins = false\n[model_providers.fixture]\nname = \"Fixture\"\nbase_url = \"http://{}/v1\"\nwire_api = \"responses\"\nenv_key = \"EMP_TEST_KEY\"\nrequires_openai_auth = false\nsupports_websockets = true\nhttp_headers = {{ \"X-EMP-Session\" = {} }}\n",
        serde_json::to_string(&model).unwrap(),
        serde_json::to_string(&path).unwrap(),
        server.local_addr(),
        serde_json::to_string(&server.session_token()).unwrap()
    );
    std::fs::write(home.join("config.toml"), settings).unwrap();
    let mut codex = Codex::start(&home);
    let info = codex.rpc(
        1,
        "initialize",
        json!({"clientInfo":{"name":"transport_recovery_fixture","version":"1"},
        "capabilities":{"experimentalApi":true}}),
    );
    eprintln!("transport recovery installed engine: {}", info["userAgent"]);
    codex.send(json!({"method":"initialized"}));
    let thread = codex.rpc(2, "thread/start", json!({"model":model,"cwd":home,"ephemeral":true,
        "approvalPolicy":"never","sandbox":"read-only","baseInstructions":"Reply only OK. Do not call tools."}));
    let id = &thread["thread"]["id"];
    let turns = [
        (3, format!("{}Reply only OK.", "fixture ".repeat(100_000))),
        (4, "Reply only OK.".into()),
        (5, "Reply only OK.".into()),
        (6, "Reply only OK.".into()),
    ];
    let count = if fault == Fault::DisconnectFull {
        1
    } else {
        turns.len()
    };
    for (number, text) in turns.into_iter().take(count) {
        codex.rpc(
            number,
            "turn/start",
            json!({"threadId":id,"input":[{"type":"text","text":text}]}),
        );
        let saw_reply = std::cell::Cell::new(false);
        let done = codex.wait(|event| {
            if event["method"] == "item/completed"
                && event["params"]["item"]["type"] == "agentMessage"
                && event["params"]["item"]["text"] == "OK"
            {
                saw_reply.set(true);
            }
            event["method"] == "turn/completed" && event["params"]["threadId"] == *id
        });
        assert_eq!(done["params"]["turn"]["status"], "completed", "{done}");
        assert!(
            saw_reply.get(),
            "the recovered reply must reach the real client"
        );
    }
    drop(codex);
    let notices = &server.state.backend.native_websocket_connections;
    let notice = notices.take_http_fallback_notice();
    assert!(!notices.take_http_fallback_notice());
    eprintln!("transport notice: {notice:?}");
    server.shutdown().unwrap();
    let stats = upstream.traffic.lock().unwrap();
    if fault == Fault::DisconnectFull {
        eprintln!("persistent disconnect: {stats:?}");
        assert!(stats.ws_connections > 1);
        assert_eq!(stats.http_requests, 1);
        assert_eq!(stats.generated_hashes.len(), 1);
        assert!(notice);
        return;
    }
    assert_eq!(
        stats.ws_connections, 2,
        "one failed and one recovered native connection"
    );
    assert_eq!(
        stats.http_requests, 0,
        "a transient disconnect must not disable WebSocket"
    );
    assert!(!notice);
    assert_eq!(
        stats.generated_hashes.len(),
        4,
        "one successful inference per turn"
    );
    let journal = crate::tests::internal_events_contract::final_journal(directory.path());
    let receipts = receipts(&journal);
    eprintln!(
        "encoded upload bytes: {:?}",
        receipts
            .iter()
            .map(|r| (&r["upstream_encoded_bytes_sent"], &r["has_prior"]))
            .collect::<Vec<_>>()
    );
    let restored = receipts
        .iter()
        .find(|r| {
            r["upstream_encoded_bytes_sent"]
                .as_u64()
                .is_some_and(|bytes| bytes > 512 * 1024)
                && r["peer_close_code"].is_null()
        })
        .unwrap();
    let incremental = receipts[receipts.len() - 1];
    assert_eq!(incremental["connection_reused"], true);
    assert!(
        incremental["upstream_decoded_bytes_sent"].as_u64().unwrap() * 2
            < restored["upstream_decoded_bytes_sent"].as_u64().unwrap(),
        "restored WebSocket turns must upload deltas instead of complete history"
    );
    assert_private(&journal);
}
