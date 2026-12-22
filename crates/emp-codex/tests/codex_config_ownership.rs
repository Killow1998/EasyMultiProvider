//! EMP owns only the leased config fields. Provider-specific settings survive
//! enable, restore and crash recovery.

use emp_codex::configuration::IntegrationManager;
use std::fs;

fn manager(directory: &std::path::Path) -> IntegrationManager {
    IntegrationManager::new(
        directory.join("config.toml"),
        directory.join("state/lease.json"),
        Some("fixture-instance".to_owned()),
    )
    .expect("manager")
}

#[test]
#[cfg(unix)]
fn an_active_lease_follows_an_alias_but_not_a_different_home() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let home = directory.path().join("home");
    let relocated = directory.path().join("relocated");
    fs::create_dir(&home).unwrap();
    let native = "model = 'original'\n";
    fs::write(home.join("config.toml"), native).unwrap();
    assert!(
        manager(&home)
            .enable("http://127.0.0.1:123/v1", None, true)
            .unwrap()
            .ok()
    );
    fs::rename(&home, &relocated).unwrap();
    let moved = manager(&relocated);
    assert!(moved.restore().is_err());
    std::os::unix::fs::symlink(&relocated, &home).unwrap();
    assert!(moved.restore().unwrap().ok());
    assert_eq!(
        fs::read_to_string(home.join("config.toml")).unwrap(),
        native
    );
}

#[test]
fn a_released_lease_does_not_own_subsequent_user_changes() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let manager = manager(directory.path());
    let endpoint = "http://127.0.0.1:123/v1";
    assert!(manager.enable(endpoint, None, true).unwrap().ok());
    assert!(manager.restore().unwrap().ok());
    let new_config = "openai_base_url = \"https://user.example/v1\"\n";
    fs::write(manager.config_path(), new_config).unwrap();
    assert!(manager.recover(true, true).unwrap().ok());
    assert!(manager.enable(endpoint, None, true).unwrap().ok());
    assert!(manager.restore().unwrap().ok());
    assert_eq!(
        fs::read_to_string(manager.config_path()).unwrap(),
        new_config
    );
}

#[test]
fn managed_edits_preserve_the_codex_files_text_format() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let root = directory.path();
    let manager = manager(root);
    let config = manager.config_path();
    let search = emp_codex::configuration::search::SearchFeatureManager::new(
        config.to_owned(),
        root.join("state/search.json"),
    );
    let preferences = emp_codex::configuration::preferences::CodexPreferences::new(
        config.to_owned(),
        root.join("state/compaction.json"),
    );
    for original in [
        "\u{feff}# 个人配置\r\nmodel = 'fixture'\r\n",
        "model = 'fixture'\r\n[features]\r\nunified_exec = true",
    ] {
        fs::write(config, original).unwrap();
        assert!(
            manager
                .enable("http://localhost:123/v1", None, true)
                .unwrap()
                .ok()
        );
        search.apply(true).unwrap();
        preferences.apply(Some(true), "test-model", "").unwrap();
        let active = fs::read_to_string(config).unwrap();
        assert!(!active.replace("\r\n", "").contains('\n'));
        assert_eq!(active.ends_with('\n'), original.ends_with('\n'));
        preferences.restore().unwrap();
        search.restore().unwrap();
        assert!(manager.restore().unwrap().ok());
        assert_eq!(fs::read_to_string(config).unwrap(), original);
    }
}

#[test]
fn enable_writes_managed_fields_and_restore_returns_the_original_config() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let config = directory.path().join("config.toml");
    let original = r#"# header
