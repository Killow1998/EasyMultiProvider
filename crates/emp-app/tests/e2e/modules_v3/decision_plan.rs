use super::fixture::DECISION_PANEL_SOURCE;
use super::{
    Emp, Observation, PROVIDER_KEY, Response, Upstream, Workspace, change, deadline, http, install,
    json, public_key, save, sideband, start, status, v2, v3,
};
use crate::support::http::send_request;
use emp_test_support::Deadline;
use serde_json::Value;
use std::net::TcpStream;

const INFERENCE: &str = "/v1/decisions";
const DISCOVERY: &str = "/api/decisions/models";
const CONNECTION: &str = "/api/decisions/connection";
const TEAM_PROVIDER: &str = "team-0123456789abcdef0123456789abcdef";
const SECOND_KEY: &str = "decision-second-key";

fn workspace(first: &Upstream, second: &Upstream, default: &str, first_enabled: bool) -> Workspace {
    let workspace = Workspace::new();
    workspace.write_config(json!({
        "decision_provider":default,
        "providers":[
            {"id":"first","enabled":first_enabled,"base_url":first.base_url(),
             "protocol":"responses","auth_mode":"api_key","api_key":PROVIDER_KEY,
             "decision_api":{"protocol":"openrouter","model":"decision-model"}},
            {"id":"second","base_url":second.base_url(),
             "protocol":"responses","auth_mode":"api_key","api_key":SECOND_KEY,
             "decision_api":{"protocol":"openrouter","model":"decision-model"}}
        ]
    }));
    workspace
}

fn launch(workspace: &Workspace, mode: Option<&str>) -> Emp {
    let api2 = mode.is_none().then(|| v2(workspace, "decision", false));
    let api3 = mode.map(|mode| v3(workspace, "decision", mode));
    save(
        workspace,
        &json!({"decision":install(api2.as_ref(),api3.as_ref())}),
    );
    let side = sideband();
    let emp = start(workspace, &side, None, None);
    if let Some(artifact) = api3 {
        let _started = Observation::next(&side, &deadline());
        assert_eq!(
            status(&emp, "decision")["active_revision"],
            artifact["digest"]
        );
    }
    emp
}

fn assert_error(response: &Response, status: u16, code: &str) {
    assert_eq!(response.status, status, "{}", response.text());
    assert_eq!(
        response.json()["error"]["code"],
        code,
        "{}",
        response.text()
    );
}

#[test]
fn s6b2_uses_the_selected_key_and_the_shared_reply_and_ledger() {
    for mode in [None, Some("decision-plans")] {
        let first = Upstream::start();
        let second = Upstream::start();
        let workspace = workspace(&first, &second, "second", true);
        let emp = launch(&workspace, mode);
        let body = br#"{"usage":{"prompt_tokens":7,"completion_tokens":3}}"#;
        second.configure_with_headers(
            429,
            "application/problem+json",
            body.as_slice(),
            &[("Retry-After", "12")],
        );
        let reply = http(
            emp.port,
            "POST",
            if mode.is_some() {
                "/v1/systemone"
            } else {
                INFERENCE
            },
            &[
                ("Authorization", &public_key(&workspace)),
                ("Content-Type", "application/json"),
                ("TypeSafe-Danger-Zone-Images", "yes"),
                ("thread-id", "decision-parent"),
            ],
            b"{}",
        );
        assert_eq!(reply.status, 429, "{}", reply.text());
        assert_eq!(
            reply.header("Content-Type"),
            Some("application/problem+json")
        );
        assert_eq!(reply.header("Retry-After"), Some("12"));
        assert_eq!(reply.body, body);
        let forwarded = second.next_forwarded();
        assert_eq!(forwarded.method, "POST");
        assert_eq!(forwarded.path, "/alpha/decisions");
        assert_eq!(
            forwarded.headers["authorization"],
            format!("Bearer {SECOND_KEY}")
        );
        assert_eq!(forwarded.headers["typesafe-danger-zone-images"], "yes");
        assert_eq!(forwarded.body.unwrap()["model"], "decision-model");
        let calls = emp.get("/api/calls?start=0&end=4102444800").json();
        let records = calls["records"].as_array().unwrap();
        assert_eq!(records.len(), 1, "{calls}");
        let call = &records[0];
        assert_eq!(call["provider_id"], "second", "{call}");
        assert_eq!(call["model_id"], "decision-model", "{call}");
        assert_eq!(call["parent_thread_id"], "decision-parent", "{call}");
        assert_eq!(call["status"], 429, "{call}");
        first.assert_idle();
        second.assert_idle();
        emp.stop();
    }
}

