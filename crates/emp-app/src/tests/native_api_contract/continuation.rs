//! Observable continuation, isolation, cancellation and upload contracts.
use super::*;
use emp_test_support::{Deadline, test_timeout};
use sha2::{Digest, Sha256};
mod collaboration;
mod fixture;
mod inline_ids;
mod transport;
use fixture::*;

#[test]
fn large_websocket_upload_expires_while_the_peer_keeps_reading() {
    use emp_test_support::websocket::ClientWebSocket;
    use std::io::ErrorKind;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let stop = AtomicBool::new(false);
    let payload = json!({"input": "x".repeat(14 * 1024 * 1024)}).to_string();
    let io_budget = test_timeout(Duration::from_secs(5));
    let accept_deadline = Deadline::after(io_budget);
    thread::scope(|scope| {
        let stop = &stop;
        let peer = Observation::with_worker(|probe| {
            scope.spawn(move || {
                let stream =
                    super::interrupt::complete_upgrade(accept_before(&listener, &accept_deadline));
                let Some(request) = probe.next_request() else {
                    return;
                };
                let mut input = request.deadline().io(stream);
                let mut second_read = Some(request);
                let mut reads = 0;
                while !stop.load(Ordering::Acquire) {
                    match input.read(&mut [0; 8192]) {
                        Ok(0) => break,
                        Ok(_) => {
                            reads += 1;
                            if reads == 2 {
                                second_read.take().unwrap().complete(());
                            }
                        }
                        Err(error) if error.kind() == ErrorKind::TimedOut => break,
                        Err(error) => panic!("read upload: {error}"),
                    }
                    #[expect(clippy::disallowed_methods, reason = "模拟对端持续慢读")]
                    thread::sleep(test_timeout(Duration::from_millis(10)).duration());
                }
            })
        });
        let mut client = ClientWebSocket::connect(
            &format!("ws://{address}/v1/responses"),
            &Default::default(),
            io_budget.duration(),
        )
        .unwrap();
        let start = Instant::now();
        let deadline = Deadline::starting_at(start, test_timeout(Duration::from_secs(1)));
        let finish_by = Deadline::starting_at(start, test_timeout(Duration::from_secs(3)));
        let second_read = peer.begin(
            Deadline::starting_at(start, io_budget),
            "slow peer reading WebSocket upload twice",
        );
        let result = client.send_text_before(&payload, &deadline);
        stop.store(true, Ordering::Release);
        finish_by
            .accept((), "WebSocket send returned near its deadline")
            .unwrap();
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
        assert!(deadline.is_expired());
        assert_eq!(
            client.poll_receive_text().unwrap(),
            emp_test_support::websocket::WebSocketPoll::Closed { code: None }
        );
        second_read.wait().unwrap();
    });
}

#[test]
#[ignore = "memory smoke: requires at least 1536 MiB available"]
fn native_websocket_accepts_a_full_128_mib_message_without_http_replay() {
    let maximum = emp_transport::MAX_RESPONSES_WEBSOCKET_BYTES;
    let upstream = Upstream::start(maximum);
    let (_directory, server, model) = server(&upstream, true);
    let mut client = connect(&server, "expanded-websocket-fixture");
    client.set_max_message_bytes(maximum).unwrap();
    let body = json!({"type":"response.create","model":model,"input":[
        {"role":"user","content":"x".repeat(65 * 1024 * 1024)}
    ]});
    let mut wire = body.to_string().into_bytes();
    drop(body);
    wire.resize(maximum, b' ');
    client
        .send_text(std::str::from_utf8(&wire).unwrap())
        .unwrap();
    drop(wire);
    let deadline = Deadline::after(test_timeout(Duration::from_secs(90)));
    let previous = loop {
        assert!(
            !deadline.is_expired(),
            "large WebSocket turn did not complete"
        );
        let remaining = deadline
            .remaining()
            .min(test_timeout(Duration::from_secs(30)).duration());
        let text = match client.poll_receive_text_with_timeout(remaining).unwrap() {
            emp_test_support::websocket::WebSocketPoll::Text(text) => text,
            emp_test_support::websocket::WebSocketPoll::Pending => continue,
            other => panic!("unexpected large WebSocket frame: {other:?}"),
        };
        let event: Value = serde_json::from_str(&text).unwrap();
        assert_ne!(event["type"], "error", "{event}");
        if event["type"] == "response.completed" {
            let id = event["response"]["id"].as_str().unwrap().to_owned();
            break deadline.accept(id, "large WebSocket turn").unwrap();
        }
    };
    completed(turn(
        &mut client,
        &json!({"type":"response.create","model":model,
        "previous_response_id":previous,"input":[{"role":"user","content":"incremental follow-up"}]}),
    ));
    client.close();
    let limits = Arc::clone(&server.state.backend.transport.request_limits);
    server.shutdown().unwrap();
    assert_eq!(limits.snapshot().unwrap().reserved_bytes, 0);
    let stats = upstream.traffic.lock().unwrap();
    assert_eq!(stats.ws_connections, 1);
    assert_eq!(stats.http_requests, 0);
    assert_eq!(stats.generated_hashes.len(), 2);
    assert!(stats.application_bytes > 65 * 1024 * 1024);
}

