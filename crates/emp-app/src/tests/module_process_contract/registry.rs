use super::{budget, fixture};
use crate::{
    http::request::{MAX_HEADER_BYTES, request_head_end},
    lifecycle::ServerHandle,
    modules::{
        process::{ModuleProcess, ValidatedManifest},
        registry::shortest_credential_header,
    },
    server::http::tests::{
        assert_status, assert_wire, connect_wire_from, json_body, json_request, request,
    },
};
use emp_modules::{
    manifest::{HookPhase, RouteAuth},
    peer::{CallError, Handlers},
};
use emp_test_support::{fixture_dir, test_timeout};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PREFIX: &str = "/api/module-runtime/fixture-module";

async fn start(
    state_dir: &Path,
    id: &str,
    contributions: Value,
) -> (ModuleProcess, ValidatedManifest) {
    let manifest = json!({
        "id": id, "module_version": "1.0.0",
        "host_api": {"major": 3, "min_minor": 0}, "contributions": contributions,
    });
    let mut command = fixture("registry");
    command.env("EMP_TEST_API3_REGISTRY_MANIFEST", manifest.to_string());
    ModuleProcess::start(command, state_dir, Handlers::default(), budget(), None)
        .await
        .unwrap()
}

pub(super) fn with_registry_server(check: impl AsyncFnOnce(&ServerHandle, &Path)) {
    with_runtime_fixture(fixture_dir().unwrap(), check);
}

#[test]
fn module_routes_match_literal_paths_and_authorize_before_handoff() {
    with_registry_server(check_routes);
}

#[test]
fn half_closed_requests_receive_complete_module_route_errors() {
    with_registry_server(async |server, state_dir| {
        let (process, manifest) = start(
            state_dir,
            "fixture-module",
            json!([
                {"type":"http_route","id":"root","method":"GET","path":"/","auth":"management"},
            ]),
        )
        .await;
        let address = server.local_addr();
        let port = address.port();
        let backend = &server.state.backend;
        backend
            .modules
            .registry
            .publish(manifest, 1, &process, port, backend.gateway_key.len())
            .unwrap();
        let session = format!("X-EMP-Session: {}", server.session_token());
        for (path, headers, status, message) in [
            ("/missing", [].as_slice(), 404, "not found"),
            ("/", [].as_slice(), 401, "management session is required"),
            (
                "/",
                [session.as_str()].as_slice(),
                503,
                "module data endpoint is unavailable",
            ),
        ] {
            let wire = request(port, "GET", &format!("{PREFIX}{path}"), headers, b"");
            let reply = assert_wire(address, &wire, true, status).await;
            assert_eq!(json_body(&reply)["error"]["message"], message);
        }
        process.stop().await.unwrap();
    });
}

