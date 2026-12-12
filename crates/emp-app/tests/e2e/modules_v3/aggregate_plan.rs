use super::*;
use crate::support::NATIVE_TOKEN;

#[test]
fn aggregate_v3_resolves_only_declared_plans_with_known_distinct_owners() {
    for (mode, expected) in [
        ("aggregate-valid", None),
        ("aggregate-unknown", Some("auto/probe")),
        ("aggregate-duplicate-owner", Some("auto/probe")),
        ("aggregate-empty", Some("auto/probe")),
        ("aggregate-positional", Some("auto/probe")),
        (
            "aggregate-undeclared",
            Some("auto/probe: Aggregate Routing is disabled"),
        ),
    ] {
        let upstream = Upstream::start();
        upstream.reply_json(&json!({"id":"resp-aggregate","object":"response",
            "status":"completed","model":"upstream-model","output":[]}));
        let workspace = Workspace::new();
        workspace.write_config(json!({
            "providers":[
                {"id":"first","base_url":upstream.base_url(),"protocol":"responses","auth_mode":"api_key","api_key":"first-key"},
                {"id":"second","base_url":upstream.base_url(),"protocol":"responses","auth_mode":"api_key","api_key":"second-key"}
            ],
            "models":[
                {"id":"first/model","provider":"first","upstream_id":"upstream-model","enabled":true},
                {"id":"first/alias","provider":"first","upstream_id":"upstream-model","enabled":true},
                {"id":"second/model","provider":"second","upstream_id":"upstream-model","enabled":true}
            ],
            "model_groups":[{"id":"auto/probe","policy":"priority","sources":["first/model","first/alias","second/model"]}]
        }));
        let artifact = v3(&workspace, "aggregate", mode);
        save(
            &workspace,
            &json!({"aggregate":install(None, Some(&artifact))}),
        );
        let side = sideband();
        let emp = start(&workspace, &side, None, None);
        let _started = Observation::next(&side, &deadline());
        let active = status(&emp, "aggregate");
        assert_eq!(
            active["active_revision"], artifact["digest"],
            "{mode}: {active}"
        );
        let reply = http(
            emp.port,
            "POST",
            "/v1/responses",
            &[
                ("Authorization", &format!("Bearer {NATIVE_TOKEN}")),
                ("Content-Type", "application/json"),
                ("thread-id", "aggregate-fixture"),
            ],
            br#"{"model":"auto/probe","input":"plan fixture","stream":false}"#,
        );
        if let Some(expected) = expected {
            assert_eq!(reply.status, 503, "{mode}: {}", reply.text());
            assert_eq!(
                reply.json()["error"]["message"],
                format!(
                    "EMP 请求处理出错\n[EMP] provider for model is missing or disabled: {expected}"
                ),
                "{mode}"
            );
        } else {
            assert_eq!(reply.status, 200, "{mode}: {}", reply.text());
            assert_eq!(
                upstream.next_forwarded().headers["authorization"],
                "Bearer second-key"
            );
        }
        upstream.assert_idle();
        emp.stop();
    }
}

#[test]
fn aggregate_probe_rejects_positional_success_plans() {
    let workspace = Workspace::new();
    let artifact = v3(&workspace, "aggregate", "aggregate-positional-probe");
    save(
        &workspace,
        &json!({"aggregate":install(None, Some(&artifact))}),
    );
    let side = sideband();
    let emp = start(&workspace, &side, None, None);
    let _started = Observation::next(&side, &deadline());
    let active = status(&emp, "aggregate");
    assert_eq!(active["active"], false, "{active}");
    assert_eq!(active["error"], "incompatible_module", "{active}");
    emp.stop();
}
