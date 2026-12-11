use super::{budget, fixture};
use crate::tests::OneShotUpstream;
use crate::{
    http::request::{MAX_HEADER_BYTES, request_head_end},
    lifecycle::ServerHandle,
    modules::{
        process::{ModuleProcess, ValidatedManifest},
        registry::shortest_credential_header,
    },
    server::http::tests::{
        assert_status, assert_wire, connect_wire_from, exchange_wire, install_worker_fixture,
        json_body, json_request, request,
    },
};
use emp_modules::{
    manifest::{HookPhase, RouteAuth},
    peer::{CallError, Handlers},
};
use emp_test_support::{fixture_dir, test_timeout};
use emp_updater::{manager::UpdateManager, release::UpdateEndpoints};
use serde_json::{Value, json};
use std::{io::Write, path::Path, sync::Mutex, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

pub(crate) fn install_legacy_planners(root: &Path, ids: &[&str]) {
    use std::fs;
    let installs = root.join("state/modules/modules.json");
    let mut records = match fs::read(&installs) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => panic!("{installs:?}: {error}"),
    };
    let executable = std::env::current_exe().unwrap();
    let executable = shlex::try_quote(executable.to_str().unwrap()).unwrap();
    let mode = super::CHILD_MODE;
    for &id in ids {
        let module = emp_modules::Module::ALL
            .into_iter()
            .find(|module| module.id() == id)
            .unwrap();
        let handler = format!(
            "{mode}=legacy-{id} exec {executable} --exact tests::module_process_contract::module_fixture --nocapture 3>&1 1>&2"
        );
        let digest = install_worker_fixture(root, module, "export default {}", &handler);
        records[id] = json!({"enabled":true,"versions":{},
            "artifact":{"digest":digest,"version":module.version()}});
    }
    fs::write(installs, records.to_string()).unwrap();
}

fn decision_fixture(command: emp_modules::Command) -> Result<Value, &'static str> {
    use emp_modules::{
        Command,
        decision_plan::{
            ModelChoice, ModelInput, PlanError, Protocol, ProtocolPreference, ServiceAccess,
        },
        legacy_v2::decision::Request,
    };
    Ok(match command {
        Command::Decision {
            request:
                Request::Plan {
                    default_service,
                    override_service,
                    model,
                    context,
                },
        } => {
            let Some(service) = override_service.or(default_service) else {
                return Ok(json!({"Err":PlanError::ProviderRequired}));
            };
            let ServiceAccess::ApiKey {
                protocol,
                default_model,
                ..
            } = service.access
            else {
                return Ok(json!({"Err":PlanError::ApiServiceRequired}));
            };
            let protocol = match protocol {
                ProtocolPreference::Explicit(protocol) => protocol,
                _ => Protocol::OpenRouter,
            };
            let model = match (model, default_model) {
                (ModelInput::Explicit, _) => ModelChoice::Explicit,
                (ModelInput::Omitted, Some(model)) => ModelChoice::Default(model),
                _ => return Ok(json!({"Err":PlanError::ModelRequired})),
            };
            json!({"Ok":{"provider":service.id,"protocol":protocol,"model":model,"headers":context}})
        }
        Command::Decision {
            request: Request::Discover { protocol, .. },
        } => {
            json!({"check_key":false,"filter_decisions":protocol == Protocol::OpenRouter})
        }
        _ => return Err("invalid_module_command"),
    })
}

pub(super) fn legacy_planner(id: &str, mut output: impl Write) {
    use emp_modules::legacy_v2::Reply;
    use std::io::{self, BufRead};
    let handle = match id {
        "gateway" => emp_mod_gateway::handle,
        "aggregate" => emp_mod_aggregate::handle,
        "decision" => decision_fixture,
        _ => panic!("unexpected legacy planner: {id}"),
    };
    for line in io::stdin().lock().lines() {
        let command = serde_json::from_str(&line.unwrap()).unwrap();
        let result = handle(command);
        let reply = match result {
            Ok(value) => Reply { value, error: None },
            Err(error) => Reply {
                value: Value::Null,
                error: Some(error.into()),
            },
        };
        writeln!(output, "{}", json!(reply)).unwrap();
    }
}

const AERO_MODULE: emp_modules::Module = emp_modules::Module::Aero;
pub(super) fn install_api2_aero_fixture(root: &Path) {
    install_worker_fixture(
        root,
        AERO_MODULE,
        "fixture",
        "while read -r line; do :; done",
    );
}

pub(super) fn stage_api3_aero_fixture(server: &ServerHandle) -> impl FnOnce() + '_ {
    use crate::modules::registry::Protocol;
    let registry = &server.state.backend.modules.registry;
    let v2 = registry
        .running(AERO_MODULE)
        .runtime
        .unwrap()
        .v2()
        .unwrap()
        .clone();
    registry.installs().remove(&AERO_MODULE);
    let drain = {
        let claim = registry.claim(AERO_MODULE.id()).unwrap();
        claim.select_protocol(Protocol::V3);
        claim.pause().unwrap()
    };
    move || {
        let claim = registry.claim(AERO_MODULE.id()).unwrap();
        claim.select_protocol(Protocol::V2);
        claim.configure_v2(Some(v2), None);
        drop(drain);
    }
}

const TEAM_MODULE: emp_modules::Module = emp_modules::Module::Team;

pub(super) mod team_client;
pub(super) mod team_host;

const PREFIX: &str = "/api/module-runtime/fixture-module";

async fn start(
    state_dir: &Path,
    id: &str,
    contributions: Value,
) -> (ModuleProcess, ValidatedManifest) {
    let mut manifest = json!({
        "id": id, "module_version": "1.0.0",
        "host_api": {"major": 3, "min_minor": 0}, "contributions": contributions,
    });
    if id == "team" {
        manifest["capabilities"] = json!({"lifecycle":1,"team_operations":2,"team_notice":1});
    } else if id == "aero" {
        manifest["capabilities"] = json!({"lifecycle":1,"aero_catalog":1,"aero_history":1});
    } else {
        manifest["capabilities"] = json!({"lifecycle":1});
    }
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
fn official_candidates_require_lifecycle_v1_in_probe() {
    with_registry_server(async |_, root| {
        for id in ["gateway", "decision", "aggregate", "aero"] {
            for capabilities in [None, Some(json!({"lifecycle":2}))] {
                let mut manifest = json!({"id":id,"module_version":"1.0.0",
                    "host_api":{"major":3,"min_minor":0},"contributions":[]});
                if let Some(capabilities) = capabilities {
                    manifest["capabilities"] = capabilities;
                }
                let mut command = fixture("registry");
                command.env("EMP_TEST_API3_REGISTRY_MANIFEST", manifest.to_string());
                let result =
                    ModuleProcess::start(command, root, Handlers::default(), budget(), None).await;
                let Err(crate::modules::process::StartError::InvalidManifest(error)) = result
                else {
                    panic!("{id} reached probe without lifecycle=1");
                };
                assert!(
                    error
                        .to_string()
                        .contains(&format!("module {id} requires lifecycle=1"))
                );
            }
        }
    });
}

#[test]
fn decision_exit_before_enqueue_returns_module_stopped() {
    let dir = fixture_dir().unwrap();
    crate::tests::install_legacy_planners(dir.path(), &["gateway"]);
    with_runtime_fixture(dir, async |server, root| {
        let (process, manifest) = start(root, "decision", json!([{"type":"decision_plan"}])).await;
        let state = &server.state;
        let address = server.local_addr();
        state
            .backend
            .modules
            .registry
            .publish_for_test(
                manifest,
                1,
                &process,
                address.port(),
                state.backend.gateway_key.len(),
            )
            .unwrap();
        assert!(matches!(
            process
                .connection()
                .call("module.exit", Value::Null, budget()),
            Err(CallError::Disconnected)
        ));
        assert!(process.stop().await.unwrap().success());
        let wire = json_request(
            address.port(),
            "/v1/decisions",
            &[&format!(
                "Authorization: Bearer {}",
                state.backend.gateway_key
            )],
            b"{}",
        );
        let reply = assert_wire(address, &wire, false, 503).await;
        assert_eq!(json_body(&reply)["error"]["code"], "module_stopped");
    });
}

#[test]
fn module_routes_match_literal_paths_and_authorize_before_handoff() {
    let dir = fixture_dir().unwrap();
    crate::tests::install_legacy_planners(dir.path(), &["gateway"]);
    with_runtime_fixture(dir, check_routes);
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
            .publish_for_test(manifest, 1, &process, port, backend.gateway_key.len())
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
    crate::tests::install_legacy_planners(dir.path(), &["gateway"]);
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
            {"type":"panel","id":"settings","entry":"status.js","revision":"1","format":"esm","uses":{"settings":true},"requests":[]},
        ]);
        registry.installs().remove(&emp_modules::Module::Gateway);
        let gateway_drain = {
            let claim = registry.claim("gateway").unwrap();
            claim.select_protocol(crate::modules::registry::Protocol::V3);
            claim.pause().unwrap()
        };
        let mut processes = Vec::new();
        for id in ["decision", "gateway", "team", "aero"] {
            let (process, manifest) = start(state_dir, id, contributions.clone()).await;
            registry
                .publish_for_test(manifest, 1, &process, port, backend.gateway_key.len())
                .unwrap();
            processes.push(process);
        }
        drop(gateway_drain);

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
        registry.revoke("aero", 1);
        for path in ["/v1/responses", "/v1/responses/compact"] {
            for (headers, status, code) in [
                (vec![session.as_str()], 400, "aero_session_required"),
                (
                    vec![session.as_str(), "session_id: fixture"],
                    404,
                    "module_disabled",
                ),
            ] {
                let wire = json_request(
                    port,
                    path,
                    &headers,
                    br#"{"model":"aero/fixture","input":"fixture"}"#,
                );
                let response = assert_wire(address, &wire, false, status).await;
                assert_eq!(json_body(&response)["error"]["code"], code);
            }
        }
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
        {"type":"panel","id":"status","entry":"status.js","revision":"1","format":"esm","uses":{"toolbar":"workspace"},"requests":[]},
    ])).await;
    registry
        .publish_for_test(manifest, 1, &old, port, key_len)
        .unwrap();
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
    assert_eq!(
        registry.publish_for_test(manifest, 2, &invalid, port, key_len),
        Err("route invalid cannot be represented in an HTTP request".into())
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
    registry.revoke("fixture-module", 1);
    registry
        .publish_for_test(manifest, 3, &new, port, key_len)
        .unwrap();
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
        registry
            .publish_for_test(manifest, 1, &old, port, key_len)
            .unwrap();
        let (invalid, manifest) = start(
            state_dir,
            "fixture-module",
            contribution("oversized", &oversized),
        )
        .await;
        assert_eq!(
            registry.publish_for_test(manifest, 2, &invalid, port, key_len),
            Err("route oversized cannot be represented in an HTTP request".into())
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
        registry.revoke("fixture-module", 1);
        registry
            .publish_for_test(manifest, 3, &new, port, key_len)
            .unwrap();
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
        registry
            .publish_for_test(manifest, 1, &old, port, key_len)
            .unwrap();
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
        assert_eq!(
            registry.publish_for_test(manifest, 2, &invalid, port, key_len),
            Err("route oversized cannot be represented in an HTTP request".into())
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
                .publish_for_test(manifest, 1, &process, port, key_len)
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

pub(super) fn seed_team_profile(root: &Path, imported: Value) {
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

async fn observed<T>(event: oneshot::Receiver<T>) -> T {
    tokio::time::timeout(budget(), event)
        .await
        .unwrap()
        .unwrap()
}

fn pause(
    probe: &Mutex<Option<Box<dyn FnOnce() + Send>>>,
) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (arrived, reached) = oneshot::channel();
    let (release, released) = oneshot::channel();
    *probe.lock().unwrap() = Some(Box::new(move || {
        arrived.send(()).unwrap();
        let _ = released.blocking_recv();
    }));
    (reached, release)
}

fn row(status: &Value, id: &str) -> Value {
    status["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|module| module["id"] == id)
        .unwrap()
        .clone()
}

async fn change_module(server: &ServerHandle, id: &str, action: &str, status: u16) -> Value {
    let address = server.local_addr();
    let session = format!("X-EMP-Session: {}", server.session_token());
    let wire = json_request(
        address.port(),
        "/api/modules",
        &[&session],
        json!({"id":id,"action":action}).to_string().as_bytes(),
    );
    json_body(&assert_wire(address, &wire, false, status).await)
}

fn status_request(server: &ServerHandle) -> Vec<u8> {
    request(
        server.local_addr().port(),
        "GET",
        "/api/modules",
        &[&format!("X-EMP-Session: {}", server.session_token())],
        b"",
    )
}

#[test]
fn v3_publication_requires_no_api2_installation() {
    use emp_modules::Module;

    let dir = fixture_dir().unwrap();
    install_worker_fixture(
        dir.path(),
        Module::Aero,
        "panel",
        "while read -r line; do :; done",
    );
    with_runtime_fixture(dir, async |server, root| {
        let backend = &server.state.backend;
        let lease = crate::modules::legacy_runtime("aero")
            .hold_for_test(&backend.modules)
            .unwrap();
        let publish = async |generation| {
            let (process, manifest) = start(root, "aero", json!([])).await;
            let result = backend.modules.registry.publish_for_test(
                manifest,
                generation,
                &process,
                server.local_addr().port(),
                backend.gateway_key.len(),
            );
            process.stop().await.unwrap();
            result
        };
        assert_eq!(publish(1).await.unwrap_err(), "module_busy");
        let claim = backend.modules.registry.claim("aero").unwrap();
        let drain = claim.pause().unwrap();
        assert_eq!(drain.wait(std::time::Instant::now()), Err("module_busy"));
        assert_eq!(publish(2).await.unwrap_err(), "module_busy");
        drop((drain, claim, lease));
        let disabled = change_module(server, "aero", "disable", 200).await;
        assert_eq!(row(&disabled, "aero")["draining"], false);
        let status =
            json_body(&assert_wire(server.local_addr(), &status_request(server), false, 200).await);
        assert_eq!(row(&status, "aero")["draining"], false);
        assert_eq!(publish(3).await.unwrap_err(), "module_busy");
        change_module(server, "aero", "uninstall", 200).await;
        assert_eq!(publish(4).await.unwrap_err(), "module_busy");
    });
}

fn obstruct_install_save(root: &Path) {
    use emp_modules::Module;
    use std::fs;
    let path = root.join("state/modules/modules.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let decision = Module::Decision;
    let previous =
        install_worker_fixture(root, decision, "panel", "while read -r line; do :; done");
    record["decision"] = json!({"enabled":true,"versions":{},
        "previous":{"digest":previous,"version":decision.version()}});
    let original = path.with_file_name("record.json");
    fs::rename(&path, &original).unwrap();
    fs::write(&original, record.to_string()).unwrap();
    std::os::unix::fs::symlink(original, path).unwrap();
}

fn seed_installed_api3(root: &Path) -> std::path::PathBuf {
    seed_installed_api3_with(root, json!([]))
}

fn seed_installed_api3_with(root: &Path, contributions: Value) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let directory = root.join("state/modules");
    std::fs::create_dir_all(&directory).unwrap();
    let manifest = json!({"id":"gateway","module_version":"3.1.0",
        "host_api":{"major":3,"min_minor":0},"capabilities":{"lifecycle":1},"contributions":contributions});
    let binary = std::env::current_exe().unwrap();
    let binary = binary.to_str().unwrap().replace('\'', "'\\''");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{}'/api3.pid\nEMP_TEST_API3_HANDSHAKE=registry EMP_TEST_API3_REGISTRY_MANIFEST='{manifest}' exec '{binary}' --exact tests::module_process_contract::module_fixture --nocapture 3>&1 1>&2\n",
        directory.display(),
    );
    let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
    emp_test_support::write_executable(&directory.join(format!("gateway-{digest}")), &script);
    let settings = directory.join("modules.json");
    std::fs::write(
        &settings,
        json!({"gateway":{"enabled":false,"versions":{},
        "artifact":{"digest":"0".repeat(64),"version":"2.0.0"},
        "previous":{"digest":"1".repeat(64),"version":"1.9.0"},
        "by_host_api":{"3":{"artifact":{"digest":digest,"version":"3.1.0"}}}}})
        .to_string(),
    )
    .unwrap();
    settings
}

#[test]
fn stateful_api3_module_receives_its_directory_only_during_activation() {
    let dir = fixture_dir().unwrap();
    seed_installed_api3_with(dir.path(), json!([{"type":"state_directory"}]));
    with_runtime_fixture(dir, async |server, root| {
        let expected = root.join("state/modules/api3/gateway");
        assert!(!expected.exists());
        change_module(server, "gateway", "enable", 200).await;
        let active = server
            .state
            .backend
            .modules
            .registry
            .get("gateway")
            .unwrap();
        let directory = active
            .connection
            .call("module.state", Value::Null, budget())
            .unwrap();
        assert_eq!(directory, json!(expected));
    });
}

#[test]
fn api3_enable_rolls_back_an_install_save_failure_without_fixing_protocol() {
    use std::{fs, sync::atomic::Ordering};
    let dir = fixture_dir().unwrap();
    let settings = seed_installed_api3(dir.path());
    with_runtime_fixture(dir, async |server, _| {
        let registry = &server.state.backend.modules.registry;
        let original = fs::read(&settings).unwrap();
        registry
            .probes
            .fail_after_install_save
            .store(true, Ordering::SeqCst);
        let failed = change_module(server, "gateway", "enable", 409).await;
        assert_eq!(failed["error"]["code"], "module_directory_unavailable");
        assert!(
            registry
                .running(emp_modules::Module::Gateway)
                .protocol
                .is_none()
        );
        let pid = fs::read_to_string(settings.with_file_name("api3.pid")).unwrap();
        let pid = rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        assert_eq!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH)
        );
        assert_eq!(fs::read(&settings).unwrap(), original);
        change_module(server, "gateway", "enable", 200).await;
    });
}

#[test]
fn v3_publish_uses_the_install_record_and_rejects_closed_or_occupied_candidates() {
    let dir = fixture_dir().unwrap();
    let settings = seed_installed_api3(dir.path());
    let mut installs: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    installs["gateway"]
        .as_object_mut()
        .unwrap()
        .remove("artifact");
    installs["gateway"]
        .as_object_mut()
        .unwrap()
        .remove("previous");
    std::fs::write(settings, installs.to_string()).unwrap();
    with_runtime_fixture(dir, async |server, root| {
        let registry = &server.state.backend.modules.registry;
        let (closed, manifest) = start(root, "gateway", json!([])).await;
        assert!(matches!(
            closed
                .connection()
                .call("module.exit", Value::Null, budget()),
            Err(CallError::Disconnected)
        ));
        let mut disconnected = closed.disconnected();
        tokio::time::timeout(budget(), disconnected.wait_for(|closed| *closed))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            registry
                .publish_for_test(manifest, 1, &closed, 0, 0)
                .unwrap_err(),
            "module_stopped"
        );
        assert!(
            registry
                .running(emp_modules::Module::Gateway)
                .protocol
                .is_none()
        );
        closed.stop().await.unwrap();

        let (live, manifest) = start(root, "gateway", json!([])).await;
        registry.publish_for_test(manifest, 2, &live, 0, 0).unwrap();
        let (other, manifest) = start(root, "gateway", json!([])).await;
        assert_eq!(
            registry
                .publish_for_test(manifest, 3, &other, 0, 0)
                .unwrap_err(),
            "module_busy"
        );
        assert_eq!(registry.get("gateway").unwrap().generation, 2);
        live.stop().await.unwrap();
        other.stop().await.unwrap();
    });
}