#[test]
fn v3_slots_close_legacy_urls_policies_and_writers() {
    let dir = fixture_dir().unwrap();
    seed_team_profile(dir.path(), json!({}));
    with_runtime_fixture(dir, async |server, state_dir| {
        let state = &server.state;
        let backend = &state.backend;
        let registry = &backend.modules.registry;
        let address = server.local_addr();
        let port = address.port();
        let session = format!("X-EMP-Session: {}", server.session_token());
        let issue = json_request(
            port,
            "/api/gateway/clients",
            &[&session],
            br#"{"name":"Device"}"#,
        );
        let issued = json_body(&assert_wire(address, &issue, false, 200).await);
        let device_key = format!(
            "Authorization: Bearer {}",
            issued["api_key"].as_str().unwrap()
        );
        let inference = json_request(port, "/v1/responses", &[&device_key], b"{}");
        assert_wire(address, &inference, false, 400).await;
        let local_key = format!("Authorization: Bearer {}", backend.gateway_key);
        let shared = json_request(port, "/v1/responses", &[&local_key], b"{}");
        assert_wire(address, &shared, false, 400).await;
        let scope = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:fixture";
        let ledger = &backend.usage.ledger;
        ledger
            .record_completion(
                &json!({"route":"responses","attempts":1,"request_id":"fixture-team-report",
            "upstream_model":"demo/model","team_usage":{"scope":scope,"share":"fixture"}}),
                2.0,
                1.0,
                2.0,
            )
            .unwrap();
        let queued = ledger.team_events(scope).unwrap();
        assert_eq!(queued.len(), 1);

        let contributions = json!([
            {"type":"http_route","id":"status","method":"GET","path":"/","auth":"management"},
            {"type":"hook","phase":"check_access"}, {"type":"catalog"},
            {"type":"panel","id":"settings","entry":"status.js","revision":"1"},
        ]);
        let mut processes = Vec::new();
        for id in ["decision", "gateway", "team", "aero"] {
            let (process, manifest) = start(state_dir, id, contributions.clone()).await;
            registry
                .publish(manifest, 1, &process, port, backend.gateway_key.len())
                .unwrap();
            processes.push(process);
        }

        for (method, path, body) in [
            ("GET", "/api/gateway/clients", b"".as_slice()),
            ("POST", "/v1/decisions", b"{}".as_slice()),
            ("POST", "/api/team/logout", b"{}".as_slice()),
        ] {
            let wire = if method == "POST" {
                json_request(port, path, &[&session], body)
            } else {
                request(port, method, path, &[&session], body)
            };
            let reply = assert_wire(address, &wire, false, 404).await;
            assert_eq!(
                json_body(&reply)["error"]["code"],
                "module_disabled",
                "{path}"
            );
        }
        assert_wire(address, &inference, false, 401).await;
        assert_wire(address, &shared, false, 401).await;
        let (processed, opportunity) = tokio::sync::oneshot::channel();
        *state.lifecycle.test_hooks.team_background.lock().unwrap() = Some(processed);
        crate::modules::legacy_policy(state).completion_recorded(&json!({"team_usage": {}}));
        assert!(
            !tokio::time::timeout(budget(), opportunity)
                .await
                .unwrap()
                .unwrap()
        );
        assert_eq!(ledger.team_events(scope).unwrap(), queued);

        let mut config = backend.configuration.snapshot().unwrap();
        config["aero_profiles"] = json!([{
            "name":"fixture", "route_names":[],
            "planner":{"model":"demo/model"}, "executor":{"model":"demo/model"}
        }]);
        *backend.configuration.test_config().lock().unwrap() = config.clone();
        let mut catalog = json!({"models":[{"slug":"demo/model"}]});
        crate::modules::legacy_policy(state).augment_catalog(&config, &mut catalog);
        assert_eq!(catalog["models"], json!([{"slug":"demo/model"}]));

        for path in ["/v1/responses", "/v1/responses/compact"] {
            let wire = json_request(
                port,
                path,
                &[&session],
                br#"{"model":"aero/fixture","input":"fixture"}"#,
            );
            let reply = assert_wire(address, &wire, false, 404).await;
            assert_ne!(json_body(&reply)["error"]["code"], "aero_session_required");
        }
        let token = server.session_token().to_owned();
        tokio::task::spawn_blocking(move || {
            let mut socket = emp_test_support::websocket::ClientWebSocket::connect(
                &format!("ws://{address}/v1/responses"),
                &[("X-EMP-Session".into(), token)].into(),
                test_timeout(Duration::from_secs(5)).duration(),
            )
            .unwrap();
            socket
                .send_json(
                    &json!({"type":"response.create","model":"aero/fixture","input":"fixture"}),
                )
                .unwrap();
            let mut error = socket.receive_json().unwrap().unwrap();
            if error["type"] == "codex.response.metadata" {
                error = socket.receive_json().unwrap().unwrap();
            }
            assert_eq!(error["type"], "error", "{error}");
            assert_eq!(error["status"], 404, "{error}");
            assert_ne!(error["error"]["code"], "aero_session_required");
            socket.close();
        })
        .await
        .unwrap();

        let wire = request(
            port,
            "GET",
            "/api/module-runtime/gateway/",
            &[&session],
            b"",
        );
        let reply = assert_wire(address, &wire, false, 503).await;
        assert_eq!(
            json_body(&reply)["error"]["message"],
            "module data endpoint is unavailable"
        );
        assert_eq!(
            std::mem::take(&mut *state.lifecycle.test_hooks.module_routes.lock().unwrap()),
            [("gateway".into(), "status".into(), 1, "local".into())]
        );
        let active = registry.get("gateway").unwrap();
        assert!(active.catalog);
        assert!(active.hooks.contains(&HookPhase::CheckAccess));
        assert_eq!(active.panels["settings"].entry, "status.js");

        for process in processes {
            process.stop().await.unwrap();
        }
    });
}

