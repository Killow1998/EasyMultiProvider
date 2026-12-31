use crate::support::{ORIGINAL_CODEX_CONFIG, Upstream, Workspace, write_file};
use emp_test_support::{Deadline, test_timeout};
use serde_json::{Value, json};

#[test]
fn uninstall_preserves_data_until_codex_history_is_verified() {
    use emp_codex::configuration::IntegrationManager;
    use emp_files::lock::FileLock;
    use std::fs;

    let workspace = Workspace::new();
    let home = &workspace.codex_home;
    let config = &workspace.config_path;
    workspace.write_config(json!({}));
    let binding = json!({"config":config,"codex_home":home});
    write_file(
        &config.with_file_name("state/storage-owner.json"),
        &binding.to_string(),
    );
    let gateway = config.with_file_name("state/gateway-key");
    write_file(&gateway, "fixture gateway credential");
    let integration = workspace.integration_dir();
    let manager = IntegrationManager::new(
        workspace.codex_config(),
        integration.join("lease.json"),
        None,
    )
    .unwrap();
    assert!(
        manager
            .enable("http://127.0.0.1:9", None, true)
            .unwrap()
            .ok()
    );
    write_file(
        &integration.join("storage-owner.json"),
        &json!({
            "binding":binding,"instance":manager.instance_id
        })
        .to_string(),
    );

    let id = "11111111-1111-4111-8111-111111111111";
    let rollout = home.join(format!("sessions/{id}.jsonl"));
    let records = [
        json!({"type":"session_meta","payload":{"id":id,"history_mode":"legacy"}}),
        json!({"type":"compacted","payload":{"message":"old checkpoint","replacement_history":[
            {"type":"compaction","id":"cmp_fixture","encrypted_content":"emp1:Zml4dHVyZSBzdW1tYXJ5"}
        ]}}),
    ];
    let original = format!("{}\n{}\n", records[0], records[1]);
    write_file(&rollout, &original);
    let database = rusqlite::Connection::open(home.join("state_1.sqlite")).unwrap();
    database
        .execute("CREATE TABLE threads(id TEXT, rollout_path TEXT)", [])
        .unwrap();
    database
        .execute(
            "INSERT INTO threads VALUES (?1,?2)",
            [id, rollout.to_str().unwrap()],
        )
        .unwrap();
    drop(database);

    let uninstall = || {
        workspace
            .command()
            .args(["uninstall", "--apply", "--config"])
            .arg(config)
            .output()
            .unwrap()
    };
    let assert_blocked = |expected_status| {
        let result = uninstall();
        assert!(
            !result.status.success(),
            "uninstall removed data with {expected_status} history"
        );
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains("native history"), "{stderr}");
        let report: Value =
            serde_json::from_slice(&fs::read(integration.join("history-restore.json")).unwrap())
                .unwrap();
        assert_eq!(report["outcome"]["status"], expected_status);
        assert!(config.is_file());
        assert_eq!(
            fs::read_to_string(&gateway).unwrap(),
            "fixture gateway credential"
        );
        assert_eq!(fs::read_to_string(&rollout).unwrap(), original);
    };
    assert_blocked("deferred");
    assert_eq!(manager.status().unwrap().state, "active");

    let restore = workspace
        .command()
        .args(["restore", "--json"])
        .output()
        .unwrap();
    assert!(
        restore.status.success(),
        "{}",
        String::from_utf8_lossy(&restore.stderr)
    );
    assert_eq!(manager.status().unwrap().state, "restored");
    assert_blocked("deferred");

    let locks = home.join("thread-writer-locks");
    write_file(&locks.join(".coordination.lock"), "");
    let writer = fs::File::create(locks.join(format!("{id}.lock"))).unwrap();
    let writer = FileLock::acquire(writer).unwrap();
    assert_blocked("unchecked");
    drop(writer);

    let migration = workspace
        .command()
        .args(["migrate-history", "--thread-id", id, "--json"])
        .output()
        .unwrap();
    assert!(
        migration.status.success(),
        "{}",
        String::from_utf8_lossy(&migration.stderr)
    );
    let report: Value = serde_json::from_slice(&migration.stdout).unwrap();
    assert_eq!(report["threads_repaired"], 1);
    let result = uninstall();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!config.exists());
    assert!(!gateway.exists());
    assert!(
        fs::read_to_string(rollout)
            .unwrap()
            .contains("fixture summary")
    );
}