#[test]
fn native_app_page_context_keeps_large_history_prefill_and_exact_order() {
    for imported in [false, true] {
        let upstream = Upstream::start(10 * 1024 * 1024);
        let (_directory, server, model) = server(&upstream, imported);
        let mut input = initial_input();
        for (index, name) in [
            "codex_apps_open_page",
            "codex_apps_selected_page_part_1_of_1",
        ]
        .into_iter()
        .enumerate()
        {
            input.insert(
                index + 2,
                json!({"type":"function_call_output",
                "id":format!("fco_page_context_{index}"), "namespace":"agent",
                "name":name, "output":format!("public app context {index}")}),
            );
        }
        let body = json!({"type":"response.create","model":model,"input":input});
        let mut expected = Sha256::new();
        append_input(&mut expected, &body);
        let mut client = connect(&server, "app-page-context-fixture");
        completed(turn(&mut client, &body));
        client.close();
        server.shutdown().unwrap();
        let stats = upstream.traffic.lock().unwrap();
        assert_eq!(
            stats.generated_hashes,
            [format!("{:x}", expected.finalize())]
        );
        assert!(
            stats.warmups > 0,
            "large history must use generation-free batches"
        );
        assert_eq!(stats.rejected_large, 0);
        assert_eq!(stats.http_requests, 0);
        assert_eq!(stats.ws_connections, 1);
    }
}

