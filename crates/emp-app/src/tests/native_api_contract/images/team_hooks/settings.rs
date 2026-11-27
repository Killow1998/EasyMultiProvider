use super::*;
use emp_modules::{handshake::AERO_ID, manifest::settings::NORMALIZE};
use std::sync::{Mutex, mpsc};

#[test]
fn admitted_settings_save_cannot_commit_after_generation_revocation() {
    concurrent_settings_save(Some("module_generation_inactive"), |server, generation| {
        server
            .state
            .backend
            .modules
            .registry
            .revoke(AERO_ID, generation);
    });
}

#[test]
fn admitted_settings_save_cannot_overwrite_a_concurrent_configuration() {
    concurrent_settings_save(Some("aero.settings_changed"), |server, _| {
        let body = json!({"language":"zh-CN"});
        let wire = post(
            server,
            "/api/language",
            &serde_json::to_vec(&body).unwrap(),
            &[&session_header(server)],
        );
        assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
        assert_eq!(
            server.state.backend.configuration.read().unwrap()["language"],
            "zh-CN"
        );
    });
}

#[test]
fn admitted_settings_save_survives_a_refresh_without_source_changes() {
    concurrent_settings_save(None, |server, _| {
        let reply = post(
            server,
            "/api/catalog/refresh",
            b"{}",
            &[&session_header(server)],
        );
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    });
}

fn concurrent_settings_save(
    expected: Option<&str>,
    concurrent_change: impl FnOnce(&ServerHandle, u64),
) {
    let (root, server) =
        image_server_with("http://127.0.0.1:1", "missing-test-codex", |_, config| {
            config["language"] = json!("en");
            config["aero_profiles"] = json!([]);
        });
    let generation = 4;
    let (entered, waiting) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    let process = install_contract(
        &server,
        root.path(),
        AERO_ID,
        generation,
        json!([{"type":"settings_section","section":"aero_profiles"}]),
        json!({(NORMALIZE):"host_reply"}),
        move |request| {
            if request["method"] == NORMALIZE {
                entered.send(request["params"].clone()).unwrap();
                resume
                    .lock()
                    .unwrap()
                    .recv_timeout(deadline.remaining())
                    .unwrap();
                return Ok(json!({"value":request["params"]["proposed"]}));
            }
            Ok(Value::Null)
        },
    );
    let config = &server.state.backend.configuration;
    let body = json!({"aero_profiles":[{
        "id":"aero/late","name":"late","route_names":[],
        "planner":{"model":"gpt-6.1-sol"},"executor":{"model":"gpt-6.1-sol"},
    }]});
    let address = server.local_addr();
    let request = crate::server::http::tests::json_request(
        address.port(),
        "/api/config",
        &[&session_header(&server), "Connection: close"],
        &serde_json::to_vec(&body).unwrap(),
    );
    let response = Observation::spawn(move |probe| {
        probe.observe(|deadline| {
            let mut stream = deadline.io(deadline.connect(address).unwrap());
            stream.write_all(&request).unwrap();
            crate::tests::complete_response_from(&mut stream, deadline)
        });
    });
    let saved = response.begin(deadline, "settings response after concurrent change");
    let params = waiting.recv_timeout(deadline.remaining()).unwrap();
    assert_eq!(
        params,
        json!({"before":[],"proposed":body["aero_profiles"]})
    );
    concurrent_change(&server, generation);
    let before = std::fs::read(&config.config_path).unwrap();
    release.send(()).unwrap();
    let wire = saved.wait().unwrap();
    if let Some(expected) = expected {
        assert!(wire.starts_with("HTTP/1.1 409"), "{wire}");
        assert!(wire.contains(expected), "{wire}");
        assert_eq!(std::fs::read(&config.config_path).unwrap(), before);
    } else {
        assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
        assert_eq!(
            config.read().unwrap()["aero_profiles"],
            body["aero_profiles"]
        );
    }
    server.shutdown().unwrap();
    drop(process);
}

#[cfg(unix)]
#[test]
fn catalog_projection_can_finish_during_configuration_save() {
    let (root, server) = image_server_with("http://127.0.0.1:1", "missing-test-codex", |_, _| {});
    let state = &server.state;
    let aero = install_contract(
        &server,
        root.path(),
        AERO_ID,
        4,
        json!([{"type":"settings_section","section":"aero_profiles"}]),
        json!({(NORMALIZE):"host_reply"}),
        |request| Ok(json!({"value":request["params"]["proposed"]})),
    );
    let (entered, waiting) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    let exercise = Arc::new(AtomicBool::new(false));
    let exercise_hook = exercise.clone();
    let hook_state = state.clone();
    let team = install_contract(
        &server,
        root.path(),
        "team",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
        json!({(HookPhase::ProjectCatalog.method()):"host_reply"}),
        move |request| {
            if request["method"] == HookPhase::ProjectCatalog.method()
                && exercise_hook.swap(false, Ordering::AcqRel)
            {
                assert!(hook_state.backend.configuration.try_lock().is_err());
                entered.send(()).unwrap();
                resume
                    .lock()
                    .unwrap()
                    .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
                    .unwrap();
            }
            Ok(claim(json!({"hide":[],"add":[]})))
        },
    );
    let configuration = &state.backend.configuration;
    let snapshot = configuration.snapshot().unwrap();
    let state_for_projection = state.clone();
    let built = Observation::spawn(move |probe| {
        probe.observe(|_| {
            crate::services::catalog::server_catalog(&state_for_projection, &snapshot)
        });
    });
    let held = configuration.edit().unwrap();
    exercise.store(true, Ordering::Release);
    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    let projected = built.begin(
        deadline,
        "catalog projection while configuration save holds lock",
    );
    waiting.recv_timeout(deadline.remaining()).unwrap();
    release.send(()).unwrap();
    let result = projected.wait().unwrap();
    assert!(result["models"].is_array());
    drop(held);

    let saved = post(
        &server,
        "/api/config",
        br#"{"aero_profiles":[{"id":"aero/late","name":"late","route_names":[],
            "planner":{"model":"gpt-6.1-sol"},"executor":{"model":"gpt-6.1-sol"}}]}"#,
        &[&session_header(&server)],
    );
    assert!(saved.starts_with("HTTP/1.1 200"), "{saved}");
    server.shutdown().unwrap();
    drop((team, aero));
}