#[test]
fn linked_codex_home_preserves_native_models_but_rejects_a_redirected_snapshot() {
    let workspace = Workspace::new();
    let target = workspace.root.join("relocated");
    std::fs::rename(&workspace.codex_home, &target).unwrap();
    std::os::unix::fs::symlink(&target, &workspace.codex_home).unwrap();
    let native = json!({"models":[{"slug":"native-fixture","visibility":"list"}]});
    write_file(&target.join("models_cache.json"), &native.to_string());
    let config = json!({"auto_enable_on_start":false,"codex_base_url":"http://127.0.0.1:9"});
    write_file(&workspace.config_path, &config.to_string());
    let emp = workspace.start_without_path_cli();
    let models = || emp.codex("GET", "/v1/models?client_version=fixture", None);
    let snapshot = target.join("easy-multi-provider/native-catalog.json");
    assert_eq!(models().status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(&snapshot).unwrap()).unwrap(),
        native
    );

    let outside = workspace.root.join("outside");
    write_file(&outside, "untouched");
    std::fs::remove_file(&snapshot).unwrap();
    std::os::unix::fs::symlink(&outside, &snapshot).unwrap();
    assert_eq!(emp.codex("GET", "/v1/models", None).status, 200);
    let failed = models();
    assert_eq!(failed.status, 500);
    assert_eq!(failed.json()["error"]["code"], "native_catalog_save_failed");
    assert_eq!(
        emp.get("/api/integration").json()["native_catalog_save_failed"],
        true
    );
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");

    std::fs::remove_file(&snapshot).unwrap();
    assert_eq!(emp.post("/api/catalog/refresh", &json!({})).status, 200);
    assert!(snapshot.is_file());
    assert_eq!(
        emp.get("/api/integration").json()["native_catalog_save_failed"],
        false
    );
    assert_eq!(models().status, 200);
}

#[test]
fn codex_integration_enable_and_restore_preserve_user_toml() {
    // Instructions containing managed-looking lines are string data.
    let original = "# keep this header\n\
                    \"openai_base_url\"   = \"native\"  # keep this inline comment\n\
                    instructions = '''Read this example literally:\n\
                    openai_base_url = \"this is instruction text\"\n\
                    [example]\nend of instructions'''\n\
                    \n[nested]\nopenai_base_url = \"nested-value\"\nenabled = true\n";
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    write_file(&workspace.codex_config(), original);
    let mut emp = workspace.start();
    let pid = emp.pid();

    let enabled = emp.post("/api/integration/enable", &json!({"confirm_reload": true}));
    assert_eq!(enabled.status, 200, "{}", enabled.text());
    let applied = workspace.read_codex_config();
    emp.assert_codex_endpoint(&applied);
    assert!(applied.contains("openai_base_url = \"this is instruction text\""));
    assert!(applied.contains("[nested]\nopenai_base_url = \"nested-value\"\nenabled = true"));
    assert!(workspace.integration_dir().join("lease.json").is_file());
    let summary = emp.get("/api/integration");
    assert_eq!(summary.status, 200, "{}", summary.text());
    assert_eq!(summary.json()["configuration"]["state"], "emp_applied");

    let restored = emp.post("/api/integration/restore", &json!({"confirm_reload": true}));
    assert_eq!(restored.status, 200, "{}", restored.text());
    assert_eq!(workspace.read_codex_config(), original);
    assert_eq!(emp.get("/healthz").status, 200);
    assert_eq!(emp.get("/api/config").status, 200);
    assert_eq!(
        emp.get("/api/integration").json()["configuration"]["state"],
        "native"
    );
    // Restore is repeatable and the same running service can be enabled again.
    assert_eq!(
        emp.post("/api/integration/restore", &json!({"confirm_reload":true}))
            .status,
        200
    );
    assert_eq!(
        emp.post("/api/integration/enable", &json!({"confirm_reload":true}))
            .status,
        200
    );
    assert_eq!(
        emp.get("/api/integration").json()["configuration"]["state"],
        "emp_applied"
    );
    assert_eq!(emp.pid(), pid);
    // Only the separate Quit action restores and ends this process.
    assert_eq!(emp.post("/api/quit", &json!({})).status, 200);
    assert_eq!(
        emp.wait_exit_before(&Deadline::after(test_timeout(
            std::time::Duration::from_secs(10)
        ))),
        Some(0)
    );
    assert_eq!(workspace.read_codex_config(), original);
    upstream.assert_idle();
}

