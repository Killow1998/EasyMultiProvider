use crate::support::modules::{BuiltModule, Fault, ModuleEmp};
use crate::support::team::{Protocol, SHARED_MODEL, Team, denied, next_event, poll, report, team};
use serde_json::{Value, json};

fn import_personal_login(fixture: &Team, token: &str) {
    let response = fixture.devices[1].post(
        "/api/accounts/import",
        &json!({"id":"kept","name":"Original subscription","prefix":"kept",
        "auth_json":{"auth_mode":"chatgpt","tokens":{
            "access_token":token,"account_id":"m03-subscription",
            "refresh_token":"personal-refresh","id_token":"personal-id"
        }}}),
    );
    assert_eq!(response.status, 200, "{}", response.text());
}

fn reused_share(fixture: &Team) -> String {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let route = fixture.share();
    let mut claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(fixture.token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    claims["exp"] = json!(claims["exp"].as_i64().unwrap() - 3600);
    let older = format!("e30.{}.fixture", URL_SAFE_NO_PAD.encode(claims.to_string()));
    import_personal_login(fixture, &older);
    assert_eq!(
        team(&fixture.devices[1], "sync", json!({}), 200)["synced"],
        1
    );
    fixture.seed_subscription_catalog("kept");
    route
}

fn stop_reused_share(fixture: &Team) {
    let subscriptions = team(&fixture.devices[0], "subscriptions", json!({}), 200);
    let share = &subscriptions["subscriptions"][0];
    team(
        &fixture.devices[0],
        "review_service",
        json!({"id":share["share"],"version":1,"shared":false}),
        200,
    );
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_permission_refresh_revokes_reused_share() {
    permission_refresh_revokes_reused_share(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_permission_refresh_revokes_reused_share() {
    permission_refresh_revokes_reused_share(Protocol::Api3);
}

fn permission_refresh_revokes_reused_share(protocol: Protocol) {
    let fixture = Team::start(protocol);
    let old_route = reused_share(&fixture);
    let emp = &fixture.devices[1];
    let path = fixture.workspaces[1]
        .root
        .join("accounts/kept/auth.json.enc");
    let credential = std::fs::read(&path).unwrap();
    fixture.relay.old_status(true);
    stop_reused_share(&fixture);
    assert_eq!(
        team(emp, "status", json!({}), 200)["identity"]["member"]["sync"],
        true
    );
    assert_eq!(std::fs::read(&path).unwrap(), credential);
    fixture.relay.old_status(false);
    assert_eq!(
        team(emp, "status", json!({}), 200)["identity"]["member"]["sync"],
        true
    );
    denied(
        emp.responses(&json!({"model":old_route,"input":"revoked during status refresh"})),
        403,
        "workspace_permission_required",
    );
    fixture.subscription.assert_idle();
    assert!(
        !path.exists(),
        "status refresh must remove the shared credential"
    );
    let account = &report(emp, "/api/config")["accounts"][0];
    assert_eq!(account["id"], "kept");
    assert_ne!(account["workspace_shared"], true);
    import_personal_login(&fixture, &fixture.token);
    fixture.call(
        1,
        &old_route,
        "resp_m03_restored_status_route",
        &fixture.subscription,
    );
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_admin_requests_reset_for_reused_share() {
    admin_requests_reset_for_reused_share(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_admin_requests_reset_for_reused_share() {
    admin_requests_reset_for_reused_share(Protocol::Api3);
}

fn admin_requests_reset_for_reused_share(protocol: Protocol) {
    let fixture = Team::start(protocol);
    reused_share(&fixture);
    fixture.login(1, "deployment", "vps_admin");
    let emp = &fixture.devices[1];
    assert_eq!(
        report(emp, "/api/config")["accounts"][0]["team_reset_allowed"],
        true
    );
    let reset = emp.post(
        "/api/accounts/kept/quota-reset",
        &json!({"idempotency_key":"12345678-1234-4123-8123-123456789abc"}),
    );
    let audit = team(emp, "audit", json!({}), 200);
    assert_eq!(
        audit["entries"][0]["kind"],
        "reset_requested",
        "reset did not reach the VPS: HTTP {} {}",
        reset.status,
        reset.text(),
    );
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_catalog_restores_reimported_personal_login_after_restart() {
    let mut fixture = Team::start(Protocol::Api2);
    reused_share(&fixture);
    fixture.devices.pop().unwrap().stop();
    fixture
        .devices
        .push(fixture.release.start_emp(&fixture.workspaces[1]));
    let emp = &fixture.devices[1];
    emp.active(&fixture.current);
    let model = format!("Original subscription/{SHARED_MODEL}");
    let listed = || {
        let reply = emp.codex("GET", "/v1/models", None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == model)
    };
    assert!(
        listed(),
        "the shared login must have a model before withdrawal"
    );
    fixture.relay.old_status(true);
    stop_reused_share(&fixture);
    fixture.relay.old_status(false);
    team(emp, "sync", json!({}), 200);
    import_personal_login(&fixture, &fixture.token);
    fixture.seed_subscription_catalog("kept");
    assert!(
        listed(),
        "the restored personal model must reappear without a second restart"
    );
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_sync16b_preserves_account_and_classifies_shares() {
    sync16b_preserves_account_and_classifies_shares(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_sync16b_preserves_account_and_classifies_shares() {
    sync16b_preserves_account_and_classifies_shares(Protocol::Api3);
}

fn sync16b_preserves_account_and_classifies_shares(protocol: Protocol) {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use std::fs;

    let fixture = Team::start(protocol);
    let emp = &fixture.devices[1];
    let manager = &fixture.devices[0];
    let workspace = &fixture.workspaces[1];
    assert_eq!(report(emp, "/api/team/status")["joined"], true);
    let access = |enabled| {
        json!({"id":fixture.member,"role":"member","enabled":enabled,
        "publish":false,"sync":true})
    };
    team(manager, "member_access", access(false), 200);
    team(emp, "sync", json!({}), 401);
    let status = report(emp, "/api/team/status");
    assert_eq!(status["sign_in_required"], true);
    assert_eq!(status["recovery_required"], false);
    team(manager, "member_access", access(true), 200);
    fixture.login(1, "researcher", "member");
    assert_ne!(report(emp, "/api/team/status")["sign_in_required"], true);

    let old_route = fixture.share();
    let old_id = old_route.split_once('/').unwrap().0;
    let share = old_id.strip_prefix("team-").unwrap();
    let old_auth = workspace
        .root
        .join("accounts")
        .join(old_id)
        .join("auth.json.enc");
    let auth_path = workspace.root.join("accounts/kept/auth.json.enc");
    let rows = || -> Vec<Value> {
        let config: Value =
            serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
        config["accounts"].as_array().unwrap().clone()
    };
    let auth = |access_token: &str| {
        json!({"auth_mode":"chatgpt","tokens":{
            "access_token":access_token,"account_id":"m03-subscription",
            "refresh_token":"personal-refresh","id_token":"personal-id"
        }})
    };
    let import = |body: Value| {
        let response = emp.post("/api/accounts/import", &body);
        assert_eq!(response.status, 200, "{}", response.text());
    };
    import(
        json!({"id":"kept","name":"Original subscription","prefix":"kept",
        "model_context_windows":{SHARED_MODEL:192000},"auth_json":auth(&fixture.token)}),
    );
    let personal = fs::read(&auth_path).unwrap();
    assert_eq!(team(emp, "sync", json!({}), 200)["synced"], 1);
    assert_eq!(rows().len(), 1);
    assert_eq!(rows()[0]["id"], "kept");
    assert_ne!(rows()[0]["workspace_shared"], true);
    assert_eq!(fs::read(&auth_path).unwrap(), personal);
    assert!(!old_auth.exists());

    let mut claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(fixture.token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    claims["exp"] = json!(claims["exp"].as_i64().unwrap() - 172800);
    let older = format!("e30.{}.fixture", URL_SAFE_NO_PAD.encode(claims.to_string()));
    import(
        json!({"id":"kept","name":"Original subscription","prefix":"kept",
        "model_context_windows":{SHARED_MODEL:192000},"auth_json":auth(&older)}),
    );
    assert_eq!(team(emp, "sync", json!({}), 200)["synced"], 1);
    let kept = &rows()[0];
    assert_eq!(kept["id"], "kept");
    assert_eq!(kept["workspace_shared"], true);
    assert_eq!(kept["model_context_windows"][SHARED_MODEL], 192000);
    assert!(
        kept["route_names"]
            .as_array()
            .unwrap()
            .contains(&json!(old_id))
    );
    fixture.seed_subscription_catalog("kept");
    let request = fixture.call(
        1,
        &old_route,
        "resp_m03_preserved_route",
        &fixture.subscription,
    );
    assert_eq!(fixture.local_call(1, &request)["account_id"], "kept");
    fixture.usage(&fixture.member, 1);
    let profile = team(emp, "profile", json!({"member":fixture.member}), 200);
    let today = &profile["activity"][0];
    assert_eq!(today["requests"], 1);
    assert_eq!(today["input_tokens"], 7);
    assert_eq!(today["output_tokens"], 3);
    assert!(today.get("estimated_usd_nanos").is_some());

    let credential = fs::read(&auth_path).unwrap();
    assert_eq!(team(emp, "sync", json!({}), 200)["unchanged"], 1);
    assert_eq!(fs::read(&auth_path).unwrap(), credential);
    for snapshot in [
        json!({"shares":[]}),
        json!({"shares":[],"expired":[share],"invalid":[]}),
    ] {
        fixture.relay.share_snapshot(Some(snapshot));
        assert_eq!(team(emp, "sync", json!({}), 200)["expired"], 1);
        assert_eq!(fs::read(&auth_path).unwrap(), credential);
        let expired = &report(emp, "/api/accounts")["accounts"][0];
        assert_eq!(expired["id"], "kept");
        assert_eq!(expired["team_login_issue"], "team_shared_login_expired");
        assert_eq!(expired["credential_status"], "invalid");
        let settings = report(emp, "/api/config");
        let saved = emp.post("/api/config", &settings);
        assert_eq!(saved.status, 200, "{}", saved.text());
        assert_eq!(rows()[0]["enabled"], true);
        fixture.relay.share_snapshot(None);
        assert_eq!(team(emp, "sync", json!({}), 200)["synced"], 1);
        let renewed = &report(emp, "/api/accounts")["accounts"][0];
        assert!(renewed.get("team_login_issue").is_none());
        assert_ne!(renewed["credential_status"], "invalid");
        assert_eq!(renewed["enabled"], true);
    }

    team(
        manager,
        "review_service",
        json!({"id":share,"version":1,"shared":false}),
        200,
    );
    for snapshot in [
        json!({"shares":[{"id":"unreadable"}],"expired":[],"invalid":[]}),
        json!({"shares":[],"expired":[],"invalid":[share]}),
    ] {
        fixture.relay.share_snapshot(Some(snapshot));
        let result = team(emp, "sync", json!({}), 200);
        assert_eq!(result["invalid"], 1);
        assert!(result.get("removed").is_none());
        assert_eq!(fs::read(&auth_path).unwrap(), credential);
        assert_eq!(rows()[0]["workspace_shared"], true);
    }
    fixture.relay.share_snapshot(None);
    assert_eq!(team(emp, "sync", json!({}), 200)["removed"], 1);
    assert!(!auth_path.exists());
    denied(
        emp.responses(&json!({"model":old_route,"input":"revoked subscription"})),
        403,
        "workspace_permission_required",
    );
    fixture.subscription.assert_idle();
    let retained = &rows()[0];
    assert_eq!(retained["id"], "kept");
    assert_eq!(retained["auth_file"], "");
    assert_eq!(retained["route_names"], kept["route_names"]);
    import(json!({"name":"Original subscription","auth_json":auth(&fixture.token)}));
    assert_eq!(rows().len(), 1);
    assert_eq!(rows()[0]["id"], "kept");
    assert_eq!(rows()[0]["route_names"], kept["route_names"]);
    assert!(auth_path.is_file());
    assert_eq!(fixture.local_call(1, &request)["account_id"], "kept");
    team(
        manager,
        "review_service",
        json!({"id":share,"version":1,"shared":true}),
        200,
    );
    fixture.login(0, "deployment", "vps_admin");
    claims["exp"] = json!(claims["exp"].as_i64().unwrap() + 176400);
    let latest = format!("e30.{}.fixture", URL_SAFE_NO_PAD.encode(claims.to_string()));
    fs::write(
        fixture.workspaces[0].codex_home.join("auth.json"),
        auth(&latest).to_string(),
    )
    .unwrap();
    let next = team(manager, "publish", json!({}), 200);
    team(
        manager,
        "review_service",
        json!({"id":next["id"],"version":next["version"],"shared":true}),
        200,
    );
    assert_eq!(team(emp, "sync", json!({}), 200)["synced"], 1);
    assert_eq!(team(emp, "sync", json!({}), 200)["synced"], 0);
    assert_eq!(rows().len(), 1);
    let vault = emp_state::VaultStore::from_sources(None, &workspace.root.join("state/master.key"))
        .unwrap();
    let saved = vault.read_encrypted_json(&auth_path).unwrap();
    assert_eq!(saved["tokens"]["access_token"], latest);
    assert_eq!(saved["tokens"]["refresh_token"], "");
    assert!(!old_auth.exists());
    team(emp, "logout", json!({}), 200);
    assert!(!auth_path.exists());
    assert_eq!(rows()[0]["id"], "kept");
    assert_eq!(rows()[0]["route_names"], kept["route_names"]);
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_roles_require_enrollment_review_and_enforce_management_permissions() {
    roles_require_enrollment_review_and_enforce_management_permissions(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_roles_require_enrollment_review_and_enforce_management_permissions() {
    roles_require_enrollment_review_and_enforce_management_permissions(Protocol::Api3);
}

fn roles_require_enrollment_review_and_enforce_management_permissions(protocol: Protocol) {
    let fixture = Team::start(protocol);
    for (device, name, role, members_status, backup_status) in [
        (0, "deployment", "vps_admin", 200, 200),
        (0, "manager", "team_admin", 200, 403),
        (1, "researcher", "member", 403, 403),
    ] {
        fixture.login(device, name, role);
        let emp = &fixture.devices[device];
        team(emp, "list_members", json!({}), members_status);
        let backup = team(emp, "backup", json!({}), backup_status);
        if backup_status == 200 {
            assert_eq!(backup["format"], "emp-team-backup-v1");
            assert!(
                !backup["data"]
                    .as_str()
                    .expect("encrypted backup")
                    .is_empty()
            );
        }
        let promotion = json!({"id":fixture.member,"role":"team_admin",
            "publish":false,"sync":true,"enabled":true});
        let expected = if role == "vps_admin" { 200 } else { 403 };
        team(emp, "member_access", promotion, expected);
        if role == "vps_admin" {
            team(
                emp,
                "member_access",
                json!({"id":fixture.member,"role":"member",
                    "publish":false,"sync":true,"enabled":true}),
                200,
            );
        }
        if role == "member" {
            for action in ["issue_invite", "shared_services", "publish_source"] {
                let denied = team(emp, action, json!({}), 403);
                assert_eq!(denied["error"]["code"], "workspace_permission_required");
            }
        }
    }
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_two_devices_forward_shared_subscription_and_keep_personal_data_after_uninstall() {
    two_devices_forward_shared_subscription_and_keep_personal_data_after_uninstall(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_two_devices_forward_shared_subscription_and_keep_personal_data_after_uninstall() {
    two_devices_forward_shared_subscription_and_keep_personal_data_after_uninstall(Protocol::Api3);
}

fn two_devices_forward_shared_subscription_and_keep_personal_data_after_uninstall(
    protocol: Protocol,
) {
    let fixture = Team::start(protocol);
    let native_auth = std::fs::read(fixture.workspaces[1].codex_home.join("auth.json"))
        .expect("personal native credentials");
    let shared = fixture.share();
    let config = report(&fixture.devices[1], "/api/config");
    let account = config["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|row| row["prefix"] == shared.split('/').next().expect("route prefix"))
        .expect("shared account")["id"]
        .as_str()
        .expect("account ID")
        .to_owned();
    let first = fixture.call(1, &shared, "resp_m03_member", &fixture.subscription);
    let call = fixture.local_call(1, &first);
    assert_eq!(call["account_id"], account);
    assert_eq!(call["provider_id"], account);
    assert_eq!(call["session_id"], "resp_m03_member");
    assert_eq!(call["output_tokens"], 3);
    let row = fixture.usage(&fixture.member, 1);
    assert_eq!(row["input_tokens"], 7);
    assert_eq!(row["output_tokens"], 3);
    assert_eq!(row["models"][0]["model"], SHARED_MODEL);
    assert_eq!(fixture.usage(&fixture.manager, 0)["requests"], 0);
    let first_report = fixture.relay.next_report();
    assert_eq!(first_report.events.len(), 1);
    assert_eq!(first_report.inserted, 1);
    assert_eq!(
        first_report.events[0]["share"],
        account.trim_start_matches("team-")
    );

    fixture.login(0, "researcher", "member");
    assert_eq!(
        team(&fixture.devices[0], "sync", json!({}), 200)["skipped_native"],
        1
    );
    let second = fixture.call(
        0,
        SHARED_MODEL,
        "resp_m03_other_device",
        &fixture.subscription,
    );
    fixture.local_call(0, &second);
    let combined = fixture.usage(&fixture.member, 2);
    for emp in &fixture.devices {
        let usage = team(emp, "usage", json!({"period":"lifetime"}), 200);
        assert_eq!(
            usage["rows"].as_array().expect("member-only usage").len(),
            1
        );
        assert_eq!(usage["rows"][0], combined);
    }
    assert_eq!(combined["input_tokens"], 14);
    assert_eq!(combined["output_tokens"], 6);
    let second_report = fixture.relay.next_report();
    assert_eq!(second_report.events.len(), 1);
    assert_eq!(second_report.inserted, 1);
    assert_eq!(
        second_report.events[0]["share"],
        first_report.events[0]["share"]
    );
    assert_ne!(second_report.events[0]["id"], first_report.events[0]["id"]);

    let personal_request =
        fixture.call(1, "personal/model", "resp_m03_personal", &fixture.personal);
    let personal_call = fixture.local_call(1, &personal_request);
    assert_eq!(personal_call["provider_id"], "personal");
    assert!(personal_call["account_id"].is_null());
    let before = report(&fixture.devices[1], "/api/usage?start=0&end=4102444800");
    assert_eq!(before["totals"]["requests"], 2);
    let config = report(&fixture.devices[1], "/api/config");
    let personal = config["providers"]
        .as_array()
        .expect("providers")
        .iter()
        .find(|row| row["id"] == "personal")
        .expect("personal provider")
        .clone();
    let pid = fixture.devices[1].active(&fixture.current);
    fixture.devices[1].change("team", "disable");
    fixture.devices[1].assert_gone(pid);
    fixture.devices[1].change("team", "uninstall");
    assert!(fixture.devices[1].status("team")["installed_version"].is_null());
    let config = report(&fixture.devices[1], "/api/config");
    assert!(
        config["providers"]
            .as_array()
            .expect("providers")
            .contains(&personal)
    );
    assert!(
        !config["accounts"]
            .as_array()
            .expect("accounts")
            .iter()
            .any(|row| row["id"] == account)
    );
    assert_eq!(
        std::fs::read(fixture.workspaces[1].codex_home.join("auth.json"))
            .expect("personal native credentials after uninstall"),
        native_auth
    );
    let after = report(&fixture.devices[1], "/api/usage?start=0&end=4102444800");
    assert_eq!(after["totals"], before["totals"]);
    assert_eq!(fixture.local_call(1, &personal_request), personal_call);
    fixture.call(
        1,
        "personal/model",
        "resp_m03_personal_after_uninstall",
        &fixture.personal,
    );
    denied(
        fixture.devices[1].post("/api/team/sync", &json!({})),
        404,
        "module_disabled",
    );
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_offline_completion_retries_unacknowledged_usage_without_double_billing() {
    offline_completion_retries_unacknowledged_usage_without_double_billing(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_offline_completion_retries_unacknowledged_usage_without_double_billing() {
    offline_completion_retries_unacknowledged_usage_without_double_billing(Protocol::Api3);
}

fn offline_completion_retries_unacknowledged_usage_without_double_billing(protocol: Protocol) {
    let mut fixture = Team::start(protocol);
    let shared = fixture.share();
    let scope = fixture.member_scope(1);
    let (mut client, gate) = fixture.stream(&shared, "resp_m03_offline");
    fixture.server.stop();
    gate.finish();
    assert_eq!(
        next_event(&mut client, "response.completed")["response"]["id"],
        "resp_m03_offline"
    );
    client.stop_at_chunk_boundary().unwrap();
    let local = poll("offline completion in local ledger", |deadline| {
        let usage = crate::support::team::report_before(
            &fixture.devices[1],
            "/api/usage?start=0&end=4102444800",
            deadline,
        );
        (usage["totals"]["requests"] == 1).then_some(usage)
    });
    assert_eq!(local["totals"]["requests"], 1);
    let queued = fixture.outbox(1);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].0, scope);
    denied(
        fixture.devices[1].responses(&json!({"model":shared,"input":"offline admission"})),
        503,
        "workspace_budget_unavailable",
    );
    fixture.subscription.assert_idle();

    fixture.relay.drop_next_report_reply();
    fixture.server.restart();
    team(
        &fixture.devices[1],
        "usage",
        json!({"period":"lifetime"}),
        200,
    );
    let first = fixture.relay.next_report();
    assert_eq!(first.events, [queued[0].1.clone()]);
    assert_eq!(first.inserted, 1, "{first:?}");
    let row = fixture.usage(&fixture.member, 1);
    assert_eq!(row["input_tokens"], 7);
    team(
        &fixture.devices[1],
        "usage",
        json!({"period":"lifetime"}),
        200,
    );
    let replay = fixture.relay.next_report();
    assert_eq!(
        replay.events, first.events,
        "the same durable event must be retried"
    );
    assert_eq!(replay.inserted, 0, "server must deduplicate the replay");
    let final_usage = fixture.usage(&fixture.member, 1);
    for field in ["requests", "input_tokens", "output_tokens", "models"] {
        assert_eq!(final_usage[field], row[field], "replay changed {field}");
    }
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_budget_and_revocation_block_shared_requests_before_the_upstream() {
    budget_and_revocation_block_shared_requests_before_the_upstream(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_budget_and_revocation_block_shared_requests_before_the_upstream() {
    budget_and_revocation_block_shared_requests_before_the_upstream(Protocol::Api3);
}

fn budget_and_revocation_block_shared_requests_before_the_upstream(protocol: Protocol) {
    for (sync, enabled, sync_status) in [(false, true, 403), (true, false, 401)] {
        let fixture = Team::start(protocol);
        let shared = fixture.share();
        let emp = &fixture.devices[1];
        let client_alias = format!("manager/{SHARED_MODEL}");
        let catalog = || {
            let response = emp.codex("GET", "/v1/models?client_version=0.168.0", None);
            assert_eq!(response.status, 200, "{}", response.text());
            let etag = response
                .header("ETag")
                .expect("client catalog ETag")
                .to_owned();
            let models = response.json();
            assert_eq!(etag, emp_state::catalog_etag(&models).unwrap());
            (models, etag)
        };
        let before = catalog();
        assert!(
            before.0["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["slug"] == client_alias)
        );
        fixture.call(1, &shared, "resp_m03_before_revoke", &fixture.subscription);
        fixture.usage(&fixture.member, 1);
        team(
            &fixture.devices[0],
            "budget",
            json!({"member":fixture.member,"daily_usd_nanos":0}),
            200,
        );
        denied(
            fixture.devices[1].responses(&json!({"model":shared,"input":"over budget"})),
            403,
            "workspace_budget_reached",
        );
        fixture.subscription.assert_idle();
        team(
            &fixture.devices[0],
            "budget",
            json!({"member":fixture.member,"daily_usd_nanos":null}),
            200,
        );
        team(
            &fixture.devices[0],
            "member_access",
            json!({"id":fixture.member,"role":"member",
                "publish":false,"sync":sync,"enabled":enabled}),
            200,
        );
        if !enabled {
            denied(
                fixture.devices[1].responses(&json!({"model":shared,"input":"revoked member"})),
                403,
                "workspace_permission_required",
            );
        }
        let rejected = team(&fixture.devices[1], "sync", json!({}), sync_status);
        assert_eq!(
            rejected["error"]["code"],
            if enabled {
                "workspace_permission_required"
            } else {
                "workspace_login_required"
            }
        );
        let rejected =
            fixture.devices[1].responses(&json!({"model":shared,"input":"revoked route"}));
        eprintln!(
            "Team {protocol:?} sync={sync} enabled={enabled}: HTTP {} error {}",
            rejected.status,
            rejected.json()["error"]["code"]
        );
        denied(rejected, 403, "workspace_permission_required");
        fixture.assert_shared_model_listed(false);
        let (visible, etag) = catalog();
        assert!(
            !visible["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["slug"] == client_alias)
        );
        assert_ne!(etag, before.1);
        let config = report(emp, "/api/config");
        assert_eq!(
            config["catalog_models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["id"] == shared),
            protocol == Protocol::Api2,
        );
        let saved = emp.post("/api/config", &config);
        assert_eq!(saved.status, 200, "{}", saved.text());
        assert_eq!(saved.json()["catalog_models"], config["catalog_models"]);
        assert_eq!(catalog(), (visible, etag));
        fixture.subscription.assert_idle();
        fixture.call(
            1,
            "personal/model",
            "resp_m03_personal_after_revoke",
            &fixture.personal,
        );
        fixture.usage(&fixture.member, 1);
        fixture.stop();
    }
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_hot_update_switches_workers_and_delivers_each_usage_event_once() {
    let fixture = Team::start(Protocol::Api2);
    let shared = fixture.share();
    let emp = &fixture.devices[1];
    let next = BuiltModule::next("team");
    assert_ne!(next.version, fixture.current.version);
    assert_ne!(next.digest, fixture.current.digest);
    fixture.release.publish(&next, Fault::None);
    let offers = emp.post("/api/modules", &json!({"action":"check_updates"}));
    assert_eq!(offers.status, 200, "{}", offers.text());
    let offers = offers.json();
    let offer = offers["updates"]
        .as_array()
        .expect("updates")
        .iter()
        .find(|row| row["id"] == "team")
        .expect("higher-version Team offer");
    assert_eq!(offer["latest_version"], next.version);
    let old_pid = emp.active(&fixture.current);
    let other_pid = fixture.devices[0].active(&fixture.current);
    let core_pid = emp.pid();

    let (mut client, gate) = fixture.stream(&shared, "resp_m03_during_update");
    let release_receipt = fixture.relay.hold_next_report_reply();
    gate.finish();
    next_event(&mut client, "response.completed");
    client.stop_at_chunk_boundary().unwrap();
    let in_flight = fixture.relay.next_report();
    assert_eq!(in_flight.events.len(), 1);
    assert_eq!(in_flight.inserted, 1);
    release_receipt
        .send(())
        .expect("acknowledge real server report");

    let updated = emp.post(
        "/api/modules",
        &json!({"id":"team","action":"update","revision":offer["revision"]}),
    );
    assert_eq!(updated.status, 200, "{}", updated.text());
    assert_eq!(emp.pid(), core_pid);
    assert_ne!(emp.active(&next), old_pid);
    emp.assert_gone(old_pid);
    assert_eq!(fixture.devices[0].active(&fixture.current), other_pid);
    fixture.usage(&fixture.member, 1);
    fixture.call(1, &shared, "resp_m03_after_update", &fixture.subscription);
    let after = fixture.relay.next_report();
    assert_eq!(after.events.len(), 1);
    assert_ne!(after.events[0]["id"], in_flight.events[0]["id"]);
    assert_eq!(after.inserted, 1);
    fixture.usage(&fixture.member, 2);
    for report in [in_flight, after] {
        fixture
            .relay
            .assert_single_delivery(&report.events[0]["id"]);
    }
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_disable_and_reenable_reaps_worker_and_resumes_outbox() {
    disable_and_reenable_while_report_in_flight(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_disable_and_reenable_reaps_worker_and_resumes_outbox() {
    disable_and_reenable_while_report_in_flight(Protocol::Api3);
}

fn disable_and_reenable_while_report_in_flight(protocol: Protocol) {
    use crate::support::{Response, http::send_request, io_timeout};
    use emp_test_support::Deadline;

    let fixture = Team::start(protocol);
    let shared = fixture.share();
    let emp = &fixture.devices[1];
    let old_pid = emp.active(&fixture.current);
    let other_pid = fixture.devices[0].active(&fixture.current);
    let core_pid = emp.pid();
    let (mut client, gate) = fixture.stream(&shared, "resp_m03_during_disable");
    let (mut pending, pending_gate) = fixture.stream(&shared, "resp_m03_pending");
    let scope = fixture.member_scope(1);
    let release_receipt = fixture.relay.hold_next_report_reply();
    gate.finish();
    next_event(&mut client, "response.completed");
    client.stop_at_chunk_boundary().unwrap();
    let in_flight = fixture.relay.next_report();
    assert_eq!(in_flight.events.len(), 1);
    assert_eq!(in_flight.inserted, 1);
    let reports = fixture.relay.report_count();
    assert_eq!(reports, 1);

    let deadline = Deadline::after(io_timeout());
    let disable = send_request(
        emp.port,
        "POST",
        "/api/modules",
        &[
            ("X-EMP-Session", &emp.session),
            ("Content-Type", "application/json"),
        ],
        br#"{"id":"team","action":"disable"}"#,
        &deadline,
    )
    .expect("send Team disable");
    poll("Team closes admission during disable", |_| {
        (emp.status("team")["draining"] == true).then_some(())
    });
    let busy = emp.post("/api/modules", &json!({"id":"team","action":"enable"}));
    denied(busy, 409, "module_busy");
    assert_eq!(emp.get("/api/team/status").status, 404);
    assert_eq!(fixture.relay.report_count(), reports);
    assert_eq!(fixture.outbox(1)[0].1["id"], in_flight.events[0]["id"]);
    release_receipt
        .send(())
        .expect("release receipt while draining");
    let disabled = Response::read_before(disable, &deadline).expect("Team disable response");
    assert_eq!(disabled.status, 200, "{}", disabled.text());
    emp.assert_gone(old_pid);
    assert!(fixture.outbox(1).is_empty());
    denied(
        emp.post("/api/team/status", &json!({})),
        404,
        "module_disabled",
    );
    let rejected = emp.responses(&json!({"model":shared,"input":"disabled Team"}));
    assert!(
        matches!(rejected.status, 400 | 403 | 404),
        "{}",
        rejected.text()
    );
    fixture.subscription.assert_idle();
    fixture.call(
        1,
        "personal/model",
        "resp_m03_while_disabled",
        &fixture.personal,
    );

    pending_gate.finish();
    assert_eq!(
        next_event(&mut pending, "response.completed")["response"]["id"],
        "resp_m03_pending"
    );
    pending.stop_at_chunk_boundary().unwrap();
    let queued = poll(
        "admitted call committed its outbox while Team was disabled",
        |_| {
            let queued = fixture.outbox(1);
            (!queued.is_empty()).then_some(queued)
        },
    );
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].0, scope);
    assert_eq!(
        fixture.relay.report_count() - reports,
        0,
        "report attempted during disable"
    );

    emp.change("team", "enable");
    assert_eq!(emp.pid(), core_pid);
    assert_ne!(emp.active(&fixture.current), old_pid);
    assert_eq!(fixture.devices[0].active(&fixture.current), other_pid);
    let resumed = fixture.relay.next_report();
    assert_eq!(resumed.events, [queued[0].1.clone()]);
    assert_eq!(resumed.inserted, 1);
    fixture.usage(&fixture.member, 2);
    fixture.call(1, &shared, "resp_m03_after_enable", &fixture.subscription);
    let after = fixture.relay.next_report();
    assert_eq!(after.events.len(), 1);
    assert_eq!(after.inserted, 1);
    fixture.usage(&fixture.member, 3);
    for report in [in_flight, resumed, after] {
        fixture
            .relay
            .assert_single_delivery(&report.events[0]["id"]);
    }
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_sync_files_survive_restart_and_failed_commit() {
    sync_files_survive_restart_and_failed_commit(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_sync_files_survive_dual_record_start_and_failed_commit() {
    sync_files_survive_restart_and_failed_commit(Protocol::Api3);
}

fn sync_files_survive_restart_and_failed_commit(protocol: Protocol) {
    use std::fs;

    let mut fixture = Team::start(protocol);
    let shared = fixture.share();
    let workspace = &fixture.workspaces[1];
    let config = report(&fixture.devices[1], "/api/config");
    let account = config["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|row| row["prefix"] == shared.split('/').next().unwrap())
        .expect("shared account")["id"]
        .as_str()
        .expect("shared account ID");
    let directory = workspace.root.join("accounts").join(account);
    let paths = [
        directory.join("auth.json.enc"),
        directory.join("config.toml"),
        workspace.root.join("state/team-profile.json"),
        workspace.root.join("state/team-device-id"),
        workspace.config_path.clone(),
    ];
    let read = || {
        paths
            .each_ref()
            .map(|path| fs::read(path).expect("persisted Team file"))
    };
    let before = read();
    let emp = &fixture.devices[1];
    let pid = emp.active(&fixture.current);
    emp.change("team", "disable");
    emp.assert_gone(pid);
    assert_eq!(read(), before);
    emp.change("team", "enable");
    assert_ne!(emp.active(&fixture.current), pid);
    assert_eq!(read(), before);
    fixture.devices.pop().unwrap().stop();

    let api2_start_log = if protocol == Protocol::Api3 {
        let directory = workspace.root.join("state/modules");
        let path = directory.join("modules.json");
        let mut saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let (artifact, starts) = BuiltModule::team_package(2).stage_with_start_log(&directory);
        saved["team"]["artifact"] = artifact;
        fs::write(path, saved.to_string()).unwrap();
        Some(starts)
    } else {
        None
    };
    let emp = fixture.release.start_emp(workspace);
    if let Some(starts) = &api2_start_log {
        assert_eq!(
            fs::read_to_string(starts).unwrap(),
            "",
            "API2 started with both records present"
        );
    }
    emp.active(&fixture.current);
    fixture.devices.push(emp);
    assert_eq!(read(), before);
    let emp = &fixture.devices[1];
    assert_eq!(team(emp, "sync", json!({}), 200)["unchanged"], 1);
    assert_eq!(read(), before);

    let publisher_auth = fixture.workspaces[0].codex_home.join("auth.json");
    let mut auth: serde_json::Value =
        serde_json::from_slice(&fs::read(&publisher_auth).unwrap()).unwrap();
    auth["tokens"]["access_token"] = json!(format!("{}-rotated", fixture.token));
    fs::write(publisher_auth, auth.to_string()).unwrap();
    let updated = team(&fixture.devices[0], "publish", json!({}), 200);
    assert_eq!(updated["version"], 2);
    if updated["review_required"] == true {
        team(
            &fixture.devices[0],
            "review_service",
            json!({"id":updated["id"],"version":updated["version"],"shared":true}),
            200,
        );
    }
    let companion = &paths[1];
    let saved_companion = directory.join("saved-config.toml");
    fs::rename(companion, &saved_companion).unwrap();
    fs::create_dir(companion).unwrap();
    let result = emp.post("/api/team/sync", &json!({}));
    assert!(companion.is_dir());
    fs::remove_dir(companion).unwrap();
    fs::rename(saved_companion, companion).unwrap();
    assert_eq!(result.status, 503, "{}", result.text());
    assert_eq!(
        result.json()["error"]["code"],
        "workspace_local_storage_unavailable"
    );
    assert_eq!(read(), before);
    assert_eq!(team(emp, "sync", json!({}), 200)["synced"], 1);
    assert_ne!(read()[0], before[0]);

    fixture.devices.pop().unwrap().stop();
    let vault = emp_state::VaultStore::from_sources(None, &workspace.root.join("state/master.key"))
        .unwrap();
    let mut profile = vault.read_encrypted_json(&paths[2]).unwrap();
    let current_workspace = profile["session"]["identity"]["workspace"]["id"].clone();
    let foreign_workspace = json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let current = "team-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let foreign = "team-cccccccccccccccccccccccccccccccc";
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    let stopped = "team-dddddddddddddddddddddddddddddddd";
    let stopped_auth = workspace
        .root
        .join("accounts")
        .join(stopped)
        .join("auth.json.enc");
    let document = vault.read_encrypted_json(&paths[0]).unwrap();
    vault
        .write_encrypted_json(&stopped_auth, &document)
        .unwrap();
    let mut stopped_record = profile["imported"][account].clone();
    stopped_record["share"] = json!(stopped.trim_start_matches("team-"));
    stopped_record["available"] = json!(false);
    profile["imported"][stopped] = stopped_record;
    config["accounts"].as_array_mut().unwrap().push(json!({
        "id":stopped,"prefix":stopped,"name":"Stopped subscription",
        "workspace_shared":true,"auth_file":stopped_auth,
    }));
    for (id, workspace_id) in [(current, current_workspace), (foreign, foreign_workspace)] {
        profile["imported"][id] = json!({"workspace":workspace_id,"share":id.trim_start_matches("team-"),
            "available":true,"version":1});
        config["providers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":id,"name":id,
            "base_url":"http://127.0.0.1:1/v1","protocol":"responses","api_key":"legacy"}));
        config["models"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":format!("{id}/model"),
            "provider":id,"upstream_id":"model","enabled":true}));
    }
    vault.write_encrypted_json(&paths[2], &profile).unwrap();
    workspace.write_config(config);
    fixture.devices.push(fixture.release.start_emp(workspace));
    let emp = &fixture.devices[1];
    emp.active(&fixture.current);
    assert_eq!(team(emp, "sync", json!({}), 200)["unchanged"], 1);
    let after = vault.read_encrypted_json(&paths[2]).unwrap();
    let config = report(emp, "/api/config");
    let has_provider = |id| {
        config["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|provider| provider["id"] == id)
    };
    assert!(after["imported"].get(current).is_none());
    assert!(!has_provider(current));
    assert!(!stopped_auth.exists());
    assert_eq!(after["imported"][stopped]["available"], false);
    assert!(team(emp, "sync", json!({}), 200).get("removed").is_none());
    assert_eq!(
        after["imported"].get(foreign).is_some(),
        protocol == Protocol::Api3
    );
    assert_eq!(has_provider(foreign), protocol == Protocol::Api3);
    if let Some(starts) = api2_start_log {
        assert_eq!(
            fs::read_to_string(starts).unwrap(),
            "",
            "API2 ran during dual-record operation"
        );
    }
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_follow_images_checks_fast_for_a_retained_subscription() {
    let mut fixture = Team::start(Protocol::Api2);
    fixture.share();
    fixture.token.push_str("-local");
    import_personal_login(&fixture, &fixture.token);
    let emp = &fixture.devices[1];
    assert_eq!(team(emp, "sync", json!({}), 200)["synced"], 1);
    fixture.seed_subscription_catalog("kept");

    fixture
        .subscription
        .reply_json(&json!({"id":"resp_retained","object":"response",
        "status":"completed","model":SHARED_MODEL,"output":[]}));
    let reply = emp.responses(&json!({"model":format!("kept/{SHARED_MODEL}"),"input":"fixture",
        "service_tier":"default","client_metadata":{"x-codex-turn-metadata":"{\"turn_id\":\"retained\"}"}}));
    assert_eq!(reply.status, 200, "{}", reply.text());
    let forwarded = fixture.subscription.next_forwarded();
    assert_eq!(
        forwarded.headers["authorization"],
        format!("Bearer {}", fixture.token)
    );

    fixture
        .subscription
        .reply_json(&json!({"created":1,"data":[{"b64_json":"ZmFrZQ=="}]}));
    denied(
        request_images(emp, "retained", "fast"),
        403,
        "workspace_fast_forbidden",
    );
    fixture.subscription.assert_idle();
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_follow_images_checks_fast_for_an_unsynced_native_usage_grant() {
    let fixture = Team::start(Protocol::Api2);
    let published = team(&fixture.devices[0], "publish", json!({}), 200);
    let review = json!({"id":published["id"],"version":published["version"],"shared":true});
    team(&fixture.devices[0], "review_service", review, 200);
    import_personal_login(&fixture, &fixture.token);
    let emp = &fixture.devices[1];
    let status = team(emp, "status", json!({}), 200);
    assert_eq!(status["identity"]["member"]["sync"], true, "{status}");
    fixture.seed_subscription_catalog("kept");

    fixture
        .subscription
        .reply_json(&json!({"id":"resp_unsynced","object":"response",
        "status":"completed","model":SHARED_MODEL,"output":[]}));
    let reply = emp.responses(&json!({"model":format!("kept/{SHARED_MODEL}"),"input":"fixture",
        "service_tier":"default","client_metadata":{"x-codex-turn-metadata":"{\"turn_id\":\"unsynced\"}"}}));
    assert_eq!(reply.status, 200, "{}", reply.text());
    fixture.subscription.next_forwarded();

    fixture
        .subscription
        .reply_json(&json!({"created":1,"data":[{"b64_json":"ZmFrZQ=="}]}));
    denied(
        request_images(emp, "unsynced", "fast"),
        403,
        "workspace_fast_forbidden",
    );
    fixture.subscription.assert_idle();
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_projects_the_credential_used_by_responses_and_images() {
    projects_the_credential_used_by_responses_and_images(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_projects_the_credential_used_by_responses_and_images() {
    projects_the_credential_used_by_responses_and_images(Protocol::Api3);
}

fn request_images(emp: &ModuleEmp, turn: &str, tier: &str) -> crate::support::Response {
    use crate::support::{NATIVE_TOKEN, http};

    http(
        emp.port,
        "POST",
        "/v1/images/generations",
        &[
            ("Authorization", &format!("Bearer {NATIVE_TOKEN}")),
            ("Content-Type", "application/json"),
            ("x-codex-image-turn-id", turn),
        ],
        json!({"model":"gpt-image-2","prompt":"fixture","service_tier":tier})
            .to_string()
            .as_bytes(),
    )
}

fn projects_the_credential_used_by_responses_and_images(protocol: Protocol) {
    use crate::support::{WebSocket, WebSocketUpstream, write_file};
    use emp_test_support::{Deadline, test_timeout};
    use serde_json::Value;
    use std::fs;

    let mut fixture = Team::start(protocol);
    let shared = fixture.share();
    fixture.devices.pop().unwrap().stop();
    let workspace = &fixture.workspaces[1];
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    let shared_account = config["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["prefix"] == shared.split('/').next().unwrap())
        .unwrap();
    let shared_file = std::path::PathBuf::from(shared_account["auth_file"].as_str().unwrap());
    let private_file = shared_file
        .parent()
        .unwrap()
        .with_file_name("logical")
        .join("auth.json.enc");
    fs::create_dir_all(private_file.parent().unwrap()).unwrap();
    let vault = emp_state::VaultStore::from_sources(None, &workspace.root.join("state/master.key"))
        .unwrap();
    let mut private = vault.read_encrypted_json(&shared_file).unwrap();
    private["tokens"]["access_token"] = json!("private-stale");
    vault.write_encrypted_json(&private_file, &private).unwrap();
    let mut cache: Value =
        serde_json::from_slice(&fs::read(shared_file.with_file_name("models_cache.json")).unwrap())
            .unwrap();
    let headers = emp_codex::account_auth_headers(&private).unwrap();
    cache["account_owner"] = json!(emp_codex::native_catalog_owner(&headers));
    write_file(
        &private_file.with_file_name("models_cache.json"),
        &cache.to_string(),
    );
    config["accounts"].as_array_mut().unwrap().push(json!({
        "id":"logical","name":"Logical account","prefix":"logical","enabled":true,
        "auth_file":private_file,"credential_status":"invalid"
    }));
    config["image_routing"] = json!({"mode":"account","account_id":"logical"});
    workspace.write_config(config);
    fixture.devices.push(fixture.release.start_emp(workspace));

    let emp = &fixture.devices[1];
    let logical = format!("logical/{SHARED_MODEL}");
    let body = json!({"model":logical,"input":"projected request","service_tier":"priority",
        "client_metadata":{"x-codex-turn-metadata":"{\"turn_id\":\"m03-projected\"}"}});
    denied(emp.responses(&body), 403, "workspace_fast_forbidden");
    let deadline = Deadline::after(test_timeout(std::time::Duration::from_secs(5)));
    let mut websocket = WebSocket::connect(emp.port);
    let mut turn = body.clone();
    turn["type"] = json!("response.create");
    websocket.send_json(&turn, &deadline);
    let metadata = websocket.next_json(&deadline).unwrap().unwrap();
    assert_eq!(metadata["type"], "codex.response.metadata");
    let error = websocket.next_json(&deadline).unwrap().unwrap();
    assert_eq!(
        error["error"]["code"], "workspace_fast_forbidden",
        "{error}"
    );
    websocket.close(&deadline);
    fixture.subscription.assert_idle();

    let completed = json!({"id":"resp_m03_projected_ws","object":"response",
        "status":"completed","model":SHARED_MODEL,"output":[],
        "usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}});
    let upstream = WebSocketUpstream::start(vec![vec![
        json!({"type":"response.completed","response":completed}),
    ]]);
    fixture.relay.forward_websocket_to(&upstream);
    let deadline = Deadline::after(test_timeout(std::time::Duration::from_secs(5)));
    let observed = upstream.begin(deadline, "projected Team WebSocket turn");
    let mut websocket = WebSocket::connect(emp.port);
    turn["service_tier"] = json!("default");
    websocket.send_json(&turn, &deadline);
    let accepted = observed.wait().unwrap().unwrap();
    let handshake = accepted.handshake.unwrap();
    assert_eq!(
        handshake.headers["authorization"],
        format!("Bearer {}", fixture.token)
    );
    assert_eq!(handshake.headers["chatgpt-account-id"], "m03-subscription");
    assert_eq!(accepted.request["model"], SHARED_MODEL);
    assert_eq!(accepted.request["service_tier"], "default");
    loop {
        let event = websocket.next_json(&deadline).unwrap().unwrap();
        if event["type"] == "response.completed" {
            assert_eq!(event["response"]["id"], "resp_m03_projected_ws");
            break;
        }
        assert_ne!(event["type"], "error", "{event}");
    }
    let closed = upstream.begin(deadline, "close projected Team WebSocket");
    websocket.close(&deadline);
    assert!(closed.wait().unwrap().is_none());

    let bind_turn = |id: &str| {
        fixture
            .subscription
            .reply_json(&json!({"id":"resp_m03_projection","object":"response",
            "model":SHARED_MODEL,"status":"completed","output":[],
            "usage":{"input_tokens":7,"output_tokens":3}}));
        let mut ordinary = body.clone();
        ordinary["client_metadata"]["x-codex-turn-metadata"] =
            json!(json!({"turn_id":id}).to_string());
        ordinary["service_tier"] = json!("default");
        let response = emp.responses(&ordinary);
        assert_eq!(response.status, 200, "{}", response.text());
        let forwarded = fixture.subscription.next_forwarded();
        assert_eq!(
            forwarded.headers["authorization"],
            format!("Bearer {}", fixture.token)
        );
        assert_eq!(forwarded.headers["chatgpt-account-id"], "m03-subscription");
        let payload = forwarded.body.unwrap();
        assert_eq!(payload["model"], SHARED_MODEL);
        assert_eq!(payload["service_tier"], "default");
        assert_eq!(
            fixture.local_call(1, &forwarded.headers["x-emp-request-id"])["account_id"],
            "logical"
        );
        fixture
            .subscription
            .reply_json(&json!({"created":1,"data":[{"b64_json":"ZmFrZQ=="}]}));
    };
    let images = |turn: &str, tier: &str| request_images(emp, turn, tier);
    let assert_image = |turn: &str, tier: &str| {
        let reply = images(turn, tier);
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(reply.json()["data"][0]["b64_json"], "ZmFrZQ==");
        let forwarded = fixture.subscription.next_forwarded();
        assert_eq!(forwarded.path, "/v1/images/generations");
        assert_eq!(
            forwarded.headers["authorization"],
            format!("Bearer {}", fixture.token)
        );
        assert_eq!(forwarded.headers["chatgpt-account-id"], "m03-subscription");
        assert_eq!(forwarded.body.unwrap()["service_tier"], tier);
        fixture.subscription.assert_idle();
    };

    bind_turn("m03-explicit-image");
    match protocol {
        Protocol::Api2 => {
            let reply = images("m03-explicit-image", "default");
            assert_eq!(reply.status, 409, "{}", reply.text());
            assert!(
                reply
                    .text()
                    .contains("The configured image account is disabled, removed or unavailable"),
                "{}",
                reply.text()
            );
            fixture.subscription.assert_idle();
        }
        Protocol::Api3 => {
            denied(
                images("m03-explicit-image", "fast"),
                403,
                "workspace_fast_forbidden",
            );
            fixture.subscription.assert_idle();
            assert_image("m03-explicit-image", "default");
        }
    }

    let mut config = report(emp, "/api/config");
    config["image_routing"] = json!({"mode":"follow"});
    let saved = emp.post("/api/config", &config);
    assert_eq!(saved.status, 200, "{}", saved.text());
    bind_turn("m03-follow-image");
    assert_image("m03-follow-image", "default");
    denied(
        images("m03-follow-image", "fast"),
        403,
        "workspace_fast_forbidden",
    );
    fixture.subscription.assert_idle();
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_rejects_both_catalog_collision_types_and_keeps_aero_sources() {
    rejects_both_catalog_collision_types_and_keeps_aero_sources(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_rejects_both_catalog_collision_types_and_keeps_aero_sources() {
    rejects_both_catalog_collision_types_and_keeps_aero_sources(Protocol::Api3);
}

fn rejects_both_catalog_collision_types_and_keeps_aero_sources(protocol: Protocol) {
    use serde_json::Value;
    use std::fs;

    const FAMILY: &str = "aero/m03-workflow-id";
    const CONTRIBUTION: &str = "fixture/addition";

    let mut fixture = Team::start(protocol);
    let shared = fixture.share();
    fixture.devices.pop().unwrap().stop();
    let workspace = &fixture.workspaces[1];
    super::modules_v3::install_catalog_probe(workspace);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["aero_profiles"] = json!([{"id":FAMILY,"name":"m03-workflow",
        "planner":{"model":"personal/model"},"executor":{"model":shared}}]);
    workspace.write_config(config);
    let delta = workspace.root.join("catalog-delta.json");
    let write_delta = |add: Vec<Value>| {
        emp_state::atomic_write_private_state(
            &delta,
            json!({"hide":[],"add":add}).to_string().as_bytes(),
        )
        .unwrap();
    };
    write_delta(Vec::new());
    fixture.devices.push(fixture.release.start_emp(workspace));
    let emp = &fixture.devices[1];
    emp.active(&fixture.current);
    assert_eq!(emp.status("aggregate")["active"], true);
    assert_eq!(emp.status("aero")["active"], true);
    let views = || {
        let management = report(emp, "/api/config");
        let saved = emp.post("/api/config", &management);
        assert_eq!(saved.status, 200, "{}", saved.text());
        let saved = saved.json();
        assert_eq!(saved["catalog_models"], management["catalog_models"]);
        assert_eq!(saved["catalog_families"], management["catalog_families"]);
        let family = management["catalog_families"]
            .as_array()
            .unwrap()
            .iter()
            .find(|family| family["id"] == FAMILY)
            .unwrap();
        let aero = family["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|route| route["source_type"] == "aero")
            .unwrap();
        assert_eq!(aero["sources"], json!(["personal/model", shared]));
        let client = emp.codex("GET", "/v1/models?client_version=0.168.0", None);
        assert_eq!(client.status, 200, "{}", client.text());
        let catalog = client.json();
        let etag = client.header("ETag").unwrap().to_owned();
        assert_eq!(etag, emp_state::catalog_etag(&catalog).unwrap());
        (
            management["catalog_models"].clone(),
            family.clone(),
            catalog,
            etag,
        )
    };
    let baseline = views();
    let addition = |id: &str| {
        json!({"id":id,"owner":"aggregate",
        "model":{"family_id":FAMILY,"display_name":"M03 contribution","visibility":"list",
            "input_modalities":["text"],"supported_in_api":true}})
    };
    write_delta(vec![addition(CONTRIBUTION)]);
    let (management, family, client, etag) = views();
    assert!(
        management
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == CONTRIBUTION)
    );
    assert!(
        family["routes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|route| route["id"] == CONTRIBUTION)
    );
    assert!(
        client["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["slug"] == CONTRIBUTION)
    );
    assert_ne!(etag, baseline.3);

    let alias = format!("manager/{SHARED_MODEL}");
    for collision in [FAMILY, alias.as_str()] {
        write_delta(vec![addition(CONTRIBUTION), addition(collision)]);
        assert_eq!(
            views(),
            baseline,
            "catalog accepted one or more entries from a conflicting projection"
        );
    }
    let completed = fixture.call(1, &shared, "resp_m03_finish", &fixture.subscription);
    let local = fixture.local_call(1, &completed);
    assert_eq!(local["account_id"], shared.split('/').next().unwrap());
    fixture.subscription.configure(
        422,
        "application/json",
        br#"{"error":{"message":"M03 rejection"}}"#.to_vec(),
    );
    let rejected = emp.responses(&json!({"model":shared,"input":"terminal error"}));
    assert_eq!(rejected.status, 422, "{}", rejected.text());
    let failed = fixture.subscription.next_forwarded().headers["x-emp-request-id"].clone();
    fixture.subscription.assert_idle();
    let path = workspace.root.join("call-finished.json");
    let events = || {
        fs::read(&path)
            .ok()
            .map(|bytes| serde_json::from_slice::<Vec<Value>>(&bytes).unwrap())
    };
    poll("worker received both call terminals", |_| {
        events().filter(|rows| rows.len() >= 2)
    });
    fixture.devices.pop().unwrap().stop();
    let events = events().unwrap();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events[0]["pid"].as_u64().is_some());
    assert_eq!(events[0]["pid"], events[1]["pid"]);
    for (row, (request, state, status)) in events
        .iter()
        .zip([(completed, "completed", 200), (failed, "failed", 422)])
    {
        assert_eq!(row["notification"]["operation_id"], request);
        let input = &row["notification"]["input"];
        assert_eq!(input["operation_id"], request);
        assert_eq!(input["recorded"], true);
        assert_eq!(input["outcome"]["state"], state);
        assert_eq!(input["outcome"]["status"], status);
    }
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_team_handoff_waits_for_the_old_background_ack() {
    use crate::support::modules::{HeldResponse, ModuleRelease};
    use std::fs;

    let mut fixture = Team::start(Protocol::Api2);
    let shared = fixture.share();
    let next = BuiltModule::team_package(3);
    let release = ModuleRelease::start(std::slice::from_ref(&next));
    let background = release.hold_release_list();
    fixture.devices.pop().unwrap().stop();
    fixture
        .devices
        .push(release.start_emp(&fixture.workspaces[1]));
    let _background = HeldResponse::await_migration(background);
    let emp = &fixture.devices[1];
    let core = emp.pid();
    let pid = emp.active(&fixture.current);
    let root = &fixture.workspaces[1].root;
    let account = report(emp, "/api/config")["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["prefix"] == shared.split('/').next().unwrap())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let paths = [
        root.join("state/team-profile.json"),
        root.join("state/team-device-id"),
        root.join("accounts").join(&account).join("auth.json.enc"),
        root.join("accounts").join(&account).join("config.toml"),
        fixture.workspaces[1].config_path.clone(),
    ];
    let bytes = || paths.each_ref().map(|path| fs::read(path).unwrap());
    let original = bytes();
    let installs = root.join("state/modules/modules.json");
    let before = fs::read(&installs).unwrap();
    let (mut stream, upstream) = fixture.stream(&shared, "resp_old_team_writer");
    let receipt = fixture.relay.hold_next_report_reply();
    upstream.finish();
    next_event(&mut stream, "response.completed");
    stream.stop_at_chunk_boundary().unwrap();
    let report = fixture.relay.next_report();
    assert_eq!(report.events.len(), 1);
    let id = &report.events[0]["id"];
    std::thread::scope(|scope| {
        let update =
            scope.spawn(|| emp.post("/api/modules", &json!({"id":"team","action":"update"})));
        poll("old Team writer closes its admission", |_| {
            (emp.status("team")["draining"] == true).then_some(())
        });
        denied(
            emp.post("/api/modules", &json!({"id":"team","action":"update"})),
            409,
            "module_busy",
        );
        assert_eq!(fs::read(&installs).unwrap(), before);
        assert_eq!(bytes(), original);
        assert_eq!(fixture.outbox(1)[0].1["id"], *id);
        fixture.relay.assert_single_delivery(id);
        receipt.send(()).unwrap();
        let reply = update.join().unwrap();
        assert_eq!(reply.status, 200, "{}", reply.text());
    });
    assert_eq!(emp.pid(), core);
    assert_ne!(emp.active(&next), pid);
    emp.assert_gone(pid);
    assert!(fixture.outbox(1).is_empty());
    assert_eq!(bytes(), original);
    fixture.relay.assert_single_delivery(id);
    fixture.call(1, &shared, "resp_new_team_writer", &fixture.subscription);
    let reported = fixture.relay.next_report();
    assert_ne!(reported.events[0]["id"], *id);
    fixture
        .relay
        .assert_single_delivery(&reported.events[0]["id"]);
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_guardian_reports_revoked_aggregate_source_as_permission_denied() {
    guardian_reports_revoked_aggregate_source_as_permission_denied(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_guardian_reports_revoked_aggregate_source_as_permission_denied() {
    guardian_reports_revoked_aggregate_source_as_permission_denied(Protocol::Api3);
}

fn guardian_reports_revoked_aggregate_source_as_permission_denied(protocol: Protocol) {
    let mut fixture = Team::start(protocol);
    let shared = fixture.share();
    fixture.devices.pop().unwrap().stop();
    let workspace = &fixture.workspaces[1];
    let directory = workspace.root.join("state/modules");
    let installs = directory.join("modules.json");
    let mut modules: Value = serde_json::from_slice(&std::fs::read(&installs).unwrap()).unwrap();
    let aggregate = match protocol {
        Protocol::Api2 => BuiltModule::current("aggregate"),
        Protocol::Api3 => BuiltModule::aggregate_api3(),
    };
    let artifact = aggregate.stage(&directory);
    modules["aggregate"] = match protocol {
        Protocol::Api2 => json!({"enabled":true,"versions":{},"artifact":artifact}),
        Protocol::Api3 => {
            json!({"enabled":true,"versions":{},"by_host_api":{"3":{"artifact":artifact}}})
        }
    };
    crate::support::write_file(&installs, &modules.to_string());
    let mut config: Value =
        serde_json::from_slice(&std::fs::read(&workspace.config_path).unwrap()).unwrap();
    config["model_groups"] = json!([{"id":"auto/team","name":"Team and personal",
        "policy":"priority","sources":[shared,"personal/model"]}]);
    workspace.write_config(config);
    fixture.devices.push(fixture.release.start_emp(workspace));
    let emp = &fixture.devices[1];
    emp.active(&aggregate);
    let parent = "resp_revoked_aggregate_parent";
    fixture
        .subscription
        .reply_json(&json!({"id":parent,"object":"response",
        "status":"completed","model":SHARED_MODEL,"output":[],
        "usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}}));
    let reply = emp.responses(&json!({"model":"auto/team","input":"parent","stream":false,
        "client_metadata":{"x-codex-turn-metadata":json!({"thread_id":parent}).to_string()}}));
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["id"], parent);
    let forwarded = fixture.subscription.next_forwarded();
    assert_eq!(forwarded.body.unwrap()["model"], SHARED_MODEL);
    assert_eq!(
        forwarded.headers["authorization"],
        format!("Bearer {}", fixture.token)
    );
    let call = fixture.local_call(1, &forwarded.headers["x-emp-request-id"]);
    assert_eq!(call["session_id"], parent);
    assert_eq!(call["aggregate_source"], shared);

    team(
        &fixture.devices[0],
        "member_access",
        json!({
            "id":fixture.member,"role":"member","publish":false,"sync":false,"enabled":true
        }),
        200,
    );
    team(emp, "sync", json!({}), 403);
    denied(
        emp.responses(&json!({"model":shared,"input":"direct subscription","stream":false})),
        403,
        "workspace_permission_required",
    );
    let guardian = |model: &str| {
        emp.responses(&json!({"model":model,"input":"approve","stream":false,
            "client_metadata":{"x-openai-subagent":"guardian","x-codex-parent-thread-id":parent}}))
    };
    denied(
        guardian("codex-auto-review"),
        403,
        "workspace_permission_required",
    );
    denied(guardian("auto/team"), 403, "workspace_permission_required");
    fixture.subscription.assert_idle();
    fixture.personal.assert_idle();
    fixture.stop();
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api2_guardian_preserves_personal_and_team_access_when_workspace_is_offline() {
    guardian_preserves_personal_and_team_access_when_workspace_is_offline(Protocol::Api2);
}

#[test]
#[ignore = "needs packaged Team modules; run cargo xtask module-e2e"]
fn m03_api3_guardian_preserves_personal_and_team_access_when_workspace_is_offline() {
    guardian_preserves_personal_and_team_access_when_workspace_is_offline(Protocol::Api3);
}

fn guardian_preserves_personal_and_team_access_when_workspace_is_offline(protocol: Protocol) {
    let mut fixture = Team::start(protocol);
    let shared = fixture.share();
    let emp = &fixture.devices[1];
    let guardian = |model: &str, parent: &str| {
        json!({
            "model":model,"input":"Synthetic auto review","stream":false,
            "client_metadata":{"x-openai-subagent":"guardian","x-codex-parent-thread-id":parent}
        })
    };
    let team_parent = "resp_m03_team_review_parent";
    let personal_parent = "resp_m03_personal_review_parent";
    let team_id = fixture.call(1, &shared, team_parent, &fixture.subscription);
    let personal_id = fixture.call(1, "personal/model", personal_parent, &fixture.personal);
    fixture.local_call(1, &team_id);
    fixture.local_call(1, &personal_id);

    let rich = emp.codex("GET", "/v1/models?client_version=0.173.0", None);
    assert_eq!(rich.status, 200, "{}", rich.text());
    let personal = rich.json()["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == "Personal API/model")
        .cloned()
        .unwrap_or_else(|| panic!("personal route missing from {}", rich.text()));
    assert_eq!(personal["auto_review_model_override"], "Personal API/model");

    let review = guardian("codex-auto-review", team_parent);
    fixture.subscription.reply_json(&json!({
        "id":"resp_team_review","object":"response","status":"completed","model":SHARED_MODEL,
        "output":[],"usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}
    }));
    let allowed = emp.responses(&review);
    assert_eq!(allowed.status, 200, "{}", allowed.text());
    assert_eq!(allowed.json()["id"], "resp_team_review");
    let forwarded = fixture.subscription.next_forwarded();
    assert_eq!(forwarded.body.unwrap()["model"], SHARED_MODEL);
    assert_eq!(
        forwarded.headers["authorization"],
        format!("Bearer {}", fixture.token)
    );
    fixture.usage(&fixture.member, 2);

    team(
        &fixture.devices[0],
        "budget",
        json!({"member":fixture.member,"daily_usd_nanos":0}),
        200,
    );
    denied(emp.responses(&review), 403, "workspace_budget_reached");
    fixture.subscription.assert_idle();
    team(
        &fixture.devices[0],
        "budget",
        json!({"member":fixture.member,"daily_usd_nanos":null}),
        200,
    );
    team(
        &fixture.devices[0],
        "member_access",
        json!({
            "id":fixture.member,"role":"member","publish":false,"sync":false,"enabled":true
        }),
        200,
    );
    team(emp, "sync", json!({}), 403);
    denied(emp.responses(&review), 403, "workspace_permission_required");
    fixture.subscription.assert_idle();
    team(
        &fixture.devices[0],
        "member_access",
        json!({
            "id":fixture.member,"role":"member","publish":false,"sync":true,"enabled":true
        }),
        200,
    );
    team(emp, "sync", json!({}), 200);

    let owner = &fixture.devices[0];
    let legacy_review =
        json!({"model":"codex-auto-review","input":"Synthetic legacy review","stream":true});
    let owner_bearer = format!("Bearer {}", fixture.token);
    let send_owner = |body: &Value| {
        crate::support::http(
            owner.port,
            "POST",
            "/v1/responses",
            &[
                ("Authorization", &owner_bearer),
                ("Content-Type", "application/json"),
            ],
            body.to_string().as_bytes(),
        )
    };
    let models = [SHARED_MODEL, "codex-auto-review"].map(|slug| {
        json!({
            "slug":slug,"visibility":"list","supported_in_api":true,"context_window":256000
        })
    });
    let catalog = json!({"models":models});
    let native = fixture.workspaces[0].root.join("native.json");
    crate::support::write_file(&native, &catalog.to_string());
    crate::support::write_file(
        &emp_codex::preserved_native_catalog_path(&serde_json::Map::from_iter([(
            "native_catalog_path".into(),
            json!(native),
        )])),
        &catalog.to_string(),
    );
    team(owner, "status", json!({}), 200);
    let mut personal_claims = serde_json::from_slice::<Value>(
        &base64::Engine::decode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            fixture.token.split('.').nth(1).unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    personal_claims["https://api.openai.com/auth"]["chatgpt_account_id"] =
        "m03-personal-review".into();
    let personal_token = format!(
        "e30.{}.fixture",
        base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            personal_claims.to_string(),
        )
    );
    let imported = owner.post("/api/accounts/import", &json!({
        "id":"personal-review","name":"Personal review","prefix":"personal-review",
        "auth_json":{"auth_mode":"chatgpt","tokens":{"access_token":personal_token,
            "id_token":personal_token,"account_id":"m03-personal-review","refresh_token":"personal-review-refresh"}}
    }));
    assert_eq!(imported.status, 200, "{}", imported.text());

    let assert_legacy_review = |token: &str| {
        fixture.subscription.reply_response_script(&[json!({
            "id":"resp_legacy_review","object":"response","status":"completed","model":"codex-auto-review",
            "output":[{"id":"msg_review","type":"message","status":"completed","role":"assistant",
                "content":[{"type":"output_text","text":"FIXTURE_COMPLETE","annotations":[]}]}]
        })]);
        let reply = send_owner(&legacy_review);
        assert_eq!(
            reply.status,
            200,
            "legacy review, personal={}: {}",
            token == personal_token,
            reply.text()
        );
        assert!(
            reply.text().contains("response.completed"),
            "{}",
            reply.text()
        );
        assert!(
            reply.text().contains("FIXTURE_COMPLETE"),
            "{}",
            reply.text()
        );
        let forwarded = fixture.subscription.next_forwarded();
        assert_eq!(forwarded.body.unwrap()["model"], "codex-auto-review");
        assert_eq!(
            forwarded.headers["authorization"],
            format!("Bearer {token}")
        );
        fixture.subscription.assert_idle();
    };
    assert_legacy_review(&fixture.token);
    fixture.server.stop();
    denied(
        send_owner(&json!({"model":SHARED_MODEL,"input":"Protected native Team request"})),
        503,
        "workspace_budget_unavailable",
    );
    assert_legacy_review(&personal_token);
    let mut config = report(owner, "/api/config");
    config["auto_review_fallback"] = false.into();
    let saved = owner.post("/api/config", &config);
    assert_eq!(saved.status, 200, "{}", saved.text());
    denied(
        send_owner(&legacy_review),
        503,
        "workspace_budget_unavailable",
    );
    denied(
        emp.responses(&json!({"model":shared,"input":"Protected team request"})),
        503,
        "workspace_budget_unavailable",
    );
    denied(emp.responses(&review), 503, "workspace_budget_unavailable");
    fixture.subscription.assert_idle();

    fixture.personal.reply_response_script(&[json!({
        "id":"resp_personal_review","object":"response","status":"completed",
        "model":crate::support::team::PERSONAL_MODEL,
        "output":[{"id":"msg_review","type":"message","status":"completed","role":"assistant",
            "content":[{"type":"output_text","text":"FIXTURE_COMPLETE","annotations":[]}]}]
    })]);
    let mut review = guardian("codex-auto-review", personal_parent);
    review["stream"] = true.into();
    let approval = emp.responses(&review);
    assert_eq!(approval.status, 200, "{}", approval.text());
    assert!(
        approval.text().contains("response.completed"),
        "{}",
        approval.text()
    );
    assert!(
        approval.text().contains("FIXTURE_COMPLETE"),
        "{}",
        approval.text()
    );
    let forwarded = fixture.personal.next_forwarded();
    assert_eq!(
        forwarded.body.unwrap()["model"],
        crate::support::team::PERSONAL_MODEL
    );
    assert_eq!(
        forwarded.headers["authorization"],
        "Bearer m03-personal-key"
    );
    fixture.personal.assert_idle();
    fixture.subscription.assert_idle();
    fixture.server.restart();
    fixture.stop();
}
