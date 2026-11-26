use super::*;
use crate::modules::process::ModuleProcess;
use emp_modules::{manifest::HookPhase, peer::Handlers};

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
        let upstream = ImageUpstream::start(200);
        let (root, server) = image_server(&upstream.base_url());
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
        let project = HookPhase::ProjectAccounts.method();
        let access = HookPhase::CheckAccess.method();
        let mut command = crate::tests::module_process_contract::fixture("hooks");
        command.env("EMP_TEST_HOOK_MANIFEST", json!({
            "id":"team","module_version":"0.1.0","host_api":{"major":3,"min_minor":0},
            "contributions":[{"type":"hook","phase":"project_accounts"},{"type":"hook","phase":"check_access"}]
        }).to_string());
        command.env(
            "EMP_TEST_HOOK_BEHAVIORS",
            json!({(project):projection,(access):check}).to_string(),
        );
        let (sent, facts) = mpsc::channel();
        let mut handlers = Handlers::default();
        handlers.register("host.hook", move |params, _, _| {
            if params["method"] == access {
                sent.send(params["params"]["input"].clone()).unwrap();
            } else if params["method"] == "cancelled" {
                sent.send(params["params"].clone()).unwrap();
            }
            Ok(Value::Null)
        });
        let (process, manifest) = server
            .state
            .backend
            .transport
            .runtime
            .block_on(ModuleProcess::start(
                command,
                root.path(),
                handlers,
                test_timeout(Duration::from_secs(5)).duration(),
                None,
            ))
            .unwrap();
        server
            .state
            .backend
            .modules
            .registry
            .publish_for_test(manifest, 1, &process, 0, 0)
            .unwrap();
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
    assert!(
        public
            .get(crate::modules::team_hooks::PERMISSIONS)
            .is_none()
    );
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
    let facts = crate::modules::team_hooks::account_facts(
        state,
        emp_modules::team_hooks::AccessOperation::Search,
        "codex-native",
        &Value::Null,
        None,
    );
    let deadline = std::time::Instant::now() + test_timeout(Duration::from_secs(1)).duration();
    let error = state
        .backend
        .transport
        .runtime
        .block_on(crate::modules::team_hooks::check(
            state,
            facts,
            &Default::default(),
            Some(deadline),
        ))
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
