use super::{OneShotUpstream, credential_root, post, session_header};
use crate::lifecycle::ServerHandle;
use emp_codex::{account_auth_headers, native_catalog_owner};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr};

fn post_guardian(server: &ServerHandle, model: &str) -> String {
    let request = json!({
        "model":model,"input":"approve","stream":false,
        "client_metadata":{"x-openai-subagent":"guardian","x-codex-parent-thread-id":"first-turn"}
    });
    post(
        server,
        "/v1/responses",
        request.to_string().as_bytes(),
        &[&session_header(server)],
    )
}

#[test]
fn guardian_never_sends_approval_to_an_ordinary_chat_model() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    for mode in ["api_key", "forward"] {
        let (_directory, server) = super::configured_protocol_server(
            &format!("http://{}", listener.local_addr().unwrap()),
            "responses",
            mode,
        );
        let reply = post_guardian(&server, "Demo/model");
        assert!(
            reply.starts_with("HTTP/1.1 403") && reply.contains("手动审批"),
            "{reply}"
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        server.shutdown().unwrap();
    }
}

#[test]
fn guardian_uses_the_dedicated_model_with_the_conversations_credentials() {
    for (model, token) in [
        ("fixture-native", "native-secret"),
        ("selected/chat", "selected-token"),
        ("demo/model", "upstream-secret"),
    ] {
        let upstream = OneShotUpstream::start(json!({
            "id":"resp_approval","object":"response","status":"completed","output":[]
        }));
        let (_directory, server) = if model == "demo/model" {
            let (directory, server) =
                super::configured_protocol_server(&upstream.base_url(), "responses", "api_key");
            server
                .state
                .backend
                .configuration
                .test_config()
                .lock()
                .unwrap()["providers"][0]["cpa"] = json!("codex");
            (directory, server)
        } else {
            let accounts =
                ["spare", "selected"].map(|id| json!({"id":id,"prefix":id,"enabled":true}));
            let (directory, server, _) =
                make_review_server(&upstream.base_url(), &accounts, Some("regular"));
            (directory, server)
        };
        let reply = post_guardian(&server, model);
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{model}: {reply}");
        let (_, headers, body) = upstream.observed();
        assert_eq!(body["model"], "codex-auto-review");
        assert_eq!(headers["authorization"], format!("Bearer {token}"));
        server.shutdown().unwrap();
    }
}