#[test]
fn s6b2_rejects_plan_providers_outside_the_input_or_disabled() {
    for (enabled, mode, override_id) in [
        (true, Some("decision-outside"), None),
        (false, Some("decision-plans"), Some("first")),
        (false, None, Some("first")),
    ] {
        let first = Upstream::start();
        let second = Upstream::start();
        let workspace = workspace(&first, &second, "second", enabled);
        let emp = launch(&workspace, mode);
        let key = public_key(&workspace);
        let mut headers = vec![
            ("Authorization", key.as_str()),
            ("Content-Type", "application/json"),
        ];
        if let Some(id) = override_id {
            headers.push(("X-EMP-Provider", id));
        }
        let reply = http(emp.port, "POST", INFERENCE, &headers, b"{}");
        assert_error(&reply, 503, "invalid_module_reply");
        first.assert_idle();
        second.assert_idle();
        emp.stop();
    }
}

#[test]
fn s6b2_rejects_an_endpoint_that_names_a_host() {
    let first = Upstream::start();
    let second = Upstream::start();
    let workspace = workspace(&first, &second, "first", true);
    let emp = launch(&workspace, Some("decision-origin"));
    let key = public_key(&workspace);
    for selected in [Some("second"), None] {
        let mut headers = vec![
            ("Authorization", key.as_str()),
            ("Content-Type", "application/json"),
        ];
        headers.extend(selected.map(|id| ("X-EMP-Provider", id)));
        let reply = http(emp.port, "POST", INFERENCE, &headers, b"{}");
        assert_error(&reply, 400, "invalid_decision_url");
    }
    first.assert_idle();
    second.assert_idle();
    emp.stop();
}

#[test]
fn s6b2_leaves_all_three_posts_disabled_without_the_declaration() {
    let first = Upstream::start();
    let second = Upstream::start();
    let workspace = workspace(&first, &second, "second", true);
    let emp = launch(&workspace, Some("decision-undeclared"));
    for path in [INFERENCE, "/v1/systemone"] {
        assert_error(
            &emp.codex("POST", path, Some(&json!({}))),
            404,
            "module_disabled",
        );
    }
    assert_error(
        &emp.post(
            DISCOVERY,
            &json!({"provider":"second","protocol":"openrouter"}),
        ),
        404,
        "module_disabled",
    );
    assert_eq!(emp.get("/api/decisions/connection").status, 200);
    first.assert_idle();
    second.assert_idle();
    emp.stop();
}

fn assert_decision_fallback(mode: &str) {
    let first = Upstream::start();
    let second = Upstream::start();
    let workspace = workspace(&first, &second, "second", true);
    let api2 = v2(&workspace, "decision", false);
    let api3 = v3(&workspace, "decision", mode);
    save(
        &workspace,
        &json!({"decision":install(Some(&api2),Some(&api3))}),
    );
    let side = sideband();
    let emp = start(&workspace, &side, None, None);
    let mut failed = Observation::next(&side, &deadline());
    assert_eq!(
        status(&emp, "decision")["active_revision"],
        api2["digest"],
        "{mode}"
    );
    assert_eq!(failed.read(&deadline()), None);
    let reply = emp.codex("POST", INFERENCE, Some(&json!({})));
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(second.next_forwarded().path, "/alpha/decisions");
    emp.stop();
}