#[test]
fn api3_install_save_leaves_other_module_lookups_open() {
    let dir = fixture_dir().unwrap();
    seed_installed_api3(dir.path());
    with_runtime_fixture(dir, async |server, root| {
        let registry = &server.state.backend.modules.registry;
        let (process, manifest) = start(root, "other", json!([])).await;
        registry
            .publish_for_test(manifest, 1, &process, server.local_addr().port(), 32)
            .unwrap();
        let (before_save, release) = pause(&registry.probes.before_install_save);
        let inspect = async {
            observed(before_save).await;
            let registry = registry.clone();
            let lookup = tokio::task::spawn_blocking(move || registry.get("other").is_some());
            let result = tokio::time::timeout(budget(), lookup).await;
            release.send(()).unwrap();
            assert!(
                result
                    .expect("other module waited for installation save")
                    .unwrap()
            );
        };
        tokio::join!(change_module(server, "gateway", "enable", 200), inspect);
        process.stop().await.unwrap();
    });
}

#[test]
fn cold_start_uses_api3_previous_then_api2_without_rewriting_the_installation() {
    use crate::modules::registry::Protocol;
    use emp_modules::Module;
    use std::fs;

    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let legacy = install_worker_fixture(
        root,
        Module::Gateway,
        "API2 panel",
        "while read -r line; do :; done",
    );
    let settings = seed_installed_api3(root);
    let mut saved: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    let gateway = &mut saved["gateway"];
    let previous = gateway["by_host_api"]["3"]["artifact"].clone();
    gateway["by_host_api"]["3"] = json!({
        "artifact":{"digest":"a".repeat(64),"version":"3.2.0"}, "previous": previous
    });
    gateway["artifact"] = json!({"digest":legacy,"version":"2.0.0"});
    gateway["enabled"] = json!(true);
    let original = saved.to_string();
    fs::write(&settings, &original).unwrap();
    let start = || {
        ServerHandle::start_for_test(
            [127, 0, 0, 1].into(),
            &root.join("config.json"),
            root.join("auth.json"),
        )
        .unwrap()
    };
    let server = start();
    let modules = &server.state.backend.modules;
    assert!(modules.registry.running(Module::Gateway).protocol == Some(Protocol::V3));
    let status = |server: &ServerHandle| {
        server
            .state
            .backend
            .modules
            .status()
            .into_iter()
            .find(|row| row["id"] == "gateway")
            .unwrap()
    };
    let digest = previous["digest"].as_str().unwrap();
    assert_eq!(status(&server)["active_revision"], digest);
    assert_eq!(status(&server)["error"], "module_update_rolled_back");
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
    server.shutdown().unwrap();

    fs::write(
        settings.with_file_name(format!("gateway-{digest}")),
        b"corrupt",
    )
    .unwrap();
    let server = start();
    assert!(
        server
            .state
            .backend
            .modules
            .registry
            .running(Module::Gateway)
            .protocol
            == Some(Protocol::V2)
    );
    let fallback = status(&server);
    assert_eq!(fallback["active_revision"], legacy);
    assert_eq!(fallback["ui"]["panel"]["format"], "api2");
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
    server.shutdown().unwrap();
}

#[test]
fn api3_previous_is_available_after_disable_in_both_startup_modes() {
    use std::fs;

    for current_is_bad in [false, true] {
        let dir = fixture_dir().unwrap();
        let settings = seed_installed_api3(dir.path());
        let mut installs: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        let api3 = &mut installs["gateway"]["by_host_api"]["3"];
        api3["previous"] = api3["artifact"].take();
        if current_is_bad {
            api3["artifact"] = json!({"digest":"a".repeat(64),"version":"3.2.0"});
        }
        let digest = api3["previous"]["digest"].as_str().unwrap().to_owned();
        installs["gateway"]["enabled"] = json!(true);
        fs::write(&settings, installs.to_string()).unwrap();
        with_runtime_fixture(dir, async |server, root| {
            let check = |status: &Value| {
                let gateway = row(status, "gateway");
                assert_eq!(gateway["installed_version"], "3.1.0");
                assert_eq!(gateway["active_revision"], digest);
            };
            check(&json!({"modules":server.state.backend.modules.status()}));
            change_module(server, "gateway", "disable", 200).await;
            check(&change_module(server, "gateway", "enable", 200).await);
            change_module(server, "gateway", "disable", 200).await;
            let modules = server.state.backend.modules.clone();
            *modules.registry.saved.lock().unwrap() = serde_json::from_value(installs).unwrap();
            tokio::task::spawn_blocking(move || {
                modules.recover_startup(
                    crate::services::modules::Startup::PreparedUpdate,
                    None,
                    || Ok(()),
                )
            })
            .await
            .unwrap()
            .unwrap();
            assert!(root.join("state/modules/api3.pid").exists());
            check(&json!({"modules":server.state.backend.modules.status()}));
        });
    }
}

#[test]
fn duplicate_api3_digest_is_probed_once_before_api2() {
    use emp_modules::Module;
    use sha2::{Digest, Sha256};
    use std::fs;

    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let api2 = install_worker_fixture(
        root,
        Module::Gateway,
        "fallback",
        "while read -r line; do :; done",
    );
    let directory = root.join("state/modules");
    let attempts = directory.join("attempts");
    let script = format!(
        "#!/bin/sh\nprintf x >> '{}'\nprintf 'invalid handshake\\n'\n",
        attempts.display()
    );
    let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
    emp_test_support::write_executable(&directory.join(format!("gateway-{digest}")), &script);
    let artifact = json!({"digest":digest,"version":"3.1.0"});
    fs::write(
        directory.join("modules.json"),
        json!({"gateway":{"enabled":true,"versions":{},
        "artifact":{"digest":api2,"version":"2.0.0"},
        "by_host_api":{"3":{"artifact":artifact,"previous":artifact}}}})
        .to_string(),
    )
    .unwrap();
    with_runtime_fixture(dir, async |server, _| {
        assert_eq!(fs::read(attempts).unwrap(), b"x");
        let rows = json!({"modules":server.state.backend.modules.status()});
        assert_eq!(row(&rows, "gateway")["active_revision"], api2);
    });
}

#[test]
fn a_state_directory_access_error_prevents_the_probe_from_starting() {
    use std::{fs, os::unix::fs::PermissionsExt};

    let dir = fixture_dir().unwrap();
    let settings = seed_installed_api3(dir.path());
    let parent = settings.with_file_name("api3");
    let state = parent.join("gateway");
    fs::create_dir_all(&state).unwrap();
    with_runtime_fixture(dir, async |server, _| {
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();
        if state.symlink_metadata().is_ok() {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
            eprintln!("skipped: needs an identity without permission overrides");
            return;
        }
        let result = change_module(server, "gateway", "enable", 409).await;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(result["error"]["code"], "module_directory_unavailable");
        assert!(!settings.with_file_name("api3.pid").exists());
    });
}

#[test]
fn uninstall_with_failed_artifact_cleanup_succeeds_and_records_the_error() {
    use emp_modules::Module;
    use std::fs;

    let dir = fixture_dir().unwrap();
    let digest = install_worker_fixture(
        dir.path(),
        Module::Decision,
        "panel",
        "while read -r line; do :; done",
    );
    with_runtime_fixture(dir, async |server, root| {
        change_module(server, "decision", "disable", 200).await;
        let modules = root.join("state/modules");
        let stale = modules.join(format!("decision-{digest}"));
        fs::remove_file(&stale).unwrap();
        fs::create_dir(&stale).unwrap();
        let (logged, event) = oneshot::channel();
        server.state.backend.diagnostics.journal.gate_next_event(
            "module_artifact_cleanup_failed",
            move || {
                logged.send(()).unwrap();
            },
        );
        let result = change_module(server, "decision", "uninstall", 200).await;
        observed(event).await;
        assert!(row(&result, "decision")["installed_version"].is_null());
        let saved: Value =
            serde_json::from_slice(&fs::read(modules.join("modules.json")).unwrap()).unwrap();
        assert!(saved.get("decision").is_none());
        assert!(stale.is_dir());
    });
}

#[test]
fn api3_delayed_exit_notice_does_not_revoke_new_generation() {
    let dir = fixture_dir().unwrap();
    seed_installed_api3(dir.path());
    with_runtime_fixture(dir, async |server, _| {
        let registry = &server.state.backend.modules.registry;
        change_module(server, "gateway", "enable", 200).await;
        let old = registry.get("gateway").unwrap();
        let (reached, release) = pause(&registry.probes.before_module_revoke);
        let (done, revoked) = oneshot::channel();
        *registry.probes.after_module_revoke.lock().unwrap() = Some(Box::new(move || {
            done.send(()).unwrap();
        }));
        change_module(server, "gateway", "disable", 200).await;
        observed(reached).await;
        change_module(server, "gateway", "enable", 200).await;
        let new = registry.get("gateway").unwrap();
        assert_ne!(new.generation, old.generation);
        release.send(()).unwrap();
        observed(revoked).await;
        assert_eq!(
            registry.get("gateway").map(|active| active.generation),
            Some(new.generation)
        );
    });
}

fn core_compatibility_release(apis: &[u16]) -> OneShotUpstream {
    let apis: Vec<_> = apis
        .iter()
        .map(|major| json!({"major":major,"minor":0}))
        .collect();
    core_release_fixture(json!({"core_host_apis":apis,"assets":[]}), vec![], &[])
}

fn core_release_fixture(
    mut manifest: Value,
    artifacts: Vec<(String, Vec<u8>)>,
    downloads: &[usize],
) -> OneShotUpstream {
    use emp_updater::release::MODULE_COMPAT;
    use sha2::{Digest, Sha256};

    let tag = "v1.0.0";
    manifest["schema"] = json!(1);
    manifest["release_tag"] = json!(tag);
    let manifest = manifest.to_string().into_bytes();
    let mut requested = 0;
    let downloads = downloads.to_vec();
    OneShotUpstream::serve(2 + downloads.len(), move |stream| {
        let body = if requested == 0 {
            let base = format!("http://{}/v1", stream.local_addr().unwrap());
            let asset = |name: &str, bytes: &[u8]| {
                json!({
                    "name":name, "size":bytes.len(),
                    "digest":format!("sha256:{:x}", Sha256::digest(bytes)),
                    "browser_download_url":format!("{base}/releases/download/{tag}/{name}"),
                })
            };
            let assets: Vec<_> = std::iter::once(asset(MODULE_COMPAT, &manifest))
                .chain(artifacts.iter().map(|(name, bytes)| asset(name, bytes)))
                .collect();
            serde_json::to_vec(
                &json!({"tag_name":tag,"draft":false,"prerelease":false,"assets":assets}),
            )
            .unwrap()
        } else if requested == 1 {
            manifest.clone()
        } else {
            artifacts[downloads[requested - 2]].1.clone()
        };
        requested += 1;
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .and_then(|()| stream.write_all(&body));
    })
}

