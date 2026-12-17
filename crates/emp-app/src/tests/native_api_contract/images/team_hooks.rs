use super::*;
use crate::modules::process::ModuleProcess;
use emp_modules::manifest::HookPhase;

mod catalog;
mod completion;
mod refresh_locks;
mod settings;

const SCHEDULING_MARGIN_MS: u128 = 1_000;
const SHARED: &str = "team-1234567890abcdef1234567890abcdef";

struct Case {
    _root: TempDir,
    server: ServerHandle,
    upstream: ImageUpstream,
    process: ModuleProcess,
    facts: mpsc::Receiver<Value>,
}

impl Case {
    fn new(projection: Value, check: Value) -> Self {
        Self::with_config(projection, check, |_, _| {})
    }

    fn with_config(
        projection: Value,
        check: Value,
        configure: impl FnOnce(&Path, &mut Value),
    ) -> Self {
        let upstream = ImageUpstream::start(200);
        let (root, server) =
            image_server_with(&upstream.base_url(), "missing-test-codex", configure);
        {
            let mut config = server
                .state
                .backend
                .configuration
                .test_config()
                .lock()
                .unwrap();
            config["accounts"][1]["id"] = json!(SHARED);
            config["accounts"][1]["workspace_shared"] = json!(true);
            config["image_routing"] = json!({"mode":"account","account_id":"selected"});
        }
        let (sent, facts) = mpsc::channel();
        let process = install_hooks(
            &server,
            root.path(),
            "team",
            projection,
            check,
            move |params| {
                if params["method"] == HookPhase::CheckAccess.method() {
                    sent.send(params["params"]["input"].clone()).unwrap();
                } else if params["method"] == "cancelled" {
                    sent.send(params["params"].clone()).unwrap();
                }
                Ok(Value::Null)
            },
        );
        Self {
            _root: root,
            server,
            upstream,
            process,
            facts,
        }
    }

    fn post(&self, path: &str, body: Value, extra: &[&str]) -> String {
        let session = session_header(&self.server);
        let headers = [&[session.as_str()], extra].concat();
        post(
            &self.server,
            path,
            &serde_json::to_vec(&body).unwrap(),
            &headers,
        )
    }

    fn response(&self, tier: &str) -> String {
        self.post(
            "/v1/responses",
            json!({"model":"selected/gpt-6.1-sol","input":[],"service_tier":tier,
            "client_metadata":{"x-codex-turn-metadata":"{\"turn_id\":\"projected-turn\"}"}}),
            &[],
        )
    }

    fn next_facts(&self, operation: &str) -> Value {
        let facts = self
            .facts
            .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
            .unwrap();
        assert_eq!(facts["operation"], operation);
        facts
    }

    fn close(self) {
        self.server.shutdown().unwrap();
        drop(self.process);
    }
}

pub(in crate::tests) fn install_hooks(
    server: &ServerHandle,
    root: &Path,
    id: &str,
    projection: Value,
    check: Value,
    hook: impl Fn(Value) -> Result<Value, emp_modules::peer::ResponseError> + Send + Sync + 'static,
) -> ModuleProcess {
    install_hooks_at_generation(server, root, id, 1, projection, check, hook)
}

fn install_hooks_at_generation(
    server: &ServerHandle,
    root: &Path,
    id: &str,
    generation: u64,
    projection: Value,
    check: Value,
    hook: impl Fn(Value) -> Result<Value, emp_modules::peer::ResponseError> + Send + Sync + 'static,
) -> ModuleProcess {
    let mut contributions = vec![json!({"type":"hook","phase":"check_access"})];
    if !projection.is_null() {
        contributions.push(json!({"type":"hook","phase":"project_accounts"}));
    }
    install_contract(
        server,
        root,
        id,
        generation,
        json!(contributions),
        json!({(HookPhase::ProjectAccounts.method()):projection,(HookPhase::CheckAccess.method()):check}),
        hook,
    )
}

pub(in crate::tests) fn install_contract(
    server: &ServerHandle,
    root: &Path,
    id: &str,
    generation: u64,
    contributions: Value,
    behaviors: Value,
    hook: impl Fn(Value) -> Result<Value, emp_modules::peer::ResponseError> + Send + Sync + 'static,
) -> ModuleProcess {
    let mut command = crate::tests::module_process_contract::fixture("hooks");
    let mut manifest = json!({
        "id":id,"module_version":"0.1.0","host_api":{"major":3,"min_minor":0},
        "contributions":contributions
    });
    manifest["capabilities"] = match id {
        "team" => json!({"lifecycle":1,"team_operations":2,"team_notice":1}),
        "aero" => json!({"lifecycle":1,"aero_catalog":1,"aero_history":1}),
        _ => json!({"lifecycle":1}),
    };
    command.env("EMP_TEST_HOOK_MANIFEST", manifest.to_string());
    command.env("EMP_TEST_HOOK_BEHAVIORS", behaviors.to_string());
    let team_client = std::sync::Arc::default();
    let mut handlers =
        crate::modules::host::handlers(&server.state.backend.modules.registry, id, &team_client)
            .unwrap();
    let hook = std::sync::Arc::new(hook);
    let received = hook.clone();
    handlers.register("host.hook", move |params, _, _| hook(params));
    handlers.register("host.received_frame", move |params, _, _| {
        received(json!({"frame":params}))
    });
    let (process, manifest) = server
        .state
        .backend
        .transport
        .runtime
        .block_on(ModuleProcess::start(
            command,
            root,
            handlers,
            test_timeout(Duration::from_secs(5)).duration(),
            None,
        ))
        .unwrap();
    let mut active =
        crate::modules::registry::ActiveModule::from_manifest(manifest, generation, &process, 0, 0)
            .unwrap();
    active.team_client = team_client;
    server
        .state
        .backend
        .modules
        .registry
        .claim(active.id.as_ref())
        .unwrap()
        .publish_v3(active, None, |_| process.authorize_callbacks())
        .unwrap();
    process
}

fn claim(value: Value) -> Value {
    json!({"status":"claimed","value":value})
}

fn project(credentials: Value) -> Value {
    claim(
        json!({"credentials":credentials, "permissions":{(SHARED):{"available":true,"reset_allowed":true}}}),
    )
}

fn allow() -> Value {
    claim(json!({"decision":"allow","usage_attachment":null}))
}