#[test]
fn s6b2_falls_back_if_either_advertised_method_is_missing() {
    for mode in ["decision-plan-missing", "decision-discovery-missing"] {
        assert_decision_fallback(mode);
    }
}

#[test]
fn decision_probe_rejects_a_success_plan_without_an_endpoint() {
    assert_decision_fallback("decision-api2-reply");
}

#[test]
fn decision_probe_rejects_positional_success_plans() {
    assert_decision_fallback("decision-positional-probe");
}

#[test]
fn decision_probe_rejects_positional_discovery_replies() {
    assert_decision_fallback("decision-discovery-array");
}

#[test]
fn s6b2_discovery_uses_the_shared_request_headers_limits_and_errors() {
    let mut legacy_error = None;
    for mode in [None, Some("decision-plans")] {
        let first = Upstream::start();
        let second = Upstream::start();
        let workspace = workspace(&first, &second, "second", true);
        let emp = launch(&workspace, mode);
        let input = json!({"provider":"second","protocol":"openrouter"});
        second.reply_json(&json!({
            "data":[{"id":"supported","architecture":{"output_modalities":["decisions"]}},
                    {"id":"chat","architecture":{"output_modalities":["text"]}}]
        }));
        let reply = emp.post(DISCOVERY, &input);
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(
            reply.json(),
            json!({"models":[{"id":"supported","name":"supported"}]})
        );
        for path in ["/v1/key", "/v1/models?output_modalities=decisions"] {
            let request = second.next_request();
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, path);
            assert_eq!(
                request.headers["authorization"],
                format!("Bearer {SECOND_KEY}")
            );
            assert_eq!(
                request.headers["user-agent"],
                concat!("EMP/", env!("CARGO_PKG_VERSION"))
            );
        }

        let mut oversized = vec![b' '; emp_router::discovery::MAX_DISCOVERY_BODY_BYTES + 1];
        oversized[..2].copy_from_slice(b"{}");
        second.configure(200, "application/json", oversized);
        let reply = emp.post(DISCOVERY, &input);
        assert_eq!(reply.status, 502, "{}", reply.text());
        let error: Value = reply.json()["error"].clone();
        assert_eq!(
            error["message"],
            "[EMP] provider discovery response exceeded its limit"
        );
        if let Some(legacy) = &legacy_error {
            assert_eq!(&error, legacy);
        } else {
            legacy_error = Some(error);
        }
        assert_eq!(second.next_request().path, "/v1/key");
        first.assert_idle();
        second.assert_idle();
        emp.stop();
    }
}

#[test]
fn disabling_published_v3_decision_does_not_expose_v2() {
    let first = Upstream::start();
    let second = Upstream::start();
    let workspace = workspace(&first, &second, "second", true);
    let api2 = v2(&workspace, "decision", false);
    let api3 = v3(&workspace, "decision", "decision-plans");
    save(
        &workspace,
        &json!({"decision":install(Some(&api2),Some(&api3))}),
    );
    let side = sideband();
    let emp = start(&workspace, &side, None, None);
    let _started = Observation::next(&side, &deadline());
    assert_eq!(status(&emp, "decision")["active_revision"], api3["digest"]);
    assert_eq!(emp.get(CONNECTION).status, 200);

    change(&emp, "decision", "disable", 200);
    assert_error(
        &emp.codex("POST", INFERENCE, Some(&json!({}))),
        404,
        "module_disabled",
    );
    assert_eq!(emp.get(CONNECTION).status, 404);
    assert!(!workspace.root.join("v2-decision.starts").exists());
    first.assert_idle();
    second.assert_idle();
}