async fn check_routes(server: &ServerHandle, state_dir: &Path) {
    let address = server.local_addr();
    let port = address.port();
    let send = async |method, path, headers: &[&str], status| {
        let path = format!("{PREFIX}{path}");
        assert_wire(
            address,
            &request(port, method, &path, headers, b""),
            false,
            status,
        )
        .await
    };
    let state = &server.state;
    let registry = &state.backend.modules.registry;
    let records = &state.lifecycle.test_hooks.module_routes;
    let session = format!("X-EMP-Session: {}", server.session_token());
    let key_len = state.backend.gateway_key.len();
    let local_key = format!("Authorization: Bearer {}", state.backend.gateway_key);
    let origin = format!("Origin: http://localhost:{port}");
    let (old, manifest) = start(state_dir, "fixture-module", json!([
        {"type":"http_route","id":"root","method":"GET","path":"/","auth":"management"},
        {"type":"http_route","id":"put","method":"PUT","path":"/items/%61","auth":"proxy"},
        {"type":"http_route","id":"patch","method":"PATCH","path":"/items/%61","auth":"local_proxy"},
        {"type":"http_route","id":"post","method":"POST","path":"/items","auth":"management"},
        {"type":"http_route","id":"delete","method":"DELETE","path":"/items","auth":"management"},
        {"type":"hook","phase":"check_access"}, {"type":"catalog"},
        {"type":"panel","id":"status","entry":"status.js","revision":"1"},
    ])).await;
    registry.publish(manifest, 1, &old, port, key_len).unwrap();
    let declarations = registry.get("fixture-module").unwrap();
    assert!(declarations.hooks.contains(&HookPhase::CheckAccess));
    assert!(declarations.catalog);
    let panel = &declarations.panels["status"];
    assert_eq!(
        (panel.entry.as_str(), panel.revision.as_str()),
        ("status.js", "1")
    );

    let device = json_request(
        port,
        "/api/gateway/clients",
        &[&session],
        br#"{"name":"Device"}"#,
    );
    let issued = json_body(&assert_wire(address, &device, false, 200).await);
    let device_key = format!(
        "Authorization: Bearer {}",
        issued["api_key"].as_str().unwrap()
    );
    let device_id = issued["id"].as_str().unwrap();
    for (method, path, headers, status) in [
        ("GET", "", Vec::<&str>::new(), 404),
        ("GET", "/undeclared", vec![], 404),
        ("PUT", "/items/a", vec![&device_key], 404),
        ("PATCH", "/", vec![], 405),
        ("PUT", "/", vec![], 405),
        ("HEAD", "/", vec![], 405),
        ("OPTIONS", "/", vec![], 405),
        ("GET", "/", vec![], 401),
        ("GET", "/", vec![&device_key], 401),
        (
            "GET",
            "/",
            vec![&session, "Origin: https://foreign.invalid"],
            403,
        ),
        ("PUT", "/items/%61", vec![], 401),
        ("PUT", "/items/%61", vec![&device_key, &device_key], 401),
        (
            "PUT",
            "/items/%61",
            vec![&device_key, "Origin: https://foreign.invalid"],
            403,
        ),
        ("PATCH", "/items/%61", vec![], 401),
        ("PATCH", "/items/%61", vec![&device_key], 401),
        (
            "PATCH",
            "/items/%61",
            vec!["Authorization: Bearer wrong"],
            401,
        ),
        ("PATCH", "/items/%61", vec![&local_key, &local_key], 401),
        ("PATCH", "/items/%61", vec![&local_key, &origin], 403),
        (
            "PATCH",
            "/items/%61",
            vec![&local_key, "Host: foreign.invalid"],
            403,
        ),
    ] {
        let reply = send(method, path, &headers, status).await;
        if status == 405 {
            assert!(String::from_utf8_lossy(&reply).contains("\r\nAllow: GET\r\n"));
        }
    }
    let wire = request(
        port,
        "PATCH",
        &format!("{PREFIX}/items/%61"),
        &[&local_key, "X-EMP-Peer-IP: 127.0.0.1"],
        b"",
    );
    let remote_reply =
        tokio::time::timeout(test_timeout(Duration::from_secs(15)).duration(), async {
            let (mut client, connection) =
                connect_wire_from(state, Some([192, 0, 2, 1].into())).await;
            client.write_all(&wire).await.unwrap();
            let mut reply = Vec::new();
            client.read_to_end(&mut reply).await.unwrap();
            connection.await.unwrap();
            reply
        })
        .await
        .unwrap();
    assert_status(&remote_reply, 403);
    assert!(records.lock().unwrap().is_empty());

    for (method, path, header, id, caller) in [
        ("GET", "/?x=/undeclared", &session, "root", "local"),
        ("POST", "/items", &session, "post", "local"),
        ("DELETE", "/items", &session, "delete", "local"),
        ("PUT", "/items/%61?q=1", &device_key, "put", device_id),
        ("PATCH", "/items/%61", &local_key, "patch", "local"),
    ] {
        send(method, path, &[header], 503).await;
        assert_eq!(
            std::mem::take(&mut *records.lock().unwrap()),
            [("fixture-module".into(), id.to_owned(), 1, caller.to_owned())]
        );
    }
    let reply = send("POST", "/items/%61", &[], 405).await;
    assert!(String::from_utf8_lossy(&reply).contains("\r\nAllow: PATCH, PUT\r\n"));

    let (invalid, manifest) = start(state_dir, "fixture-module", json!([
        {"type":"http_route","id":"invalid","method":"GET","path":"/cannot match","auth":"management"},
    ])).await;
    assert!(
        registry
            .publish(manifest, 2, &invalid, port, key_len)
            .is_err()
    );
    invalid.stop().await.unwrap();
    send("GET", "/", &[&session], 503).await;
    assert_eq!(
        std::mem::take(&mut *records.lock().unwrap()),
        [("fixture-module".into(), "root".into(), 1, "local".into())]
    );

    let (new, manifest) = start(state_dir, "fixture-module", json!([
        {"type":"http_route","id":"new-put","method":"PUT","path":"/items/%61","auth":"proxy"},
        {"type":"http_route","id":"new-patch","method":"PATCH","path":"/items/%61","auth":"local_proxy"},
    ])).await;
    registry.publish(manifest, 3, &new, port, key_len).unwrap();
    assert!(matches!(
        old.connection().call("module.exit", Value::Null, budget()),
        Err(CallError::Disconnected)
    ));
    assert!(old.stop().await.unwrap().success());
    registry.revoke("fixture-module", 1);
    send("GET", "/", &[&session], 404).await;
    send("PUT", "/items/%61", &[&device_key], 503).await;
    assert_eq!(
        std::mem::take(&mut *records.lock().unwrap()),
        [(
            "fixture-module".into(),
            "new-put".into(),
            3,
            device_id.into()
        )]
    );

    state.lifecycle.updates().close();
    for (method, header) in [("PUT", &device_key), ("PATCH", &local_key)] {
        let reply = send(method, "/items/%61", &[header], 503).await;
        assert_eq!(json_body(&reply)["error"]["code"], "updating");
    }
    registry.revoke("fixture-module", 3);
    send("PUT", "/items/%61", &[&device_key], 404).await;
    assert!(records.lock().unwrap().is_empty());
    new.stop().await.unwrap();
}