#[test]
fn native_large_context_keeps_twenty_incremental_turns_for_imported_and_default_accounts() {
    for imported in [true, false] {
        let upstream = Upstream::start(10 * 1024 * 1024);
        let (directory, server, model) = server(&upstream, imported);
        let mut client = connect(&server, "large-context-fixture");
        let mut input = initial_input();
        let initial_bytes = serde_json::to_vec(&input).unwrap().len();
        let mut hash = Sha256::new();
        append_input(&mut hash, &json!({"input":input}));
        let mut expected = vec![format!("{:x}", hash.clone().finalize())];
        let first = turn(
            &mut client,
            &json!({"type":"response.create","model":model,"input":input}),
        );
        assert_eq!(
            first["type"], "response.completed",
            "imported={imported}: {first}"
        );
        let mut prior = first["response"]["id"].as_str().unwrap().to_owned();
        let mut recoveries = 0;
        for step in 0..20 {
            let delta = json!({"role":"user","content":format!("small addition {step}")});
            input.push(delta.clone());
            append_input(&mut hash, &json!({"input":[delta]}));
            expected.push(format!("{:x}", hash.clone().finalize()));
            let mut result = turn(
                &mut client,
                &json!({"type":"response.create","model":model,"previous_response_id":prior,"input":[delta]}),
            );
            if result["error"]["code"] == "previous_response_not_found" {
                // Emulate Codex's observable full-history recovery, including reconnect.
                recoveries += 1;
                client.close();
                client = connect(&server, "large-context-fixture");
                result = turn(
                    &mut client,
                    &json!({"type":"response.create","model":model,"input":input}),
                );
            }
            assert_eq!(result["type"], "response.completed");
            prior = result["response"]["id"].as_str().unwrap().to_owned();
        }
        client.close();
        server.shutdown().unwrap();
        let stats = upstream.traffic.lock().unwrap();
        assert_eq!(
            stats.generated_hashes, expected,
            "every text, image and tool item must survive in order"
        );
        eprintln!(
            "continuation imported={imported} initial_bytes={initial_bytes} upstream_application_bytes={} recoveries={recoveries} ws_connections={} http_requests={} warmups={}",
            stats.application_bytes, stats.ws_connections, stats.http_requests, stats.warmups
        );
        assert_eq!(
            recoveries, 0,
            "valid continuations must not trigger full replay"
        );
        assert_eq!(stats.http_requests, 0);
        assert_eq!(stats.ws_connections, 1);
        assert!(
            stats.application_bytes < initial_bytes + 128 * 1024,
            "upload must scale with new input"
        );
        let journal = crate::tests::internal_events_contract::final_journal(directory.path());
        let receipts = receipts(&journal);
        let encoded: Vec<_> = receipts
            .iter()
            .map(|receipt| receipt["upstream_encoded_bytes_sent"].as_u64().unwrap())
            .collect();
        eprintln!(
            "healthy imported={imported} ws_encoded={encoded:?} socket_read_bytes={}",
            stats.socket_read_bytes
        );
        assert_eq!(
            receipts.len(),
            21,
            "exactly one byte receipt per downstream request"
        );
        assert_eq!(
            receipts
                .iter()
                .map(|r| r["upstream_decoded_bytes_sent"].as_u64().unwrap())
                .sum::<u64>(),
            stats.application_bytes as u64
        );
        assert_eq!(
            receipts
                .iter()
                .filter(|r| r["connection_reused"] == true)
                .count(),
            20
        );
        assert_eq!(
            receipts
                .iter()
                .map(|r| r["connections_opened"].as_u64().unwrap())
                .sum::<u64>(),
            1
        );
        for receipt in receipts {
            assert_eq!(receipt["byte_scope"], "websocket_text_payload");
            assert_eq!(receipt["permessage_deflate"], false);
            assert_eq!(
                receipt["upstream_decoded_bytes_sent"],
                receipt["upstream_encoded_bytes_sent"]
            );
            assert!(receipt["reason"].is_null());
        }
        assert_private(&journal);
    }
}

fn receipts(journal: &[Value]) -> Vec<&Value> {
    journal
        .iter()
        .filter(|event| event["event"] == "request_finished")
        .filter_map(|event| event["fields"].get("native_continuation"))
        .collect()
}

fn assert_private(journal: &[Value]) {
    let text = serde_json::to_string(journal).unwrap();
    for private in [
        "fixture-access",
        "fixture-owner",
        "fixture-call",
        "synthetic-0",
        "data:image",
        "resp_1_",
        "11111111-1111-4111-8111-111111111111",
    ] {
        assert!(
            !text.contains(private),
            "private fixture data appeared in diagnostics"
        );
    }
}

fn small_request(model: &str, prior: Option<&str>, window: &str) -> Value {
    json!({"type":"response.create","model":model,"previous_response_id":prior,
        "input":[{"role":"user","content":"small synthetic input"}],
        "client_metadata":{"x-codex-turn-metadata":serde_json::to_string(&json!({"turn_id":"33333333-3333-4333-8333-333333333333","window_id":window})).unwrap()}})
}

fn completed(event: Value) -> String {
    assert_eq!(event["type"], "response.completed", "{event}");
    event["response"]["id"].as_str().unwrap().into()
}

fn configure_cpa(server: &ServerHandle, upstream: &Upstream) {
    let mut config = server
        .state
        .backend
        .configuration
        .test_config()
        .lock()
        .unwrap();
    config["providers"] = json!([{"id":"pool","name":"pool","cpa":"codex","auth_mode":"api_key",
            "api_key":"synthetic-cpa-key","base_url":format!("http://{}/v1",upstream.address),
            "protocol":"responses","enabled":true}]);
    config["models"] = json!([
        {"id":"pool/first","provider":"pool","upstream_id":"first","enabled":true},
        {"id":"pool/second","provider":"pool","upstream_id":"second","enabled":true}
    ]);
}