fn start_gated_plan(workspace: &Workspace, wait: &Deadline) -> (Emp, Observation, TcpStream) {
    let artifact = v3(workspace, "decision", "decision-gated");
    save(
        workspace,
        &json!({"decision":install(None,Some(&artifact))}),
    );
    let side = sideband();
    let emp = start(workspace, &side, None, None);
    let mut control = Observation::next(&side, wait);
    let stream = send_request(
        emp.port,
        "POST",
        INFERENCE,
        &[
            ("Authorization", &public_key(workspace)),
            ("Content-Type", "application/json"),
        ],
        b"{}",
        wait,
    )
    .unwrap();
    assert_eq!(control.read(wait), Some(b'?'));
    (emp, control, stream)
}

#[test]
fn slow_decision_plan_allows_an_unrelated_connection() {
    let first = Upstream::start();
    let second = Upstream::start();
    let workspace = workspace(&first, &second, "second", true);
    let wait = deadline();
    let (emp, mut control, stream) = start_gated_plan(&workspace, &wait);
    assert_eq!(emp.get_before("/healthz", &wait).status, 200);
    control.send(b'!', &wait);
    let reply = Response::read_before(stream, &wait).unwrap();
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(second.next_forwarded().path, "/alpha/decisions");
}

#[test]
fn timed_out_decision_plan_returns_module_unresponsive() {
    let first = Upstream::start();
    let second = Upstream::start();
    let workspace = workspace(&first, &second, "second", true);
    let wait = deadline();
    let (_emp, mut control, stream) = start_gated_plan(&workspace, &wait);
    let reply = Response::read_before(stream, &wait).unwrap();
    control.send(b'!', &wait);
    assert_error(&reply, 503, "module_unresponsive");
    first.assert_idle();
    second.assert_idle();
}

#[test]
fn invalid_and_closed_decision_plan_replies_have_distinct_errors() {
    for (mode, default, code) in [
        (
            Some("decision-positional"),
            "second",
            "invalid_module_reply",
        ),
        (
            Some("decision-invalid-reply"),
            "second",
            "invalid_module_reply",
        ),
        (Some("decision-disconnect"), "second", "module_unresponsive"),
        (Some("decision-bad-frame"), "second", "module_unresponsive"),
        (None, "exit", "module_unresponsive"),
    ] {
        let first = Upstream::start();
        let second = Upstream::start();
        let workspace = workspace(&first, &second, default, true);
        let emp = launch(&workspace, mode);
        assert_error(&emp.codex("POST", INFERENCE, Some(&json!({}))), 503, code);
        first.assert_idle();
        second.assert_idle();
    }
}

#[test]
fn v3_decision_business_rejections_match_v2_without_upstream_calls() {
    for mode in [None, Some("decision-business-errors")] {
        let first = Upstream::start();
        let second = Upstream::start();
        let workspace = workspace(&first, &second, "second", false);
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(&workspace.config_path).unwrap()).unwrap();
        config["accounts"] =
            json!([{"id":TEAM_PROVIDER,"prefix":"shared","workspace_shared":true}]);
        config["providers"][0]["id"] = json!("disabled-service");
        workspace.write_config(config);
        let emp = launch(&workspace, mode);
        for (id, expected_status, expected_code, message) in [
            (
                "disabled-service",
                404,
                Value::Null,
                "Decision service is not enabled",
            ),
            (
                TEAM_PROVIDER,
                403,
                json!("workspace_decision_provider_denied"),
                "Decision requires a personal API service",
            ),
        ] {
            let reply = http(
                emp.port,
                "POST",
                INFERENCE,
                &[
                    ("Authorization", &public_key(&workspace)),
                    ("Content-Type", "application/json"),
                    ("X-EMP-Provider", id),
                ],
                b"{}",
            );
            assert_eq!(reply.status, expected_status, "{mode:?}: {}", reply.text());
            let error = &reply.json()["error"];
            assert_eq!(error["code"], expected_code);
            assert_eq!(error["message"], message);
        }
        first.assert_idle();
        second.assert_idle();
    }
}