#[test]
fn module_routes_fit_the_authenticated_request_head_before_publication() {
    with_registry_server(async |server, state_dir| {
        let address = server.local_addr();
        let port = address.port();
        let state = &server.state;
        let registry = &state.backend.modules.registry;
        let records = &state.lifecycle.test_hooks.module_routes;
        let key_len = state.backend.gateway_key.len();
        let host = format!("Host:127.0.0.1:{port}");
        let session = format!("X-EMP-Session:{}", server.session_token());
        let wire = |path: &str| {
            request(
                port,
                "GET",
                &format!("{PREFIX}{path}"),
                &[&host, &session],
                b"",
            )
        };
        let exact = format!("/{}", "x".repeat(8192 + 4 - wire("/").len()));
        let oversized = format!("{exact}x");
        let contribution = |id: &str, path: &str| {
            json!([
                {"type":"http_route","id":id,"method":"GET","path":path,"auth":"management"},
            ])
        };

        let (old, manifest) = start(state_dir, "fixture-module", contribution("old", "/")).await;
        registry.publish(manifest, 1, &old, port, key_len).unwrap();
        let (invalid, manifest) = start(
            state_dir,
            "fixture-module",
            contribution("oversized", &oversized),
        )
        .await;
        assert!(
            registry
                .publish(manifest, 2, &invalid, port, key_len)
                .is_err()
        );
        invalid.stop().await.unwrap();
        assert_wire(address, &wire(&oversized), false, 400).await;
        assert_wire(address, &wire("/"), false, 503).await;
        assert_eq!(
            std::mem::take(&mut *records.lock().unwrap()),
            [("fixture-module".into(), "old".into(), 1, "local".into())],
        );

        let (new, manifest) =
            start(state_dir, "fixture-module", contribution("exact", &exact)).await;
        registry.publish(manifest, 3, &new, port, key_len).unwrap();
        assert_wire(address, &wire(&exact), false, 503).await;
        assert_eq!(
            std::mem::take(&mut *records.lock().unwrap()),
            [("fixture-module".into(), "exact".into(), 3, "local".into())],
        );
        old.stop().await.unwrap();
        new.stop().await.unwrap();
    });
}

