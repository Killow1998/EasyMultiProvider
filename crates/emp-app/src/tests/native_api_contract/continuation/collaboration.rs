//! Changing collaboration policy must replace an inherited upstream tool catalog.
use super::*;

fn code_mode_input() -> Value {
    json!([
        {"type":"additional_tools", "role":"developer", "id":"at_fixture", "tools":[
            {"type":"namespace", "name":"functions", "tools":[
                {"type":"custom", "name":"exec"}
            ]},
            {"type":"namespace", "name":"collaboration", "tools":[
                {"type":"function", "name":"spawn_agent", "parameters":{
                    "type":"object", "properties":{"message":{"type":"string", "encrypted":true}}
                }}
            ]}
        ]},
        {"type":"message", "role":"user", "content":"synthetic task"}
    ])
}

#[test]
fn native_code_mode_preserves_lite_tool_declarations_after_prewarm() {
    for imported in [false, true] {
        let upstream = Upstream::with_fault(1024 * 1024, Fault::RejectRewrittenCodeMode);
        let (_directory, server, model) = server(&upstream, imported);
        let mut client = connect(&server, "native-code-mode-prewarm");
        let prewarm =
            json!({"type":"response.create", "model":model, "input":[], "generate":false});
        let id = completed(turn(&mut client, &prewarm));
        let input = code_mode_input();
        let request = json!({"type":"response.create", "model":model, "input":input, "previous_response_id":id});
        completed(turn(&mut client, &request));
        client.close();
        server.shutdown().unwrap();
        let stats = upstream.traffic.lock().unwrap();
        let mut hash = Sha256::new();
        append_input(&mut hash, &request);
        assert_eq!(stats.generated_hashes, [format!("{:x}", hash.finalize())]);
        assert_eq!(
            (stats.ws_connections, stats.warmups, stats.http_requests),
            (1, 1, 0)
        );
    }
}

#[test]
fn native_code_mode_preserves_lite_tool_declarations_over_http() {
    let upstream = Upstream::start(1024 * 1024);
    let (_directory, server, model) = server(&upstream, false);
    let cookie = session_header(&server);
    let mut hashes = Vec::new();
    for stream in [false, true] {
        let request = json!({"model":model, "input":code_mode_input(), "stream":stream});
        let request_http = if stream { post_stream } else { post };
        let response = request_http(
            &server,
            "/v1/responses",
            &serde_json::to_vec(&request).unwrap(),
            &[&cookie, "originator: codex_cli_rs"],
        );
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let mut hash = Sha256::new();
        append_input(&mut hash, &request);
        hashes.push(format!("{:x}", hash.finalize()));
    }
    server.shutdown().unwrap();
    let stats = upstream.traffic.lock().unwrap();
    assert_eq!((stats.ws_connections, stats.http_requests), (0, 2));
    assert_eq!(stats.generated_hashes, hashes);
}

#[test]
fn switching_collaboration_policy_recovers_the_socket_catalog() {
    let upstream = Upstream::start(1024 * 1024);
    let (_directory, server, model) = server(&upstream, false);
    server
        .state
        .backend
        .configuration
        .test_config()
        .lock()
        .unwrap()["providers"] = json!([{
        "id":"unused", "base_url":"http://127.0.0.1:1/v1", "protocol":"responses",
        "auth_mode":"api_key", "api_key":"fixture-only"
    }]);
    let input = json!([
        {"type":"additional_tools", "role":"developer", "id":"at_fixture", "tools":[
            {"type":"namespace", "name":"collaboration", "tools":[
                {"type":"function", "name":"send_message", "parameters":{
                    "type":"object", "properties":{"message":{"type":"string", "encrypted":true}}
                }}
            ]}
        ]},
        {"role":"user", "content":"synthetic task"}
    ]);
    let mut hash = Sha256::new();
    append_input(&mut hash, &json!({"input":input}));
    let native_hash = format!("{:x}", hash.finalize());
    let mut client = connect(&server, "collaboration-policy-fixture");
    let mut prior = completed(turn(
        &mut client,
        &json!({
            "type":"response.create", "model":model, "input":input
        }),
    ));
    for enabled in ["off", "on"] {
        server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap()["external_collaboration"] = json!(enabled);
        let recovery = turn(
            &mut client,
            &json!({
                "type":"response.create", "model":model, "previous_response_id":prior, "input":[]
            }),
        );
        assert_eq!(recovery["error"]["code"], "previous_response_not_found");
        assert_eq!(recovery["error"]["failure_reason"], "route_mismatch");
        prior = completed(turn(
            &mut client,
            &json!({
                "type":"response.create", "model":model, "input":input
            }),
        ));
    }
    client.close();
    server.shutdown().unwrap();
    let stats = upstream.traffic.lock().unwrap();
    assert_eq!(stats.ws_connections, 3);
    assert_eq!(stats.http_requests, 0);
    assert_eq!(
        stats.generated_hashes.len(),
        3,
        "policy recovery never generates a response"
    );
    assert_ne!(stats.generated_hashes[0], native_hash);
    assert_eq!(stats.generated_hashes[1], native_hash);
    assert_eq!(
        stats.generated_hashes[2], stats.generated_hashes[0],
        "restoring collaboration restores the plaintext compatibility catalog"
    );
}