#[test]
fn empty_model_picker_cannot_enable_integration() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    // Exercise a rejected manual activation from Native. With automatic
    // activation enabled, the initial non-empty catalog already owns a lease.
    let mut initial: Value =
        serde_json::from_slice(&std::fs::read(&workspace.config_path).unwrap()).unwrap();
    initial["auto_enable_on_start"] = json!(false);
    workspace.write_config(initial);
    let emp = workspace.start();
    assert_eq!(workspace.read_codex_config(), ORIGINAL_CODEX_CONFIG);
    let mut config = emp.get("/api/config").json();
    config["models"] = json!([]);
    let saved = emp.post("/api/config", &config);
    assert_eq!(saved.status, 200, "{}", saved.text());

    let response = emp.post("/api/integration/enable", &json!({"confirm_reload": true}));
    assert_eq!(response.status, 409, "{}", response.text());
    assert_eq!(response.json()["error"]["code"], "empty_emp_catalog");
    assert_eq!(workspace.read_codex_config(), ORIGINAL_CODEX_CONFIG);
    assert!(!workspace.integration_dir().join("lease.json").exists());
}

#[test]
fn failed_activation_rolls_back_the_entire_codex_configuration() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let mut config: Value =
        serde_json::from_slice(&std::fs::read(&workspace.config_path).unwrap()).unwrap();
    config["subscription_search"] = json!({"enabled":true});
    config["background_compaction"] = json!(true);
    config["memory_extraction_model"] = json!("gpt-6-luna");
    config["auto_enable_on_start"] = json!(false);
    write_file(&workspace.config_path, &config.to_string());
    let original = "model = 'native'\n[memories]\nextract_model = 33\n";
    write_file(&workspace.codex_config(), original);
    let emp = workspace.start();
    let response = emp.post("/api/integration/enable", &json!({"confirm_reload":true}));
    assert_eq!(response.status, 409, "{}", response.text());
    assert_eq!(workspace.read_codex_config().trim(), original.trim());
}

