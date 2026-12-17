use super::*;
use crate::lifecycle::ServerHandle;
use std::net::{IpAddr, Ipv4Addr};

#[test]
fn loopback_upgrade_preserves_native_settings_and_static_catalogs() {
    for dynamic in [false, true] {
        for owned_sideband in [false, true] {
            let directory = emp_test_support::fixture_dir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let app_config = root.join("config.json");
            std::fs::write(&app_config, br#"{"auto_enable_on_start":false}"#).unwrap();
            let codex = root.join("codex");
            std::fs::create_dir(&codex).unwrap();
            let original = "# user settings\nopenai_base_url = \"https://native.example/v1\"\nexperimental_realtime_ws_base_url = \"https://voice.example/v1\"\nmodel = \"kept\"\n";
            std::fs::write(codex.join("config.toml"), original).unwrap();
            let auth = codex.join("auth.json");
            if dynamic {
                std::fs::write(&auth, br#"{"tokens":{"access_token":"fixture-native","account_id":"fixture-account"}}"#).unwrap();
            }
            let server = ServerHandle::start_with_config_options(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                0,
                &app_config,
                "missing-test-codex",
                auth,
            )
            .unwrap();
            let manager = &server.state.backend.integration.manager;
            let previous = format!("http://127.0.0.1:{}/v1", server.local_addr().port());
            let desired = format!("http://localhost:{}/v1", server.local_addr().port());
            let catalog = generated_catalog_path(&server.state)
                .to_string_lossy()
                .into_owned();
            assert!(
                manager
                    .enable_with_options(
                        &previous,
                        Some(&catalog),
                        true,
                        owned_sideband.then_some(previous.as_str()),
                        None,
                    )
                    .unwrap()
                    .ok()
            );

            reconcile_with_base_url(&server.state, &desired).unwrap();
            let status = manager.status().unwrap();
            assert_eq!(status.state, "active");
            assert!(
                server
                    .state
                    .backend
                    .integration
                    .startup_conflicts
                    .lock()
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                status.fields["openai_base_url"].value.as_deref(),
                Some(desired.as_str())
            );
            assert_eq!(
                status.fields["model_catalog_json"].value.as_deref(),
                (!dynamic).then_some(catalog.as_str())
            );
            assert_eq!(
                status.fields[emp_codex::configuration::REALTIME_SIDEBAND_FIELD]
                    .value
                    .as_deref(),
                Some(if dynamic || owned_sideband {
                    desired.as_str()
                } else {
                    "https://voice.example/v1"
                })
            );
            let lease_before = std::fs::read(manager.lease_path()).unwrap();
            reconcile_with_base_url(&server.state, &desired).unwrap();
            let lease_after: serde_json::Value =
                serde_json::from_slice(&std::fs::read(manager.lease_path()).unwrap()).unwrap();
            let lease_before: serde_json::Value = serde_json::from_slice(&lease_before).unwrap();
            assert_eq!(
                lease_after["fields"], lease_before["fields"],
                "repeated startup keeps the original restoration baseline"
            );
            server.shutdown().unwrap();
            assert_eq!(
                std::fs::read_to_string(codex.join("config.toml")).unwrap(),
                original
            );
        }
    }
}

#[test]
fn loopback_upgrade_preserves_foreign_listener_and_external_edits() {
    for external_edit in [false, true] {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let config = root.join("config.json");
        std::fs::write(&config, br#"{"auto_enable_on_start":false}"#).unwrap();
        let codex = root.join("codex");
        std::fs::create_dir(&codex).unwrap();
        std::fs::write(codex.join("config.toml"), "model = \"kept\"\n").unwrap();
        let server = ServerHandle::start_with_config_options(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            0,
            &config,
            "missing-test-codex",
            codex.join("auth.json"),
        )
        .unwrap();
        let manager = &server.state.backend.integration.manager;
        let port = server.local_addr().port();
        let previous = format!(
            "http://127.0.0.1:{}/v1",
            if external_edit { port } else { port - 1 }
        );
        let mut previous_manager = manager.clone();
        previous_manager.instance_id = "previous-instance".into();
        assert!(previous_manager.enable(&previous, None, true).unwrap().ok());
        if external_edit {
            std::fs::write(
                manager.config_path(),
                "openai_base_url = \"https://changed.example/v1\"\nmodel = \"kept\"\n",
            )
            .unwrap();
        }
        let before = std::fs::read(manager.config_path()).unwrap();
        let lease_before = std::fs::read(manager.lease_path()).unwrap();
        reconcile_with_base_url(&server.state, &format!("http://localhost:{port}/v1")).unwrap();
        assert_eq!(std::fs::read(manager.config_path()).unwrap(), before);
        assert_eq!(std::fs::read(manager.lease_path()).unwrap(), lease_before);
        if !external_edit {
            assert_eq!(
                *server
                    .state
                    .backend
                    .integration
                    .startup_conflicts
                    .lock()
                    .unwrap(),
                vec!["listener_mismatch"]
            );
        } else {
            assert_eq!(manager.status().unwrap().state, "conflict");
        }
        server.shutdown().unwrap();
        assert_eq!(std::fs::read(codex.join("config.toml")).unwrap(), before);
    }
}

#[test]
fn startup_recovers_missing_local_auth_with_the_managed_image_mcp() {
    startup_recovers_managed_image_mcp(false, false);
}

#[test]
fn startup_upgrades_legacy_local_auth_with_the_managed_image_mcp() {
    startup_recovers_managed_image_mcp(true, false);
}

#[test]
fn startup_moves_a_subscription_lease_to_the_static_catalog_after_recreating_local_auth() {
    startup_recovers_managed_image_mcp(false, true);
}

#[test]
fn failed_takeover_keeps_an_upgraded_legacy_local_auth() {
    use crate::services::integration::enable::{EnableError, with_local_auth};
    use emp_codex::configuration::local_auth;
    let directory = emp_test_support::fixture_dir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let config = root.join("config.json");
    std::fs::write(&config, br#"{"auto_enable_on_start":false}"#).unwrap();
    let codex = root.join("codex");
    std::fs::create_dir(&codex).unwrap();
    let auth = codex.join("auth.json");
    let server = ServerHandle::start_with_config_options(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        0,
        &config,
        "missing-test-codex",
        auth.clone(),
    )
    .unwrap();
    for store in ["keyring", "auto"] {
        std::fs::write(
            codex.join("config.toml"),
            format!("cli_auth_credentials_store = {store:?}"),
        )
        .unwrap();
        assert!(matches!(
            with_local_auth(&server.state, |_, _| panic!("unconfirmed login")),
            Err(EnableError::UnknownLogin)
        ));
        assert!(!auth.exists());
    }
    std::fs::write(
        codex.join("config.toml"),
        "cli_auth_credentials_store = \"file\"",
    )
    .unwrap();
    let key = server.state.backend.gateway_key.clone();
    emp_state::atomic_write_private_state(
        &auth,
        &serde_json::to_vec(&serde_json::json!({
            "OPENAI_API_KEY":key,"emp_local_connection":true
        }))
        .unwrap(),
    )
    .unwrap();

    let failed = with_local_auth(&server.state, |created, _| {
        assert!(created, "legacy file is upgraded in place");
        Err(EnableError::Unavailable(409))
    });
    assert!(failed.is_err());
    let kept = local_auth::read(&auth)
        .unwrap()
        .expect("upgraded credential kept");
    assert_eq!(kept["auth_mode"], "apikey");
    assert_eq!(kept["OPENAI_API_KEY"], key.as_str());
    server.shutdown().unwrap();
}

fn startup_recovers_managed_image_mcp(legacy: bool, subscription_lease: bool) {
    use emp_codex::configuration::{IMAGE_MCP_FIELD, ImageMcpConfig, local_auth};
    let directory = emp_test_support::fixture_dir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let config = root.join("config.json");
    std::fs::write(&config, br#"{"auto_enable_on_start":false}"#).unwrap();
    let codex = root.join("codex");
    std::fs::create_dir(&codex).unwrap();
    let auth = codex.join("auth.json");
    let server = ServerHandle::start_with_config_options(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        0,
        &config,
        "missing-test-codex",
        auth.clone(),
    )
    .unwrap();
    let state = &server.state;
    let manager = &state.backend.integration.manager;
    let catalog = generated_catalog_path(state);
    let images = ImageMcpConfig {
        command: std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        key_file: root
            .join("state/gateway-key")
            .to_string_lossy()
            .into_owned(),
    };
    assert!(
        manager
            .enable_with_options(
                &state.base_url,
                (!subscription_lease).then(|| catalog.to_str().unwrap()),
                true,
                subscription_lease.then_some(state.base_url.as_str()),
                Some(&images),
            )
            .unwrap()
            .ok()
    );
    let expected_mcp = manager.status().unwrap().fields[IMAGE_MCP_FIELD].clone();
    if legacy {
        emp_state::atomic_write_private_state(
            &auth,
            &serde_json::to_vec(&serde_json::json!({
                "OPENAI_API_KEY":state.backend.gateway_key,"emp_local_connection":true
            }))
            .unwrap(),
        )
        .unwrap();
    } else {
        assert!(local_auth::read(&auth).unwrap().is_none());
    }

    reconcile(state).unwrap();
    let restored = local_auth::read(&auth).unwrap().unwrap();
    assert!(local_auth::is_local(&restored));
    assert_eq!(restored["auth_mode"], "apikey");
    assert_eq!(restored["OPENAI_API_KEY"], state.backend.gateway_key);
    let status = manager.status().unwrap();
    assert_eq!(status.state, "active");
    assert_eq!(status.fields[IMAGE_MCP_FIELD], expected_mcp);
    assert_eq!(
        status.fields["model_catalog_json"].value.as_deref(),
        catalog.to_str()
    );
    server.shutdown().unwrap();
}