#[test]
fn guardian_keeps_classifier_and_reviewer_on_the_originating_cpa_turn() {
    let upstream = OneShotUpstream::start_repeated_wire(
        200,
        "application/json",
        None,
        10,
        vec![br#"{"id":"upstream","object":"response","status":"completed","output":[]}"#.to_vec()],
    );
    let (_directory, server, config) =
        make_review_server(&upstream.base_url(), &[], Some("regular"));
    std::fs::write(
        config["native_catalog_path"].as_str().unwrap(),
        br#"{"models":[{"slug":"gpt-5.6-luna","supported_in_api":true}]}"#,
    )
    .unwrap();
    {
        let mut config = server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap();
        config["providers"] = json!([{"id":"pool","name":"CPA","cpa":"codex",
            "base_url":upstream.base_url(),"protocol":"responses","auth_mode":"api_key",
            "api_key":"cpa-secret","enabled":true}]);
        config["models"] = json!([{"id":"pool/chat","provider":"pool",
            "upstream_id":"gpt-6.3-astra","enabled":true,
            "codex_priority":true,"codex_default_fast":true}]);
    }
    let send = |body: Value| {
        post(
            &server,
            "/v1/responses",
            body.to_string().as_bytes(),
            &[&session_header(&server), "originator: codex_cli_rs"],
        )
    };
    let flex =
        send(json!({"model":"pool/chat","input":"flex","stream":false,"service_tier":"flex"}));
    assert!(flex.starts_with("HTTP/1.1 200"), "{flex}");
    assert_eq!(upstream.observed().2["service_tier"], "flex");
    let parent = send(json!({"model":"pool/chat","input":"parent","stream":false,
        "client_metadata":{"x-codex-turn-metadata":json!({
            "thread_id":"source","turn_id":"current"
        }).to_string()}
    }));
    assert!(parent.starts_with("HTTP/1.1 200"), "{parent}");
    let (_, _, parent_body) = upstream.observed();
    assert_eq!(parent_body["model"], "gpt-6.3-astra");
    assert_eq!(parent_body["service_tier"], "priority");
    let classify = |source: Option<&str>, turn: &str| {
        json!({"model":"gpt-5.6-luna","input":"classify","stream":false,
            "client_metadata":{"x-openai-subagent":"guardian","x-codex-turn-metadata":json!({
                "thread_id":"classifier","turn_id":"classification","parent_turn_id":turn,
                "guardian_classifier_source_thread_id":source,
                "thread_source":"guardian_classifier","turn_trigger":"guardian_classifier"
            }).to_string()}
        })
    };
    let reply = send(classify(Some("source"), "current"));
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    let (_, headers, body) = upstream.observed();
    assert_eq!(headers["authorization"], "Bearer cpa-secret");
    assert_eq!(body["model"], "gpt-5.6-luna");
    assert!(body.get("service_tier").is_none());
    for (header, metadata) in [
        ("x-codex-guardian: reviewer", json!({})),
        (
            "x-codex-guardian: classifier",
            json!({"x-codex-guardian":"reviewer"}),
        ),
    ] {
        let request = json!({"model":"codex-auto-review","input":"review",
            "stream":false,"client_metadata":metadata});
        let reviewer = post(
            &server,
            "/v1/responses",
            request.to_string().as_bytes(),
            &[
                &session_header(&server),
                header,
                "x-codex-parent-thread-id: source",
            ],
        );
        assert!(reviewer.starts_with("HTTP/1.1 200"), "{reviewer}");
        let (_, headers, body) = upstream.observed();
        assert_eq!(headers["authorization"], "Bearer cpa-secret");
        assert_eq!(body["model"], "codex-auto-review");
    }
    let reply = send(json!({
        "model":"gpt-5.6-luna","input":"classify","stream":false,
        "client_metadata":{"x-codex-guardian":"classifier","x-codex-parent-thread-id":"source"}
    }));
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert_eq!(upstream.observed().1["authorization"], "Bearer cpa-secret");
    let next = send(
        json!({"model":"gpt-5.6-luna","input":"ordinary","stream":false,
            "client_metadata":{"x-codex-turn-metadata":json!({
                "thread_id":"source","turn_id":"later","guardian_classifier_source_thread_id":null
            }).to_string()}
        }),
    );
    assert!(next.starts_with("HTTP/1.1 200"), "{next}");
    assert_eq!(
        upstream.observed().1["authorization"],
        "Bearer native-secret"
    );
    let mut delayed = classify(Some("source"), "current");
    delayed["client_metadata"]
        .as_object_mut()
        .unwrap()
        .remove("x-openai-subagent");
    let reply = send(delayed);
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert_eq!(upstream.observed().1["authorization"], "Bearer cpa-secret");
    let review = |model: &str, turn: &str| {
        json!({"model":model,"input":"review","stream":false,
            "client_metadata":{"x-openai-subagent":"guardian","x-codex-parent-thread-id":"source",
                "x-codex-turn-metadata":json!({"thread_source":"guardian_review",
                    "turn_trigger":"guardian_review","parent_turn_id":turn}).to_string()}
        })
    };
    for model in ["codex-auto-review", "gpt-5.6-luna"] {
        let reply = send(review(model, "current"));
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        let (_, headers, body) = upstream.observed();
        assert_eq!(headers["authorization"], "Bearer cpa-secret");
        assert_eq!(body["model"], "codex-auto-review");
    }
    for body in [
        classify(None, "current"),
        classify(Some("source"), "next"),
        review("codex-auto-review", "missing"),
    ] {
        let reply = send(body);
        assert!(
            reply.starts_with("HTTP/1.1 503") && reply.contains("手动审批"),
            "{reply}"
        );
    }
    let mut unsupported = classify(Some("source"), "current");
    unsupported["model"] = json!("other");
    let reply = send(unsupported);
    assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
    server.shutdown().unwrap();
}

pub(super) fn make_review_server(
    base_url: &str,
    accounts: &[Value],
    native_auth: Option<&str>,
) -> (tempfile::TempDir, ServerHandle, Value) {
    make_review_server_in(
        emp_test_support::fixture_dir().expect("auto-review tempdir"),
        base_url,
        accounts,
        native_auth,
    )
}

pub(super) fn make_review_server_in(
    directory: tempfile::TempDir,
    base_url: &str,
    accounts: &[Value],
    native_auth: Option<&str>,
) -> (tempfile::TempDir, ServerHandle, Value) {
    let root = credential_root(&directory);
    let catalog = root.join("models_cache.json");
    std::fs::write(
        &catalog,
        serde_json::to_vec(&json!({"models":[{
            "slug":"codex-auto-review", "supported_in_api":true,
            "context_window":128000
        },{"slug":"fixture-native","supported_in_api":true}]}))
        .expect("native catalog JSON"),
    )
    .expect("write review catalog");
    let config_path = root.join("config.json");
    let native_auth_path = root.join("codex/auth.json");
    std::fs::create_dir_all(native_auth_path.parent().expect("native parent"))
        .expect("create native parent");
    match native_auth {
        Some("symlink") => {
            let target = root.join("real-auth.json");
            std::fs::write(&target, br#"{"tokens":{"access_token":"native-secret"}}"#)
                .expect("write symlink target");
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &native_auth_path).expect("native symlink");
            #[cfg(not(unix))]
            panic!("symlink contract test requires Unix");
        }
        Some("regular") => {
            std::fs::write(
                &native_auth_path,
                br#"{"tokens":{"access_token":"native-secret"}}"#,
            )
            .expect("write regular native auth");
        }
        _ => {}
    }
    let mut config = json!({
        "codex_base_url":base_url,
        "native_catalog_path":catalog,
        "providers":[], "models":[], "accounts":accounts
    });
    let account_ids = config["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .map(|account| account["id"].as_str().expect("account id").to_owned())
        .collect::<Vec<_>>();
    for (index, id) in account_ids.iter().enumerate() {
        let auth_path = emp_state::account_auth_path(&config, id, &config_path)
            .expect("managed account auth path");
        config["accounts"][index]["auth_file"] =
            Value::String(auth_path.to_string_lossy().into_owned());
    }
    std::fs::write(
        &config_path,
        serde_json::to_vec(&config).expect("config JSON"),
    )
    .expect("write config");
    let server = ServerHandle::start_with_config_options(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        0,
        &config_path,
        "missing-test-codex",
        native_auth_path,
    )
    .expect("start auto-review server");
    for account in config["accounts"].as_array().expect("accounts") {
        let auth_path = account["auth_file"].as_str().expect("account auth path");
        server
            .state
            .backend
            .configuration
            .vault
            .write_encrypted_json(
                std::path::Path::new(auth_path),
                &json!({"tokens":{
                    "access_token":format!("{}-token", account["id"].as_str().unwrap()),
                    "account_id":format!("{}-owner", account["id"].as_str().unwrap())
                }}),
            )
            .expect("write encrypted account auth");
    }
    (directory, server, config)
}

#[cfg_attr(
    windows,
    allow(
        dead_code,
        reason = "The account catalog fixture is shared with tests gated to Unix"
    )
)]
pub(super) fn write_owned_subscription_catalog(
    server: &ServerHandle,
    account: &Value,
    base_url: &str,
    models: Vec<Value>,
) {
    let auth_path = std::path::Path::new(account["auth_file"].as_str().expect("auth path"));
    let auth = server
        .state
        .backend
        .configuration
        .vault
        .read_encrypted_json(auth_path)
        .expect("read account auth");
    let headers = account_auth_headers(&auth).expect("account catalog headers");
    let owner = native_catalog_owner(&headers);
    let cache_path = auth_path
        .parent()
        .expect("account directory")
        .join("models_cache.json");
    std::fs::write(
        cache_path,
        serde_json::to_vec(&json!({"account_owner":owner,"base_url":base_url,"models":models}))
            .expect("owned catalog JSON"),
    )
    .expect("write owned account catalog");
}