fn decision_api3_asset(bytes: &[u8]) -> (String, Value) {
    use sha2::{Digest, Sha256};

    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let name = emp_updater::release::api3_asset("decision", os, arch);
    let record = json!({"id":"decision","name":name,"os":os,"arch":arch,
        "module_version":"3.1.0","host_api":{"major":3,"min_minor":0},
        "capabilities":{"lifecycle":1},"size":bytes.len(),
        "sha256":format!("{:x}", Sha256::digest(bytes))});
    (name, record)
}

#[test]
fn core_update_keeps_serving_api3_with_both_protocols_installed() {
    let dir = fixture_dir().unwrap();
    let settings = seed_installed_api3(dir.path());
    with_runtime_fixture(dir, async |server, root| {
        use emp_modules::Module;
        let modules = server.state.backend.modules.clone();
        let api2 = install_worker_fixture(
            root,
            Module::Gateway,
            "panel",
            "while read -r line; do :; done",
        );
        let mut installs: Value =
            serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
        installs["gateway"]["by_host_api"] = serde_json::to_value(
            &modules.registry.installs()[&Module::Gateway],
        )
        .unwrap()["by_host_api"]
            .clone();
        *modules.registry.saved.lock().unwrap() = serde_json::from_value(installs).unwrap();
        let current = row(
            &change_module(server, "gateway", "enable", 200).await,
            "gateway",
        )["active_revision"]
            .clone();
        assert_ne!(current, api2);
        let original = std::fs::read(&settings).unwrap();
        let release = core_compatibility_release(&[2, 3]);
        let updater = test_updater(root, &release);
        let plan = tokio::task::spawn_blocking(move || {
            let target = updater.core_release("1.0.0").unwrap();
            modules.prepare_update(&updater, &target).unwrap().plan
        })
        .await
        .unwrap();
        let gateway = &plan.required[0];
        assert_eq!(gateway.id, "gateway");
        assert_eq!(gateway.host_api, 3);
        assert_eq!(current, gateway.digest);
        assert_eq!(gateway.version, "3.1.0");
        assert_eq!(release.observed().0, "/v1/releases/tags/v1.0.0");
        assert!(
            release
                .observed()
                .0
                .ends_with(emp_updater::release::MODULE_COMPAT)
        );
        assert!(release.observed.try_recv().is_err());
        assert_eq!(std::fs::read(&settings).unwrap(), original);
    });
}

#[test]
fn core_update_keeps_serving_api2_after_api3_fallback() {
    use crate::modules::registry::Protocol;
    use emp_modules::Module;
    use std::fs;
    let dir = fixture_dir().unwrap();
    let digest = install_worker_fixture(
        dir.path(),
        Module::Decision,
        "panel",
        "while read -r line; do :; done",
    );
    let settings = dir.path().join("state/modules/modules.json");
    let mut installs: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    installs["decision"]["by_host_api"] =
        json!({"3":{"artifact":{"digest":"a".repeat(64),"version":"3.1.0"}}});
    fs::write(&settings, installs.to_string()).unwrap();
    with_runtime_fixture(dir, async |server, root| {
        let modules = server.state.backend.modules.clone();
        assert!(modules.registry.running(Module::Decision).protocol == Some(Protocol::V2));
        let original = fs::read(&settings).unwrap();
        let release = core_compatibility_release(&[2, 3]);
        let updater = test_updater(root, &release);
        let plan = tokio::task::spawn_blocking(move || {
            let target = updater.core_release("1.0.0").unwrap();
            modules.prepare_update(&updater, &target).unwrap().plan
        })
        .await
        .unwrap();
        assert_eq!(plan.required[0].id, "decision");
        assert_eq!(plan.required[0].host_api, 2);
        assert_eq!(plan.required[0].digest, digest);
        release.observed();
        release.observed();
        assert!(release.observed.try_recv().is_err());
        assert_eq!(fs::read(&settings).unwrap(), original);
    });
}

#[test]
fn core_update_records_api2_only_modules_for_restoration() {
    use emp_modules::Module;
    let dir = fixture_dir().unwrap();
    install_worker_fixture(
        dir.path(),
        Module::Decision,
        "panel",
        "while read -r line; do :; done",
    );
    with_runtime_fixture(dir, async |server, root| {
        let modules = server.state.backend.modules.clone();
        let bytes = b"#!/bin/sh\nexit 1\n";
        let (name, asset) = decision_api3_asset(bytes);
        let release = core_release_fixture(
            json!({"core_host_apis":[{"major":3,"minor":0}],"assets":[asset]}),
            vec![(name, bytes.to_vec())],
            &[0],
        );
        let updater = test_updater(root, &release);
        let prepared = tokio::task::spawn_blocking(move || {
            let target = updater.core_release("1.0.0").unwrap();
            modules
                .prepare_update(&updater, &target)
                .map(|prepared| prepared.plan)
        })
        .await;
        release.observed();
        release.observed();
        assert!(
            release.observed.try_recv().is_err(),
            "optional module was requested"
        );
        let plan = prepared.unwrap().unwrap();
        assert!(plan.required.is_empty());
        assert_eq!(plan.pending_restore, ["decision"]);
    });
}

#[test]
fn core_update_falls_back_to_same_tag_api2_after_rejected_api3() {
    assert_core_update_api2_fallback(true);
}

#[test]
fn core_update_falls_back_to_same_tag_api2_after_api3_probe_failure() {
    assert_core_update_api2_fallback(false);
}

fn assert_core_update_api2_fallback(rejected: bool) {
    use emp_modules::Module;
    use std::fs;

    let dir = fixture_dir().unwrap();
    let staged = dir.path().join("release");
    let digest = install_worker_fixture(
        &staged,
        Module::Decision,
        "panel",
        "while read -r line; do :; done",
    );
    let api2 = fs::read(staged.join(format!("state/modules/decision-{digest}"))).unwrap();
    let api3 = b"#!/bin/sh\nexit 1\n";
    let (name, asset) = decision_api3_asset(api3);
    let directory = dir.path().join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let mut install = json!({"decision":{"enabled":true,"versions":{}}});
    if rejected {
        let digest = asset["sha256"].as_str().unwrap();
        emp_test_support::write_executable(
            &directory.join(format!("decision-{digest}")),
            std::str::from_utf8(api3).unwrap(),
        );
        install["decision"]["by_host_api"] =
            json!({"3":{"artifact":{"digest":digest,"version":"3.1.0"}}});
    }
    fs::write(directory.join("modules.json"), install.to_string()).unwrap();
    with_runtime_fixture(dir, async |server, root| {
        let modules = server.state.backend.modules.clone();
        let api2_name = Module::Decision.asset();
        let release = core_release_fixture(
            json!({"core_host_apis":[{"major":2,"minor":0},{"major":3,"minor":0}],"assets":[asset]}),
            vec![(name.clone(), api3.to_vec()), (api2_name.clone(), api2)],
            if rejected { &[1] } else { &[0, 1] },
        );
        let updater = test_updater(root, &release);
        let plan = tokio::task::spawn_blocking(move || {
            let target = updater.core_release("1.0.0").unwrap();
            modules
                .prepare_update(&updater, &target)
                .map(|prepared| prepared.plan)
        })
        .await
        .unwrap()
        .unwrap();
        let [candidate] = plan.required.as_slice() else {
            panic!("expected one required module")
        };
        assert_eq!(
            (&*candidate.id, candidate.host_api, &*candidate.digest),
            ("decision", 2, digest.as_str())
        );
        assert!(plan.pending_restore.is_empty());
        release.observed();
        release.observed();
        if !rejected {
            assert!(release.observed().0.ends_with(&name));
        }
        assert!(release.observed().0.ends_with(&api2_name));
    });
}

#[test]
fn team_uninstall_rolls_back_when_saving_the_install_table_fails() {
    use emp_modules::Module;
    use std::fs;

    let dir = fixture_dir().unwrap();
    install_worker_fixture(
        dir.path(),
        Module::Team,
        "panel",
        "while read -r line; do :; done",
    );
    seed_team_profile(dir.path(), json!({}));
    with_runtime_fixture(dir, async |server, root| {
        let probes = &server.state.backend.modules.registry.probes;
        let profile = root.join("state/team-profile.json");
        let original = fs::read(&profile).unwrap();
        let device = root.join("state/team-device-id");
        assert!(!device.exists(), "the device ID lives only in the profile");
        let settings = root.join("state/modules/modules.json");
        let config = root.join("config.json");
        let previous_config = fs::read(&config).ok();
        change_module(server, "team", "disable", 200).await;
        let saved = fs::read(&settings).unwrap();
        let parked = settings.with_extension("parked");
        *probes.before_install_save.lock().unwrap() = Some(Box::new({
            let (settings, parked) = (settings.clone(), parked.clone());
            move || {
                fs::rename(&settings, &parked).unwrap();
                std::os::unix::fs::symlink(&parked, &settings).unwrap();
            }
        }));
        let (paused, resume) = pause(&probes.after_install_save);
        let uninstall = change_module(server, "team", "uninstall", 409);
        let inspect = async {
            observed(paused).await;
            let cleaned = !profile.exists();
            let retained = fs::read(&settings).unwrap() == saved;
            fs::remove_file(&settings).unwrap();
            fs::rename(&parked, &settings).unwrap();
            resume.send(()).unwrap();
            (cleaned, retained)
        };
        let (failure, (cleaned, retained)) = tokio::join!(uninstall, inspect);
        assert_eq!(failure["error"]["code"], "module_directory_unavailable");
        assert!(
            cleaned && retained,
            "Team files must be removed while the installation is still on disk"
        );
        assert_eq!(fs::read(&profile).unwrap(), original);
        assert!(
            !device.exists(),
            "the device ID written during cleanup is rolled back"
        );
        assert_eq!(fs::read(&settings).unwrap(), saved);
        assert_eq!(fs::read(config).ok(), previous_config);
        change_module(server, "team", "uninstall", 200).await;
        assert!(!profile.exists());
    });
}

#[test]
fn team_uninstall_restores_the_install_table_when_saving_fails_after_replacing_it() {
    use emp_modules::Module;
    use std::{fs, sync::atomic::Ordering};

    let dir = fixture_dir().unwrap();
    install_worker_fixture(
        dir.path(),
        Module::Team,
        "panel",
        "while read -r line; do :; done",
    );
    seed_team_profile(dir.path(), json!({}));
    with_runtime_fixture(dir, async |server, root| {
        let probes = &server.state.backend.modules.registry.probes;
        let profile = root.join("state/team-profile.json");
        let original = fs::read(&profile).unwrap();
        let device = root.join("state/team-device-id");
        let settings = root.join("state/modules/modules.json");
        let config = root.join("config.json");
        let previous_config = fs::read(&config).ok();
        change_module(server, "team", "disable", 200).await;
        let saved = fs::read(&settings).unwrap();
        probes.fail_after_install_save.store(true, Ordering::SeqCst);
        let failure = change_module(server, "team", "uninstall", 409).await;
        assert_eq!(failure["error"]["code"], "module_directory_unavailable");
        assert_eq!(
            fs::read(&settings).unwrap(),
            saved,
            "an install table replaced before the error is restored"
        );
        assert_eq!(fs::read(&profile).unwrap(), original);
        assert!(!device.exists());
        assert_eq!(fs::read(config).ok(), previous_config);
        change_module(server, "team", "uninstall", 200).await;
        assert!(!profile.exists());
    });
}

#[test]
fn team_uninstall_keeps_the_api2_reservation_until_cleanup_finishes() {
    use emp_modules::Module;
    use std::fs;

    let dir = fixture_dir().unwrap();
    install_worker_fixture(
        dir.path(),
        Module::Team,
        "panel",
        "while read -r line; do :; done",
    );
    let settings = dir.path().join("state/modules/modules.json");
    let mut installs: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    installs["team"]["enabled"] = json!(false);
    fs::write(&settings, installs.to_string()).unwrap();
    seed_team_profile(dir.path(), json!({}));
    with_runtime_fixture(dir, async |server, root| {
        let backend = &server.state.backend;
        let registry = &backend.modules.registry;
        let profile = root.join("state/team-profile.json");
        let original = fs::read(&profile).unwrap();
        let port = server.local_addr().port();
        let key_len = backend.gateway_key.len();

        let (paused, resume) = pause(&registry.probes.after_install_save);
        let (process, manifest) = start(
            root,
            "team",
            json!([{"type":"hook","phase":"check_access"}]),
        )
        .await;
        let uninstall = async {
            let status = change_module(server, "team", "uninstall", 200).await;
            assert!(row(&status, "team")["installed_version"].is_null());
        };
        let publish = async {
            observed(paused).await;
            let saved: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
            let cleaned = !profile.exists();
            let result = registry.publish_for_test(manifest, 1, &process, port, key_len);
            let rejected = backend.modules.change(
                Module::Team,
                crate::services::modules::Action::Enable,
                None,
                &server.state.lifecycle.updates().manager,
                |_| unreachable!(),
            );
            resume.send(()).unwrap();
            assert_eq!(rejected.unwrap_err(), "module_busy");
            assert!(saved.get("team").is_none());
            assert!(
                cleaned,
                "Team files must be removed before saving the installation table"
            );
            assert_eq!(result.unwrap_err(), "module_busy");
            assert!(registry.hooks().0.is_empty());
        };
        tokio::join!(uninstall, publish);
        assert!(!profile.exists());

        let (winner, manifest) = start(root, "team", json!([])).await;
        registry
            .publish_for_test(manifest, 2, &winner, port, key_len)
            .unwrap();
        fs::write(&profile, &original).unwrap();
        let failure = change_module(server, "team", "uninstall", 409).await;
        assert_eq!(failure["error"]["code"], "module_not_installed");
        assert_eq!(fs::read(&profile).unwrap(), original);
        assert_eq!(registry.get("team").unwrap().generation, 2);
        process.stop().await.unwrap();
        winner.stop().await.unwrap();
    });
}