#[test]
fn subscription_search_enable_restore_and_external_edit_conflict() {
    let original = "# user preferences\nmodel = \"native\"\n[features]\nunified_exec = true\n";
    for edit in ["none", "partial_restore", "conflict"] {
        let upstream = Upstream::start();
        let workspace = Workspace::with_routes(&upstream);
        write_file(&workspace.codex_config(), original);
        let emp = workspace.start();
        let mut config = emp.get("/api/config").json();
        config["subscription_search"] = json!({"enabled": true});
        let saved = emp.post("/api/config", &config);
        assert_eq!(saved.status, 200, "{}", saved.text());

        let enabled = emp.post("/api/integration/enable", &json!({"confirm_reload": true}));
        assert_eq!(enabled.status, 200, "{}", enabled.text());
        let applied = workspace.read_codex_config();
        assert!(applied.contains("web_search = \"live\""), "{applied}");
        assert!(
            applied.contains("standalone_web_search = true"),
            "{applied}"
        );
        assert!(applied.contains("unified_exec = true"), "{applied}");
        let lease_path = workspace.integration_dir().join("search.json");
        let lease: Value =
            serde_json::from_slice(&std::fs::read(&lease_path).expect("search lease"))
                .expect("lease JSON");
        assert_eq!(lease["config_path"], json!(workspace.codex_config()));

        if edit == "none" {
            for enabled in [false, true] {
                let mut config = emp.get("/api/config").json();
                config["subscription_search"] = json!({"enabled":enabled});
                let saved = emp.post("/api/config", &config);
                assert_eq!(saved.status, 200, "{}", saved.text());
                let current = workspace.read_codex_config();
                assert_eq!(current.contains("web_search = \"live\""), enabled);
                assert_eq!(current.contains("standalone_web_search = true"), enabled);
                assert!(current.contains("unified_exec = true"));
            }
        }
        if edit == "conflict" {
            let external = applied.replace("web_search = \"live\"", "web_search = \"disabled\"");
            write_file(&workspace.codex_config(), &external);
            let response = emp.post("/api/integration/restore", &json!({"confirm_reload": true}));
            assert_eq!(response.status, 409, "{}", response.text());
            assert_eq!(
                workspace.read_codex_config(),
                external,
                "a user's own edit is never overwritten"
            );
        } else {
            if edit == "partial_restore" {
                write_file(
                    &workspace.codex_config(),
                    &applied.replace("web_search = \"live\"\n", ""),
                );
            }
            let response = emp.post("/api/integration/restore", &json!({"confirm_reload": true}));
            assert_eq!(response.status, 200, "{}", response.text());
            let restored = workspace.read_codex_config();
            assert!(!restored.contains("web_search"), "{restored}");
            assert!(restored.contains("unified_exec = true"), "{restored}");
            let lease: Value =
                serde_json::from_slice(&std::fs::read(&lease_path).expect("search lease"))
                    .expect("lease JSON");
            assert_eq!(lease["status"], "restored");
        }
    }
}

#[test]
fn sigterm_restores_the_owned_codex_integration() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let mut emp = workspace.start();
    let enabled = emp.post("/api/integration/enable", &json!({"confirm_reload": true}));
    assert_eq!(enabled.status, 200, "{}", enabled.text());
    emp.assert_codex_endpoint(&workspace.read_codex_config());

    emp.signal(libc::SIGTERM);
    assert_eq!(emp.wait_exit(), Some(0));
    // The user's settings and comments come back; blank-line layout may differ.
    let content_lines = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect()
    };
    let restored = workspace.read_codex_config();
    assert_eq!(
        content_lines(&restored),
        content_lines(ORIGINAL_CODEX_CONFIG),
        "{restored}"
    );
}

#[test]
fn quit_from_the_page_stops_the_process() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let mut emp = workspace.start();
    let enabled = emp.post("/api/integration/enable", &json!({"confirm_reload": true}));
    assert_eq!(enabled.status, 200, "{}", enabled.text());
    emp.assert_codex_endpoint(&workspace.read_codex_config());
    let response = emp.post("/api/quit", &json!({}));
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(response.json(), json!({"status": "stopping"}));
    assert_eq!(
        emp.wait_exit_before(&Deadline::after(test_timeout(
            std::time::Duration::from_secs(30)
        ))),
        Some(0)
    );
    let restored = workspace.read_codex_config();
    let content_lines = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(
        content_lines(&restored),
        content_lines(ORIGINAL_CODEX_CONFIG)
    );
    let mut config: Value =
        serde_json::from_slice(&std::fs::read(&workspace.config_path).unwrap()).unwrap();
    config["auto_enable_on_start"] = json!(false);
    workspace.write_config(config);
    let mut restarted = workspace.start();
    assert_eq!(restarted.get("/api/config").status, 200);
    assert_eq!(workspace.read_codex_config(), restored);
    assert_eq!(restarted.post("/api/quit", &json!({})).status, 200);
    assert_eq!(
        restarted.wait_exit_before(&Deadline::after(test_timeout(
            std::time::Duration::from_secs(30)
        ))),
        Some(0)
    );
    upstream.assert_idle();
}