#[test]
fn project_accounts_continues_after_a_non_team_protocol_error() {
    let case = Case::new(project(json!({"selected":SHARED})), allow());
    let contributor = install_hooks(
        &case.server,
        case._root.path(),
        "aaa",
        json!({"status":"invalid"}),
        Value::Null,
        |_| Ok(Value::Null),
    );
    let state = &case.server.state;
    let config = state.backend.configuration.snapshot().unwrap();
    let projected = crate::modules::module_policy(state)
        .account_projection(&config)
        .unwrap();
    assert_eq!(
        projected.effective["_emp_team_permissions"][SHARED]["available"],
        true
    );
    let events = crate::tests::internal_events_contract::flushed_journal(case._root.path(), state);
    assert!(
        events
            .iter()
            .any(|event| event["event"] == "module_hook_failed"
                && event["fields"]["module_id"] == "aaa"
                && event["fields"]["reason"] == "InvalidReply"),
        "{events:?}"
    );
    case.close();
    drop(contributor);
}

#[test]
fn account_projection_obeys_the_parent_deadline() {
    let (root, server) = image_server("http://127.0.0.1:1");
    let (sent, events) = mpsc::channel();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        json!("block"),
        allow(),
        move |event| {
            sent.send(event).unwrap();
            Ok(Value::Null)
        },
    );
    let state = &server.state;
    let deadline = std::time::Instant::now() + HookPhase::ProjectAccounts.local_budget() / 5;
    let policy = crate::modules::module_policy(state);
    let hooks = policy.call_hooks(None, None);
    let result = state.backend.transport.runtime.block_on(
        policy.refresh_target_until(
            "selected",
            crate::modules::AccessContext::default()
                .with_hooks(&hooks)
                .with_deadline(Some(deadline)),
        ),
    );
    let finished = std::time::Instant::now();
    let budget = test_timeout(Duration::from_secs(5)).duration();
    assert_eq!(
        events.recv_timeout(budget).unwrap()["method"],
        HookPhase::ProjectAccounts.method()
    );
    assert_eq!(
        events.recv_timeout(budget).unwrap()["frame"][0],
        "$/cancelRequest"
    );
    team.connection()
        .call("module.release", Value::Null, budget)
        .unwrap();
    assert_eq!(
        result
            .err()
            .expect("projection exceeded the request deadline")
            .status,
        504
    );
    let late_by = finished.saturating_duration_since(deadline);
    assert!(
        late_by.as_millis() < SCHEDULING_MARGIN_MS,
        "{late_by:?} past the parent deadline"
    );
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn refresh_cancellation_preserves_an_admitted_team_ack() {
    let (root, server) =
        image_server_with("http://127.0.0.1:1", "missing-test-codex", |root, _| {
            seed_profile(root, json!([]), json!({}));
        });
    let event = "cancelled-refresh";
    let scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
    let state = &server.state;
    let ledger = &state.backend.usage.ledger;
    ledger
        .record_completion(
            &json!({"route":"responses","attempts":1,"request_id":event,"observation_id":event,
            "upstream_model":"demo/model","team_usage":{"scope":scope,"share":SHARE}}),
            2.0,
            1.0,
            2.0,
        )
        .unwrap();
    let (cancelled, received_cancel) = mpsc::channel();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        claim(json!({"credentials":{},"permissions":{}})),
        json!({"ack_refresh":event}),
        move |event| {
            if event["frame"][0] == "$/cancelRequest" {
                cancelled.send(()).unwrap();
            }
            Ok(allow())
        },
    );
    let (writing, began) = tokio::sync::oneshot::channel();
    let (release, pending) = mpsc::channel();
    let budget = test_timeout(Duration::from_secs(5)).duration();
    *state
        .backend
        .modules
        .registry
        .probes
        .before_team_host_write
        .lock()
        .unwrap() = Some(Box::new(move || {
        writing.send(()).unwrap();
        pending.recv_timeout(budget).unwrap();
    }));
    state.backend.transport.runtime.block_on(async {
        let (mut sender, receiver) = tokio::sync::oneshot::channel();
        let mut cancel = crate::server::disconnect::UpstreamCancel::Response(&mut sender);
        let headers = Default::default();
        let policy = crate::modules::module_policy(state);
        let refresh = policy.refresh_target_until(
            "selected",
            crate::modules::AccessContext::new(&headers, Some(&mut cancel)),
        );
        tokio::pin!(refresh);
        tokio::select! {
            writing = tokio::time::timeout(budget, began) => writing.unwrap().unwrap(),
            _ = &mut refresh => panic!("refresh finished before the ACK entered Core"),
        }
        drop(receiver);
        assert_eq!(
            tokio::time::timeout(budget, refresh)
                .await
                .unwrap()
                .err()
                .expect("client disconnected")
                .status,
            499
        );
    });
    received_cancel.recv_timeout(budget).unwrap();
    let claim = state.backend.modules.registry.claim("team").unwrap();
    let drain = claim.pause().unwrap();
    assert_eq!(drain.wait(std::time::Instant::now()), Err("module_busy"));
    release.send(()).unwrap();
    drain.wait(std::time::Instant::now() + budget).unwrap();
    assert!(ledger.team_events(&scope).unwrap().is_empty());
    drop(drain);
    drop(claim);
    server.shutdown().unwrap();
    drop(team);
}

fn deny() -> Value {
    claim(
        json!({"decision":"deny","error":{"status":403,"code":"workspace_fast_forbidden","message":"Your team administrator has not enabled Fast for you."}}),
    )
}

