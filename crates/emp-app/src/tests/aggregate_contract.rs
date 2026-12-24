use super::auto_review_contract::{make_review_server_in, write_owned_subscription_catalog};
use crate::services::{
    request_outcome::RequestGuard,
    request_preparation::{RequestOperation, prepare_request},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[test]
fn subscription_balance_keeps_affinity_and_follows_actual_account_after_native_login_changes() {
    let endpoint = "http://127.0.0.1:9/v1";
    let directory = emp_test_support::fixture_dir().unwrap();
    super::install_planners(directory.path(), &["aggregate"]);
    let (_directory, server, config) = make_review_server_in(
        directory,
        endpoint,
        &[
            json!({"id":"a","prefix":"a","enabled":true}),
            json!({"id":"b","prefix":"b","enabled":true}),
        ],
        Some("regular"),
    );
    let models =
        vec![json!({"slug":"gpt-6-astra","supported_in_api":true,"context_window":128000})];
    std::fs::write(
        config["native_catalog_path"].as_str().unwrap(),
        serde_json::to_vec(&json!({"models":models})).unwrap(),
    )
    .unwrap();
    for account in config["accounts"].as_array().unwrap() {
        let mut account_models = models.clone();
        if account["id"] == "b" {
            account_models[0]["context_window"] = json!(64000);
        }
        write_owned_subscription_catalog(&server, account, endpoint, account_models);
    }
    let quota = |used| json!({"plan_type":"pro","rate_limits":{"primary":{"usedPercent":used}}});
    server
        .state
        .backend
        .quota
        .set_native_quota(Some(quota(80)))
        .unwrap();
    {
        let mut preferences = server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap();
        preferences["accounts"][0]["quota"] = quota(10);
        preferences["accounts"][1]["quota"] = quota(50);
        preferences["model_groups"] = json!([
            {"id":"auto/balanced","name":"balanced","policy":"balanced","sources":["gpt-6-astra","a/gpt-6-astra","b/gpt-6-astra"]},
            {"id":"auto/priority","name":"priority","policy":"priority","sources":["gpt-6-astra","a/gpt-6-astra","b/gpt-6-astra"]}
        ]);
    }
    let prepare_with_headers = |group: &str, session: &str, thread: Option<&str>| {
        let mut incoming = BTreeMap::from([
            ("session-id".into(), session.into()),
            ("X-EMP-Caller-ID".into(), "desktop".into()),
        ]);
        if let Some(thread) = thread {
            incoming.insert("Thread-Id".into(), thread.into());
        }
        prepare_request(
            &server.state,
            json!({"model":group,"input":"public fixture"}),
            RequestOperation::Responses,
            crate::modules::AccessContext::new(&incoming, None),
        )
        .unwrap()
        .route
    };
    let prepare = |group, session| prepare_with_headers(group, session, None);
    let first = prepare("auto/balanced", "first");
    assert_eq!(first.provider_id, "a");
    assert_eq!(first.model.value()["context_window"], 64000);
    assert_eq!(
        prepare_with_headers("auto/balanced", "window-1", Some("thread")).provider_id,
        "a"
    );
    {
        let mut preferences = server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap();
        preferences["accounts"][0]["quota"] = quota(90);
        preferences["accounts"][1]["quota"] = quota(5);
    }
    assert_eq!(prepare("auto/balanced", "first").provider_id, "a");
    assert_eq!(prepare("auto/balanced", "new").provider_id, "b");
    assert_eq!(
        prepare_with_headers("auto/balanced", "window-2", Some("thread")).provider_id,
        "a"
    );
    assert_eq!(
        prepare_with_headers("auto/balanced", "window-1", Some("another-thread")).provider_id,
        "b"
    );
    // Exhaustion moves the affected conversation, including its next tool result.
    server
        .state
        .backend
        .configuration
        .test_config()
        .lock()
        .unwrap()["accounts"][0]["quota"] = quota(100);
    assert_eq!(prepare("auto/balanced", "first").provider_id, "b");

    let first = prepare("auto/priority", "native-thread");
    assert_eq!(first.provider_id, "codex-native");
    let auth_path = &server.state.backend.codex.auth_path;
    let old_native: Value = serde_json::from_slice(&std::fs::read(auth_path).unwrap()).unwrap();
    let a_path = std::path::Path::new(config["accounts"][0]["auth_file"].as_str().unwrap());
    let a_auth = server
        .state
        .backend
        .configuration
        .vault
        .read_encrypted_json(a_path)
        .unwrap();
    emp_state::atomic_write_private_state(auth_path, &serde_json::to_vec(&a_auth).unwrap())
        .unwrap();
    let b_path = std::path::Path::new(config["accounts"][1]["auth_file"].as_str().unwrap());
    server
        .state
        .backend
        .configuration
        .vault
        .write_encrypted_json(b_path, &old_native)
        .unwrap();
    write_owned_subscription_catalog(&server, &config["accounts"][1], endpoint, models);
    let moved = prepare("auto/priority", "native-thread");
    assert_eq!(moved.provider_id, "b");
    assert_eq!(
        first.model.value()["_emp_aggregate_owner"],
        moved.model.value()["_emp_aggregate_owner"]
    );
    assert_eq!(
        prepare("auto/priority", "new-login-thread").provider_id,
        "codex-native"
    );

    // A known upstream limit cools this actual account, without retrying its output.
    let mut outcome = RequestGuard::new(
        &server.state,
        &moved,
        &json!({}),
        &BTreeMap::new(),
        None,
        "responses",
    );
    outcome.dispatch();
    outcome.http_status(429);
    outcome.finish();
    drop(outcome);
    assert_eq!(
        prepare("auto/priority", "native-thread").provider_id,
        "codex-native"
    );
    server.shutdown().unwrap();
}

#[test]
fn guardian_uses_the_parent_aggregate_binding_without_binding_the_review_thread() {
    use super::{
        OneShotUpstream, configured_protocol_server_in, post, recorded_calls, session_header,
    };

    let upstream = OneShotUpstream::start_repeated_wire(
        200,
        "application/json",
        None,
        2,
        vec![br#"{"id":"upstream","object":"response","status":"completed","output":[]}"#.to_vec()],
    );
    let directory = emp_test_support::fixture_dir().unwrap();
    super::install_planners(directory.path(), &["aggregate"]);
    let (_directory, server) =
        configured_protocol_server_in(directory, &upstream.base_url(), "responses", "api_key");
    let configuration = server.state.backend.configuration.test_config();
    {
        let mut config = configuration.lock().unwrap();
        config["providers"][0]["cpa"] = json!("codex");
        let mut second = config["models"][0].clone();
        second["id"] = json!("demo/another");
        second["upstream_id"] = json!("another-upstream-model");
        config["models"].as_array_mut().unwrap().push(second);
        config["model_groups"] = json!([{
            "id":"auto/group","name":"Group","policy":"priority","sources":["demo/model","demo/another"]
        }]);
    }
    let send = |request: Value| {
        post(
            &server,
            "/v1/responses",
            request.to_string().as_bytes(),
            &[&session_header(&server)],
        )
    };
    let parent = send(json!({"model":"auto/group","input":"parent",
        "metadata":{"session_id":"aggregate-parent"},"stream":false,
        "client_metadata":{"x-codex-turn-metadata":"{\"thread_id\":\"aggregate-parent\"}"}
    }));
    assert!(parent.starts_with("HTTP/1.1 200 OK"), "{parent}");
    assert_eq!(upstream.observed().2["model"], "upstream-model");
    let calls = recorded_calls(&server, &session_header(&server));
    assert_eq!(calls["records"][0]["aggregate_source"], "demo/model");
    configuration.lock().unwrap()["model_groups"][0]["sources"] =
        json!(["demo/another", "demo/model"]);
    let review = send(json!({
        "model":"codex-auto-review", "input":"approve", "stream":false,
        "metadata":{"session_id":"aggregate-review"},
        "client_metadata":{
            "x-openai-subagent":"guardian","x-codex-parent-thread-id":"aggregate-parent",
            "x-codex-turn-metadata":"{\"thread_id\":\"aggregate-review\"}"
        }
    }));
    assert!(review.starts_with("HTTP/1.1 200 OK"), "{review}");
    assert_eq!(upstream.observed().2["model"], "codex-auto-review");
    let ledger = &server.state.backend.usage.ledger;
    assert!(
        ledger
            .aggregate_binding("local", "aggregate-review", "auto/group")
            .unwrap()
            .is_none()
    );
    server.shutdown().unwrap();
}

#[test]
fn guardian_explicit_aggregate_uses_parent_binding_before_completion() {
    guardian_explicit_aggregate(true);
}

#[test]
fn guardian_does_not_select_a_source_without_parent_binding() {
    guardian_explicit_aggregate(false);
}

fn guardian_explicit_aggregate(bound: bool) {
    use super::{OneShotUpstream, configured_protocol_server_in, post, session_header};

    let upstream = bound.then(|| {
        OneShotUpstream::start(json!({
            "id":"resp_aggregate_approval","object":"response","status":"completed","output":[]
        }))
    });
    let directory = emp_test_support::fixture_dir().unwrap();
    super::install_planners(directory.path(), &["aggregate"]);
    let (_directory, server) = configured_protocol_server_in(
        directory,
        &upstream
            .as_ref()
            .map_or_else(|| "http://127.0.0.1:9".into(), OneShotUpstream::base_url),
        "responses",
        "api_key",
    );
    let configuration = server.state.backend.configuration.test_config();
    {
        let mut config = configuration.lock().unwrap();
        config["providers"][0]["cpa"] = json!("codex");
        let mut second = config["models"][0].clone();
        second["id"] = json!("demo/another");
        second["upstream_id"] = json!("another-upstream-model");
        config["models"].as_array_mut().unwrap().push(second);
        config["model_groups"] = json!([{
            "id":"auto/group","name":"Group","policy":"priority","sources":["demo/model","demo/another"]
        }]);
    }
    let ledger = &server.state.backend.usage.ledger;
    if bound {
        let headers = BTreeMap::from([("thread-id".into(), "aggregate-parent".into())]);
        let parent = prepare_request(
            &server.state,
            json!({"model":"auto/group","input":"parent"}),
            RequestOperation::Responses,
            crate::modules::AccessContext::new(&headers, None),
        )
        .unwrap();
        assert_eq!(parent.route.upstream_model, "upstream-model");
    }
    configuration.lock().unwrap()["model_groups"][0]["sources"] =
        json!(["demo/another", "demo/model"]);
    let reply = post(
        &server,
        "/v1/responses",
        json!({
            "model":"auto/group","input":"approve","stream":false,
            "client_metadata":{
                "x-openai-subagent":"guardian","x-codex-parent-thread-id":"aggregate-parent",
                "x-codex-turn-metadata":"{\"thread_id\":\"aggregate-review\"}"
            }
        })
        .to_string()
        .as_bytes(),
        &[&session_header(&server)],
    );
    if !bound {
        assert!(reply.starts_with("HTTP/1.1 503"), "{reply}");
        assert!(
            ledger
                .aggregate_binding("local", "aggregate-parent", "auto/group")
                .unwrap()
                .is_none()
        );
        server.shutdown().unwrap();
        return;
    }
    assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
    assert_eq!(upstream.unwrap().observed().2["model"], "codex-auto-review");
    assert_eq!(
        ledger
            .aggregate_binding("local", "aggregate-parent", "auto/group")
            .unwrap()
            .map(|binding| binding.owner)
            .as_deref(),
        Some("provider:demo:upstream-model")
    );
    assert!(
        ledger
            .aggregate_binding("local", "aggregate-review", "auto/group")
            .unwrap()
            .is_none()
    );
    server.shutdown().unwrap();
}

#[test]
fn guardian_explicit_aggregate_keeps_the_parent_alias_on_a_shared_upstream() {
    use super::{
        OneShotUpstream, configured_protocol_server_in, post, recorded_calls, session_header,
    };

    let upstream = OneShotUpstream::start_repeated_wire(
        200,
        "application/json",
        None,
        5,
        vec![br#"{"id":"upstream","object":"response","status":"completed","output":[]}"#.to_vec()],
    );
    let directory = emp_test_support::fixture_dir().unwrap();
    super::install_planners(directory.path(), &["aggregate"]);
    let (_directory, server) =
        configured_protocol_server_in(directory, &upstream.base_url(), "responses", "api_key");
    let configuration = server.state.backend.configuration.test_config();
    {
        let mut config = configuration.lock().unwrap();
        config["providers"][0]["cpa"] = json!("codex");
        let mut alias = config["models"][0].clone();
        alias["id"] = json!("demo/alias");
        config["models"].as_array_mut().unwrap().push(alias);
        config["model_groups"] = json!([{
            "id":"auto/group","name":"Group","policy":"priority","sources":["demo/model","demo/alias"]
        }]);
    }
    let send = |request: Value| {
        post(
            &server,
            "/v1/responses",
            request.to_string().as_bytes(),
            &[&session_header(&server)],
        )
    };
    let parent = send(json!({"model":"auto/group","input":"parent",
        "metadata":{"session_id":"alias-parent"},"stream":false,
        "client_metadata":{"x-codex-turn-metadata":"{\"thread_id\":\"alias-parent\",\"turn_id\":\"first\"}"}
    }));
    assert!(parent.starts_with("HTTP/1.1 200 OK"), "{parent}");
    configuration.lock().unwrap()["model_groups"][0]["sources"] =
        json!(["demo/alias", "demo/model"]);
    let review = |model: &str, parent_turn: Option<&str>| {
        let reply = send(json!({
            "model":model, "input":"approve", "stream":false,
            "metadata":{"session_id":"alias-review"},
            "client_metadata":{
                "x-openai-subagent":"guardian","x-codex-parent-thread-id":"alias-parent",
                "x-codex-turn-metadata":json!({"thread_id":"alias-review","parent_turn_id":parent_turn}).to_string()
            }
        }));
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        recorded_calls(&server, &session_header(&server))["records"][0]["aggregate_source"].clone()
    };
    assert_eq!(review("auto/group", None), "demo/model");
    let headers = BTreeMap::from([("thread-id".into(), "alias-parent".into())]);
    let next = prepare_request(
        &server.state,
        json!({"model":"auto/group","input":"next","stream":true}),
        RequestOperation::Responses,
        crate::modules::AccessContext::new(&headers, None),
    )
    .unwrap();
    assert_eq!(
        next.route.model.value()["_emp_aggregate_source"],
        "demo/alias"
    );
    configuration.lock().unwrap()["model_groups"][0]["sources"] =
        json!(["demo/model", "demo/alias"]);
    assert_eq!(review("auto/group", None), "demo/alias");
    assert_eq!(review("codex-auto-review", None), "demo/alias");
    assert_eq!(review("auto/group", Some("first")), "demo/model");
    server.shutdown().unwrap();
}

#[test]
fn guardian_reports_a_revoked_api2_share_bound_to_the_parent_as_permission_denied() {
    let endpoint = "http://127.0.0.1:9/v1";
    let directory = emp_test_support::fixture_dir().unwrap();
    super::install_planners(directory.path(), &["aggregate"]);
    let (_directory, server, config) = make_review_server_in(
        directory,
        endpoint,
        &[json!({"id":"a","prefix":"a","enabled":true})],
        Some("regular"),
    );
    let models =
        vec![json!({"slug":"gpt-6-astra","supported_in_api":true,"context_window":128000})];
    write_owned_subscription_catalog(&server, &config["accounts"][0], endpoint, models);
    let preferences = server.state.backend.configuration.test_config();
    preferences.lock().unwrap()["model_groups"] = json!([
        {"id":"auto/team","name":"team","policy":"priority","sources":["a/gpt-6-astra"]}
    ]);
    let prepare = |incoming: BTreeMap<String, String>| {
        prepare_request(
            &server.state,
            json!({"model":"auto/team","input":"public fixture"}),
            RequestOperation::Responses,
            crate::modules::AccessContext::new(&incoming, None),
        )
    };
    let parent = prepare(BTreeMap::from([
        ("session-id".into(), "parent".into()),
        ("Thread-Id".into(), "parent".into()),
        ("X-EMP-Caller-ID".into(), "desktop".into()),
    ]))
    .unwrap()
    .route;
    assert_eq!(parent.provider_id, "a");
    let owner = parent.model.value()["_emp_aggregate_owner"].clone();
    {
        let mut preferences = preferences.lock().unwrap();
        let account = &mut preferences["accounts"][0];
        account["retained_identity"] = owner;
        account["auth_file"] = json!("");
        account["credential_status"] = json!("invalid");
        account["workspace_shared"] = json!(true);
    }
    let review = prepare(BTreeMap::from([
        ("x-openai-subagent".into(), "guardian".into()),
        ("x-codex-parent-thread-id".into(), "parent".into()),
        ("X-EMP-Caller-ID".into(), "desktop".into()),
    ]));
    match review {
        Err(crate::services::request_preparation::RequestPreparationError::TeamAccess(
            crate::modules::TeamRequestDenied::ShareUnavailable,
        )) => {}
        Err(error) => panic!("expected the share denial, got {error:?}"),
        Ok(prepared) => panic!(
            "revoked share still routed to {}",
            prepared.route.provider_id
        ),
    }
    server.shutdown().unwrap();
}