#[test]
fn official_v3_publication_refuses_an_unreadable_api2_install_table() {
    use emp_modules::Module;

    let dir = fixture_dir().unwrap();
    install_worker_fixture(
        dir.path(),
        Module::Team,
        "panel",
        "while read -r line; do :; done",
    );
    let path = dir.path().join("state/modules/modules.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    saved["aero"] = json!("invalid install");
    std::fs::write(path, saved.to_string()).unwrap();
    with_runtime_fixture(dir, async |server, root| {
        let registry = &server.state.backend.modules.registry;
        let (official, manifest) = start(root, "team", json!([])).await;
        let rejected = registry.publish_for_test(manifest, 1, &official, 0, 0);
        assert_eq!(rejected.unwrap_err(), "invalid_module_settings");
        assert!(registry.get("team").is_none());
        let (external, manifest) = start(root, "fixture-module", json!([])).await;
        registry
            .publish_for_test(manifest, 1, &external, 0, 0)
            .unwrap();
        assert_eq!(registry.get("fixture-module").unwrap().generation, 1);
        official.stop().await.unwrap();
        external.stop().await.unwrap();
    });
}

#[test]
fn prepared_update_validates_gateway_artifact_even_with_corrupt_credentials() {
    use crate::services::modules::{Modules, Startup};
    use emp_modules::Module;
    use std::fs;

    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let digest = install_worker_fixture(
        root,
        Module::Gateway,
        "panel",
        "while read -r line; do :; done",
    );
    let state = root.join("state");
    let modules = state.join("modules");
    let clients = state.join("gateway-clients.json");
    let vault = emp_state::VaultStore::from_sources(None, &state.join("master.key")).unwrap();
    fs::write(&clients, b"{invalid gateway credentials").unwrap();
    fs::remove_file(modules.join(format!("gateway-{digest}"))).unwrap();
    let pending = Modules::open(modules);
    let opened = pending
        .validate_required(Startup::PreparedUpdate)
        .and_then(|()| {
            pending.activate(
                Startup::PreparedUpdate,
                &json!({}),
                crate::modules::GatewayClientsHandle::open(clients, &vault),
                None,
            )
        })
        .and_then(|modules| modules.recover_startup(Startup::PreparedUpdate, None, || Ok(())));
    assert_eq!(
        opened
            .expect_err("invalid selected Gateway artifact")
            .to_string(),
        "module_not_installed"
    );
}

#[test]
fn prepared_update_checks_required_gateway_handshake_before_private_state() {
    use crate::services::modules::{Modules, Startup};
    use emp_modules::Module;
    use sha2::{Digest, Sha256};
    use std::fs;

    let dir = fixture_dir().unwrap();
    let root = dir.path();
    install_worker_fixture(root, Module::Gateway, "panel", "exit 0");
    let state = root.join("state");
    let modules = state.join("modules");
    let clients = state.join("gateway-clients.json");
    let vault = emp_state::VaultStore::from_sources(None, &state.join("master.key")).unwrap();
    fs::write(&clients, b"{invalid gateway credentials").unwrap();
    let worker = b"#!/bin/sh\nprintf '%s\\n' 'invalid handshake'\n";
    let digest = format!("{:x}", Sha256::digest(worker));
    let filename = modules.join(format!("gateway-{digest}"));
    emp_test_support::write_executable(&filename, std::str::from_utf8(worker).unwrap());
    let settings = modules.join("modules.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    saved["gateway"]["artifact"]["digest"] = json!(digest);
    fs::write(settings, saved.to_string()).unwrap();
    let pending = Modules::open(modules);
    pending.validate_required(Startup::PreparedUpdate).unwrap();
    let opened = pending
        .activate(
            Startup::PreparedUpdate,
            &json!({}),
            crate::modules::GatewayClientsHandle::open(clients, &vault),
            None,
        )
        .unwrap();
    assert_eq!(
        opened
            .recover_startup(Startup::PreparedUpdate, None, || Ok(()))
            .unwrap_err()
            .to_string(),
        "invalid_module_handshake"
    );
}

#[test]
fn prepared_update_propagates_aero_database_io_failure() {
    use crate::services::modules::{Modules, Startup};
    use emp_modules::Module;
    use std::fs;

    let dir = fixture_dir().unwrap();
    let root = dir.path();
    install_worker_fixture(
        root,
        Module::Aero,
        "panel",
        "while read -r line; do :; done",
    );
    let state = root.join("state");
    let vault = emp_state::VaultStore::from_sources(None, &state.join("master.key")).unwrap();
    let database = root.join("aero/sessions.sqlite3");
    fs::create_dir_all(&database).unwrap();
    let pending = Modules::open(state.join("modules"));
    pending.validate_required(Startup::PreparedUpdate).unwrap();
    let modules = pending
        .activate(
            Startup::PreparedUpdate,
            &json!({}),
            crate::modules::GatewayClientsHandle::open(state.join("gateway-clients.json"), &vault),
            None,
        )
        .unwrap();
    let recovered = modules.recover_startup(Startup::PreparedUpdate, None, || Ok(()));
    assert_eq!(
        recovered.unwrap_err().to_string(),
        "aero_runtime_unavailable"
    );
}

#[test]
fn prepared_update_propagates_api3_aero_storage_failure() {
    use crate::services::{
        modules::{Modules, Startup, V3Host},
        observation::diagnostics::Diagnostics,
    };
    use sha2::{Digest, Sha256};
    use std::{fs, sync::Arc};

    let dir = fixture_dir().unwrap();
    let state = dir.path().join("state");
    let modules = state.join("modules");
    fs::create_dir_all(&modules).unwrap();
    let vault = emp_state::VaultStore::from_sources(None, &state.join("master.key")).unwrap();
    let binary = std::env::current_exe().unwrap();
    let worker = format!(
        "#!/bin/sh\nEMP_TEST_AERO_ACTIVATION_IO=1 {}=aero-activation exec '{}' --exact tests::module_process_contract::module_fixture --nocapture 3>&1 1>&2\n",
        super::CHILD_MODE,
        binary.display(),
    );
    let digest = format!("{:x}", Sha256::digest(worker.as_bytes()));
    emp_test_support::write_executable(&modules.join(format!("aero-{digest}")), &worker);
    fs::write(
        modules.join("modules.json"),
        json!({"aero":{"enabled":true,"versions":{},
        "by_host_api":{"3":{"artifact":{"digest":digest,"version":"3.1.0"}}}}})
        .to_string(),
    )
    .unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let host = V3Host::new(
        runtime.handle().clone(),
        0,
        1.try_into().unwrap(),
        32,
        Arc::new(Diagnostics::new(&state)),
    );
    let modules = Modules::open(modules)
        .activate(
            Startup::PreparedUpdate,
            &json!({}),
            crate::modules::GatewayClientsHandle::open(state.join("gateway-clients.json"), &vault),
            Some(host),
        )
        .unwrap();
    assert_eq!(
        modules
            .recover_startup(Startup::PreparedUpdate, None, || Ok(()))
            .unwrap_err()
            .to_string(),
        "aero_runtime_unavailable"
    );
}

#[test]
fn gateway_ciphertext_proves_the_key_when_the_only_provider_cannot_decrypt() {
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let state = root.join("state");
    let key = state.join("master.key");
    let vault = emp_state::VaultStore::from_sources(None, &key).unwrap();
    vault
        .write_encrypted_json(&state.join("gateway-clients.json"), &json!([]))
        .unwrap();
    let wrong = emp_state::VaultStore::from_sources(None, &state.join("another.key")).unwrap();
    let credential = state.join("secrets/fixture.key.enc");
    std::fs::create_dir(credential.parent().unwrap()).unwrap();
    wrong.write_encrypted_text(&credential, "fixture").unwrap();
    std::fs::write(
        root.join("config.json"),
        json!({
            "providers":[{"id":"fixture","base_url":"http://127.0.0.1:1/v1",
                "api_key_file":credential}]
        })
        .to_string(),
    )
    .unwrap();
    with_runtime_fixture(dir, async |server, _| {
        assert_wire(server.local_addr(), &status_request(server), false, 200).await;
    });
}

#[test]
fn team_ciphertext_alone_detects_a_replaced_master_key() {
    let dir = fixture_dir().unwrap();
    seed_team_profile(dir.path(), json!({}));
    let state = dir.path().join("state");
    std::fs::remove_file(state.join("master.key")).unwrap();
    emp_state::VaultStore::from_sources(None, &state.join("master.key")).unwrap();
    let error = ServerHandle::start_for_test(
        [127, 0, 0, 1].into(),
        &dir.path().join("config.json"),
        dir.path().join("auth.json"),
    )
    .err()
    .expect("the only credential cannot prove the master key");
    assert_eq!(crate::startup_recovery::issue(&error), "key_mismatch");
}

#[test]
fn unreadable_team_ciphertext_prevents_creating_a_master_key() {
    use std::{fs, os::unix::fs::PermissionsExt};

    let dir = fixture_dir().unwrap();
    seed_team_profile(dir.path(), json!({}));
    let state = dir.path().join("state");
    let profile = state.join("team-profile.json");
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&profile).is_ok() {
        eprintln!("skipping unreadable Team profile: current identity can bypass file permissions");
        return;
    }
    let key = state.join("master.key");
    fs::remove_file(&key).unwrap();
    assert!(matches!(
        crate::startup_recovery::open_vault(&json!({}), &state, false),
        Err(crate::error::AppError::CredentialKeyMissing)
    ));
    assert!(!key.exists());
}

#[test]
fn prepared_update_rejects_team_history_io_failure() {
    use crate::services::modules::Startup;
    use std::fs;

    for damaged_profile in [false, true] {
        let dir = fixture_dir().unwrap();
        install_worker_fixture(
            dir.path(),
            TEAM_MODULE,
            "panel",
            "while read -r line; do :; done",
        );
        let history = dir.path().join("state/team-budget-notices.json");
        fs::create_dir(&history).unwrap();
        if damaged_profile {
            fs::write(dir.path().join("state/team-profile.json"), b"{").unwrap();
        }
        with_runtime_fixture(dir, async |server, _| {
            let modules = &server.state.backend.modules;
            assert_eq!(
                modules
                    .recover_startup(Startup::PreparedUpdate, None, || Ok(()))
                    .unwrap_err()
                    .to_string(),
                "module_start_failed"
            );
            let status = row(&json!({"modules":modules.status()}), "team");
            assert_eq!(status["active"], false);
            assert_eq!(status["installed_version"], TEAM_MODULE.version());
            assert!(history.is_dir());
        });
    }
}

#[test]
fn api2_team_enable_rejects_history_damaged_after_core_start() {
    let dir = fixture_dir().unwrap();
    install_worker_fixture(
        dir.path(),
        TEAM_MODULE,
        "panel",
        "while read -r line; do :; done",
    );
    let history = dir.path().join("state/team-budget-notices.json");
    with_runtime_fixture(dir, async |server, _| {
        change_module(server, "team", "disable", 200).await;
        let damaged = b"{";
        std::fs::write(&history, damaged).unwrap();
        let reply = change_module(server, "team", "enable", 409).await;
        assert_eq!(
            reply["error"]["code"],
            "workspace_local_storage_unavailable"
        );
        assert_eq!(std::fs::read(&history).unwrap(), damaged);
        let status = row(
            &json!({"modules":server.state.backend.modules.status()}),
            "team",
        );
        assert_eq!(status["enabled"], false);
        assert_eq!(status["active"], false);
    });
}

#[test]
fn oversized_gateway_ciphertext_only_isolates_gateway_at_startup() {
    let dir = fixture_dir().unwrap();
    let state = dir.path().join("state");
    install_worker_fixture(dir.path(), emp_modules::Module::Gateway, "panel", "exit 0");
    emp_state::VaultStore::from_sources(None, &state.join("master.key")).unwrap();
    let mut clients = std::fs::File::create(state.join("gateway-clients.json")).unwrap();
    clients.write_all(emp_state::vault::VAULT_MAGIC).unwrap();
    clients
        .set_len(emp_state::MAX_ENCRYPTED_FILE_BYTES as u64 + 1)
        .unwrap();
    drop(clients);
    with_runtime_fixture(dir, async |server, _| {
        let status =
            json_body(&assert_wire(server.local_addr(), &status_request(server), false, 200).await);
        assert_eq!(row(&status, "gateway")["active"], false);
        assert_eq!(row(&status, "gateway")["error"], "invalid_gateway_clients");
        assert!(server.state.backend.modules.registry_error().is_none());
    });
}

#[test]
fn team_login_proves_the_key_when_only_gateway_ciphertext_is_damaged() {
    let dir = fixture_dir().unwrap();
    seed_team_profile(dir.path(), json!({}));
    install_worker_fixture(dir.path(), emp_modules::Module::Gateway, "panel", "exit 0");
    let clients = dir.path().join("state/gateway-clients.json");
    let mut damaged = emp_state::vault::VAULT_MAGIC.to_vec();
    damaged.extend_from_slice(b"broken");
    std::fs::write(&clients, &damaged).unwrap();
    with_runtime_fixture(dir, async |server, _| {
        let status =
            json_body(&assert_wire(server.local_addr(), &status_request(server), false, 200).await);
        assert_eq!(row(&status, "gateway")["error"], "invalid_gateway_clients");
        assert!(
            crate::modules::legacy_policy(&server.state)
                .prepare_team(true)
                .is_ok()
        );
        assert_eq!(std::fs::read(clients).unwrap(), damaged);
    });
}

#[test]
fn explicit_team_uninstall_clears_a_damaged_profile_and_install_record() {
    let dir = fixture_dir().unwrap();
    install_worker_fixture(dir.path(), emp_modules::Module::Team, "panel", "exit 0");
    let profile = dir.path().join("state/team-profile.json");
    std::fs::write(&profile, b"invalid Team profile").unwrap();
    with_runtime_fixture(dir, async |server, root| {
        let disabled = change_module(server, "team", "disable", 200).await;
        assert_eq!(row(&disabled, "team")["enabled"], false);
        assert!(profile.exists());
        let uninstalled = change_module(server, "team", "uninstall", 200).await;
        assert!(row(&uninstalled, "team")["installed_version"].is_null());
        assert!(!profile.exists());
        let settings: Value = serde_json::from_slice(
            &std::fs::read(root.join("state/modules/modules.json")).unwrap(),
        )
        .unwrap();
        assert!(settings.get("team").is_none());
    });
}

#[test]
fn team_reinstalled_after_uninstalling_a_corrupt_profile_logs_in_with_the_same_device() {
    use crate::services::modules::Action;
    use std::fs;

    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let device = "dddddddddddddddddddddddddddddddd";
    let workspace = OneShotUpstream::start(json!({
        "token":"fixture-token",
        "workspace":{"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
        "member":{"id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","role":"member"}
    }));
    install_worker_fixture(root, TEAM_MODULE, "panel", "while read -r line; do :; done");
    fs::write(root.join("state/team-device-id"), device).unwrap();
    fs::write(root.join("state/team-profile.json"), b"corrupt").unwrap();
    let staging = root.join("candidate");
    let endpoint = json!({"value":{"url":format!("{}/workspace/v1/login", workspace.base_url()),
        "method":"post","announcement_origin":null}});
    let identity = json!({"value":{"migration_allowed":false,"sync_allowed":false}});
    let handler = format!(
        r#"while read -r line; do case "$line" in *endpoint*) printf '%s\n' '{endpoint}' ;; *) printf '%s\n' '{identity}' ;; esac; done"#
    );
    let digest = install_worker_fixture(&staging, TEAM_MODULE, "panel", &handler);
    let worker = fs::read(staging.join(format!("state/modules/team-{digest}"))).unwrap();
    let (release, _) = module_update_release(TEAM_MODULE, worker);
    let updater = test_updater(root, &release);
    with_runtime_fixture(dir, async |server, root| {
        crate::modules::legacy_policy(&server.state).isolate_team_for_test();
        change_module(server, "team", "disable", 200).await;
        change_module(server, "team", "uninstall", 200).await;
        let modules = server.state.backend.modules.clone();
        tokio::task::spawn_blocking(move || {
            modules.change(TEAM_MODULE, Action::Install, None, &updater, |_| Ok(()))
        })
        .await
        .unwrap()
        .unwrap();
        let address = server.local_addr();
        let reply = json_body(
            &assert_wire(
                address,
                &json_request(
                    address.port(),
                    "/api/team/login",
                    &[&format!("X-EMP-Session: {}", server.session_token())],
                    json!({"base":workspace.base_url(),"name":"member","password":"fixture"})
                        .to_string()
                        .as_bytes(),
                ),
                false,
                200,
            )
            .await,
        );
        assert_eq!(reply["joined"], true);
        assert_eq!(workspace.observed().2["device"], device);
        assert_eq!(
            fs::read_to_string(root.join("state/team-device-id")).unwrap(),
            device
        );
    });
}

#[test]
fn damaged_gateway_ciphertext_requires_a_decryptable_second_credential() {
    use crate::{error::AppError, startup_recovery::open_vault};
    use emp_state::{FilesystemError, VaultStore};
    use std::fs;

    let dir = fixture_dir().unwrap();
    let state = dir.path().join("state");
    emp_state::filesystem::create_private_directory(&state).unwrap();
    let vault = VaultStore::from_sources(None, &state.join("master.key")).unwrap();
    let credential = state.join("providers-key");
    vault
        .write_encrypted_text(&credential, "fixture credential")
        .unwrap();
    let mut config = json!({"providers":[{"api_key_file": credential}]});
    let mut damaged = emp_state::vault::VAULT_MAGIC.to_vec();
    damaged.extend_from_slice(b"broken");
    fs::write(state.join("gateway-clients.json"), &damaged).unwrap();
    assert!(open_vault(&config, &state, false).is_ok());
    config["providers"][0]["api_key_file"] = json!(state.join("missing.enc"));
    assert!(matches!(
        open_vault(&config, &state, false),
        Err(AppError::Filesystem(
            FilesystemError::CredentialDecryptFailed
        ))
    ));
    config["providers"] = json!([]);
    assert!(matches!(
        open_vault(&config, &state, false),
        Err(AppError::Filesystem(
            FilesystemError::CredentialDecryptFailed
        ))
    ));
    fs::remove_file(state.join("master.key")).unwrap();
    assert!(matches!(
        open_vault(&config, &state, false),
        Err(AppError::CredentialKeyMissing)
    ));
    assert!(!state.join("master.key").exists());
    assert_eq!(
        fs::read(state.join("gateway-clients.json")).unwrap(),
        damaged
    );
}

#[test]
fn corrupt_gateway_store_survives_disable_and_enable() {
    use emp_modules::Module;
    use std::fs;

    let dir = fixture_dir().unwrap();
    install_worker_fixture(
        dir.path(),
        Module::Gateway,
        "panel",
        "while read -r line; do :; done",
    );
    let path = dir.path().join("state/gateway-clients.json");
    let original = b"{broken-client-store";
    fs::write(&path, original).unwrap();
    with_runtime_fixture(dir, async |server, root| {
        let address = server.local_addr();
        let backend = &server.state.backend;
        let session = format!("X-EMP-Session: {}", server.session_token());
        let issue = json_request(
            address.port(),
            "/api/gateway/clients",
            &[&session],
            br#"{"name":"Device"}"#,
        );
        assert_wire(address, &issue, false, 404).await;
        let disabled = change_module(server, "gateway", "disable", 200).await;
        assert_eq!(
            row(&disabled, "gateway")["error"],
            "invalid_gateway_clients"
        );
        let enable = change_module(server, "gateway", "enable", 409).await;
        assert_eq!(enable["error"]["code"], "invalid_gateway_clients");
        assert_wire(address, &issue, false, 404).await;

        change_module(server, "gateway", "uninstall", 200).await;
        let (process, manifest) = start(root, "gateway", json!([])).await;
        let rejected = backend.modules.registry.publish_for_test(
            manifest,
            1,
            &process,
            address.port(),
            backend.gateway_key.len(),
        );
        assert_eq!(rejected.unwrap_err(), "module_busy");
        assert_wire(address, &issue, false, 404).await;
        assert_eq!(fs::read(path).unwrap(), original);
        process.stop().await.unwrap();
    });
}

#[test]
fn module_status_uses_the_runtime_and_error_captured_before_clearing_the_slot() {
    use emp_modules::Module;

    let dir = fixture_dir().unwrap();
    let revision = install_worker_fixture(
        dir.path(),
        Module::Aero,
        "panel",
        "while read -r line; do :; done",
    );
    with_runtime_fixture(dir, async |server, _| {
        let modules = &server.state.backend.modules;
        let address = server.local_addr();
        let request = status_request(server);
        let (paused, resume) = pause(&modules.registry.probes.before_aero_status);
        let read = async { json_body(&assert_wire(address, &request, false, 200).await) };
        let clear = async {
            observed(paused).await;
            modules.mark_unavailable(Module::Aero, "module_stopped");
            resume.send(()).unwrap();
        };
        let (response, ()) = tokio::join!(read, clear);
        let before = row(&response, "aero");
        assert_eq!(before["active_revision"], revision);
        assert_eq!(before["active"], true);
        assert!(before["error"].is_null(), "{before}");
        let after = row(
            &json_body(&assert_wire(address, &request, false, 200).await),
            "aero",
        );
        assert_eq!(after["active"], false);
        assert_eq!(after["error"], "module_stopped");
    });
}

fn test_updater(root: &Path, upstream: &OneShotUpstream) -> UpdateManager {
    let base = upstream.base_url();
    UpdateManager::with_endpoints(
        root.join("EMP"),
        vec![],
        crate::VERSION,
        UpdateEndpoints::for_source(&base, format!("{base}/releases")),
        || Ok(()),
    )
    .unwrap()
}

#[test]
fn idle_aero_update_during_status_waits_for_old_process_exit_before_publication() {
    use crate::services::modules::Action;
    use emp_modules::Module;
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let gate = test_fifo(root.join("aero-exit"));
    let old = install_worker_fixture(root, Module::Aero, "old panel", &hold_aero_exit(&gate));
    let (upstream, new) = aero_update_release(root, "while read -r line; do :; done");
    let updater = test_updater(root, &upstream);
    with_runtime_fixture(dir, async |server, _| {
        let modules = &server.state.backend.modules;
        let address = server.local_addr();
        let wire = status_request(server);
        let (paused, resume) = pause(&modules.registry.probes.before_aero_status);
        let read = async { json_body(&assert_wire(address, &wire, false, 200).await) };
        let replace = async {
            observed(paused).await;
            let changing = modules.clone();
            let mut change = tokio::task::spawn_blocking(move || {
                changing.change(Module::Aero, Action::Update, None, &updater, |_| Ok(()))
            });
            let mut exit = tokio::select! {
                result = &mut change => panic!("Aero update completed before old process exit: {result:?}"),
                exit = wait_for_fifo_reader(gate) => exit,
            };
            let panel = request(address.port(), "GET", "/assets/module-aero.js", &[], b"");
            assert_wire(address, &panel, false, 404).await;
            assert!(!change.is_finished());
            exit.write_all(b"exit\n").unwrap();
            assert_eq!(change.await.unwrap(), Ok(()));
            resume.send(()).unwrap();
            let response = assert_wire(address, &panel, false, 200).await;
            assert!(response.ends_with(b"new panel"));
        };
        let (before, ()) = tokio::join!(read, replace);
        assert_eq!(row(&before, "aero")["active_revision"], old);
        let after = json_body(&assert_wire(address, &wire, false, 200).await);
        assert_eq!(row(&after, "aero")["active_revision"], new);
    });
}

#[test]
fn api2_aero_update_with_storage_error_keeps_the_old_process() {
    use crate::services::modules::Action;
    use emp_modules::Module;

    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let old = install_worker_fixture(
        root,
        Module::Aero,
        "old panel",
        "while read -r line; do :; done",
    );
    let (release, _) = aero_update_release(root, "while read -r line; do :; done");
    let updater = test_updater(root, &release);
    with_runtime_fixture(dir, async |server, root| {
        std::fs::create_dir_all(root.join("aero/sessions.sqlite3")).unwrap();
        let modules = server.state.backend.modules.clone();
        let change = tokio::task::spawn_blocking(move || {
            modules.change(Module::Aero, Action::Update, None, &updater, |_| Ok(()))
        })
        .await
        .unwrap();
        assert_eq!(change.unwrap_err(), "aero_runtime_unavailable");
        let address = server.local_addr();
        let status = json_body(&assert_wire(address, &status_request(server), false, 200).await);
        assert_eq!(row(&status, "aero")["active_revision"], old);
        let panel = request(address.port(), "GET", "/assets/module-aero.js", &[], b"");
        assert!(
            assert_wire(address, &panel, false, 200)
                .await
                .ends_with(b"old panel")
        );
    });
}

#[test]
fn api2_aero_rejects_sessions_without_a_unique_id() {
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    install_worker_fixture(
        root,
        emp_modules::Module::Aero,
        "panel",
        "while read -r line; do :; done",
    );
    let db = root.join("aero/sessions.sqlite3");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("CREATE TABLE sessions (id TEXT, state TEXT)", [])
        .unwrap();
    let original = std::fs::read(&db).unwrap();
    with_runtime_fixture(dir, async |server, _| {
        let status = row(
            &json!({"modules":server.state.backend.modules.status()}),
            "aero",
        );
        assert_eq!(status["active"], false);
        assert_eq!(status["error"], "aero_runtime_unavailable");
        assert_eq!(std::fs::read(db).unwrap(), original);
    });
}

#[test]
fn busy_aero_update_releases_status_reads_before_candidate_exit() {
    use crate::services::modules::Action;
    use emp_modules::Module;

    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let (arrived, accepted) = oneshot::channel();
    let (finish_request, resume_request) = oneshot::channel();
    let mut request_gate = Some((arrived, resume_request));
    let upstream = OneShotUpstream::serve(1, move |stream| {
        let (arrived, resume) = request_gate.take().unwrap();
        let _ = arrived.send(());
        if resume.blocking_recv().is_ok() {
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
        }
    });
    let started = json!({"value":{"endpoint":upstream.base_url()}});
    let old = install_worker_fixture(
        root,
        Module::Aero,
        "old panel",
        &format!("while read -r line; do printf '%s\\n' '{started}'; done"),
    );
    let gate = test_fifo(root.join("aero-exit"));
    let (release, _) = aero_update_release(root, &hold_aero_exit(&gate));
    let updater = test_updater(root, &release);
    let second_updater = test_updater(root, &release);
    with_runtime_fixture(dir, async |server, _| {
        let backend = &server.state.backend;
        backend.configuration.test_config().lock().unwrap()["aero_profiles"] = json!([{
            "name":"fixture", "route_names":[], "planner":{"model":"demo/model"}, "executor":{"model":"demo/model"}
        }]);
        let address = server.local_addr();
        let session = format!("X-EMP-Session: {}", server.session_token());
        let inference = json_request(
            address.port(),
            "/v1/responses",
            &[&session, "session_id: fixture"],
            br#"{"model":"aero/fixture","input":"fixture"}"#,
        );
        let in_flight =
            tokio::spawn(async move { assert_wire(address, &inference, false, 200).await });
        observed(accepted).await;
        let modules = &backend.modules;
        let changing = modules.clone();
        let mut rejected = tokio::task::spawn_blocking(move || {
            changing.change(Module::Aero, Action::Update, None, &updater, |_| Ok(()))
        });
        let mut exit = tokio::select! {
            result = &mut rejected => panic!("Aero change completed before candidate exit: {result:?}"),
            exit = wait_for_fifo_reader(gate) => exit,
        };
        let status = json_body(&assert_wire(address, &status_request(server), false, 200).await);
        assert_eq!(row(&status, "aero")["active_revision"], old);
        let changing = modules.clone();
        let second = tokio::task::spawn_blocking(move || {
            changing.change(
                Module::Decision,
                Action::Disable,
                None,
                &second_updater,
                |_| Ok(()),
            )
        });
        let decision = tokio::time::timeout(budget(), second).await;
        assert!(!rejected.is_finished(), "candidate exit gate was bypassed");
        exit.write_all(b"exit\n").unwrap();
        assert_eq!(
            decision
                .expect("Decision management waited for the Aero process")
                .unwrap()
                .unwrap_err(),
            "module_not_installed",
        );
        let other = modules.registry.claim(Module::Aero.id());
        assert!(matches!(other, Err("module_busy")));
        finish_request.send(()).unwrap();
        in_flight.await.unwrap();
        assert_eq!(rejected.await.unwrap(), Ok(()));
    });
}

fn test_fifo(gate: std::path::PathBuf) -> std::path::PathBuf {
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    gate
}

fn hold_aero_exit(gate: &Path) -> String {
    format!(
        "while read -r line; do :; done\ncase \"$0\" in */aero-*) read -r release < '{}' ;; esac",
        gate.display()
    )
}

async fn wait_for_fifo_reader(gate: std::path::PathBuf) -> std::fs::File {
    use std::{fs, os::unix::fs::OpenOptionsExt};

    tokio::task::spawn_blocking(move || {
        let deadline = emp_test_support::Deadline::after(test_timeout(Duration::from_secs(5)));
        let mut exit = None;
        crate::tests::wait_for(&deadline, || {
            exit = fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&gate)
                .ok();
            exit.is_some()
        });
        exit.unwrap()
    })
    .await
    .unwrap()
}

fn aero_update_release(root: &Path, handler: &str) -> (OneShotUpstream, String) {
    use emp_modules::Module;
    use std::fs;

    let staging = root.join("candidate");
    let new = install_worker_fixture(&staging, Module::Aero, "new panel", handler);
    let artifact = fs::read(staging.join("state/modules").join(format!("aero-{new}"))).unwrap();
    module_update_release(Module::Aero, artifact)
}

fn module_update_release(
    module: emp_modules::Module,
    artifact: Vec<u8>,
) -> (OneShotUpstream, String) {
    use sha2::{Digest, Sha256};

    let version = "99.0.0";
    let artifact = String::from_utf8(artifact)
        .unwrap()
        .replacen(
            &format!(r#""module_version":"{}""#, module.version()),
            &format!(r#""module_version":"{version}""#),
            1,
        )
        .into_bytes();
    let (endpoint, base) = std::sync::mpsc::channel();
    let digest = format!("{:x}", Sha256::digest(&artifact));
    let release_digest = digest.clone();
    let mut base = Some(base);
    let mut count = 0;
    let upstream = OneShotUpstream::serve(2, move |stream| {
        let (kind, body) = if count == 0 {
            let base: String = base.take().unwrap().recv().unwrap();
            let tag = format!("emp-mod-{}-api2-v{version}", module.id());
            let asset = module.asset();
            (
                "application/json",
                json!([{"tag_name":tag,"draft":false,"prerelease":false,
                "assets":[{"name":asset,"size":artifact.len(),"digest":format!("sha256:{release_digest}"),
                    "browser_download_url":format!("{base}/releases/download/{tag}/{asset}")}]}])
                .to_string()
                .into_bytes(),
            )
        } else {
            ("application/octet-stream", artifact.clone())
        };
        count += 1;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
        stream.write_all(&body).unwrap();
    });
    endpoint.send(upstream.base_url()).unwrap();
    (upstream, digest)
}

#[test]
fn failed_installs_keep_the_old_worker_serving_and_success_publishes_once() {
    use crate::services::modules::Action;
    use emp_modules::Module;
    use std::{fs, sync::atomic::Ordering};

    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let artifact = |root: &Path, module: Module, label: &str| {
        let headers = if label == "new" {
            json!(["long_context"])
        } else {
            json!([])
        };
        let reply = json!({"value":{"Ok":{"provider":"fixture","protocol":"openai",
            "model":"explicit","headers":headers}}});
        install_worker_fixture(
            root,
            module,
            label,
            &format!("while read -r line; do printf '%s\\n' '{reply}'; done"),
        )
    };
    let other = artifact(root, Module::Gateway, "unrelated");
    let path = root.join("state/modules/modules.json");
    let gateway: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let old = artifact(root, Module::Decision, "old");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["gateway"] = gateway["gateway"].clone();
    let original = serde_json::to_vec_pretty(&saved).unwrap();
    fs::write(&path, &original).unwrap();
    let staging = root.join("candidate");
    let staged = artifact(&staging, Module::Decision, "new");
    let script =
        fs::read_to_string(staging.join(format!("state/modules/decision-{staged}"))).unwrap();
    let upstream = OneShotUpstream::start_repeated_wire(
        200,
        "application/json",
        None,
        5,
        vec![b"{}".to_vec()],
    );
    fs::write(
        root.join("config.json"),
        json!({
            "auto_enable_on_start":false,"decision_provider":"fixture",
            "providers":[{"id":"fixture","base_url":upstream.base_url(),
                "auth_mode":"api_key","api_key":"fixture","protocol":"responses"}],
        })
        .to_string(),
    )
    .unwrap();
    with_runtime_fixture(dir, async |server, root| {
        let modules = &server.state.backend.modules;
        let probes = &modules.registry.probes;
        let pid = std::process::id();
        let query = |expected: &'static str| {
            let address = server.local_addr();
            let session = format!("X-EMP-Session: {}", server.session_token());
            let wire = json_request(
                address.port(),
                "/v1/decisions",
                &[&session, "TypeSafe-Danger-Zone-Long-Context: 1"],
                br#"{"model":"fixture/test","state":{"task":"fixture"},"questions":{}}"#,
            );
            let upstream = &upstream;
            async move {
                assert_wire(address, &wire, false, 200).await;
                let (_, headers, _) = upstream.observed();
                assert_eq!(
                    headers
                        .get("typesafe-danger-zone-long-context")
                        .map(String::as_str),
                    (expected == "new").then_some("1"),
                );
            }
        };
        let status = || json!({"modules":modules.status()});
        let generation = row(&status(), "decision")["ui"]["panel"]["generation"]
            .as_u64()
            .unwrap();
        let catalog_generation = modules.registry.catalog_generation();
        let readiness = root.join("readiness");
        let broken_ready = script.replacen(
            "read -r line\n",
            &format!(
                "read -r line\nif test -e '{0}'; then printf 'activation\\n' >> '{0}'; exit 1; fi\nprintf 'download\\n' > '{0}'\n",
                readiness.display()
            ),
            1,
        );
        for (mode, candidate) in [
            ("handshake", "#!/bin/sh\nprintf 'invalid handshake\\n'\n"),
            ("readiness", broken_ready.as_str()),
            ("before_save", script.as_str()),
            ("after_save", script.as_str()),
            ("success", script.as_str()),
        ] {
            let (release, new) =
                module_update_release(Module::Decision, candidate.as_bytes().to_vec());
            let updater = test_updater(root, &release);
            if mode == "before_save" {
                *probes.before_install_save.lock().unwrap() = Some(Box::new({
                    let path = path.clone();
                    move || {
                        let parked = path.with_extension("parked");
                        fs::rename(&path, &parked).unwrap();
                        std::os::unix::fs::symlink(&parked, &path).unwrap();
                    }
                }));
                *probes.after_install_save.lock().unwrap() = Some(Box::new({
                    let path = path.clone();
                    move || {
                        fs::remove_file(&path).unwrap();
                        fs::rename(path.with_extension("parked"), &path).unwrap();
                    }
                }));
            }
            if mode == "after_save" {
                probes.fail_after_install_save.store(true, Ordering::SeqCst);
            }
            let changing = modules.clone();
            let result = tokio::task::spawn_blocking(move || {
                changing.change(Module::Decision, Action::Update, None, &updater, |_| Ok(()))
            })
            .await
            .unwrap();
            let current = status();
            let decision = row(&current, "decision");
            assert_eq!(std::process::id(), pid);
            assert_eq!(row(&current, "gateway")["active_revision"], other);
            if mode == "success" {
                result.unwrap();
                assert_eq!(decision["active_revision"], new);
                assert_eq!(
                    decision["ui"]["panel"]["generation"],
                    catalog_generation + 1
                );
                query("new").await;
            } else {
                let error = result.expect_err(mode);
                if mode.ends_with("_save") {
                    assert_eq!(error, "module_directory_unavailable");
                }
                if mode == "readiness" {
                    assert_eq!(fs::read(&readiness).unwrap(), b"download\nactivation\n");
                }
                assert_eq!(fs::read(&path).unwrap(), original);
                assert_eq!(decision["active_revision"], old);
                assert_eq!(decision["ui"]["panel"]["generation"], generation);
                query("old").await;
            }
        }
    });
}

#[test]
fn decision_in_flight_does_not_disable_panel_actions() {
    use emp_modules::Module;
    use std::fs;

    let dir = fixture_dir().unwrap();
    let plan = json!({"value":{"Ok":{"provider":"decision-fixture","protocol":"openai",
        "model":"explicit","headers":[]}}});
    install_worker_fixture(
        dir.path(),
        Module::Decision,
        "panel",
        &format!("while read -r line; do printf '%s\\n' '{plan}'; done"),
    );
    let (arrived, reached) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let mut upstream_gate = Some((arrived, released));
    let upstream = OneShotUpstream::serve(1, move |stream| {
        let (arrived, released) = upstream_gate.take().unwrap();
        arrived.send(()).unwrap();
        if released.blocking_recv().is_ok() {
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
        }
    });
    fs::write(
        dir.path().join("config.json"),
        json!({
            "auto_enable_on_start":false,"decision_provider":"decision-fixture",
            "providers":[{"id":"decision-fixture","base_url":upstream.base_url(),
                "auth_mode":"api_key","api_key":"fixture","protocol":"responses"}],
        })
        .to_string(),
    )
    .unwrap();
    let releases = OneShotUpstream::start(json!([]));
    let updater = test_updater(dir.path(), &releases);
    with_runtime_fixture(dir, async |server, _| {
        let address = server.local_addr();
        let session = format!("X-EMP-Session: {}", server.session_token());
        let wire = json_request(
            address.port(),
            "/v1/decisions",
            &[&session],
            br#"{"model":"decision-fixture/test","state":{"task":"fixture"},"questions":{}}"#,
        );
        let inference = async { assert_wire(address, &wire, false, 200).await };
        let operate = async {
            observed(reached).await;
            let status = change_module(server, "decision", "disable", 200).await;
            let decision = row(&status, "decision");
            assert_eq!(decision["enabled"], false);
            assert_eq!(decision["active"], false);
            assert_eq!(decision["draining"], false);
            assert!(decision["installed_version"].is_string());

            let modules = server.state.backend.modules.clone();
            let updates = tokio::task::spawn_blocking(move || modules.check_updates(&updater))
                .await
                .unwrap()
                .unwrap();
            assert!(updates.is_empty());
            change_module(server, "decision", "enable", 200).await;
            change_module(server, "decision", "disable", 200).await;
            let status = change_module(server, "decision", "uninstall", 200).await;
            assert!(row(&status, "decision")["installed_version"].is_null());
            release.send(()).unwrap();
        };
        tokio::join!(inference, operate);
    });
}

const SHARED_ACCOUNTS: [&str; 2] = [
    "team-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "team-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
];

fn seed_disabled_team(root: &Path) {
    seed_disabled_team_with(root, "while read -r line; do :; done");
}

pub(super) fn seed_api2_team_report(root: &Path, endpoint: &str) {
    let plan = json!({
        "value":{"endpoint":{"url":endpoint,"method":"post","announcement_origin":null},
            "report":{"events":[{"id":"old-team-report","share":"fixture","model":"demo/model","finished_at":2}]}},
        "error":null,
    });
    seed_disabled_team_with(
        root,
        &format!(
            r#"while read -r line; do
case "$line" in
    *'"action":"report"'*) printf '%s\n' '{plan}' ;;
    *) printf '%s\n' '{{"value":null,"error":"not_supported"}}' ;;
esac
done"#
        ),
    );
}