#[test]
fn proxy_route_publication_allows_the_shortest_native_bearer() {
    with_registry_server(async |server, state_dir| {
        let address = server.local_addr();
        let port = address.port();
        let state = &server.state;
        let registry = &state.backend.modules.registry;
        let records = &state.lifecycle.test_hooks.module_routes;
        let key_len = state.backend.gateway_key.len();
        let host = format!("Host:127.0.0.1:{port}");
        let session = format!("X-EMP-Session:{}", server.session_token());
        let bearer = "Authorization:Bearer x";
        let wire = |path: &str, credential: &str| {
            request(
                port,
                "GET",
                &format!("{PREFIX}{path}"),
                &[&host, credential],
                b"",
            )
        };
        let shortest = shortest_credential_header(RouteAuth::Proxy, key_len);
        let exact = format!(
            "/{}",
            "x".repeat(MAX_HEADER_BYTES + 4 - wire("/", &shortest).len())
        );
        let oversized = format!("{exact}x");
        let exact_bearer = wire(&exact, bearer);
        assert_eq!(
            request_head_end(&exact_bearer, 0),
            Ok(Some(MAX_HEADER_BYTES + 4))
        );
        let contribution = |id: &str, path: &str| {
            json!([
                {"type":"http_route","id":id,"method":"GET","path":path,"auth":"proxy"},
            ])
        };

        let (old, manifest) =
            start(state_dir, "fixture-module", contribution("exact", &exact)).await;
        registry.publish(manifest, 1, &old, port, key_len).unwrap();
        std::fs::write(
            state_dir.join("auth.json"),
            br#"{"tokens":{"access_token":"x"}}"#,
        )
        .unwrap();
        assert_wire(address, &wire(&exact, &session), false, 400).await;
        assert_wire(address, &exact_bearer, false, 503).await;
        assert_eq!(
            std::mem::take(&mut *records.lock().unwrap()),
            [("fixture-module".into(), "exact".into(), 1, "local".into())],
        );

        let (invalid, manifest) = start(
            state_dir,
            "fixture-module",
            contribution("oversized", &oversized),
        )
        .await;
        assert!(
            registry
                .publish(manifest, 2, &invalid, port, key_len)
                .is_err()
        );
        invalid.stop().await.unwrap();
        assert_wire(address, &wire(&oversized, bearer), false, 400).await;
        assert_wire(address, &exact_bearer, false, 503).await;
        assert_eq!(
            std::mem::take(&mut *records.lock().unwrap()),
            [("fixture-module".into(), "exact".into(), 1, "local".into())],
        );
        old.stop().await.unwrap();
    });
}

