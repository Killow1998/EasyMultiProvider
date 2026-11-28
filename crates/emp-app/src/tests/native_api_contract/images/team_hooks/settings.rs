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
    concurrent_settings_save(Some("config_revision_conflict"), |server, _| {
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
    let body = config.versioned().unwrap().stamp(json!({"aero_profiles":[{
        "id":"aero/late","name":"late","route_names":[],
        "planner":{"model":"gpt-6.1-sol"},"executor":{"model":"gpt-6.1-sol"},
    }]}));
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
    let exercise = Arc::new(AtomicBool::new(true));
    let team = install_contract(
        &server,
        root.path(),
        "team",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
        json!({(HookPhase::ProjectCatalog.method()):"catalog_state"}),
        move |request| {
            if request["method"] == HookPhase::ProjectCatalog.method()
                && exercise.swap(false, Ordering::AcqRel)
            {
                entered.send(()).unwrap();
                resume
                    .lock()
                    .unwrap()
                    .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
                    .unwrap();
            }
            Ok(claim(json!({"hide":[],"add":[{
                "id":"team/save-projection","owner":"team","model":{"visibility":"list"}
            }]})))
        },
    );
    let (saving, committing) = mpsc::channel();
    let (reading, callback) = mpsc::channel();
    let deadline = Deadline::after(crate::tests::response_timeout());
    *state
        .lifecycle
        .test_hooks
        .before_configuration_commit
        .lock()
        .unwrap() = Some(Box::new(move || {
        saving.send(()).unwrap();
        callback.recv_timeout(deadline.remaining()).unwrap();
    }));
    *state
        .backend
        .modules
        .registry
        .probes
        .before_team_host_read
        .lock()
        .unwrap() = Some(Box::new(move || reading.send(()).unwrap()));

    let address = server.local_addr();
    let session = session_header(&server);
    let query = format!(
        "GET /v1/models HTTP/1.1\r\nHost: {address}\r\n{session}\r\nConnection: close\r\n\r\n"
    );
    let response = Observation::spawn(move |probe| {
        probe.observe(|deadline| {
            let mut stream = deadline.io(deadline.connect(address).unwrap());
            stream.write_all(query.as_bytes()).unwrap();
            crate::tests::complete_response_from(&mut stream, deadline)
        });
    });
    let projected = response.begin(
        deadline,
        "catalog response during online configuration save",
    );
    waiting.recv_timeout(deadline.remaining()).unwrap();
    let snapshot = state.backend.configuration.versioned().unwrap();
    let patch = snapshot.stamp(
        json!({"aero_profiles":[{"id":"aero/late","name":"late","route_names":[],
            "planner":{"model":"gpt-6.1-sol"},"executor":{"model":"gpt-6.1-sol"}}]}),
    );
    let mut save = open_post_stream(
        &server,
        "/api/config",
        &serde_json::to_vec(&patch).unwrap(),
        &[&session],
    );
    committing.recv_timeout(deadline.remaining()).unwrap();
    release.send(()).unwrap();
    let wire = projected.wait().unwrap();
    let body = crate::tests::catalog_api_contract::parsed_body(&wire);
    assert!(
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "team/save-projection"),
        "{wire}"
    );
    let saved = complete_response(&mut save);
    assert!(saved.starts_with("HTTP/1.1 200"), "{saved}");
    server.shutdown().unwrap();
    drop((team, aero));
}