#[test]
fn websocket_chat_rejection_preserves_parameter_without_echoing_private_context() {
    let upstream = OneShotUpstream::start_sse(vec![format!("data: {}\n\n", json!({
        "error":{"type":"invalid_request_error","code":"unsupported_value","param":"tool_choice",
            "message":"Use auto instead. Bearer synthetic-secret"},
        "input":"private-prompt"
    })).into_bytes()]);
    let (_directory, server) = configured_server(&upstream.base_url());
    let mut client = connect(&server, "11111111-1111-4111-8111-111111111111");
    let event = turn(
        &mut client,
        &small_request("demo/model", None, "window-one"),
    );
    assert_eq!(event["status"], 400, "{event}");
    assert_eq!(event["error"]["origin"], "upstream");
    assert_eq!(event["error"]["upstream_type"], "invalid_request_error");
    assert_eq!(event["error"]["upstream_code"], "unsupported_value");
    assert_eq!(event["error"]["param"], "tool_choice");
    assert!(
        event["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Use auto instead")
    );
    assert!(!event.to_string().contains("private-prompt"));
    assert!(!event.to_string().contains("synthetic-secret"));
}

#[test]
fn cpa_http_fallback_accepts_full_history_but_never_an_orphan_delta() {
    let upstream = Upstream::with_fault(1024 * 1024, Fault::HttpOnlyCpa);
    let (_directory, server, _) = server(&upstream, false);
    configure_cpa(&server, &upstream);
    let mut client = connect(&server, "11111111-1111-4111-8111-111111111111");
    let full = small_request("pool/first", None, "window-one");
    assert!(completed(turn(&mut client, &full)).is_empty());
    let delta = small_request("pool/first", Some("foreign-id"), "window-one");
    assert_eq!(
        turn(&mut client, &delta)["error"]["code"],
        "previous_response_not_found"
    );
    assert!(completed(turn(&mut client, &full)).is_empty());
    assert_eq!(upstream.traffic.lock().unwrap().http_requests, 2);
}

#[test]
fn cpa_rejecting_previous_id_keeps_websocket_without_advertising_continuation() {
    let upstream = Upstream::with_fault(1024 * 1024, Fault::StatelessCpa);
    let (_directory, server, _) = server(&upstream, false);
    configure_cpa(&server, &upstream);
    let session = "11111111-1111-4111-8111-111111111111";
    let mut client = connect(&server, session);
    let mut full = small_request("pool/first", None, "window-one");
    let prior = completed(turn(&mut client, &full));
    assert!(!prior.is_empty());
    let delta = small_request("pool/first", Some(&prior), "window-one");
    assert_eq!(
        turn(&mut client, &delta)["error"]["code"],
        "previous_response_not_found"
    );
    client.close();
    let mut client = connect(&server, session);
    for text in ["second", "third"] {
        full["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":text}));
        let response = turn(&mut client, &full);
        assert_eq!(
            response["response"]["output"][0]["content"][0]["text"],
            "OK"
        );
        assert!(completed(response).is_empty());
    }
    let traffic = upstream.traffic.lock().unwrap();
    assert_eq!((traffic.ws_connections, traffic.http_requests), (2, 0));
    assert_eq!(traffic.generated_hashes.len(), 3);
}

#[test]
fn cpa_disconnect_then_busy_does_not_reupload_or_block_other_turns() {
    let upstream = Upstream::with_fault(2 * 1024 * 1024, Fault::BusyCpa);
    let (_directory, server, _) = server(&upstream, false);
    configure_cpa(&server, &upstream);
    let thread = "11111111-1111-4111-8111-111111111111";
    let mut request = small_request("pool/first", None, "window-one");
    request["input"][0]["content"] = json!("a".repeat(1024 * 1024));
    let first = turn(&mut connect(&server, thread), &request);
    assert_eq!(
        first["response"]["error"]["failure_reason"], "stream_incomplete",
        "{first}"
    );
    let busy = turn(&mut connect(&server, thread), &request);
    assert_eq!(
        busy["error"]["failure_reason"], "upstream_capacity",
        "{busy}"
    );
    assert_eq!(busy["error"]["retry_after_seconds"], 335);
    let before = upstream.traffic.lock().unwrap().socket_read_bytes;
    for _ in 0..3 {
        let retry = turn(&mut connect(&server, thread), &request);
        assert_eq!(retry["status"], 503, "{retry}");
        assert!(retry["error"]["retry_after_seconds"].as_u64().unwrap() > 0);
    }
    {
        let traffic = upstream.traffic.lock().unwrap();
        assert_eq!((traffic.ws_connections, traffic.http_requests), (1, 1));
        assert_eq!(traffic.socket_read_bytes, before);
    }
    let second = small_request("pool/second", None, "window-one");
    let limited = turn(&mut connect(&server, thread), &second);
    assert_eq!(limited["status"], 429, "{limited}");
    assert_eq!(limited["error"]["retry_after_seconds"], 60);
    let retry = turn(&mut connect(&server, thread), &second);
    assert_eq!(retry["status"], 429);
    assert!(retry["error"]["retry_after_seconds"].as_u64().unwrap() > 0);
    assert_eq!(upstream.traffic.lock().unwrap().ws_connections, 2);
    let other = "22222222-2222-4222-8222-222222222222";
    completed(turn(&mut connect(&server, other), &request));
    request["client_metadata"]["x-codex-turn-metadata"] = json!(
        json!({
            "turn_id": "44444444-4444-4444-8444-444444444444",
            "window_id":"window-one"
        })
        .to_string()
    );
    completed(turn(&mut connect(&server, thread), &request));
    assert_eq!(upstream.traffic.lock().unwrap().ws_connections, 4);
}