pub(super) async fn start_api2_team_report(server: &ServerHandle) -> String {
    let scope = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:fixture";
    server.state.backend.usage.ledger.record_completion(
        &json!({"route":"responses","attempts":1,"request_id":"old-team-report","observation_id":"old-team-report",
            "upstream_model":"demo/model","team_usage":{"scope":scope,"share":"fixture"}}),
        2.0, 1.0, 2.0,
    ).unwrap();
    change_module(server, "team", "enable", 200).await;
    let selection = server.state.backend.modules.registry.running(TEAM_MODULE);
    assert!(selection.runtime.unwrap().v2().is_some());
    crate::modules::legacy_policy(&server.state).completion_recorded(&json!({"team_usage":{}}));
    scope.to_owned()
}

fn seed_disabled_team_with(root: &Path, handler: &str) {
    use std::fs;

    install_worker_fixture(root, emp_modules::Module::Team, "panel", handler);
    let path = root.join("state/modules/modules.json");
    let mut installs: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    installs["team"]["enabled"] = json!(false);
    fs::write(path, installs.to_string()).unwrap();
    seed_scan_profile(root);
}

fn seed_scan_profile(root: &Path) {
    let imports = SHARED_ACCOUNTS.into_iter().map(|id| {
        (id.into(), json!({"workspace":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","share":"fixture",
            "version":1,"available":true,"expires_at":4_102_444_800_i64,"account_identity":"fixture"}))
    });
    seed_team_profile(root, Value::Object(imports.collect()));
}