#[test]
fn compact_keeps_the_requested_account_even_when_review_would_choose_another() {
    let upstream = OneShotUpstream::start(json!({
        "id":"compact-review", "object":"response.compaction", "output":[]
    }));
    let accounts = vec![
        json!({"id":"requested","prefix":"requested","enabled":true,
            "quota":{"rate_limits":{"primary":{"usedPercent":100}}}}),
        json!({"id":"available","prefix":"available","enabled":true,
            "quota":{"rate_limits":{"primary":{"usedPercent":0}}}}),
    ];
    let (_directory, server, _) = make_review_server(&upstream.base_url(), &accounts, None);
    let wire = post(
        &server,
        "/v1/responses/compact",
        br#"{"model":"requested/codex-auto-review","input":"history"}"#,
        &[&session_header(&server)],
    );
    assert!(wire.starts_with("HTTP/1.1 200 OK\r\n"), "{wire}");
    let (path, headers, body) = upstream.observed();
    assert_eq!(path, "/v1/responses/compact");
    assert_eq!(body["model"], "codex-auto-review");
    assert_eq!(headers["authorization"], "Bearer requested-token");
    server.shutdown().expect("shutdown");
}

#[test]
fn account_detail_usage_and_settings_round_trip_over_http() {
    let accounts = [json!({"id":"example","name":"Example","prefix":"example","enabled":true})];
    let (_directory, server, _) = make_review_server("http://127.0.0.1:9/v1", &accounts, None);
    let session = super::session_header(&server);
    let config_reply = super::request(&server, "/api/config", &[&session]);
    let mut config: Value =
        serde_json::from_str(config_reply.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    config["auto_review_fallback"] = json!(false);
    config["auto_enable_on_start"] = json!(true);
    let reply = super::post(
        &server,
        "/api/config",
        &serde_json::to_vec(&config).unwrap(),
        &[&session],
    );
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    let saved =
        emp_state::load_configuration(Some(&server.state.backend.configuration.config_path))
            .unwrap();
    assert_eq!(saved["auto_review_fallback"], false);
    assert_eq!(saved["auto_enable_on_start"], true);
    let owner = crate::services::accounts::quota_owner_key(&server.state, "example").unwrap();
    for (identity, tokens) in [(owner.as_str(), 100), ("account:other", 999)] {
        server.state.backend.usage.ledger.record(&json!({"route":"responses", "usage_category":"subscription",
            "usage_owner":identity, "upstream_model":"example-model", "input_tokens":tokens, "output_tokens":5}), 120.0);
    }
    let reply = super::request(
        &server,
        "/api/usage?account_id=example&start=0&end=1000",
        &[&session],
    );
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    let usage: Value = serde_json::from_str(reply.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(usage["totals"]["input_tokens"], 100);
    assert_eq!(usage["totals"]["requests"], 1);
    let missing = super::request(
        &server,
        "/api/usage?account_id=unknown&start=0&end=1000",
        &[&session],
    );
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    server.shutdown().unwrap();
}