#[test]
fn module_routes_dispatch_only_to_the_named_module() {
    with_registry_server(async |server, state_dir| {
        let address = server.local_addr();
        let port = address.port();
        let state = &server.state;
        let registry = &state.backend.modules.registry;
        let records = &state.lifecycle.test_hooks.module_routes;
        let key_len = state.backend.gateway_key.len();
        let session = format!("X-EMP-Session: {}", server.session_token());
        let mut processes = Vec::new();
        for (module, route) in [("a", "route-a"), ("b", "route-b")] {
            let (process, manifest) = start(
                state_dir,
                module,
                json!([
                    {"type":"http_route","id":route,"method":"GET","path":"/x","auth":"management"},
                ]),
            )
            .await;
            registry
                .publish(manifest, 1, &process, port, key_len)
                .unwrap();
            processes.push(process);
        }

        for (module, route) in [("a", "route-a"), ("b", "route-b")] {
            let path = format!("/api/module-runtime/{module}/x");
            assert_wire(
                address,
                &request(port, "GET", &path, &[&session], b""),
                false,
                503,
            )
            .await;
            assert_eq!(
                std::mem::take(&mut *records.lock().unwrap()),
                [(module.into(), route.into(), 1, "local".into())],
            );
        }
        for (method, path, headers) in [
            ("PUT", "/api/module-runtime/demo/", [].as_slice()),
            (
                "GET",
                "/api/module-runtime/unknown/x",
                [&*session].as_slice(),
            ),
            (
                "GET",
                "/api/module-runtime/a/../b/x",
                [&*session].as_slice(),
            ),
            (
                "GET",
                "/api/module-runtime/a/%2E%2E/b/x",
                [&*session].as_slice(),
            ),
        ] {
            assert_wire(
                address,
                &request(port, method, path, headers, b""),
                false,
                404,
            )
            .await;
            assert!(records.lock().unwrap().is_empty());
        }
        for process in processes {
            process.stop().await.unwrap();
        }
    });
}

fn with_runtime_fixture(dir: tempfile::TempDir, check: impl AsyncFnOnce(&ServerHandle, &Path)) {
    let server = ServerHandle::start_for_test(
        [127, 0, 0, 1].into(),
        &dir.path().join("config.json"),
        dir.path().join("auth.json"),
    )
    .unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(check(&server, dir.path()));
    server.shutdown().unwrap();
}

