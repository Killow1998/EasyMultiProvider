use super::{
    Emp, Observation, PROVIDER_KEY, Response, Upstream, Workspace, deadline, http, install, json,
    public_key, save, sideband, start, status, v2, v3,
};
use serde_json::Value;

const INFERENCE: &str = "/v1/decisions";
const DISCOVERY: &str = "/api/decisions/models";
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
fn s6b2_rejects_an_endpoint_outside_the_selected_origin() {
    let first = Upstream::start();
    let second = Upstream::start();
    let workspace = workspace(&first, &second, "first", true);
    let emp = launch(&workspace, Some("decision-origin"));
    let reply = http(
        emp.port,
        "POST",
        INFERENCE,
        &[
            ("Authorization", &public_key(&workspace)),
            ("Content-Type", "application/json"),
            ("X-EMP-Provider", "second"),
        ],
        b"{}",
    );
    assert_error(&reply, 400, "invalid_decision_url");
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

#[test]
fn s6b2_falls_back_if_either_advertised_method_is_missing() {
    for mode in ["decision-plan-missing", "decision-discovery-missing"] {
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
        assert_eq!(status(&emp, "decision")["active_revision"], api2["digest"]);
        assert_eq!(failed.read(&deadline()), None);
        let reply = emp.codex("POST", INFERENCE, Some(&json!({})));
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(second.next_forwarded().path, "/alpha/decisions");
        emp.stop();
    }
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