#[test]
fn api3_routes_responses_websocket_and_images_with_projected_credentials() {
    let case = Case::new(project(json!({"selected":SHARED})), allow());
    let public = request(
        &case.server,
        "/api/config",
        &[&session_header(&case.server)],
    );
    assert!(public.starts_with("HTTP/1.1 200"), "{public}");
    let public: Value = serde_json::from_str(public.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(public["accounts"][0]["credential_source"], "team");
    assert_eq!(public["accounts"][1]["team_reset_allowed"], true);
    assert!(public.get("_emp_team_permissions").is_none());
    let response = case.response("priority");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let calls = [
        ("responses", "priority", case.upstream.next()),
        ("websocket", "ultrafast", {
            select_turn_with_tier(
                &case.server,
                "selected/gpt-6.1-sol",
                "ws-projected-turn",
                true,
                Some("ultrafast"),
            );
            case.upstream.next()
        }),
        ("images", "fast", {
            let response = case.post(
                "/v1/images/generations",
                json!({"model":"gpt-image-2","prompt":"fixture","service_tier":"fast"}),
                &["x-codex-image-turn-id: projected-turn"],
            );
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            case.upstream.next()
        }),
    ];
    for (operation, tier, wire) in calls {
        let facts = case.next_facts(operation);
        assert_eq!(wire.headers["authorization"], "Bearer other-fixture");
        assert_eq!(facts["selected_account"], "selected");
        assert_eq!(facts["credential_source"]["id"], SHARED);
        assert_eq!(
            facts["credential_source"]["identity"],
            emp_state::accounts::account_auth_identity(
                &json!({"tokens":{"access_token":"other-fixture","account_id":"other-owner"}})
            )
        );
        assert_eq!(facts["forwarded_tier"], wire.body["service_tier"]);
        assert_eq!(facts["forwarded_tier"].as_str().unwrap_or_default(), tier);
    }
    case.close();
}

#[test]
fn shared_expiry_matches_account_and_refresh_results() {
    for (expired, code) in [
        (false, "team_login_expired"),
        (true, "team_shared_login_expired"),
    ] {
        let case = Case::with_config(
            claim(
                json!({"credentials":{}, "permissions":{(SHARED):{"available":false,"reset_allowed":false}}}),
            ),
            allow(),
            |root, config| {
                config["accounts"][1]["credential_status"] = json!("valid");
                seed_profile(
                    root,
                    json!([]),
                    json!({(SHARED):{"workspace":WORKSPACE,"share":SHARE,"version":1,
                        "available":true,"expires_at":1,"expired":expired}}),
                );
            },
        );
        for path in ["/api/config", "/api/accounts"] {
            let response = request(&case.server, path, &[&session_header(&case.server)]);
            let body = crate::tests::catalog_api_contract::parsed_body(&response);
            let account = body["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == SHARED)
                .unwrap();
            assert_eq!(account["credential_status"], "invalid");
            assert_eq!(account["team_login_issue"], code);
        }
        for action in ["models/refresh", "quota"] {
            let response = case.post(&format!("/api/accounts/{SHARED}/{action}"), json!({}), &[]);
            let body = crate::tests::catalog_api_contract::parsed_body(&response);
            assert_eq!(body["error"]["code"], code);
        }
        case.close();
    }
}

#[test]
fn api3_invalid_projection_rejects_the_whole_delta() {
    let case = Case::new(
        project(json!({"selected":SHARED,"unknown":SHARED})),
        allow(),
    );
    let response = case.response("priority");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let facts = case.next_facts("responses");
    assert_eq!(facts["credential_source"]["id"], "selected");
    assert_eq!(
        case.upstream.next().headers["authorization"],
        "Bearer selected-fixture"
    );
    let public = request(
        &case.server,
        "/api/config",
        &[&session_header(&case.server)],
    );
    let public: Value = serde_json::from_str(public.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(public["accounts"][1]["team_reset_allowed"], false);
    let refresh = case.post(&format!("/api/accounts/{SHARED}/quota"), json!({}), &[]);
    assert!(refresh.contains("quota_auth_required"), "{refresh}");
    assert!(
        case.facts.try_recv().is_err(),
        "the rolled-back share reached CheckAccess"
    );
    case.close();
}

#[test]
fn api3_denial_blocks_upstream_using_actual_credential_and_tier() {
    let case = Case::new(
        project(json!({"selected":SHARED})),
        json!({
            "expect":{"/credential_source/id":SHARED,"/forwarded_tier":"priority"},
            "matched":deny(),"other":allow()
        }),
    );
    let response = case.response("priority");
    assert!(
        response.starts_with("HTTP/1.1 403") && response.contains("workspace_fast_forbidden"),
        "{response}"
    );
    let facts = case.next_facts("responses");
    assert_eq!(facts["credential_source"]["id"], SHARED);
    assert!(case.upstream.observed.try_recv().is_err());
    case.close();
}

#[test]
fn api3_responses_reports_when_projection_hides_the_requested_share() {
    let case = Case::new(claim(json!({"permissions":{},"credentials":{}})), allow());
    let reply = case.post(
        "/v1/responses",
        json!({"model":"other/gpt-6.1-sol","input":[]}),
        &[],
    );
    assert!(
        reply.starts_with("HTTP/1.1 403") && reply.contains("workspace_permission_required"),
        "{reply}"
    );
    let mut config = case
        .server
        .state
        .backend
        .configuration
        .test_config()
        .lock()
        .unwrap();
    config["accounts"][0]["enabled"] = false.into();
    drop(config);
    let reply = case.response("default");
    assert!(
        reply.starts_with("HTTP/1.1 503") && reply.contains("upstream_5xx"),
        "{reply}"
    );
    assert!(case.upstream.observed.try_recv().is_err());
    case.close();
}

#[test]
fn auto_review_reports_only_projected_subscription_denials_as_permission_required() {
    let case = Case::new(claim(json!({"permissions":{},"credentials":{}})), allow());
    std::fs::remove_file(&case.server.state.backend.codex.auth_path).unwrap();
    let configuration = &case.server.state.backend.configuration;
    {
        let mut config = configuration.test_config().lock().unwrap();
        config["accounts"]
            .as_array_mut()
            .unwrap()
            .retain(|account| account["id"] == SHARED);
        std::fs::write(
            config["native_catalog_path"].as_str().unwrap(),
            br#"{"models":[{"slug":"codex-auto-review","supported_in_api":true}]}"#,
        )
        .unwrap();
        assert!(
            crate::services::auto_review::resolve_auto_review_route(
                &case.server.state,
                &config,
                "codex-auto-review"
            )
            .unwrap()
            .is_ok()
        );
    }
    let review = || {
        case.post(
            "/v1/responses",
            json!({"model":"codex-auto-review","input":"review"}),
            &[],
        )
    };
    let revoked = review();
    assert!(
        revoked.starts_with("HTTP/1.1 403") && revoked.contains("workspace_permission_required"),
        "{revoked}"
    );
    configuration.test_config().lock().unwrap()["accounts"] = json!([]);
    let unavailable = review();
    assert!(
        unavailable.starts_with("HTTP/1.1 503") && unavailable.contains("Free and Go are excluded"),
        "{unavailable}"
    );
    assert!(case.upstream.observed.try_recv().is_err());
    case.close();
}

#[test]
fn api3_access_hook_fails_closed_on_bad_reply_or_disconnection() {
    for check in [claim(json!([true])), json!("disconnect")] {
        let case = Case::new(project(json!({"selected":SHARED})), check);
        let response = case.response("priority");
        assert!(
            response.starts_with("HTTP/1.1 503")
                && response.contains("workspace_budget_unavailable"),
            "{response}"
        );
        case.next_facts("responses");
        assert!(case.upstream.observed.try_recv().is_err());
        case.close();
    }
}

#[test]
fn api3_access_uses_the_parent_deadline_and_cancels_the_hook() {
    let case = Case::new(project(json!({"selected":SHARED})), json!("block"));
    let state = &case.server.state;
    let deadline = std::time::Instant::now() + test_timeout(Duration::from_secs(1)).duration();
    let error = crate::modules::module_policy(state)
        .account_access(
            crate::modules::AccessOperation::Search,
            "codex-native",
            &Value::Null,
            None,
            crate::modules::AccessContext::default().with_deadline(Some(deadline)),
        )
        .unwrap_err();
    assert_eq!(error.body["error"]["code"], "workspace_budget_unavailable");
    case.next_facts("search");
    let connection = case.process.connection();
    connection
        .call(
            "module.release",
            Value::Null,
            test_timeout(Duration::from_secs(5)).duration(),
        )
        .unwrap();
    let cancelled = case
        .facts
        .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
        .unwrap();
    assert_eq!(cancelled, true);
    case.close();
}

#[test]
fn api3_migration_requires_team_even_when_another_module_allows() {
    for team in [
        claim(
            json!({"decision":"deny","error":{"status":403,"code":"workspace_migration_permission_required","message":"Service migration requires a team administrator"}}),
        ),
        json!({"status":"declined"}),
    ] {
        let case = Case::new(project(json!({})), team);
        let guard = install_hooks(
            &case.server,
            case._root.path(),
            "aaa",
            Value::Null,
            allow(),
            |_| Ok(Value::Null),
        );
        let confirm = case.post("/api/migration/export/confirm", json!({}), &[]);
        assert!(confirm.starts_with("HTTP/1.1 403"), "{confirm}");
        case.next_facts("migration");
        case.close();
        drop(guard);
    }
}

#[test]
fn api3_search_rejects_revoked_projection_without_forwarding_the_caller_token() {
    let case = Case::new(
        project(json!({"selected":SHARED,"unknown":SHARED})),
        allow(),
    );
    let state = &case.server.state;
    std::fs::remove_file(&state.backend.codex.auth_path).unwrap();
    {
        let mut config = state.backend.configuration.test_config().lock().unwrap();
        config["accounts"][0]["enabled"] = false.into();
        config["subscription_search"]["enabled"] = true.into();
    }
    let reply = case.post(
        "/v1/alpha/search",
        json!({"query":"fixture"}),
        &["Authorization: Bearer caller-fixture"],
    );
    assert!(
        reply.starts_with("HTTP/1.1 503") && reply.contains("subscription_required"),
        "{reply}"
    );
    assert!(case.upstream.observed.try_recv().is_err());
    case.close();
}

#[test]
fn api3_buffered_responses_accepts_an_http_write_half_close() {
    let case = Case::new(project(json!({"selected":SHARED})), allow());
    let socket = TcpStream::connect(case.server.local_addr()).unwrap();
    let mut io = Deadline::after(test_timeout(Duration::from_secs(5))).io(&socket);
    let body = br#"{"model":"selected/gpt-6.1-sol","input":[],"stream":false}"#;
    write!(io, "POST /v1/responses HTTP/1.1\r\nHost: {}\r\n{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", case.server.local_addr(), session_header(&case.server), body.len()).unwrap();
    io.write_all(body).unwrap();
    socket.shutdown(std::net::Shutdown::Write).unwrap();
    let mut response = String::new();
    io.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert_eq!(
        case.upstream.next().headers["authorization"],
        "Bearer other-fixture"
    );
    case.close();
}

#[test]
fn api3_buffered_responses_candidate_uses_request_deadline() {
    let upstream = ImageUpstream::start(200);
    let client = emp_transport::HttpClient::new(emp_transport::HttpClientPolicy::new(
        emp_transport::ProxyPolicy::default(),
        emp_transport::TimeoutPolicy {
            non_stream_wall_clock: test_timeout(Duration::from_secs(1)).duration(),
            ..Default::default()
        },
    ))
    .unwrap();
    let (root, server) = image_server_with_client(
        &upstream.base_url(),
        "missing-test-codex",
        Some(client),
        |root, config| {
            crate::tests::install_planners(root, &["aggregate"]);
            config["model_groups"] = json!([{"id":"auto/fixture","name":"Fixture","policy":"priority",
                "sources":["selected/gpt-6.1-sol","other/gpt-6.1-sol"]}]);
        },
    );
    let (sent, observed) = mpsc::channel();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        Value::Null,
        json!("block"),
        move |params| {
            if params["params"]["input"]["operation"] == "candidate" {
                sent.send(()).unwrap();
            }
            Ok(Value::Null)
        },
    );
    let reply = post(
        &server,
        "/v1/responses",
        br#"{"model":"auto/fixture","input":[]}"#,
        &[&session_header(&server), "session-id: deadline"],
    );
    assert!(reply.starts_with("HTTP/1.1 504"), "{reply}");
    let budget = test_timeout(Duration::from_secs(5)).duration();
    observed.recv_timeout(budget).unwrap();
    team.connection()
        .call("module.release", Value::Null, budget)
        .unwrap();
    assert!(upstream.observed.try_recv().is_err());
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn buffered_responses_bounds_the_aggregate_plan_by_its_parent_deadline() {
    let upstream = ImageUpstream::start(200);
    let (root, server) = image_server_with_client(
        &upstream.base_url(),
        "missing-test-codex",
        Some(short_buffered_client()),
        |_, config| {
            config["model_groups"] = json!([{
                "id":"auto/fixture","name":"Fixture","policy":"priority",
                "sources":["selected/gpt-6.1-sol","other/gpt-6.1-sol"]
            }])
        },
    );
    let (entered, planned) = mpsc::channel();
    let planner = install_contract(
        &server,
        root.path(),
        "aggregate",
        1,
        json!([{"type":"aggregate_plan"}]),
        json!({"module.aggregate.plan":"block"}),
        move |request| {
            if request["method"] == "module.aggregate.plan" {
                entered.send(()).unwrap();
            }
            Ok(Value::Null)
        },
    );
    let started = std::time::Instant::now();
    let reply = post(
        &server,
        "/v1/responses",
        br#"{"model":"auto/fixture","input":[]}"#,
        &[&session_header(&server), "session-id: deadline"],
    );
    let elapsed = started.elapsed();
    let budget = test_timeout(Duration::from_secs(5)).duration();
    planner
        .connection()
        .call("module.release", Value::Null, budget)
        .unwrap();
    planned.recv_timeout(budget).unwrap();
    assert!(
        reply.starts_with("HTTP/1.1 504") && elapsed < Duration::from_secs(4),
        "{elapsed:?} {reply}"
    );
    assert!(upstream.observed.try_recv().is_err());
    server.shutdown().unwrap();
}

fn short_buffered_client() -> emp_transport::HttpClient {
    emp_transport::HttpClient::new(emp_transport::HttpClientPolicy::new(
        emp_transport::ProxyPolicy::default(),
        emp_transport::TimeoutPolicy {
            non_stream_wall_clock: Duration::from_secs(1),
            ..Default::default()
        },
    ))
    .unwrap()
}

#[test]
fn buffered_401_refresh_uses_the_remaining_request_deadline() {
    buffered_401_refresh_is_cancellable(false);
}

#[test]
fn buffered_401_refresh_never_retries_after_client_cancellation() {
    buffered_401_refresh_is_cancellable(true);
}

fn buffered_401_refresh_is_cancellable(disconnect: bool) {
    let upstream = OneShotUpstream::serve(2, |stream| {
        let body = br#"{"error":{"message":"expired"}}"#;
        let _ = write!(
            stream,
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(body);
    });
    let (root, server) = image_server_with_client(
        &upstream.base_url(),
        "missing-test-codex",
        (!disconnect).then(short_buffered_client),
        |_, config| config["accounts"][0]["credential_source"] = json!("emp_login"),
    );
    let (sent, observed) = mpsc::channel();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        project(json!({})),
        json!({"block_operation":"refresh"}),
        move |request| {
            if request["params"]["input"]["operation"] == "refresh"
                || request["frame"][0] == "$/cancelRequest"
            {
                sent.send(request).unwrap();
            }
            Ok(Value::Null)
        },
    );
    let wait = test_timeout(Duration::from_secs(5)).duration();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let state = server.state.clone();
    let worker = Observation::spawn(move |probe| {
        probe.observe(|_| {
            let state = &state;
            let deadline = crate::services::native::buffered_deadline(state);
            let prepared = crate::services::request_preparation::prepare_request(
                state,
                json!({"model":"selected/gpt-6.1-sol","input":[],"stream":false}),
                crate::services::request_preparation::RequestOperation::Responses,
                crate::modules::AccessContext::default().with_deadline(Some(deadline)),
            )
            .unwrap();
            let mut sender = sender;
            let mut cancel = crate::server::disconnect::UpstreamCancel::Response(&mut sender);
            crate::services::native::buffered(
                state,
                &prepared.route,
                &prepared.config,
                &prepared.body,
                (&Default::default(), &prepared.hooks),
                false,
                (deadline, Some(&mut cancel)),
            )
        });
    });
    let completion = worker.begin(
        Deadline::after(test_timeout(Duration::from_secs(12))),
        "buffered request completion",
    );
    let refresh = observed.recv_timeout(wait);
    if disconnect {
        drop(receiver);
    }
    let cancelled = observed.recv_timeout(wait);
    team.connection()
        .call("module.release", Value::Null, wait)
        .unwrap();
    assert_eq!(refresh.unwrap()["params"]["input"]["operation"], "refresh");
    assert_eq!(
        upstream.observed().1["authorization"],
        "Bearer selected-fixture"
    );
    assert_eq!(cancelled.unwrap()["frame"][0], "$/cancelRequest");
    let result = completion.wait().unwrap();
    if disconnect {
        assert!(result.is_none(), "cancelled client received a result");
    } else {
        assert_eq!(result.unwrap().err().expect("expired refresh").status, 504);
    }
    server.shutdown().unwrap();
    assert!(upstream.observed.try_recv().is_err());
}

#[test]
fn buffered_401_refresh_stops_when_team_arrives_after_the_request_snapshot() {
    let upstream = OneShotUpstream::serve(2, |stream| {
        let body = br#"{"error":{"message":"expired"}}"#;
        let _ = write!(
            stream,
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(body);
    });
    let (root, server) = image_server_with_client(
        &upstream.base_url(),
        "missing-test-codex",
        None,
        |_, config| config["accounts"][0]["credential_source"] = json!("emp_login"),
    );
    let state = &server.state;
    let deadline = crate::services::native::buffered_deadline(state);
    let prepared = crate::services::request_preparation::prepare_request(
        state,
        json!({"model":"selected/gpt-6.1-sol","input":[],"stream":false}),
        crate::services::request_preparation::RequestOperation::Responses,
        crate::modules::AccessContext::default().with_deadline(Some(deadline)),
    )
    .unwrap();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        project(json!({})),
        json!("host_reply"),
        |_| Ok(allow()),
    );
    let targeted = std::sync::Arc::new(AtomicBool::new(false));
    let observed = targeted.clone();
    *state
        .lifecycle
        .test_hooks
        .quota_target_checked
        .lock()
        .unwrap() = Some(Box::new(move || observed.store(true, Ordering::Release)));
    let result = crate::services::native::buffered(
        state,
        &prepared.route,
        &prepared.config,
        &prepared.body,
        (&Default::default(), &prepared.hooks),
        false,
        (deadline, None),
    )
    .expect("buffered result");
    assert_eq!(result.err().expect("the upstream 401 stands").status, 401);
    assert!(
        !targeted.load(Ordering::Acquire),
        "refresh used a projection from before Team was enabled"
    );
    assert_eq!(
        upstream.observed().1["authorization"],
        "Bearer selected-fixture"
    );
    server.shutdown().unwrap();
    drop(team);
    assert!(upstream.observed.try_recv().is_err());
}

#[test]
fn buffered_401_refresh_stops_when_team_leaves_before_the_first_401() {
    let (send_state, state_for_upstream) =
        mpsc::channel::<std::sync::Weak<crate::app::ServerState>>();
    let mut first = true;
    let upstream = OneShotUpstream::serve(2, move |stream| {
        if std::mem::take(&mut first) {
            let state = state_for_upstream
                .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
                .unwrap()
                .upgrade()
                .unwrap();
            state
                .backend
                .modules
                .registry
                .revoke(crate::modules::host::TEAM, 1);
        }
        let body = br#"{"error":{"message":"expired"}}"#;
        let _ = write!(
            stream,
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(body);
    });
    let (root, server) = image_server_with_client(
        &upstream.base_url(),
        "missing-test-codex",
        None,
        |_, config| config["accounts"][0]["credential_source"] = json!("emp_login"),
    );
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        project(json!({})),
        json!("host_reply"),
        |_| Ok(allow()),
    );
    let state = &server.state;
    send_state.send(std::sync::Arc::downgrade(state)).unwrap();
    let deadline = crate::services::native::buffered_deadline(state);
    let prepared = crate::services::request_preparation::prepare_request(
        state,
        json!({"model":"selected/gpt-6.1-sol","input":[],"stream":false}),
        crate::services::request_preparation::RequestOperation::Responses,
        crate::modules::AccessContext::default().with_deadline(Some(deadline)),
    )
    .unwrap();
    let (targeted, targets) = mpsc::channel();
    *state
        .lifecycle
        .test_hooks
        .quota_target_checked
        .lock()
        .unwrap() = Some(Box::new(move || targeted.send(()).unwrap()));
    let result = crate::services::native::buffered(
        state,
        &prepared.route,
        &prepared.config,
        &prepared.body,
        (&Default::default(), &prepared.hooks),
        false,
        (deadline, None),
    )
    .expect("buffered result");
    assert_eq!(result.err().expect("the upstream 401 stands").status, 401);
    assert!(
        targets.try_recv().is_err(),
        "refresh selected a target after Team was disabled"
    );
    assert_eq!(
        upstream.observed().1["authorization"],
        "Bearer selected-fixture"
    );
    server.shutdown().unwrap();
    drop(team);
    assert!(upstream.observed.try_recv().is_err());
}

#[test]
fn native_responses_and_compact_do_not_restart_an_elapsed_route_deadline() {
    use crate::services::{
        native,
        request_preparation::{RequestOperation, prepare_request},
    };

    let upstream = ImageUpstream::start(200);
    let (_root, server) = image_server(&upstream.base_url());
    let state = &server.state;
    for (operation, compact) in [
        (RequestOperation::Responses, false),
        (RequestOperation::Compact, true),
    ] {
        let deadline = std::time::Instant::now();
        let prepared = prepare_request(
            state,
            json!({"model":"selected/gpt-6.1-sol","input":[]}),
            operation,
            crate::modules::AccessContext::default(),
        )
        .unwrap();
        let result = native::buffered(
            state,
            &prepared.route,
            &prepared.config,
            &prepared.body,
            (&Default::default(), &prepared.hooks),
            compact,
            (deadline, None),
        )
        .unwrap();
        assert_eq!(result.err().expect("expired request").status, 504);
    }
    assert!(upstream.observed.try_recv().is_err());
    server.shutdown().unwrap();
}

#[test]
fn api3_realtime_fails_closed_when_team_leaves_after_preparation() {
    use crate::api::realtime::{RealtimeCall, prepare_call};

    let case = Case::with_config(project(json!({"selected":SHARED})), allow(), |root, _| {
        let auth: Value =
            serde_json::from_slice(&std::fs::read(root.join("codex/auth.json")).unwrap()).unwrap();
        seed_profile(
            root,
            json!([{"share":SHARE,"account_identity":emp_state::accounts::account_auth_identity(&auth)}]),
            json!({}),
        );
    });
    let state = &case.server.state;
    let call = prepare_call(
        state,
        Default::default(),
        RealtimeCall {
            sdp: "v=0\r\n".into(),
            session: json!({}),
        },
    )
    .unwrap_or_else(|reply| panic!("{}", String::from_utf8_lossy(&reply.encode())));
    state
        .backend
        .modules
        .registry
        .revoke(crate::modules::host::TEAM, 1);
    let reply = state
        .backend
        .transport
        .runtime
        .block_on(call.send(state))
        .into_http_response();
    assert_eq!(reply.status(), 403);
    let bytes = state
        .backend
        .transport
        .runtime
        .block_on(axum::body::to_bytes(reply.into_body(), 4096))
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "workspace_permission_required");
    assert!(case.facts.try_recv().is_err());
    assert!(case.upstream.observed.try_recv().is_err());
    case.close();
}

#[test]
fn api3_enable_integration_can_read_team_state_during_projection() {
    let upstream = ImageUpstream::start(200);
    let (root, server) = image_server(&upstream.base_url());
    let state = std::sync::Arc::downgrade(&server.state);
    let (sent, observed) = mpsc::channel();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        json!("host_state"),
        allow(),
        move |params| {
            if params["method"] == HookPhase::ProjectAccounts.method() {
                let state = state.upgrade().unwrap();
                sent.send(state.backend.configuration.test_config().try_lock().is_ok())
                    .unwrap();
            }
            Ok(Value::Null)
        },
    );
    let response = post(
        &server,
        "/api/integration/enable",
        br#"{"confirm_reload":true}"#,
        &[&session_header(&server)],
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        observed.try_recv().unwrap(),
        "integration held configuration during the Team callback"
    );
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn api3_websocket_aggregate_cancellation_reaches_a_blocked_candidate() {
    websocket_aggregate_cancellation(false);
}

#[test]
fn api3_websocket_eof_cancels_access_with_a_queued_turn() {
    websocket_aggregate_cancellation(true);
}

fn websocket_aggregate_cancellation(queue_next: bool) {
    let upstream = ImageUpstream::start(200);
    let (root, server) = image_server_with(
        &upstream.base_url(),
        "missing-test-codex",
        |root, config| {
            crate::tests::install_planners(root, &["aggregate"]);
            config["model_groups"] = json!([{"id":"auto/fixture","name":"Fixture","policy":"priority",
            "sources":["selected/gpt-6.1-sol","other/gpt-6.1-sol"]}]);
        },
    );
    let (sent, observed) = mpsc::channel();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        project(json!({})),
        json!("block"),
        move |params| {
            if params["params"]["input"]["operation"] == "candidate" {
                sent.send("candidate").unwrap();
            }
            if params["frame"][0] == "$/cancelRequest" {
                sent.send("cancel").unwrap();
            }
            Ok(Value::Null)
        },
    );
    let mut client = image_socket(&server);
    send_masked_websocket_text(
        &mut client,
        &json!({"type":"response.create","model":"auto/fixture",
        "input":[],"client_metadata":{"x-codex-turn-metadata":"{\"thread_id\":\"fixture-thread\"}"}}),
    );
    let budget = test_timeout(Duration::from_secs(5)).duration();
    assert_eq!(observed.recv_timeout(budget).unwrap(), "candidate");
    if queue_next {
        let (queued, is_queued) = mpsc::channel();
        *server
            .state
            .lifecycle
            .test_hooks
            .websocket_turn_queued
            .lock()
            .unwrap() = Some(Box::new(move || {
            queued.send(()).unwrap();
        }));
        send_masked_websocket_text(
            &mut client,
            &json!({"type":"response.create","model":"selected/gpt-6.1-sol","input":"next"}),
        );
        is_queued.recv_timeout(budget).unwrap();
    }
    drop(client);
    let cancelled = observed.recv_timeout(budget);
    team.connection()
        .call("module.release", Value::Null, budget)
        .unwrap();
    assert_eq!(cancelled.unwrap(), "cancel");
    assert!(upstream.observed.try_recv().is_err());
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn websocket_reader_stops_at_the_third_create_until_the_slot_opens() {
    let upstream = ImageUpstream::with_websocket(200, false);
    let (root, server) = image_server(&upstream.base_url());
    let (entered, wait_for_turn) = mpsc::channel();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        project(json!({})),
        json!("block"),
        move |params| {
            if params["method"] == HookPhase::CheckAccess.method() {
                let _ = entered.send(());
            }
            Ok(Value::Null)
        },
    );
    let budget = test_timeout(Duration::from_secs(5)).duration();
    let mut client = image_socket(&server);
    let create =
        |input| json!({"type":"response.create","model":"selected/gpt-6.1-sol","input":input});
    send_masked_websocket_text(&mut client, &create("first"));
    wait_for_turn.recv_timeout(budget).unwrap();
    for input in ["second", "third"] {
        let (queued, observed) = mpsc::channel();
        *server
            .state
            .lifecycle
            .test_hooks
            .websocket_turn_queued
            .lock()
            .unwrap() = Some(Box::new(move || {
            let _ = queued.send(());
        }));
        send_masked_websocket_text(&mut client, &create(input));
        observed.recv_timeout(budget).unwrap();
    }
    send_masked_websocket_text(
        &mut client,
        &json!({
            "type":"response.interrupt","response_id":"invalid","mode":"discard_partial_items"
        }),
    );
    let mut byte = [0];
    client.set_deadline(&Deadline::after(test_timeout(Duration::from_millis(200))));
    let premature = client.read(&mut byte);
    team.connection()
        .call("module.release", Value::Null, budget)
        .unwrap();
    assert!(
        premature.is_err_and(|error| matches!(
            error.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        )),
        "reader handled a frame after the third create",
    );
    drop(client);
    server.shutdown().unwrap();
}

#[test]
fn api3_websocket_preserves_queued_turns_in_order() {
    let upstream = ImageUpstream::start(200);
    let (root, server) = image_server(&upstream.base_url());
    let (sent, arrived) = mpsc::channel();
    let (release, waiting) = mpsc::channel();
    let waiting = std::sync::Mutex::new(Some(waiting));
    let budget = test_timeout(Duration::from_secs(5)).duration();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        project(json!({})),
        json!("host_reply"),
        move |params| {
            if params["params"]["input"]["operation"] == "websocket"
                && let Some(waiting) = waiting.lock().unwrap().take()
            {
                sent.send(()).unwrap();
                waiting.recv_timeout(budget).unwrap();
            }
            Ok(allow())
        },
    );
    let (queued, is_queued) = tokio::sync::oneshot::channel();
    *server
        .state
        .lifecycle
        .test_hooks
        .websocket_turn_queued
        .lock()
        .unwrap() = Some(Box::new(move || {
        let _ = queued.send(());
    }));
    let mut client = image_socket(&server);
    send_masked_websocket_text(
        &mut client,
        &json!({"type":"response.create","model":"selected/gpt-6.1-sol","input":"first"}),
    );
    arrived.recv_timeout(budget).unwrap();
    for input in ["second", "third"] {
        send_masked_websocket_text(
            &mut client,
            &json!({"type":"response.create","model":"selected/gpt-6.1-sol","input":input}),
        );
    }
    server.state.backend.transport.runtime.block_on(async {
        tokio::time::timeout(budget, is_queued)
            .await
            .unwrap()
            .unwrap();
    });
    release.send(()).unwrap();
    for expected in ["first", "second", "third"] {
        loop {
            let event = receive_websocket_json(&mut client);
            assert_ne!(event["type"], "error", "{event}");
            if event["type"] == "response.completed" {
                break;
            }
        }
        let call = upstream.next();
        assert!(
            call.body["input"].to_string().contains(expected),
            "{}",
            call.body
        );
    }
    drop(client);
    server.shutdown().unwrap();
    drop(team);
}