#[test]
fn decision_panel_uses_the_active_worker_reply() {
    let first = Upstream::start();
    let second = Upstream::start();
    for (mode, status, body) in [
        ("decision-panel", 200, DECISION_PANEL_SOURCE),
        ("decision-empty-panel", 404, ""),
    ] {
        let workspace = workspace(&first, &second, "second", true);
        let emp = launch(&workspace, Some(mode));
        let panel = super::status(&emp, "decision")["ui"]["panel"].clone();
        assert_eq!(panel["format"], "esm");
        let asset = panel["url"].as_str().unwrap();
        let reply = emp.get(asset);
        assert_eq!(reply.status, status, "{mode}: {}", reply.text());
        assert_eq!(reply.body, body.as_bytes(), "{mode}");
        if status == 200 {
            assert_eq!(
                reply.header("Content-Type"),
                Some("text/javascript; charset=utf-8")
            );
            assert_eq!(reply.header("Cache-Control"), Some("no-store"));
            for stale in [
                asset.replace(panel["digest"].as_str().unwrap(), "old-digest"),
                asset.replace(
                    &format!("revision={}", panel["revision"].as_str().unwrap()),
                    "revision=old",
                ),
                asset.replace("panel=settings", "panel=old"),
                "/assets/module-decision.js".into(),
            ] {
                assert_eq!(emp.get(&stale).status, 404, "{stale}");
            }
            assert_eq!(
                http(
                    emp.port,
                    "GET",
                    asset,
                    &[("Origin", "http://foreign.invalid")],
                    b""
                )
                .status,
                404
            );
            change(&emp, "decision", "disable", 200);
            assert!(super::status(&emp, "decision")["ui"]["panel"].is_null());
            assert_eq!(emp.get(asset).status, 404);
        }
        emp.stop();
    }
}

#[test]
fn api3_handshake_rejects_classic_and_missing_panel_format() {
    for mode in ["decision-classic-panel", "decision-legacy-panel"] {
        let workspace = Workspace::new();
        let artifact = v3(&workspace, "decision", mode);
        save(
            &workspace,
            &json!({"decision":install(None, Some(&artifact))}),
        );
        let side = sideband();
        let emp = start(&workspace, &side, None, None);
        let _started = Observation::next(&side, &deadline());
        let row = status(&emp, "decision");
        assert_eq!(row["installed_version"], artifact["version"]);
        assert_eq!(row["active"], false, "{mode}: {row}");
        assert!(row["ui"]["panel"].is_null());
        emp.stop();
    }
}

#[test]
fn decision_discovery_filters_independently_of_the_key_check() {
    let first = Upstream::start();
    let second = Upstream::start();
    let workspace = workspace(&first, &second, "second", true);
    let emp = launch(&workspace, Some("decision-filter-only"));
    second.reply_json(&json!({"data":[
        {"id":"gpt-6-luna","architecture":{"output_modalities":["decisions"]}}
    ]}));
    for (protocol, path) in [
        ("openai", "/v1/models"),
        ("openrouter", "/v1/models?output_modalities=decisions"),
    ] {
        let reply = emp.post(DISCOVERY, &json!({"provider":"second","protocol":protocol}));
        assert_eq!(reply.status, 200, "{}", reply.text());
        let forwarded = second.next_request();
        assert_eq!(forwarded.method, "GET");
        assert_eq!(forwarded.path, path);
        assert_eq!(
            reply.json(),
            json!({"models":[{"id":"gpt-6-luna","name":"gpt-6-luna"}]})
        );
        second.assert_idle();
    }
}

#[test]
fn decision_runtime_rejects_positional_discovery_replies() {
    let first = Upstream::start();
    let second = Upstream::start();
    let workspace = workspace(&first, &second, "second", true);
    let emp = launch(&workspace, Some("decision-runtime-discovery-array"));
    second.reply_json(&json!({"data":[{"id":"gpt-6-luna"}]}));
    let reply = emp.post(
        DISCOVERY,
        &json!({"provider":"second","protocol":"openrouter"}),
    );
    assert_eq!(reply.status, 500, "{}", reply.text());
    second.assert_idle();
}