fn seed_scan_accounts(server: &ServerHandle, root: &Path, base: &str, ids: [&str; 2]) {
    let configuration = &server.state.backend.configuration;
    let accounts = ids
        .into_iter()
        .enumerate()
        .map(|(index, id)| {
            let path = root.join(format!("account-{index}.json"));
            configuration.vault.write_encrypted_json(&path, &json!({"tokens":{
            "access_token":format!("token-{index}"),"account_id":format!("owner-{index}")
        }})).unwrap();
            json!({"id":id,"name":id,"prefix":id,"enabled":true,"auth_file":path,
            "workspace_shared": id.starts_with("team-"),
            "quota":{"rate_limits":{"primary":{"usedPercent": if index == 0 {80} else {0}}}}})
        })
        .collect::<Vec<_>>();
    let mut config = configuration.test_config().lock().unwrap();
    config["accounts"] = json!(accounts);
    config["codex_base_url"] = json!(base);
    config["subscription_search"] = json!({"enabled":true});
    config["image_routing"] = json!({"mode":"auto"});
}

async fn enable_team_between_candidates(
    server: &ServerHandle,
    paused: oneshot::Receiver<()>,
    resume: oneshot::Sender<()>,
) {
    observed(paused).await;
    let status = change_module(server, "team", "enable", 200).await;
    assert_eq!(row(&status, "team")["active"], true);
    resume.send(()).unwrap();
}

#[test]
fn subscription_search_does_not_admit_a_later_candidate_after_team_enables() {
    let dir = fixture_dir().unwrap();
    seed_disabled_team(dir.path());
    with_runtime_fixture(dir, async |server, root| {
        seed_scan_accounts(server, root, "http://127.0.0.1:1", SHARED_ACCOUNTS);
        let address = server.local_addr();
        let session = format!("X-EMP-Session: {}", server.session_token());
        let wire = json_request(
            address.port(),
            "/v1/alpha/search",
            &[&session],
            br#"{"query":"fixture"}"#,
        );
        let (paused, resume) = pause(&server.state.lifecycle.test_hooks.subscription_candidate);
        let search = async { exchange_wire(address, &wire, false).await };
        let (response, ()) = tokio::join!(
            search,
            enable_team_between_candidates(server, paused, resume)
        );
        assert_status(&response, 503);
        assert_eq!(
            json_body(&response)["error"]["code"],
            "subscription_required"
        );
        let reply = assert_wire(address, &wire, false, 503).await;
        assert_eq!(
            json_body(&reply)["error"]["code"],
            "workspace_budget_unavailable"
        );
    });
}

#[test]
fn image_routing_keeps_the_personal_candidate_when_team_enables_mid_scan() {
    let dir = fixture_dir().unwrap();
    seed_disabled_team(dir.path());
    image_routing_during_team_enable(dir);
}

#[test]
fn api3_image_budget_keeps_the_personal_call_when_team_enables_mid_scan() {
    let dir = fixture_dir().unwrap();
    team_client::install(dir.path(), false);
    seed_scan_profile(dir.path());
    let path = dir.path().join("state/modules/modules.json");
    let mut records: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    records["team"]["enabled"] = json!(false);
    std::fs::write(path, records.to_string()).unwrap();
    image_routing_during_team_enable(dir);
}

fn image_routing_during_team_enable(dir: tempfile::TempDir) {
    with_runtime_fixture(dir, async |server, root| {
        let upstream =
            OneShotUpstream::start(json!({"created":1,"data":[{"b64_json":"ZmFrZQ=="}]}));
        seed_scan_accounts(
            server,
            root,
            &upstream.base_url(),
            ["personal", SHARED_ACCOUNTS[1]],
        );
        let route = emp_domain::resolved_route_from_parts(
            "personal/model",
            serde_json::from_value(json!({"id":"personal","base_url":upstream.base_url(),
                "protocol":"responses","auth_mode":"forward"}))
            .unwrap(),
            serde_json::from_value(json!({"id":"personal/model","upstream_id":"model"})).unwrap(),
            emp_domain::RouteSource::ExplicitModel,
        )
        .unwrap();
        let body = json!({"client_metadata":{"x-codex-turn-metadata":"{\"turn_id\":\"fixture\"}"}});
        server
            .state
            .backend
            .transport
            .image_routes
            .remember(&route, &body, &Default::default());

        let address = server.local_addr();
        let session = format!("X-EMP-Session: {}", server.session_token());
        let wire = json_request(
            address.port(),
            "/v1/images/generations",
            &[&session, "x-codex-image-turn-id: fixture"],
            br#"{"model":"gpt-image-2","prompt":"fixture"}"#,
        );
        let (paused, resume) = pause(&server.state.lifecycle.test_hooks.subscription_candidate);
        let generate = async { exchange_wire(address, &wire, false).await };
        let (response, ()) = tokio::join!(
            generate,
            enable_team_between_candidates(server, paused, resume)
        );
        assert_status(&response, 200);
        assert_eq!(json_body(&response)["data"][0]["b64_json"], "ZmFrZQ==");
        let (_, headers, _) = upstream.observed();
        assert_eq!(headers["authorization"], "Bearer token-0");
    });
}