title = "keep"
model_provider = "gcp"
openai_base_url = "native"
[nested]
key = "value"
[model_providers.gcp]
base_url = "https://vertex.example.test/v1"
[model_providers.gcp.auth]
command = "fixture-token-command"
"#;
    fs::write(&config, original).unwrap();

    let manager = manager(directory.path());
    assert_eq!(manager.status().unwrap().state, "native");

    let enabled = manager
        .enable("http://127.0.0.1:123/v1", Some("catalog.json"), true)
        .unwrap();
    assert_eq!(enabled.action, "enabled");
    assert_eq!(enabled.state, "active");
    let applied = fs::read_to_string(&config).unwrap();
    assert!(applied.contains("openai_base_url = \"http://127.0.0.1:123/v1\""));
    assert!(applied.contains("model_catalog_json"));
    assert!(
        applied.contains("title = \"keep\""),
        "unmanaged lines survive"
    );
    assert!(manager.status().unwrap().same_instance);
    let restored = manager.restore().unwrap();
    assert_eq!(restored.action, "restored");
    let config_text = fs::read_to_string(&config).unwrap();
    assert!(config_text.contains("openai_base_url = \"native\""));
    assert!(!config_text.contains("model_catalog_json"));
    assert!(config_text.contains("title = \"keep\""));
    assert!(config_text.contains("key = \"value\""));
    for text in [&applied, &config_text] {
        let parsed: toml_edit::DocumentMut = text.parse().unwrap();
        assert_eq!(parsed["model_provider"].as_str(), Some("gcp"));
        assert_eq!(
            parsed["model_providers"]["gcp"]["base_url"].as_str(),
            Some("https://vertex.example.test/v1")
        );
        assert_eq!(
            parsed["model_providers"]["gcp"]["auth"]["command"].as_str(),
            Some("fixture-token-command")
        );
    }
}

#[test]
fn restore_without_a_lease_and_crash_recovery_are_noops_that_keep_config() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let config = directory.path().join("config.toml");
    fs::write(&config, "title = \"keep\"\n").unwrap();
    let manager = manager(directory.path());
    let restored = manager.restore().unwrap();
    assert_eq!(restored.action, "noop");
    assert_eq!(fs::read_to_string(&config).unwrap(), "title = \"keep\"\n");

    // A crash mid-enable leaves the lease "prepared"; recovery restores the
    // original values so Codex is never left pointing at a dead EMP.
    let _ = manager
        .enable("http://127.0.0.1:123/v1", Some("catalog.json"), true)
        .unwrap();
    // Simulate the crash by marking the lease prepared again.
    let lease_path = directory.path().join("state/lease.json");
    let mut lease: serde_json::Value =
        serde_json::from_slice(&fs::read(&lease_path).unwrap()).unwrap();
    lease["status"] = "prepared".into();
    fs::write(&lease_path, serde_json::to_vec(&lease).unwrap()).unwrap();

    let recovered = manager.recover(false, false).unwrap();
    assert_eq!(recovered.action, "restored");
    // The user's original config (no EMP fields) is put back byte-for-byte.
    let restored_text = fs::read_to_string(&config).unwrap();
    assert_eq!(restored_text, "title = \"keep\"\n");
    assert!(!restored_text.contains("openai_base_url"));
}

#[test]
fn enabling_refuses_when_the_service_is_not_listening() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let error = manager(directory.path())
        .enable("http://127.0.0.1:123/v1", None, false)
        .expect_err("service not ready");
    assert!(error.to_string().contains("listening"));
}

#[test]
fn image_mcp_updates_and_restores_only_its_owned_entry() {
    for servers in [
        "",
        "[mcp_servers.emp_images]\ncommand = \"user-command\"\n[mcp_servers.other]\ncommand = \"other-command\"\n",
        "mcp_servers = { emp_images = {command = \"user-command\"}, other = {command = \"other-command\"} }\n",
    ] {
        let directory = emp_test_support::fixture_dir().unwrap();
        let config = directory.path().join("config.toml");
        fs::write(&config,format!("model_provider = \"openai\"\napproval_policy = \"on-request\"\nsandbox_mode = \"workspace-write\"\n{servers}")).unwrap();
        let manager = manager(directory.path());
        assert!(
            manager
                .enable("http://127.0.0.1:123/v1", Some("catalog.json"), true)
                .unwrap()
                .ok()
        );
        let original = manager.status().unwrap().lease.unwrap().fields
            [emp_codex::configuration::IMAGE_MCP_FIELD]
            .original
            .clone();
        for command in ["EMP-one", "EMP-two"] {
            let settings = emp_codex::configuration::ImageMcpConfig {
                command: command.into(),
                key_file: "/fixture/state/gateway-key".into(),
            };
            assert!(
                manager
                    .enable_with_options(
                        "http://127.0.0.1:123/v1",
                        Some("catalog.json"),
                        true,
                        None,
                        Some(&settings)
                    )
                    .unwrap()
                    .ok()
            );
            let applied: toml_edit::DocumentMut =
                fs::read_to_string(&config).unwrap().parse().unwrap();
            assert_eq!(applied["model_provider"].as_str(), Some("openai"));
            assert_eq!(
                applied["mcp_servers"]["emp_images"]["command"].as_str(),
                Some(command)
            );
            assert_eq!(applied["approval_policy"].as_str(), Some("on-request"));
            assert_eq!(applied["sandbox_mode"].as_str(), Some("workspace-write"));
            assert_eq!(
                manager
                    .enable_with_options(
                        "http://127.0.0.1:123/v1",
                        Some("catalog.json"),
                        true,
                        None,
                        Some(&settings)
                    )
                    .unwrap()
                    .action,
                "re_adopted"
            );
        }
        assert!(
            manager
                .enable("http://127.0.0.1:123/v1", Some("catalog.json"), true)
                .unwrap()
                .ok()
        );
        assert_eq!(
            manager.status().unwrap().fields[emp_codex::configuration::IMAGE_MCP_FIELD],
            original
        );
        assert!(manager.restore().unwrap().ok());
        let restored: toml_edit::DocumentMut =
            fs::read_to_string(&config).unwrap().parse().unwrap();
        assert_eq!(restored["model_provider"].as_str(), Some("openai"));
        if servers.is_empty() {
            assert!(!restored.contains_key("mcp_servers"));
        } else {
            assert_eq!(
                restored["mcp_servers"]["emp_images"]["command"].as_str(),
                Some("user-command")
            );
            assert_eq!(
                restored["mcp_servers"]["other"]["command"].as_str(),
                Some("other-command")
            );
        }
    }
}