const WORKSPACE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MEMBER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const DEVICE: &str = "dddddddddddddddddddddddddddddddd";
const SHARE: &str = "1234567890abcdef1234567890abcdef";

fn seed_profile(root: &Path, grants: Value, imports: Value) {
    let directory = root.join("state");
    std::fs::create_dir_all(&directory).unwrap();
    let vault = emp_state::VaultStore::from_sources(None, &directory.join("master.key")).unwrap();
    let profile = json!({"device":DEVICE,"session":{"base":"http://127.0.0.1:1","token":"fixture",
        "identity":{"workspace":{"id":WORKSPACE},"member":{"id":MEMBER,"sync":true,"role":"member"},
        "native_usage":grants}},"imported":imports});
    vault
        .write_encrypted_json(&directory.join("team-profile.json"), &profile)
        .unwrap();
    std::fs::write(directory.join("team-device-id"), DEVICE).unwrap();
}

#[test]
fn api3_quota_refresh_reauthorizes_when_the_module_generation_changes_at_the_lock() {
    queued_quota_reauthorization(false);
}

#[test]
fn api3_quota_refresh_reauthorizes_after_a_profile_only_revocation() {
    queued_quota_reauthorization(true);
}

fn queued_quota_reauthorization(profile_change: bool) {
    use emp_modules::team_host::{CREDENTIALS_APPLY, STATE_READ};

    let (_script, codex) = super::super::http::rotating_codex_fixture();
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        codex.to_str().unwrap(),
        |root, config| {
            config["accounts"][1]["id"] = json!(SHARED);
            config["accounts"][1]["workspace_shared"] = true.into();
            seed_profile(
                root,
                json!([]),
                json!({(SHARED):{"workspace":WORKSPACE,"share":SHARE,"version":1,
            "available":true,"expires_at":4_102_444_800_i64}}),
            );
        },
    );
    let revoked = std::sync::Arc::new(AtomicBool::new(false));
    let observed_revocation = revoked.clone();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        project(json!({})),
        json!("host_reply"),
        move |_| {
            Ok(if observed_revocation.load(Ordering::Acquire) {
                deny()
            } else {
                allow()
            })
        },
    );
    let registry = &server.state.backend.modules.registry;
    let lock = crate::services::accounts::quota_refresh_lock(&server.state, SHARED).unwrap();
    let guard = lock.lock().unwrap();
    let budget = test_timeout(Duration::from_secs(5)).duration();
    let (checked, waiting) = tokio::sync::oneshot::channel();
    *server
        .state
        .lifecycle
        .test_hooks
        .quota_target_checked
        .lock()
        .unwrap() = Some(Box::new(move || {
        let _ = checked.send(());
    }));
    let response = std::thread::scope(|scope| {
        let client = scope.spawn(|| {
            post(
                &server,
                &format!("/api/accounts/{SHARED}/quota"),
                b"{}",
                &[&session_header(&server)],
            )
        });
        server.state.backend.transport.runtime.block_on(async {
            tokio::time::timeout(budget, waiting)
                .await
                .unwrap()
                .unwrap();
        });
        let replacement = if profile_change {
            let before = server.state.backend.configuration.snapshot().unwrap();
            let peer = team.connection();
            let view = peer
                .call(
                    "module.host_call",
                    json!({"method":STATE_READ,"params":null}),
                    budget,
                )
                .unwrap();
            let revoked_profile = peer.call("module.host_call", json!({"method":CREDENTIALS_APPLY,"params":{
                "expected_config":view["config_revision"],"expected_profile":view["revision"],
                "profile_update":{"session":view["profile"]["session"]},"changes":[{"change":"revoke","share_ref":SHARE}]
            }}), budget).unwrap();
            assert_ne!(revoked_profile["profile_revision"], view["revision"]);
            assert_eq!(
                before,
                server.state.backend.configuration.snapshot().unwrap()
            );
            revoked.store(true, Ordering::Release);
            None
        } else {
            registry.revoke("team", 1);
            Some(install_hooks_at_generation(
                &server,
                root.path(),
                "team",
                2,
                project(json!({})),
                deny(),
                |_| Ok(Value::Null),
            ))
        };
        drop(guard);
        let response = client.join().unwrap();
        drop(replacement);
        response
    });
    assert!(response.contains("quota_auth_required"), "{response}");
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn api3_catalog_refresh_persists_and_publishes_against_the_projected_owner() {
    let upstream = OneShotUpstream::start(
        json!({"models":[{"slug":"fixture-refreshed","display_name":"Fixture"}]}),
    );
    let executable_dir = emp_test_support::fixture_dir().unwrap();
    let executable = executable_dir.path().join("fake-codex");
    emp_test_support::write_executable(
        &executable,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 'codex-cli 0.150.0'; else exit 99; fi
"#,
    );
    let (root, server) = image_server_with(
        &upstream.base_url(),
        executable.to_str().unwrap(),
        |_, config| {
            config["accounts"][1]["id"] = json!(SHARED);
            config["accounts"][1]["workspace_shared"] = true.into();
        },
    );
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        project(json!({"selected":SHARED})),
        allow(),
        |_| Ok(Value::Null),
    );
    let session = session_header(&server);
    let reply = post(
        &server,
        "/api/accounts/selected/models/refresh",
        b"{}",
        &[&session],
    );
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    let (_, headers, _) = upstream.observed();
    assert_eq!(headers["authorization"], format!("Bearer {SHARED}-fixture"));
    let options = request(&server, "/api/accounts/selected/models", &[&session]);
    assert!(options.contains("fixture-refreshed"), "{options}");
    let catalog = std::fs::read_to_string(crate::services::catalog::generated_catalog_path(
        &server.state,
    ))
    .unwrap();
    assert!(catalog.contains("Selected/fixture-refreshed"), "{catalog}");
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn api3_new_call_does_not_reuse_a_rejected_calls_attachment() {
    let mut attempts = 0;
    let upstream = OneShotUpstream::serve(2, move |stream| {
        let first = attempts == 0;
        attempts += 1;
        let (status, body) = if first {
            (
                400,
                br#"{"error":{"message":"unknown field reasoning_effort"}}"#.as_slice(),
            )
        } else {
            (200, br#"{"id":"fixture","object":"response","status":"completed","model":"upstream","output":[],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}"#.as_slice())
        };
        write!(stream, "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", status_text(status), body.len()).unwrap();
        stream.write_all(body).unwrap();
    });
    let (root, server) =
        image_server_with(&upstream.base_url(), "missing-test-codex", |root, _| {
            seed_profile(root, json!([]), json!({}));
        });
    let scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
    let for_module = scope.clone();
    let hits = std::sync::atomic::AtomicUsize::new(0);
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        project(json!({})),
        json!("host_reply"),
        move |params| {
            if params["params"]["input"]["operation"] == "responses"
                && hits.fetch_add(1, Ordering::Relaxed) == 0
            {
                return Ok(claim(
                    json!({"decision":"allow","usage_attachment":{"scope":for_module,"share":SHARE}}),
                ));
            }
            Ok(allow())
        },
    );
    let reply = post(
        &server,
        "/v1/responses",
        br#"{"model":"selected/gpt-6.1-sol","input":[],"reasoning_effort":"low","stream":false}"#,
        &[&session_header(&server)],
    );
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    let ledger = &server.state.backend.usage.ledger;
    let first = ledger.team_events(&scope).unwrap();
    let reply = post(
        &server,
        "/v1/responses",
        br#"{"model":"selected/gpt-6.1-sol","input":[],"stream":false}"#,
        &[&session_header(&server)],
    );
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(upstream.observed().2.get("reasoning_effort").is_some());
    assert!(upstream.observed().2.get("reasoning_effort").is_none());
    assert_eq!(ledger.team_events(&scope).unwrap(), first);
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn api3_native_and_personal_subscription_grants_require_team_to_claim_access() {
    let upstream = ImageUpstream::start(200);
    let (root, server) = image_server_with(
        &upstream.base_url(),
        "missing-test-codex",
        |root, _| {
            let grants = ["native", "selected"].map(|account| {
            let auth = json!({"tokens":{"access_token":format!("{account}-fixture"),"account_id":format!("{account}-owner")}});
            json!({"share":SHARE,"account_identity":emp_state::accounts::account_auth_identity(&auth)})
        });
            seed_profile(root, json!(grants), json!({}));
        },
    );
    let outsider = install_hooks(&server, root.path(), "aaa", Value::Null, allow(), |_| {
        Ok(Value::Null)
    });
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        project(json!({})),
        json!({"status":"declined"}),
        |_| Ok(Value::Null),
    );
    for model in ["gpt-6.1-sol", "selected/gpt-6.1-sol"] {
        let body = json!({"model":model,"input":[],"stream":false});
        let response = post(
            &server,
            "/v1/responses",
            body.to_string().as_bytes(),
            &[&session_header(&server)],
        );
        assert!(
            response.starts_with("HTTP/1.1 403")
                && response.contains("workspace_permission_required"),
            "{response}"
        );
    }
    assert!(upstream.observed.try_recv().is_err());
    server.shutdown().unwrap();
    drop((outsider, team));
}