#[test]
fn cpa_websocket_continues_across_models_and_tools_only_with_the_same_provider_and_key() {
    let upstream = Upstream::with_fault(1024 * 1024, Fault::StatefulCpa);
    let (_directory, server, _) = server(&upstream, false);
    configure_cpa(&server, &upstream);
    let config = server.state.backend.configuration.test_config();
    let mut client = connect(&server, "11111111-1111-4111-8111-111111111111");
    let tag = "random-label-".repeat(8192);
    let mut first = small_request("pool/first", None, "window-one");
    let mut warmup = first.clone();
    warmup["generate"] = json!(false);
    assert!(completed(turn(&mut client, &warmup)).is_empty());
    assert_eq!(upstream.traffic.lock().unwrap().ws_connections, 0);
    first["input"][0]["content"] = json!(tag);
    let response = turn(&mut client, &first);
    assert_eq!(
        response["response"]["output"][0]["call_id"], "call_fixture",
        "{response}"
    );
    let id = completed(response);
    assert!(!id.is_empty());
    let mut second = small_request("pool/second", Some(&id), "window-one");
    second["input"] =
        json!([{"type":"function_call_output","call_id":"call_fixture","output":"result"}]);
    config.lock().unwrap()["providers"][0]["api_key"] = json!("changed");
    assert_eq!(
        turn(&mut client, &second)["error"]["failure_reason"],
        "identity_mismatch"
    );
    config.lock().unwrap()["providers"][0]["api_key"] = json!("synthetic-cpa-key");
    let id = completed(turn(&mut client, &second));
    let answer = turn(
        &mut client,
        &small_request("pool/first", Some(&id), "window-one"),
    );
    assert!(answer["response"]["output"][0]["content"][0]["text"] == tag);
    let traffic = upstream.traffic.lock().unwrap();
    assert_eq!((traffic.ws_connections, traffic.http_requests), (1, 0));
    assert!(traffic.application_bytes < tag.len() + 4096);
}