#[test]
fn hook_snapshot_excludes_modules_published_during_the_read() {
    use std::sync::{Arc, mpsc};

    with_registry_server(async |server, root| {
        let modules = &server.state.backend.modules;
        let registry = &modules.registry;
        let make_publisher = || {
            let (ready, prepared) = oneshot::channel();
            let (release, released) = mpsc::channel();
            let (observed, wait) = mpsc::channel();
            (
                (Some((ready, released)), Some(observed)),
                (prepared, release, wait),
            )
        };
        let ids = ["fixture-a", "fixture-b", "fixture-c", "fixture-d"];
        let (gates, waits): (Vec<_>, Vec<_>) = ids.iter().map(|_| make_publisher()).unzip();
        let publishers = gates.into_iter().map(Mutex::new).collect::<Vec<_>>();
        let (prepared, releases): (Vec<_>, Vec<_>) = waits
            .into_iter()
            .map(|(prepared, release, wait)| (prepared, (release, wait)))
            .unzip();
        let contributions = json!([{"type":"hook","phase":"check_access"}]);
        let mut olds = Vec::new();
        let mut news = Vec::new();
        for (old_id, new_id) in [("fixture-a", "fixture-c"), ("fixture-b", "fixture-d")] {
            let (old, manifest) = start(root, old_id, contributions.clone()).await;
            registry.publish_for_test(manifest, 0, &old, 0, 0).unwrap();
            olds.push((old_id, old));
            news.push(start(root, new_id, contributions.clone()).await);
        }
        *registry.probes.publish_probe.lock().unwrap() = Some(Arc::new(move |id, prepared| {
            let index = ids.iter().position(|known| *known == id).unwrap();
            let mut gate = publishers[index].lock().unwrap();
            if prepared {
                if let Some((ready, released)) = gate.0.take() {
                    ready.send(()).unwrap();
                    released.recv_timeout(budget()).unwrap();
                }
            } else if let Some(observed) = gate.1.take() {
                observed.send(()).unwrap();
            }
        }));
        *registry.probes.after_first_hook.lock().unwrap() = Some(Box::new(move || {
            for (release, attempt) in releases {
                release.send(()).unwrap();
                attempt.recv_timeout(budget()).unwrap();
            }
        }));
        let revokes = olds
            .iter()
            .map(|(id, _)| {
                let (modules, id) = (Arc::clone(modules), *id);
                tokio::task::spawn_blocking(move || modules.registry.revoke(id, 0))
            })
            .collect::<Vec<_>>();
        let publishes = news
            .into_iter()
            .map(|(process, manifest)| {
                let modules = Arc::clone(modules);
                tokio::task::spawn_blocking(move || {
                    modules
                        .registry
                        .publish_for_test(manifest, 1, &process, 0, 0)
                        .unwrap();
                    process
                })
            })
            .collect::<Vec<_>>();
        for prepared in prepared {
            observed(prepared).await;
        }
        let reader = Arc::clone(modules);
        let snapshot = tokio::task::spawn_blocking(move || reader.registry.hooks().0)
            .await
            .unwrap();
        let generations = snapshot
            .iter()
            .map(|module| module.generation)
            .collect::<Vec<_>>();
        let members = snapshot
            .iter()
            .map(|module| module.id.to_string())
            .collect::<Vec<_>>();
        for revoke in revokes {
            revoke.await.unwrap();
        }
        for publish in publishes {
            publish.await.unwrap().stop().await.unwrap();
        }
        for (_, old) in olds {
            old.stop().await.unwrap();
        }
        assert_eq!(generations, [0, 0]);
        assert_eq!(members, ["fixture-a", "fixture-b"]);
        assert!(registry.get("fixture-a").is_none());
        assert!(registry.get("fixture-b").is_none());
        assert_eq!(registry.get("fixture-c").unwrap().generation, 1);
        assert_eq!(registry.get("fixture-d").unwrap().generation, 1);
    });
}

#[test]
fn unrelated_check_access_does_not_bypass_legacy_search_team_budget() {
    assert_legacy_team_budget(
        "/v1/alpha/search",
        "application/json",
        br#"{"query":"fixture"}"#,
    );
}

#[test]
fn unrelated_check_access_does_not_bypass_legacy_realtime_team_budget() {
    assert_legacy_team_budget(
        "/v1/live",
        "multipart/form-data; boundary=VoiceFixtureBoundary",
        &crate::tests::realtime_contract::multipart_offer(),
    );
}

fn assert_legacy_team_budget(path: &str, content_type: &str, body: &[u8]) {
    use crate::tests::native_api_contract::images::team_hooks::install_hooks;

    let workspace = OneShotUpstream::start(json!({"day":1,"used":10,"limit":10}));
    let dir = fixture_dir().unwrap();
    let workspace_base = workspace.base_url();
    let workspace_base = workspace_base.trim_end_matches("/v1");
    let endpoint = json!({"value":{"url":format!("{workspace_base}/workspace/v1/budget-status"),
        "method":"get","announcement_origin":null},"error":null});
    seed_disabled_team_with(
        dir.path(),
        &format!("while read -r line; do printf '%s\\n' '{endpoint}'; done"),
    );
    let auth = json!({"tokens":{"access_token":"native-fixture","account_id":"native-owner"}});
    let state_dir = dir.path().join("state");
    let vault = emp_state::VaultStore::from_sources(None, &state_dir.join("master.key")).unwrap();
    let profile_path = state_dir.join("team-profile.json");
    let mut profile = vault.read_encrypted_json(&profile_path).unwrap();
    profile["session"]["base"] = json!(workspace_base);
    profile["session"]["identity"]["native_usage"] = json!([{"share":"cccccccccccccccccccccccccccccccc",
        "account_identity":emp_state::accounts::account_auth_identity(&auth)}]);
    vault.write_encrypted_json(&profile_path, &profile).unwrap();
    std::fs::write(dir.path().join("auth.json"), auth.to_string()).unwrap();
    let server = ServerHandle::start_for_test(
        [127, 0, 0, 1].into(),
        &dir.path().join("config.json"),
        dir.path().join("auth.json"),
    )
    .unwrap();
    {
        let mut config = server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap();
        config["subscription_search"]["enabled"] = true.into();
        config["codex_base_url"] = json!("http://127.0.0.1:1");
    }
    crate::modules::legacy_policy(&server.state).isolate_team_for_test();
    server
        .state
        .backend
        .transport
        .runtime
        .block_on(change_module(&server, "team", "enable", 200));
    let observer = install_hooks(
        &server,
        dir.path(),
        "aaa",
        Value::Null,
        json!({"status":"declined"}),
        |_| Ok(Value::Null),
    );
    let header = format!("Content-Type: {content_type}");
    let reply = crate::tests::post(
        &server,
        path,
        body,
        &[&crate::tests::session_header(&server), &header],
    );
    assert_status(reply.as_bytes(), 403);
    assert_eq!(
        json_body(reply.as_bytes())["error"]["code"],
        "workspace_budget_reached"
    );
    assert_eq!(workspace.observed().0, "/workspace/v1/budget-status");
    server.shutdown().unwrap();
    drop(observer);
}

#[test]
fn images_budget_matches_the_subscription_and_uses_the_captured_api2_worker() {
    assert_captured_api2_budget(true);
}

#[test]
fn realtime_budget_uses_the_captured_api2_worker() {
    assert_captured_api2_budget(false);
}

/// The VPS fixture answers a second connection too, so a budget call through a stopped worker
/// would come back reached or allowed rather than refused; only a skipped call is unavailable.
fn assert_captured_api2_budget(images: bool) {
    let reply = json!({"day":1,"used":if images { 10 } else { 2 },"limit":10}).to_string();
    let workspace = OneShotUpstream::serve(2, move |stream| {
        let _ = std::io::Write::write_all(
            stream,
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .as_bytes(),
        );
    });
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let base = workspace.base_url();
    let base = base.trim_end_matches("/v1");
    let endpoint = json!({"value":{"url":format!("{base}/workspace/v1/budget-status"),
        "method":"get","announcement_origin":null},"error":null});
    seed_disabled_team_with(
        root,
        &format!("while read -r line; do printf '%s\n' '{endpoint}'; done"),
    );
    let auth = json!({"tokens":{"access_token":"native-token","account_id":"native-owner"}});
    std::fs::write(root.join("auth.json"), auth.to_string()).unwrap();
    let path = root.join("state/team-profile.json");
    let vault = emp_state::VaultStore::from_sources(None, &root.join("state/master.key")).unwrap();
    let mut profile = vault.read_encrypted_json(&path).unwrap();
    let identity = emp_state::accounts::account_auth_identity(&auth);
    profile["session"]["base"] = json!(base);
    profile["session"]["identity"]["native_usage"] = if images {
        profile["imported"][SHARED_ACCOUNTS[0]]["account_identity"] = json!(identity);
        json!([])
    } else {
        json!([{
            "share":"cccccccccccccccccccccccccccccccc",
            "account_identity":identity,
        }])
    };
    vault.write_encrypted_json(&path, &profile).unwrap();
    with_runtime_fixture(dir, async |server, _| {
        let state = &server.state;
        let policy = crate::modules::legacy_policy(state);
        policy.isolate_team_for_test();
        change_module(server, "team", "enable", 200).await;
        let state = state.clone();
        tokio::task::spawn_blocking(move || {
            let policy = crate::modules::legacy_policy(&state);
            let hooks = policy.call_hooks_for(&Default::default());
            let in_flight = crate::modules::legacy_runtime("team")
                .hold_for_test(&state.backend.modules)
                .expect("running API2 Team");
            drop(
                state
                    .backend
                    .modules
                    .registry
                    .clear(TEAM_MODULE, None)
                    .unwrap(),
            );
            assert!(
                crate::modules::legacy_runtime("team")
                    .hold_for_test(&state.backend.modules)
                    .is_none()
            );
            let context = crate::modules::AccessContext::default().with_hooks(&hooks);
            let route = |id: &str, account: Value| {
                emp_domain::resolved_route_from_parts(
                    "model",
                    serde_json::from_value(json!({"id":id,"base_url":"http://127.0.0.1:1",
                        "protocol":"responses","auth_mode":"forward","account":account}))
                    .unwrap(),
                    serde_json::from_value(json!({"id":"model","upstream_id":"model"})).unwrap(),
                    emp_domain::RouteSource::SubscriptionAccount,
                )
                .unwrap()
            };
            let shared = route(
                "shared",
                json!({"id":"shared","_emp_shared_source":SHARED_ACCOUNTS[0]}),
            );
            let native = route("codex-native", json!({"id":"codex-native"}));
            let check = || {
                if images {
                    policy.image_budget(&native, &context).map(|_| ())
                } else {
                    policy.prepare_realtime(&auth, &context).map(|_| ())
                }
            };
            if images {
                let denied = check().expect_err("VPS denied Images");
                assert_eq!(denied.body["error"]["code"], "workspace_budget_reached");
            } else {
                assert!(check().is_ok(), "VPS allowed Realtime");
            }
            drop(in_flight);
            let stopped = check().expect_err("a stopped worker leaves the budget unavailable");
            assert_eq!(
                stopped.body["error"]["code"],
                "workspace_budget_unavailable"
            );
            let attributed = policy
                .usage_scope(&shared, &hooks, None)
                .expect("snapshot usage scope");
            assert!(attributed["scope"].is_string() && attributed["share"].is_string());
            assert!(
                policy
                    .usage_scope(&shared, &policy.call_hooks(None, None), None)
                    .is_none()
            );
        })
        .await
        .unwrap();
        let (path, headers, _) = workspace.observed();
        assert_eq!(path, "/workspace/v1/budget-status");
        assert_eq!(headers["authorization"], "Bearer fixture");
    });
}

const NATIVE_USAGE_SHARE: &str = "cccccccccccccccccccccccccccccccc";

fn native_budget_fixture(workspace: &OneShotUpstream, notice: Option<Value>) -> tempfile::TempDir {
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let base = workspace.base_url();
    let base = base.trim_end_matches("/v1");
    let endpoint = json!({"value":{"url":format!("{base}/workspace/v1/budget-status"),
        "method":"get","announcement_origin":null},"error":null});
    let logout = json!({"value":{"url":format!("{base}/workspace/v1/logout"),
        "method":"post","announcement_origin":null},"error":null});
    let notice = notice.map_or_else(|| endpoint.clone(), |value| json!({"value":value}));
    seed_disabled_team_with(
        root,
        &format!(
            r#"while read -r line; do case "$line" in *budget_notice*) printf '%s\n' '{notice}';; *logout*) printf '%s\n' '{logout}';; *) printf '%s\n' '{endpoint}';; esac; done"#
        ),
    );
    let auth = json!({"tokens":{"access_token":"native-token","account_id":"native-owner"}});
    std::fs::write(root.join("auth.json"), auth.to_string()).unwrap();
    let vault = emp_state::VaultStore::from_sources(None, &root.join("state/master.key")).unwrap();
    let path = root.join("state/team-profile.json");
    let mut profile = vault.read_encrypted_json(&path).unwrap();
    profile["session"]["base"] = json!(base);
    profile["session"]["identity"]["native_usage"] = json!([{
        "share":NATIVE_USAGE_SHARE, "account_identity":emp_state::accounts::account_auth_identity(&auth)
    }]);
    vault.write_encrypted_json(&path, &profile).unwrap();
    dir
}

fn native_fixture_route(base: &str) -> emp_domain::ResolvedRoute {
    emp_domain::resolved_route_from_parts(
        "fixture",
        serde_json::from_value(json!({"id":"codex-native","base_url":base,
            "protocol":"responses","auth_mode":"forward","implicit_native":true}))
        .unwrap(),
        serde_json::from_value(json!({"id":"fixture","upstream_id":"fixture"})).unwrap(),
        emp_domain::RouteSource::ImplicitNative,
    )
    .unwrap()
}