#[test]
fn v3_publication_waits_for_v2_aero_to_disable_and_drain() {
    use crate::server::http::tests::install_worker_fixture;
    use emp_modules::Module;

    let dir = fixture_dir().unwrap();
    install_worker_fixture(
        dir.path(),
        Module::Aero,
        "panel",
        "while read -r line; do :; done",
    );
    with_runtime_fixture(dir, async |server, state_dir| {
        let backend = &server.state.backend;
        let registry = &backend.modules.registry;
        let lease = crate::modules::legacy_runtime(Module::Aero.id())
            .hold_for_test(&backend.modules)
            .unwrap();
        let address = server.local_addr();
        let port = address.port();
        let key_len = backend.gateway_key.len();
        let (first, manifest) = start(state_dir, "aero", json!([])).await;
        assert_eq!(
            registry
                .publish(manifest, 1, &first, port, key_len)
                .unwrap_err(),
            "module_busy"
        );

        let session = format!("X-EMP-Session: {}", server.session_token());
        let disable = json_request(
            port,
            "/api/modules",
            &[&session],
            br#"{"id":"aero","action":"disable"}"#,
        );
        let status = json_body(&assert_wire(address, &disable, false, 200).await);
        let aero = status["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "aero")
            .unwrap();
        assert_eq!(aero["active"], false);
        assert_eq!(aero["draining"], true);
        let (second, manifest) = start(state_dir, "aero", json!([])).await;
        assert_eq!(
            registry
                .publish(manifest, 2, &second, port, key_len)
                .unwrap_err(),
            "module_busy"
        );
        assert!(registry.get("aero").is_none());

        drop(lease);
        let (last, manifest) = start(state_dir, "aero", json!([])).await;
        registry.publish(manifest, 3, &last, port, key_len).unwrap();
        assert_eq!(registry.get("aero").unwrap().generation, 3);
        for process in [first, second, last] {
            process.stop().await.unwrap();
        }
    });
}

#[test]
fn module_status_follows_the_same_instance_when_probe_and_retirement_interleave() {
    use crate::server::http::tests::install_worker_fixture;
    use emp_modules::Module;

    let dir = fixture_dir().unwrap();
    install_worker_fixture(
        dir.path(),
        Module::Aero,
        "panel",
        "while read -r line; do :; done",
    );
    with_runtime_fixture(dir, async |server, state_dir| {
        let backend = &server.state.backend;
        let registry = &backend.modules.registry;
        let port = server.local_addr().port();
        let read = request(
            port,
            "GET",
            "/api/modules",
            &[&format!("X-EMP-Session: {}", server.session_token())],
            b"",
        );
        let aero_status = async || {
            json_body(&assert_wire(server.local_addr(), &read, false, 200).await)["modules"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == "aero")
                .unwrap()
                .clone()
        };

        let in_flight = registry.probe(Module::Aero, |_| {
            let stopped = registry.probe(Module::Aero, |_| false);
            assert!(stopped.runtime.is_none());
            assert_eq!(stopped.error, Some("module_stopped"));
            true
        });
        assert!(in_flight.runtime.is_some());
        assert_eq!(in_flight.error, None);
        let stopped = aero_status().await;
        assert_eq!(stopped["active"], false);
        assert_eq!(stopped["error"], "module_stopped");
        drop(in_flight);

        let (process, manifest) = start(state_dir, "aero", json!([])).await;
        registry
            .publish(manifest, 1, &process, port, backend.gateway_key.len())
            .unwrap();
        let running = aero_status().await;
        assert_eq!(running["active"], true);
        assert_eq!(running["draining"], false);
        assert!(running["error"].is_null(), "{running}");
        process.stop().await.unwrap();
    });
}

#[test]
fn subscription_scan_keeps_team_state_across_candidates() {
    use crate::server::http::tests::install_worker_fixture;
    use emp_modules::Module;

    let dir = fixture_dir().unwrap();
    let revision = install_worker_fixture(
        dir.path(),
        Module::Team,
        "panel",
        "while read -r line; do :; done",
    );
    let state_dir = dir.path().join("state");
    let modules_path = state_dir.join("modules/modules.json");
    let mut install: Value =
        serde_json::from_slice(&std::fs::read(&modules_path).unwrap()).unwrap();
    install["team"]["enabled"] = json!(false);
    std::fs::write(modules_path, install.to_string()).unwrap();
    let accounts = [
        "team-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "team-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    ];
    let imports = accounts.map(|id| {
        (
            id,
            json!({"workspace":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","share":"fixture",
        "version":1,"available":true,"expires_at":4_102_444_800_i64,"account_identity":"fixture"}),
        )
    });
    seed_team_profile(
        dir.path(),
        Value::Object(
            imports
                .into_iter()
                .map(|(id, record)| (id.into(), record))
                .collect(),
        ),
    );

    with_runtime_fixture(dir, async |server, _| {
        let state = &server.state;
        let policy = crate::modules::legacy_policy(state);
        let scan = policy.subscription_scan();
        let select = |account| {
            let source = scan.source(account, &json!({"workspace_shared":true}));
            scan.access(&source).is_ok()
        };
        assert!(!select(accounts[0]));
        let port = server.local_addr().port();
        let session = format!("X-EMP-Session: {}", server.session_token());
        let enable = json_request(
            port,
            "/api/modules",
            &[&session],
            br#"{"id":"team","action":"enable"}"#,
        );
        let payload = json_body(&assert_wire(server.local_addr(), &enable, false, 200).await);
        let team = payload["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "team")
            .unwrap();
        assert_eq!(team["active_revision"], revision);
        assert!(!select(accounts[1]));
        assert!(
            accounts
                .iter()
                .all(|account| policy.subscription_access(account).is_ok())
        );
    });
}

fn seed_team_profile(root: &Path, imported: Value) {
    let state_dir = root.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let vault = emp_state::VaultStore::from_sources(None, &state_dir.join("master.key")).unwrap();
    vault.write_encrypted_json(&state_dir.join("team-profile.json"), &json!({
        "device":"fixture",
        "session":{"base":"http://127.0.0.1:1","token":"fixture",
            "identity":{"workspace":{"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"member":{"id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","sync":true}}},
        "imported":imported,
    })).unwrap();
}

#[test]
fn hook_snapshots_only_contain_generations_that_coexisted() {
    use crate::modules::registry::{ActiveModule, Transition};
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    };

    with_registry_server(async |server, state_dir| {
        let (process, _) = start(state_dir, "fixture-module", json!([])).await;
        let registry = &server.state.backend.modules.registry;
        let connection = process.connection();
        let publish = |id, generation| {
            let module = ActiveModule {
                id: Arc::from(id),
                generation,
                connection: connection.clone(),
                data_endpoint: None,
                hooks: [HookPhase::CheckAccess].into(),
                catalog: false,
                panels: Default::default(),
                routes: Default::default(),
            };
            assert!(
                registry
                    .transition(id, Transition::Publish(Arc::new(module)), || Ok(()))
                    .is_ok()
            );
        };
        publish("a", 0);
        publish("b", 0);
        let turn = Barrier::new(2);
        let start = Barrier::new(3);
        let done = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                start.wait();
                for generation in 1..=256 {
                    publish("a", generation);
                    turn.wait();
                    turn.wait();
                }
            });
            threads.spawn(|| {
                start.wait();
                for generation in 1..=256 {
                    turn.wait();
                    publish("b", generation);
                    turn.wait();
                }
                done.store(true, Ordering::Release);
            });
            start.wait();
            loop {
                let modules = registry.hooks();
                let [a, b] = modules.as_slice() else {
                    panic!("expected both hook declarations")
                };
                assert_eq!((&*a.id, &*b.id), ("a", "b"));
                assert!(
                    (b.generation..=b.generation + 1).contains(&a.generation),
                    "a={}, b={}",
                    a.generation,
                    b.generation
                );
                if done.load(Ordering::Acquire) {
                    break;
                }
            }
        });
        registry.revoke("a", 255);
        assert_eq!(registry.get("a").unwrap().generation, 256);
        registry.revoke("a", 256);
        assert!(registry.get("a").is_none());
        assert_eq!(registry.hooks().len(), 1);
        process.stop().await.unwrap();
    });
}