#[test]
fn rejected_scope_route_identity_and_foreign_prior_preserve_isolated_valid_sessions() {
    let upstream = Upstream::start(10 * 1024 * 1024);
    let (directory, server, model) = server(&upstream, false);
    let mut a = connect(&server, "11111111-1111-4111-8111-111111111111");
    let mut b = connect(&server, "44444444-4444-4444-8444-444444444444");
    let prior_a = completed(turn(&mut a, &small_request(&model, None, "window-one")));
    let prior_b = completed(turn(&mut b, &small_request(&model, None, "window-one")));
    for (prior, window, reason) in [
        (&prior_b, "window-one", "prior_response_mismatch"),
        (&prior_a, "window-two", "scope_mismatch"),
    ] {
        let error = turn(&mut a, &small_request(&model, Some(prior), window));
        assert_eq!(error["error"]["code"], "previous_response_not_found");
        assert_eq!(error["error"]["failure_reason"], reason);
    }
    let auth = directory.path().join("codex/auth.json");
    let original_auth = std::fs::read(&auth).unwrap();
    std::fs::write(
        &auth,
        br#"{"tokens":{"access_token":"another-fixture","account_id":"different-owner"}}"#,
    )
    .unwrap();
    let error = turn(&mut a, &small_request(&model, Some(&prior_a), "window-one"));
    assert_eq!(error["error"]["failure_reason"], "identity_mismatch");
    std::fs::write(&auth, original_auth).unwrap();
    let original_base = {
        let mut config = server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap();
        let original = config["codex_base_url"].clone();
        config["codex_base_url"] = json!(format!("http://{}/other", upstream.address));
        original
    };
    let error = turn(&mut a, &small_request(&model, Some(&prior_a), "window-one"));
    assert_eq!(error["error"]["failure_reason"], "route_mismatch");
    server
        .state
        .backend
        .configuration
        .test_config()
        .lock()
        .unwrap()["codex_base_url"] = original_base;
    completed(turn(
        &mut a,
        &small_request(&model, Some(&prior_a), "window-one"),
    ));
    completed(turn(
        &mut b,
        &small_request(&model, Some(&prior_b), "window-one"),
    ));
    // Explicit null establishes a fresh full-history base across a real scope change.
    let reset = completed(turn(&mut a, &small_request(&model, None, "window-two")));
    completed(turn(
        &mut a,
        &small_request(&model, Some(&reset), "window-two"),
    ));
    a.close();
    b.close();
    server.shutdown().unwrap();
    let stats = upstream.traffic.lock().unwrap();
    assert_eq!(stats.ws_connections, 2);
    assert_eq!(stats.http_requests, 0);
    assert_eq!(
        stats.generated_hashes.len(),
        6,
        "rejected requests must never reach an upstream"
    );
    let journal = crate::tests::internal_events_contract::final_journal(directory.path());
    let failures: Vec<_> = receipts(&journal)
        .into_iter()
        .filter(|r| r["reason"].is_string())
        .collect();
    assert_eq!(failures.len(), 4);
    for failure in failures {
        assert!(failure["upstream_decoded_bytes_sent"].is_null());
        assert_ne!(failure["connection_reused"], true);
    }
    assert_private(&journal);
}