#[test]
fn search_feature_toggle_and_restore_round_trips_both_field_shapes() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let config = directory.path().join("config.toml");
    fs::write(&config, "model = \"work/gpt-5\"\n").unwrap();
    let lease = directory.path().join("state/search-lease.json");
    let search =
        emp_codex::configuration::search::SearchFeatureManager::new(config.clone(), lease.clone());

    search.apply(true).expect("enable search");
    let applied = fs::read_to_string(&config).unwrap();
    assert!(applied.contains("web_search"));
    assert!(applied.contains("standalone_web_search = true"));
    search.apply(true).expect("re-apply");

    search.restore().expect("restore search");
    let restored = fs::read_to_string(&config).unwrap();
    assert!(!restored.contains("web_search"));
    assert!(restored.contains("model = \"work/gpt-5\""));
    assert!(!restored.contains("[features]"));
    search.restore().expect("second restore");

    search.apply(true).unwrap();
    let with_empty_section = format!("{restored}\n[features]\n");
    fs::write(&config, &with_empty_section).unwrap();
    search
        .restore()
        .expect("recognize already restored search fields");
    assert_eq!(fs::read_to_string(&config).unwrap(), with_empty_section);
    let record: serde_json::Value = serde_json::from_slice(&fs::read(&lease).unwrap()).unwrap();
    assert_eq!(record["status"], "restored");

    fs::write(&config, restored).unwrap();
    search.apply(true).unwrap();
    let applied = fs::read_to_string(&config).unwrap();
    let updated = applied.replace("[features]", "[features]\nunified_exec = true");
    fs::write(&config, updated).unwrap();
    search.restore().expect("keep the feature added by Codex");
    let restored = fs::read_to_string(&config).unwrap();
    assert!(restored.contains("[features]"));
    assert!(restored.contains("unified_exec = true"));
    assert!(!restored.contains("web_search"));
}

#[test]
fn runtime_records_round_trip_and_offline_snapshots_stay_truthful() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let store = emp_codex::configuration::runtime::RuntimeStore::new(
        directory.path().join("state/runtime.json"),
    );
    assert!(store.load().unwrap().is_none());

    let record = store
        .save(
            "reload_required",
            "emp",
            "applied",
            &[
                "work/gpt-5".to_owned(),
                "work/gpt-5".to_owned(),
                String::new(),
            ],
            true,
            "waiting for user",
        )
        .expect("save");
    assert_eq!(record.expected_models, ["work/gpt-5"]);
    assert_eq!(
        store.load().unwrap().expect("record").state,
        "reload_required"
    );

    // Offline status never claims a live verification happened.
    let snapshot = emp_codex::configuration::runtime::offline_snapshot(Some(&record), "stale");
    assert_eq!(snapshot["state"], "reload_required");
    assert_eq!(snapshot["verified"], false);
    assert_eq!(snapshot["last_known"]["state"], "reload_required");
    let empty = emp_codex::configuration::runtime::offline_snapshot(None, "stale");
    assert_eq!(empty["state"], "not_checked");
    assert_eq!(empty["last_known"], serde_json::Value::Null);
}