#[test]
fn api2_team_update_resumes_budget_checks_without_overwriting_damaged_history() {
    let vps = OneShotUpstream::serve(1, |stream| {
        let body = r#"{"day":1,"used":10,"limit":10}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let dir = native_budget_fixture(
        &vps,
        Some(json!({
            "day":1,"used":10,"limit":10,"reached":true,"title":"Budget reached","message":"Fixture"
        })),
    );
    let release_root = dir.path().join("candidate");
    let digest = install_worker_fixture(&release_root, TEAM_MODULE, "new panel", "exit 0");
    let artifact = std::fs::read(
        release_root
            .join("state/modules")
            .join(format!("team-{digest}")),
    )
    .unwrap();
    let (release, _) = module_update_release(TEAM_MODULE, artifact);
    let updater = test_updater(dir.path(), &release);
    let history = dir.path().join("state/team-budget-notices.json");
    std::fs::write(&history, b"[]").unwrap();
    with_runtime_fixture(dir, async |server, root| {
        use crate::services::modules::Action;

        let state = &server.state;
        let policy = crate::modules::legacy_policy(state);
        policy.isolate_team_for_test();
        let enabled = change_module(server, "team", "enable", 200).await;
        let original = row(&enabled, "team")["active_revision"].clone();
        std::fs::write(&history, b"{").unwrap();

        let modules = state.backend.modules.clone();
        let result = tokio::task::spawn_blocking(move || {
            modules.change(TEAM_MODULE, Action::Update, None, &updater, |_| Ok(()))
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap_err(), "workspace_local_storage_unavailable");
        let status =
            json_body(&assert_wire(server.local_addr(), &status_request(server), false, 200).await);
        assert_eq!(row(&status, "team")["active_revision"], original);

        let auth = serde_json::from_slice(&std::fs::read(root.join("auth.json")).unwrap()).unwrap();
        let state = state.clone();
        let error = tokio::task::spawn_blocking(move || {
            let policy = crate::modules::legacy_policy(&state);
            let hooks = policy.call_hooks_for(&Default::default());
            let context = crate::modules::AccessContext::default().with_hooks(&hooks);
            policy.prepare_realtime(&auth, &context).err().unwrap()
        })
        .await
        .unwrap();
        assert_eq!(error.body["error"]["code"], "workspace_budget_reached");
        assert_eq!(std::fs::read(history).unwrap(), b"{");
    });
}

#[test]
fn native_team_budget_keeps_its_owner_when_a_new_request_arrives_during_drain() {
    for api3 in [false, true] {
        let vps = OneShotUpstream::serve(1, |stream| {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        });
        let dir = native_budget_fixture(&vps, None);
        if api3 {
            team_client::install(dir.path(), false);
        }
        with_runtime_fixture(dir, async |server, root| {
            if !api3 {
                crate::modules::legacy_policy(&server.state).isolate_team_for_test();
                change_module(server, "team", "enable", 200).await;
            }
            let state = &server.state;
            let claim = state.backend.modules.registry.claim("team").unwrap();
            let _drain = claim.pause().unwrap();
            let policy = crate::modules::legacy_policy(state);
            let hooks = policy.call_hooks(None, None);
            let context = crate::modules::AccessContext::default().with_hooks(&hooks);
            let auth =
                serde_json::from_slice(&std::fs::read(root.join("auth.json")).unwrap()).unwrap();
            let route = native_fixture_route("http://127.0.0.1:1/v1");
            let denied = if api3 {
                policy
                    .check_outbound(
                        &route,
                        crate::modules::AccessOperation::Responses,
                        Some(emp_state::accounts::account_auth_identity(&auth)),
                        None,
                        context,
                    )
                    .await
                    .unwrap_err()
            } else {
                policy
                    .check_route(&route, None, true, &context.budget_owner(state))
                    .unwrap_err()
                    .public_error(state)
            };
            assert_eq!(
                denied.body["error"]["code"],
                if api3 {
                    "module_unavailable"
                } else {
                    "workspace_budget_unavailable"
                }
            );
            if api3 {
                assert_eq!(denied.status, 503);
            }
        });
    }
}

#[test]
fn personal_native_access_continues_to_other_hooks_while_team_drains() {
    let vps = OneShotUpstream::serve(1, |stream| {
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
    });
    let dir = native_budget_fixture(&vps, None);
    team_client::install(dir.path(), false);
    with_runtime_fixture(dir, async |server, root| {
        let method = HookPhase::CheckAccess.method();
        let mut command = fixture("hooks");
        command.env("EMP_TEST_HOOK_MANIFEST", json!({"id":"z-personal-policy","module_version":"1.0.0",
            "host_api":{"major":3,"min_minor":0}, "contributions":[{"type":"hook","phase":"check_access"}]}).to_string());
        command.env("EMP_TEST_HOOK_BEHAVIORS", json!({(method):{
            "status":"claimed","value":{"decision":"deny","error":{"status":429,"code":"personal_hook_checked","message":"fixture"}}
        }}).to_string());
        let mut handlers = Handlers::default();
        handlers.register("host.hook", |_, _, _| Ok(Value::Null));
        let (process, manifest) = ModuleProcess::start(command, root, handlers, budget(), None)
            .await
            .unwrap();
        let state = &server.state;
        let registry = &state.backend.modules.registry;
        registry
            .publish_for_test(
                manifest,
                1,
                &process,
                server.local_addr().port(),
                state.backend.gateway_key.len(),
            )
            .unwrap();
        let claim = registry.claim("team").unwrap();
        let _drain = claim.pause().unwrap();
        let policy = crate::modules::legacy_policy(state);
        let hooks = policy.call_hooks(None, None);
        let context = crate::modules::AccessContext::default().with_hooks(&hooks);
        let denied = policy
            .check_outbound(
                &native_fixture_route("http://127.0.0.1:1/v1"),
                crate::modules::AccessOperation::Responses,
                None,
                None,
                context,
            )
            .await
            .unwrap_err();
        assert_eq!(denied.status, 429);
        assert_eq!(denied.body["error"]["code"], "personal_hook_checked");
        process.stop().await.unwrap();
    });
}

#[test]
fn fixed_image_accounts_keep_team_drain_distinct_from_denied_permission() {
    let dir = fixture_dir().unwrap();
    team_client::install(dir.path(), false);
    seed_scan_profile(dir.path());
    with_runtime_fixture(dir, async |server, root| {
        let image = OneShotUpstream::start(json!({"created":1,"data":[{"b64_json":"ZmFrZQ=="}]}));
        seed_scan_accounts(
            server,
            root,
            &image.base_url(),
            ["personal", SHARED_ACCOUNTS[1]],
        );
        let state = &server.state;
        let claim = state.backend.modules.registry.claim("team").unwrap();
        let _drain = claim.pause().unwrap();
        let session = format!("X-EMP-Session: {}", server.session_token());
        for (account, status) in [(SHARED_ACCOUNTS[1], 503), ("personal", 200)] {
            state.backend.configuration.test_config().lock().unwrap()["image_routing"] =
                json!({"mode":"account","account_id":account});
            state.backend.transport.image_routes.remember(
                &native_fixture_route(&image.base_url()),
                &json!({"client_metadata":{"x-codex-turn-metadata":json!({"turn_id":account}).to_string()}}),
                &Default::default(),
            );
            let turn = format!("x-codex-image-turn-id: {account}");
            let wire = json_request(
                server.local_addr().port(),
                "/v1/images/generations",
                &[&session, &turn],
                br#"{"model":"gpt-image-2","prompt":"fixture"}"#,
            );
            let reply = assert_wire(server.local_addr(), &wire, false, status).await;
            if status == 503 {
                assert_eq!(json_body(&reply)["error"]["code"], "module_unavailable");
            } else {
                assert_eq!(json_body(&reply)["data"][0]["b64_json"], "ZmFrZQ==");
            }
        }
        assert_eq!(image.observed().1["authorization"], "Bearer token-0");
    });
}

#[test]
fn personal_images_and_realtime_reach_upstream_during_team_drain() {
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    team_client::install(root, false);
    seed_scan_profile(root);
    std::fs::write(
        root.join("auth.json"),
        r#"{"tokens":{"access_token":"native-token","account_id":"native-owner"}}"#,
    )
    .unwrap();

    with_runtime_fixture(dir, async |server, root| {
        let image = OneShotUpstream::start(json!({"created":1,"data":[{"b64_json":"ZmFrZQ=="}]}));
        seed_scan_accounts(
            server,
            root,
            &image.base_url(),
            ["personal", SHARED_ACCOUNTS[1]],
        );
        let state = &server.state;
        state.backend.transport.image_routes.remember(
            &native_fixture_route(&image.base_url()),
            &json!({"client_metadata":{"x-codex-turn-metadata":"{\"turn_id\":\"personal-drain\"}"}}),
            &Default::default()
        );
        let claim = state.backend.modules.registry.claim("team").unwrap();
        let _drain = claim.pause().unwrap();
        let address = server.local_addr();
        let session = format!("X-EMP-Session: {}", server.session_token());
        let wire = json_request(
            address.port(),
            "/v1/images/generations",
            &[&session, "x-codex-image-turn-id: personal-drain"],
            br#"{"model":"gpt-image-2","prompt":"fixture"}"#,
        );
        let reply = assert_wire(address, &wire, false, 200).await;
        assert_eq!(json_body(&reply)["data"][0]["b64_json"], "ZmFrZQ==");
        let (path, headers, _) = image.observed();
        assert!(path.ends_with("/images/generations"));
        assert_eq!(headers["authorization"], "Bearer token-0");

        let voice = OneShotUpstream::serve(1, |stream| {
            stream.write_all(b"HTTP/1.1 201 Created\r\nContent-Type: application/sdp\r\nLocation: /v1/live/rtc_fixture\r\nContent-Length: 5\r\nConnection: close\r\n\r\nv=0\r\n").unwrap();
        });
        state.backend.configuration.test_config().lock().unwrap()["codex_base_url"] =
            json!(voice.base_url());
        let offer = crate::tests::realtime_contract::multipart_offer();
        let length = format!("Content-Length: {}", offer.len());
        let wire = request(
            address.port(),
            "POST",
            "/v1/live",
            &[
                &session,
                &length,
                "Content-Type: multipart/form-data; boundary=VoiceFixtureBoundary",
            ],
            &offer,
        );
        let reply = assert_wire(address, &wire, false, 201).await;
        assert!(reply.ends_with(b"v=0\r\n"));
        let (path, headers, _) = voice.observed();
        assert!(path.contains("/realtime/calls"));
        assert_eq!(headers["authorization"], "Bearer native-token");
    });
}

#[test]
fn implicit_native_usage_reaches_the_api2_outbox_after_team_stops() {
    implicit_native_usage_reaches_the_api2_outbox(false);
}

#[test]
fn implicit_native_usage_keeps_the_budget_scope_after_logout() {
    implicit_native_usage_reaches_the_api2_outbox(true);
}

fn implicit_native_usage_reaches_the_api2_outbox(logout: bool) {
    use crate::services::request_preparation::{RequestOperation, prepare_request};

    let workspace = OneShotUpstream::start_repeated_wire(
        200,
        "application/json",
        None,
        if logout { 2 } else { 1 },
        vec![br#"{"day":1,"used":2,"limit":10}"#.to_vec()],
    );
    let upstream = OneShotUpstream::start(json!({
        "id":"fixture","object":"response","status":"completed","model":"fixture",
        "output":[],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}
    }));
    let dir = native_budget_fixture(&workspace, None);
    let catalog = dir.path().join("models_cache.json");
    std::fs::write(&catalog, br#"{"models":[{"slug":"gpt-6.1-sol"}]}"#).unwrap();
    std::fs::write(
        dir.path().join("config.json"),
        json!({"codex_base_url":upstream.base_url(),"native_catalog_path":catalog}).to_string(),
    )
    .unwrap();
    with_runtime_fixture(dir, async |server, _| {
        let state = &server.state;
        let policy = crate::modules::legacy_policy(state);
        policy.isolate_team_for_test();
        change_module(server, "team", "enable", 200).await;
        let prepared = tokio::task::spawn_blocking({
            let state = state.clone();
            move || {
                prepare_request(
                    &state,
                    json!({"model":"gpt-6.1-sol","input":[]}),
                    RequestOperation::Responses,
                    crate::modules::AccessContext::default(),
                )
                .unwrap()
            }
        })
        .await
        .unwrap();
        assert_eq!(workspace.observed().0, "/workspace/v1/budget-status");
        if logout {
            let address = server.local_addr();
            let session = format!("X-EMP-Session: {}", server.session_token());
            let wire = json_request(address.port(), "/api/team/logout", &[&session], b"{}");
            assert_wire(address, &wire, false, 200).await;
            assert_eq!(workspace.observed().0, "/workspace/v1/logout");
        } else {
            change_module(server, "team", "disable", 200).await;
        }
        let state = state.clone();
        tokio::task::spawn_blocking(move || {
            let result = crate::services::native::buffered(
                &state,
                &prepared.route,
                &prepared.config,
                &prepared.body,
                (&Default::default(), &prepared.hooks),
                false,
                (crate::services::native::buffered_deadline(&state), None),
            )
            .unwrap()
            .unwrap();
            assert_eq!(result.status, 200);
            let scope = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:fixture";
            let events = state.backend.usage.ledger.team_events(scope).unwrap();
            assert_eq!(events.len(), 1, "missing Team outbox event for {scope}");
            assert_eq!(events[0].1["share"], NATIVE_USAGE_SHARE);
        })
        .await
        .unwrap();
        assert_eq!(
            upstream.observed().1["authorization"],
            "Bearer native-token"
        );
    });
}

#[test]
fn api2_budget_vps_query_obeys_the_parent_deadline() {
    let (queried, observed_query) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let wait = budget();
    let workspace = OneShotUpstream::serve(1, move |_| {
        let _ = queried.send(());
        let _ = gate.recv_timeout(wait);
    });
    let dir = native_budget_fixture(&workspace, None);
    with_runtime_fixture(dir, async |server, _| {
        let state = server.state.clone();
        crate::modules::legacy_policy(&state).isolate_team_for_test();
        change_module(server, "team", "enable", 200).await;
        let mut check = tokio::task::spawn_blocking(move || {
            let policy = crate::modules::legacy_policy(&state);
            let deadline =
                std::time::Instant::now() + test_timeout(Duration::from_secs(1)).duration();
            let owner = crate::modules::AccessContext::default()
                .with_deadline(Some(deadline))
                .budget_owner(&state);
            policy
                .check_route(
                    &native_fixture_route("http://127.0.0.1:1/v1"),
                    None,
                    true,
                    &owner,
                )
                .expect_err("an exhausted budget query must fail")
                .public_error(&state)
        });
        let response =
            tokio::time::timeout(test_timeout(Duration::from_secs(3)).duration(), &mut check).await;
        release.send(()).unwrap();
        observed_query.recv_timeout(wait).unwrap();
        let response = response
            .expect("budget query exceeded the parent deadline")
            .unwrap();
        assert_eq!(response.status, 504);
        assert_eq!(workspace.observed().0, "/workspace/v1/budget-status");
    });
}

#[test]
fn generation_timeout_restores_admission_until_a_new_drain() {
    use crate::modules::registry::Admission;
    use std::{sync::Arc, time::Instant};
    let admission = Arc::<Admission>::default();
    let old = admission.acquire().unwrap();
    let drain = admission.pause(None);
    assert!(admission.acquire().is_none());
    assert_eq!(drain.wait(Instant::now()), Err("module_busy"));
    drop(drain);
    let resumed = admission.acquire().unwrap();
    drop(old);
    let again = admission.acquire().unwrap();
    let drain = admission.pause(None);
    drop(resumed);
    assert_eq!(drain.wait(Instant::now()), Err("module_busy"));
    drop(again);
    drain.wait(Instant::now()).unwrap();
    drain.finish();
    assert!(admission.acquire().is_none());
}

#[test]
fn api2_stderr_reader_joins_with_an_inherited_writer_still_open() {
    use crate::modules::process::capture_stderr;
    use emp_modules::peer::ProcessDiagnostics;
    use emp_modules::{Module, legacy_v2::host::Worker};
    use std::{
        io::{self, Read},
        net::TcpListener,
        process::Command,
        sync::mpsc,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut holders = Vec::new();
    for generation in 0..3 {
        let (events, received) = mpsc::channel();
        let log = ProcessDiagnostics::new("decision", generation, move |event, fields| {
            events.send((event, fields.clone())).unwrap();
        });
        let binary = std::env::current_exe().unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", r#"
            "$1" --exact tests::module_process_contract::module_fixture --nocapture </dev/null >/dev/null &
            printf '%s\n' '{"module":"decision","version":"1.0.0","module_version":"1.0.0","protocol":1,"host_api":2}'
            read -r request
            printf '%s\n' '{"value":"panel"}'
            read -r request
            printf '%s\n' 'API2 final diagnostic' >&2
        "#, "sh"]).arg(binary)
            .env(super::CHILD_MODE, "stderr-holder")
            .env(super::SIDEBAND, address.to_string());
        let mut worker = Worker::open(
            command,
            Module::Decision,
            Some(log),
            capture_stderr,
            true,
            |_| Ok(None),
        )
        .unwrap();
        let deadline = emp_test_support::Deadline::after(test_timeout(Duration::from_secs(5)));
        let mut socket = None;
        crate::tests::wait_for(&deadline, || match listener.accept() {
            Ok((accepted, _)) => {
                socket = Some(accepted);
                true
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
            Err(error) => panic!("{error}"),
        });
        let mut holder = deadline.io(socket.unwrap());
        let mut ready = [0];
        holder.read_exact(&mut ready).unwrap();
        assert_eq!(ready, [b'h']);
        assert!(worker.retire("protocol_upgrade", true).unwrap().success());
        let records: Vec<_> = received.try_iter().collect();
        assert!(
            records.iter().any(|(event, fields)| {
                *event == "module_stderr_summary" && fields["lines"].as_u64().unwrap() >= 1
            }),
            "stderr reader did not finish while the descendant held the pipe"
        );
        assert!(records.iter().all(|(event, _)| *event != "module_stderr"));
        holders.push(holder);
    }
    for mut holder in holders {
        holder.write_all(b"x").unwrap();
    }
}