#[test]
fn one_real_state_loss_recovers_once_then_continues_incrementally() {
    for fault in [Fault::RejectIncremental, Fault::DisconnectIncremental] {
        let upstream = Upstream::with_fault(10 * 1024 * 1024, fault);
        let (directory, server, model) = server(&upstream, true);
        let thread = "11111111-1111-4111-8111-111111111111";
        let mut client = connect(&server, thread);
        let mut input = initial_input();
        input.truncate(8);
        let mut prior = String::new();
        let mut expected_hashes = Vec::new();
        let mut full_requests = 0;
        let mut rejections = 0;
        let mut first_request = small_request(&model, None, "window");
        first_request["input"] = json!(input);
        let first = turn(&mut client, &first_request);
        assert_eq!(first["response"]["output"][0]["content"][0]["text"], "OK");
        let first = completed(first);
        let mut hash = Sha256::new();
        append_input(&mut hash, &first_request);
        expected_hashes.push(format!("{:x}", hash.finalize()));
        let mut last_socket_bytes = upstream.traffic.lock().unwrap().socket_read_bytes;
        let mut socket_bytes_by_turn = vec![last_socket_bytes];
        let rejected = turn(&mut client, &small_request(&model, Some(&first), "window"));
        assert_eq!(rejected["error"]["code"], "previous_response_not_found");
        rejections += 1;
        client.close();
        client = connect(&server, thread);
        for _ in 0..5 {
            let mut request = small_request(
                &model,
                (!prior.is_empty()).then_some(prior.as_str()),
                "window",
            );
            input.push(request["input"][0].clone());
            let mut result = if prior.is_empty() {
                request["input"] = json!(input);
                full_requests += 1;
                turn(&mut client, &request)
            } else {
                turn(&mut client, &request)
            };
            if result["error"]["code"] == "previous_response_not_found" {
                rejections += 1;
                client.close();
                client = connect(&server, thread);
                request["previous_response_id"] = Value::Null;
                request["input"] = json!(input);
                full_requests += 1;
                result = turn(&mut client, &request);
            }
            assert_eq!(result["response"]["output"][0]["content"][0]["text"], "OK");
            prior = completed(result);
            let mut hash = Sha256::new();
            append_input(&mut hash, &json!({"input":input}));
            expected_hashes.push(format!("{:x}", hash.finalize()));
            let socket_bytes = upstream.traffic.lock().unwrap().socket_read_bytes;
            socket_bytes_by_turn.push(socket_bytes - last_socket_bytes);
            last_socket_bytes = socket_bytes;
        }
        client.close();
        let report = server.state.backend.diagnostics.snapshot();
        server.shutdown().unwrap();
        let stats = upstream.traffic.lock().unwrap();
        let journal = crate::tests::internal_events_contract::final_journal(directory.path());
        let receipts = receipts(&journal);
        let mut http_bytes = stats.http_encoded_bytes.iter();
        let encoded: Vec<_> = receipts
            .iter()
            .map(|receipt| {
                if receipt["http_fallback"] == true {
                    *http_bytes.next().unwrap() as u64
                } else {
                    receipt["upstream_encoded_bytes_sent"].as_u64().unwrap_or(0)
                }
            })
            .collect();
        let encoded_total: u64 = encoded.iter().sum();
        eprintln!(
            "recovery disconnected={} requests={} rejections={rejections} full_resends={full_requests} encoded={encoded:?} encoded_total={encoded_total} socket_by_turn={socket_bytes_by_turn:?} socket_read_bytes={} successful={}",
            fault == Fault::DisconnectIncremental,
            receipts.len(),
            stats.socket_read_bytes,
            stats.generated_hashes.len()
        );
        assert_eq!(stats.generated_hashes, expected_hashes);
        assert_eq!(rejections, 1);
        assert_eq!(full_requests, 1);
        assert_eq!(report["continuation_recovery"]["count"], 1);
        assert_eq!(report["continuation_recovery"]["measured_count"], 1);
        assert_eq!(stats.ws_connections, 2);
        assert_eq!(stats.http_requests, 0);
        let failures: Vec<_> = receipts
            .into_iter()
            .filter(|r| r["reason"].is_string())
            .collect();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[0]["reason"],
            if fault == Fault::DisconnectIncremental {
                "upstream_disconnected"
            } else {
                "upstream_recovery_required"
            }
        );
        assert_private(&journal);
    }
}

#[test]
fn prefill_rejection_unexpected_output_and_cancellation_never_replay_generation() {
    for fault in [
        Fault::RejectPrefill,
        Fault::GeneratePrefill,
        Fault::SilentPrefill,
    ] {
        let upstream = Upstream::with_fault(10 * 1024 * 1024, fault);
        let (directory, server, model) = server(&upstream, true);
        let mut client = connect(&server, "11111111-1111-4111-8111-111111111111");
        let request = json!({"type":"response.create","model":model,"input":initial_input()});
        if fault == Fault::SilentPrefill {
            let started = Instant::now();
            let deadline = Deadline::starting_at(started, large_context_turn());
            client.send_json_before(&request, &deadline).unwrap();
            while upstream.traffic.lock().unwrap().warmups == 0 {
                assert!(!deadline.is_expired());
                #[expect(
                    clippy::disallowed_methods,
                    reason = "续接替身通过共享状态报告进展，以固定间隔轮询"
                )]
                thread::sleep(Duration::from_millis(10));
            }
            deadline.accept((), "prefill upstream request").unwrap();
            if started.elapsed() > Duration::from_secs(10) {
                eprintln!(
                    "large-context fixture prefill arrived after {:?}",
                    started.elapsed()
                );
            }
            client.close();
            let deadline = Deadline::after(test_timeout(Duration::from_secs(3)));
            while upstream.traffic.lock().unwrap().cancelled_prefills == 0 {
                assert!(!deadline.is_expired(), "prefill upstream was not cancelled");
                #[expect(
                    clippy::disallowed_methods,
                    reason = "续接替身通过共享状态报告进展，以固定间隔轮询"
                )]
                thread::sleep(Duration::from_millis(10));
            }
            deadline
                .accept((), "prefill upstream cancellation")
                .unwrap();
        } else {
            let result = turn(&mut client, &request);
            if fault == Fault::RejectPrefill {
                assert_eq!(result["error"]["code"], "rate_limit_exceeded");
            } else {
                assert_eq!(result["type"], "response.failed");
                assert_ne!(
                    result["response"]["error"]["code"],
                    "previous_response_not_found"
                );
            }
            client.close();
        }
        server.shutdown().unwrap();
        let stats = upstream.traffic.lock().unwrap();
        assert_eq!(stats.ws_connections, 1);
        assert_eq!(stats.http_requests, 0);
        assert!(stats.generated_hashes.is_empty());
        let journal = crate::tests::internal_events_contract::final_journal(directory.path());
        if fault != Fault::SilentPrefill {
            assert_eq!(
                receipts(&journal)[0]["reason"],
                if fault == Fault::RejectPrefill {
                    "prefill_rejected"
                } else {
                    "prefill_invalid_response"
                }
            );
        }
        assert_private(&journal);
    }
}

