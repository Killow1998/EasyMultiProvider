use super::*;

const GROUP: &str = "auto/probe";

#[test]
fn jump_upgrade_pauses_offline_then_restores_modules_in_the_same_core() {
    let upstream = Upstream::start();
    upstream.reply_json(
        &json!({"id":"resp_recovered","object":"response","status":"completed",
        "model":"upstream-model","output":[]}),
    );
    let relay = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let groups = json!([
        {"id":GROUP,"name":GROUP,"policy":"priority","sources":["responses/model","native/model"]}
    ]);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["model_groups"] = groups.clone();
    config["auto_enable_on_start"] = json!(true);
    workspace.write_config(config);

    let (mut fixture, mut saved) = seed(workspace, true);
    let state = fixture.workspace.root.join("state");
    let old_team = "#!/bin/sh\nexit 1\n";
    let digest = format!("{:x}", Sha256::digest(old_team));
    emp_test_support::write_executable(&fixture.modules.join(format!("team-{digest}")), old_team);
    saved["team"] =
        json!({"enabled":true,"versions":{},"artifact":{"digest":digest,"version":"0.1.11"}});
    save_installs(&fixture, &saved);
    fixture.pending = vec!["gateway", "aggregate", "team"];
    let (ledger, scope) = seed_team_usage(&fixture.workspace, &relay, "member");
    let queued = ledger.team_events(&scope).unwrap();
    assert_eq!(queued.len(), 1);
    ledger
        .bind_aggregate(
            "local",
            "startup-confirmation",
            GROUP,
            &[("provider:native:upstream-model", "native/model")],
            false,
        )
        .unwrap();
    let notices = state.join("team-budget-notices.json");
    write_file(
        &notices,
        &json!([{"workspace":TEAM_WORKSPACE,"member":TEAM_MEMBER,"day":1,"at":1,
            "reached":true,"used":100,"limit":100}])
        .to_string(),
    );
    let shared = [
        state.join("gateway-clients.json"),
        state.join("team-device-id"),
        notices,
    ];
    let before = shared.each_ref().map(|file| fs::read(file).unwrap());
    let catalog = emp_state::generated_catalog_path(Some(&fixture.workspace.codex_home));

    let artifacts = [
        package(&fixture.workspace.root, "gateway", "3.1.0", false),
        package(&fixture.workspace.root, "aggregate", "3.1.0", false),
        package(&fixture.workspace.root, "team", TEAM_VERSION, false),
    ];
    let deadline = deadline();
    let (unavailable, offline) = mpsc::channel();
    let (open, online) = mpsc::channel();
    let mut unavailable = Some(unavailable);
    let mut online = Some(online);
    let release = ModuleRelease::start_intercept(&artifacts, move |path| {
        if let Some(unavailable) = unavailable.take() {
            unavailable.send(path.to_owned()).unwrap();
            return Some(503);
        }
        if let Some(online) = online.take() {
            let _ = online.recv_timeout(deadline.remaining());
        }
        None
    });
    let mut core = fixture.start_candidate_with(|command| release.configure_command(command));
    let pid = core.0.id();
    fixture.validated_ready(&deadline);
    fs::write(fixture.job.join("success"), []).unwrap();
    assert_eq!(
        offline
            .recv_timeout(deadline.remaining())
            .expect("offline release request"),
        "/releases?per_page=100"
    );
    let session = fixture.session();
    for id in &fixture.pending {
        let row = status_row(fixture.port(), &session, id);
        assert_eq!(row["error"], "module_migration_pending", "{row}");
        assert_eq!(row["enabled"], true, "{row}");
        assert_eq!(row["active"], false, "{row}");
        assert!(row["active_version"].is_null(), "{row}");
    }
    let has_group = || {
        let response = http(
            fixture.port(),
            "GET",
            "/v1/models?client_version=0.169.0",
            &[],
            b"",
        );
        assert_eq!(response.status, 200, "{}", response.text());
        response.json()["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["slug"] == GROUP)
    };
    assert!(!has_group());
    assert_eq!(fixture.inference(DEVICE_KEY, "native/model").status, 401);
    let response = fixture.inference(support::NATIVE_TOKEN, GROUP);
    assert_eq!(response.status, 503, "{}", response.text());
    assert!(response.json()["error"]["message"].as_str().unwrap()
        .contains("provider for model is missing or disabled: auto/probe: Aggregate Routing is disabled"));
    upstream.assert_no_request();
    let notices = || {
        request(
            fixture.port(),
            "GET",
            "/api/team/notices",
            Some(&session),
            None,
        )
    };
    assert_eq!(status(&notices()), 404);
    let usage = request(
        fixture.port(),
        "POST",
        "/api/team/usage",
        Some(&session),
        Some(br#"{"period":"lifetime"}"#),
    );
    assert_eq!(status(&usage), 404);
    assert_eq!(
        body_json(&request(
            fixture.port(),
            "GET",
            MODULES,
            Some(&session),
            None
        ))["migration_allowed"],
        false
    );
    assert_eq!(ledger.team_events(&scope).unwrap(), queued);
    assert_eq!(
        fs::read_to_string(fixture.modules.join("modules.json")).unwrap(),
        saved.to_string()
    );
    assert_eq!(
        shared.each_ref().map(|file| fs::read(file).unwrap()),
        before
    );
    assert_eq!(release.downloads(), 0);
    relay.assert_no_request();

    let receipt = relay.hold_json(&json!({"inserted":1,"budget":{"day":1,"used":1,"limit":100}}));
    open.send(()).unwrap();
    for artifact in &artifacts {
        wait_for_artifact(&fixture, artifact, &deadline);
        let row = status_row(fixture.port(), &session, &artifact.id);
        assert_eq!(row["enabled"], true, "{row}");
        assert_eq!(row["active"], true, "{row}");
        assert!(row["error"].is_null(), "{row}");
    }
    let report = relay.next_request();
    assert_eq!(report.path, "/workspace/v1/report");
    assert_eq!(report.body.unwrap()["events"], json!([queued[0].1]));
    assert_eq!(ledger.team_events(&scope).unwrap(), queued);
    relay.configure(503, "application/json", "{}");
    receipt.send(()).unwrap();
    assert_eq!(relay.next_request().path, "/workspace/v1/status");
    assert!(ledger.team_events(&scope).unwrap().is_empty());
    let history = notices();
    assert_eq!(status(&history), 200);
    assert_eq!(body_json(&history)[0]["used"], 100);

    let response = fixture.inference(DEVICE_KEY, "responses/model");
    assert_eq!(response.status, 200, "{}", response.text());
    let device = upstream.next_forwarded();
    assert_eq!(
        device.headers["authorization"],
        format!("Bearer {}", support::PROVIDER_KEY)
    );
    let call = eventually(&deadline, "durable device call", || {
        ledger
            .latest_conversation_call("startup-confirmation")
            .unwrap()
    });
    assert_eq!(call["caller_id"], "device", "{call}");
    assert_eq!(call["caller_name"], "Migration fixture", "{call}");

    let response = fixture.inference(support::NATIVE_TOKEN, GROUP);
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(
        upstream.next_forwarded().headers["authorization"],
        format!("Bearer {}", support::NATIVE_TOKEN)
    );
    eventually(&deadline, "group published in generated catalog", || {
        let bytes = fs::read(&catalog).ok()?;
        let catalog: Value = serde_json::from_slice(&bytes).ok()?;
        catalog["models"]
            .as_array()?
            .iter()
            .any(|model| model["slug"] == GROUP)
            .then_some(())
    });
    assert!(has_group());
    let config: Value =
        serde_json::from_slice(&fs::read(&fixture.workspace.config_path).unwrap()).unwrap();
    assert_eq!(config["model_groups"], groups);
    assert_eq!(
        shared.each_ref().map(|file| fs::read(file).unwrap()),
        before
    );
    assert_eq!(release.downloads(), artifacts.len());
    assert!(
        core.0.try_wait().unwrap().is_none(),
        "Core {pid} exited during migration"
    );
    assert_eq!(
        status(&request(
            fixture.port(),
            "POST",
            "/api/quit",
            Some(&session),
            Some(b"{}")
        )),
        200
    );
}

#[test]
fn paused_gateway_device_key_cannot_fall_back_to_a_local_bearer() {
    let upstream = Upstream::start();
    upstream.reply_json(
        &json!({"id":"resp_forwarded","object":"response","status":"completed",
        "model":"upstream-model","output":[]}),
    );
    let (mut fixture, _) = seed(Workspace::with_routes(&upstream), false);
    write_file(
        &fixture.workspace.codex_home.join("auth.json"),
        &json!({"OPENAI_API_KEY":DEVICE_KEY}).to_string(),
    );
    fixture.pending.push("gateway");
    let release = ModuleRelease::start(&[]);
    let _core = fixture.start_candidate_with(|command| release.configure_command(command));
    let deadline = deadline();
    fixture.validated_ready(&deadline);
    fs::write(fixture.job.join("success"), []).unwrap();
    eventually(&deadline, "confirmed update starts serving", || {
        (!fixture.job.exists()).then_some(())
    });

    let native = fixture.inference(DEVICE_KEY, "native/model");
    let session = fixture.session();
    let browser = http(
        fixture.port(),
        "POST",
        "/v1/responses",
        &[
            ("Authorization", &format!("bearer\t{DEVICE_KEY}")),
            ("X-EMP-Session", &session),
            ("Content-Type", "application/json"),
        ],
        br#"{"model":"native/model","input":"migration fixture","stream":false}"#,
    );
    assert_eq!(
        [native.status, browser.status],
        [401, 401],
        "native: {}, browser: {}",
        native.text(),
        browser.text()
    );
    upstream.assert_no_request();
}