#[cfg(unix)]
#[test]
fn prefill_disconnect_waits_for_the_client_to_retry() {
    use crate::server::raw_tcp::{RawClient, read_websocket_frame, websocket_frame, wire_timeout};
    use tokio::io::AsyncWriteExt;
    use tokio::time::timeout;

    {
        let upstream = Upstream::with_fault(10 * 1024 * 1024, Fault::SilentPrefill);
        let (_directory, server, model) = fixture::server(&upstream, true);
        let address = server.local_addr();
        let runtime = &server.state.backend.transport.runtime;
        let thread_id = "11111111-1111-4111-8111-111111111111";
        let request = json!({"type":"response.create","model":model,"input":initial_input()});
        let wire = format!(
            "GET /v1/responses HTTP/1.1\r\nHost: {}\r\nX-EMP-Session: {}\r\nthread-id: {thread_id}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            server.local_addr(),
            server.session_token(),
        );
        let frame = websocket_frame(
            0x81,
            Some([11, 12, 13, 14]),
            &serde_json::to_vec(&request).unwrap(),
        );
        let send_request = async |deadline: Deadline| {
            let mut client = RawClient::request(address, wire.as_bytes()).await;
            assert!(
                client
                    .head
                    .starts_with("HTTP/1.1 101 Switching Protocols\r\n")
            );
            timeout(deadline.remaining(), client.io.write_all(&frame))
                .await
                .expect("large-context request before deadline")
                .unwrap();
            client
        };
        let prefill = Deadline::after(large_context_turn());
        let mut client = runtime.block_on(send_request(prefill));
        crate::tests::wait_for(&prefill, || upstream.traffic.lock().unwrap().warmups == 1);
        runtime.block_on(client.io.shutdown()).unwrap();
        runtime.block_on(async {
            assert_eq!(
                client
                    .rest(&Deadline::after(wire_timeout()))
                    .await
                    .last_chunk::<2>(),
                Some(&[0x88, 0])
            );
        });
        crate::tests::wait_for(&Deadline::after(wire_timeout()), || {
            upstream.traffic.lock().unwrap().cancelled_prefills == 1
        });
        {
            let stats = upstream.traffic.lock().unwrap();
            assert_eq!(stats.ws_connections, 1);
            assert_eq!(stats.http_requests, 0);
            assert!(stats.generated_hashes.is_empty());
        }
        runtime.block_on(async {
            let deadline = Deadline::after(large_context_turn());
            let mut retry = send_request(deadline).await;
            loop {
                let (flags, payload) = read_websocket_frame(&mut retry.io, false, &deadline).await;
                assert_eq!(flags, 0x81);
                let event: Value = serde_json::from_slice(&payload).unwrap();
                match event["type"].as_str() {
                    Some("response.completed") => {
                        deadline.accept((), "retried prefill turn").unwrap();
                        break;
                    }
                    Some("response.failed" | "response.incomplete" | "error") => panic!("{event}"),
                    _ => {}
                }
            }
            retry.io.shutdown().await.unwrap();
            assert_eq!(
                retry.rest(&Deadline::after(wire_timeout())).await,
                b"\x88\x00"
            );
        });
        server.shutdown().unwrap();
        let stats = upstream.traffic.lock().unwrap();
        let mut expected = Sha256::new();
        append_input(&mut expected, &request);
        assert_eq!(stats.ws_connections, 2);
        assert_eq!(stats.http_requests, 0);
        assert_eq!(
            stats.generated_hashes,
            [format!("{:x}", expected.finalize())]
        );
    }
}
