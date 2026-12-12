use super::{account_writes::normalize_body, *};
use emp_codex::configuration::local_auth;
use emp_test_support::{Deadline, test_timeout};
use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tokio::io::AsyncReadExt;

const NATIVE: [&str; 3] = [
    "/api/native/login/start",
    "/api/native/login/status",
    "/api/native/login/cancel",
];
const ACCOUNTS: [&str; 3] = [
    "/api/accounts/login/start",
    "/api/accounts/login/status",
    "/api/accounts/login/cancel",
];
const USE_API_KEY: &str = "/api/native/login/use-api-key";
const USE_ACCOUNT: &str = "/api/native/login/use-account";
const USE_LOCAL_KEY: &str = "/api/native/login/use-local-key";
const BODY_LIMIT: &str = "Content-Length: 5242881";

#[test]
fn session_exchange_uses_admission_time_while_blocking_worker_is_queued() {
    let fixture = Fixture::new();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let server = ServerHandle::bind(LOOPBACK, fixture.router(), admission())
                .await
                .unwrap();
            let state = &fixture.server.state;
            let url = state.reopen_url().unwrap();
            let header = format!(
                "X-EMP-Bootstrap: {}",
                url.split_once("?bootstrap=").unwrap().1
            );
            let (admitted, ready) = tokio::sync::oneshot::channel();
            let (release, unlocked) = tokio::sync::oneshot::channel();
            let gated = state.clone();
            let hold_worker = tokio::task::spawn_blocking(move || {
                crate::tests::wait_for(
                    &Deadline::after(test_timeout(Duration::from_secs(5))),
                    || gated.lifecycle.updates().active_for_test() == 1,
                );
                admitted.send(()).unwrap();
                unlocked.blocking_recv().unwrap();
            });
            let mut client = TcpStream::connect(server.local_addr()).await.unwrap();
            let wire = request(state.port, "POST", SESSION_PATH, &[&header], b"");
            client.write_all(&wire).await.unwrap();
            ready.await.unwrap();

            let expired_at = system_now();
            state
                .reopen_bootstrap
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .expires_at = expired_at;
            release.send(()).unwrap();
            hold_worker.await.unwrap();
            let mut reply = Vec::new();
            timeout(
                test_timeout(Duration::from_secs(5)).duration(),
                client.read_to_end(&mut reply),
            )
            .await
            .unwrap()
            .unwrap();
            assert_status(&reply, 200);
            let token = json_body(&reply)["session"].as_str().unwrap().to_owned();
            assert_eq!(fixture.server.session_token(), token);
            server.shutdown().await.unwrap();
        });
    fixture.server.shutdown().unwrap();
}

#[test]
fn session_exchange_rotates_once_and_invalidates_old_token() {
    {
        Fixture::new().run_wire(async |fixture, address| {
            let port = address.port();
            for headers in [
                vec![],
                vec!["X-EMP-Bootstrap: wrong"],
                vec!["X-EMP-Bootstrap: wrong", "X-EMP-Bootstrap: wrong"],
            ] {
                let wire = request(port, "POST", SESSION_PATH, &headers, b"");
                let reply = assert_wire(address, &wire, false, 401).await;
                assert_eq!(
                    json_body(&reply)["error"]["message"],
                    "management session is required"
                );
            }

            let previous_session = fixture.session();
            let header = format!("X-EMP-Bootstrap: {}", fixture.server.state.bootstrap.token);
            let bootstrap = request(
                port,
                "POST",
                "/api/session?unused=1",
                &[&header, BODY_LIMIT],
                b"{",
            );
            assert_wire_with(address, &bootstrap, false, 200, |reply| {
                assert_rotated_session(fixture, reply)
            })
            .await;
            let stale = request(port, "GET", "/api/accounts", &[&previous_session], b"");
            for wire in [&bootstrap, &stale] {
                let reply = assert_wire(address, wire, false, 401).await;
                assert_eq!(
                    json_body(&reply)["error"]["message"],
                    "management session is required"
                );
            }
            let accounts = request(port, "GET", "/api/accounts", &[&fixture.session()], b"");
            let reply = assert_wire(address, &accounts, false, 200).await;
            assert_eq!(json_body(&reply)["accounts"], json!([]));

            let url = fixture.server.state.reopen_url().unwrap();
            let header = format!(
                "X-EMP-Bootstrap: {}",
                url.split_once("?bootstrap=").unwrap().1
            );
            drain_updates(fixture).await;
            let wire = request(port, "POST", SESSION_PATH, &[&header], b"");
            let reply = assert_wire(address, &wire, false, 503).await;
            assert_eq!(json_body(&reply)["error"]["code"], "updating");

            assert!(
                !fixture
                    .server
                    .state
                    .reopen_bootstrap
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .used
                    .load(Ordering::Acquire)
            );
            let reply = assert_wire(address, &accounts, false, 200).await;
            assert_eq!(json_body(&reply)["accounts"], json!([]));
        });
    }
}

fn assert_rotated_session(fixture: &Fixture, reply: Vec<u8>) -> Vec<u8> {
    let body = json_body(&reply);
    let token = body["session"].as_str().unwrap();
    assert_eq!(token.len(), emp_state::WEB_SESSION_TOKEN_LENGTH);
    assert!(body["expires_in"].as_u64().unwrap() > 0);
    let wire = String::from_utf8_lossy(&reply);
    assert!(wire.contains(crate::http::auth::CLEAR_LEGACY_SESSION_COOKIE));
    assert_eq!(fixture.server.session_token(), token);
    assert_eq!(
        read_json(&fixture.server.state.sessions.path)["token"],
        token
    );
    normalize_body(reply, |body| body.replace(token, "fixture-session"))
}

async fn drain_updates(fixture: &Fixture) {
    assert!(
        fixture
            .server
            .state
            .lifecycle
            .updates()
            .drain_for_test(wire_timeout())
            .await
    );
}

fn login_fixture() -> Fixture {
    let directory = emp_test_support::fixture_dir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let config = root.join("config.json");
    let catalog = root.join("native.json");
    std::fs::write(
        &catalog,
        br#"{"models":[{"slug":"fixture-native","visibility":"list","supported_in_api":true}]}"#,
    )
    .unwrap();
    std::fs::write(
        &config,
        json!({
            "auto_enable_on_start": false,
            "codex_base_url": "http://127.0.0.1:1/v1",
            "native_catalog_path": catalog,
            "account_store_path": root.join("accounts")
        })
        .to_string(),
    )
    .unwrap();
    let helper = root.join("codex-fixture");
    std::fs::write(
        &helper,
        include_bytes!("../../../../../../scripts/shadow_frontend/fixtures/device-codex.py"),
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let server = RunningServer::start_with_test_options(
        LOOPBACK.ip(),
        &config,
        root.join("codex/auth.json"),
        helper.to_str().unwrap(),
        None,
    )
    .unwrap();
    Fixture {
        directory,
        server,
        upstream: Arc::default(),
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn accounts(fixture: &Fixture) -> Vec<Value> {
    let config = read_json(&fixture.directory.path().join("config.json"));
    config["accounts"].as_array().cloned().unwrap_or_default()
}

fn assert_one_saved_account(fixture: &Fixture, name: &str, source: Value, token: &str) -> String {
    let [account]: [Value; 1] = accounts(fixture).try_into().unwrap();
    assert_eq!(account["name"], name);
    assert_eq!(account["credential_source"], source);
    let id = account["id"].as_str().unwrap().to_owned();
    let dir = fixture
        .directory
        .path()
        .canonicalize()
        .unwrap()
        .join("accounts")
        .join(&id);
    let auth_path = PathBuf::from(account["auth_file"].as_str().unwrap());
    assert_eq!(auth_path, dir.join("auth.json.enc"));
    let auth = fixture
        .server
        .state
        .backend
        .configuration
        .vault
        .read_encrypted_json(&auth_path)
        .unwrap();
    assert_eq!(auth["tokens"]["access_token"], token);
    assert_eq!(
        std::fs::read(dir.join("config.toml")).unwrap(),
        b"cli_auth_credentials_store = \"file\"\n"
    );
    assert_eq!(account["prefix"], id);
    id
}

fn native_auth(fixture: &Fixture) -> &Path {
    &fixture.server.state.backend.codex.auth_path
}

async fn conflict(fixture: &Fixture, path: &str, body: &[u8], code: &str) {
    let reply = fixture
        .request_checked(
            |port, session| json_request(port, path, &[session], body),
            409,
            |reply| {
                assert!(reply.starts_with(b"HTTP/1.1 409 Conflict\r\n"));
                reply
            },
        )
        .await;
    assert_eq!(reply["error"]["code"], code);
    assert_eq!(reply["error"]["message"], code);
}

#[test]
fn login_writes_switch_native_credentials() {
    login_fixture().run_wire(async |fixture, _| {
        let routes =
            NATIVE
                .into_iter()
                .chain(ACCOUNTS)
                .chain([USE_API_KEY, USE_ACCOUNT, USE_LOCAL_KEY]);
        for path in routes.clone() {
            fixture
                .request_json(|port, _| json_request(port, path, &[], b"{"), 401)
                .await;
            fixture
                .request_json(
                    |port, session| {
                        json_request(
                            port,
                            path,
                            &[session, "Origin: https://example.invalid"],
                            b"{",
                        )
                    },
                    403,
                )
                .await;
            assert!(
                fixture.post(path, b"{", 400).await["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("valid JSON")
            );
            assert_eq!(
                fixture.post(path, b"[]", 400).await["error"]["message"],
                "request body must be a JSON object"
            );
            let denied = fixture
                .request_json(
                    |port, session| {
                        request(
                            port,
                            "POST",
                            path,
                            &[session, "Content-Type: application/json", BODY_LIMIT],
                            b"",
                        )
                    },
                    413,
                )
                .await;
            assert_eq!(denied["error"]["limit_bytes"], 5242880);
        }
        let oversized = gzip(&vec![b' '; 5 * 1024 * 1024 + 1], Vec::new());
        fixture
            .request_json(
                |port, session| {
                    json_request(
                        port,
                        NATIVE[0],
                        &[session, "Content-Encoding: gzip"],
                        &oversized,
                    )
                },
                413,
            )
            .await;

        for [start, status, cancel] in [NATIVE, ACCOUNTS] {
            conflict(
                fixture,
                start,
                br#"{"method":"unknown"}"#,
                "login_invalid_method",
            )
            .await;
            assert_eq!(
                fixture.post(status, br#"{"ignored":null}"#, 200).await,
                json!({"status":"idle"})
            );
            assert_eq!(
                fixture.post(cancel, br#"{"ignored":null}"#, 200).await,
                json!({"status":"cancelled"})
            );
        }
        for body in [b"{}".as_slice(), br#"{"name":7}"#] {
            conflict(fixture, ACCOUNTS[0], body, "login_name_required").await;
        }
        conflict(
            fixture,
            ACCOUNTS[0],
            br#"{"name":"a/b"}"#,
            "login_name_contains_slash",
        )
        .await;
        for path in [
            "/api/accounts/login/use-api-key",
            "/api/accounts/login/use-account",
            "/api/accounts/login/use-local-key",
            "/api/native/login/",
            "/api/native/login/%73tatus",
        ] {
            conflict(fixture, path, b"{}", "login_unknown_operation").await;
        }
        assert_eq!(
            fixture
                .post("/api/accounts/login/legacy/status?unused=1", b"{}", 200)
                .await["status"],
            "cancelled"
        );

        for (path, wrong_type, code) in [
            (
                USE_API_KEY,
                br#"{"api_key":3}"#.as_slice(),
                "login_invalid_api_key",
            ),
            (
                USE_ACCOUNT,
                br#"{"account_id":3}"#,
                "login_account_required",
            ),
            (
                USE_LOCAL_KEY,
                br#"{"account_action":3}"#,
                "login_invalid_action",
            ),
        ] {
            conflict(fixture, path, b"{}", code).await;
            conflict(fixture, path, wrong_type, code).await;
        }
        conflict(
            fixture,
            USE_ACCOUNT,
            br#"{"account_id":"absent"}"#,
            "login_account_required",
        )
        .await;
        conflict(
            fixture,
            USE_LOCAL_KEY,
            br#"{"account_action":"keep"}"#,
            "login_auth_unreadable",
        )
        .await;

        let original =
            json!({"tokens":{"account_id":"original","access_token":"fixture-original"}});
        {
            emp_state::atomic_write_private_state(
                native_auth(fixture),
                &serde_json::to_vec(&original).unwrap(),
            )
            .unwrap();
        }
        let models = fixture.read("/v1/models").await;
        assert!(
            models["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["id"] == "fixture-native")
        );

        assert_eq!(
            fixture
                .post(
                    USE_LOCAL_KEY,
                    br#"{"account_action":"keep","ignored":true}"#,
                    200
                )
                .await["integration_updated"],
            true
        );
        let id = assert_one_saved_account(fixture, "Native", Value::Null, "fixture-original");
        {
            assert_eq!(local_auth::mode(native_auth(fixture)), "local_key");
            assert_eq!(
                read_json(native_auth(fixture))["OPENAI_API_KEY"],
                fixture.server.state.backend.gateway_key
            );
            let retained = read_json(
                &fixture
                    .directory
                    .path()
                    .join("state/local-key-subscription.json"),
            );
            assert_eq!(retained["status"], "kept");
            assert_eq!(retained["account_id"], id);
        }
        let local_models = fixture.read("/v1/models").await;
        assert!(
            !local_models["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["id"] == "fixture-native")
        );

        let restored = fixture
            .request_json(
                |port, session| {
                    let body = json!({"account_id":id,"ignored":true}).to_string();
                    json_request(port, USE_ACCOUNT, &[session], body.as_bytes())
                },
                200,
            )
            .await;
        assert_eq!(restored["status"], "completed");
        assert_eq!(fixture.read("/v1/models").await, models);
        {
            assert_eq!(
                read_json(native_auth(fixture))["tokens"],
                original["tokens"]
            );
            emp_state::atomic_write_private_state(
                native_auth(fixture),
                br#"{"tokens":{"account_id":"discarded","access_token":"fixture-discarded"}}"#,
            )
            .unwrap();
        }

        assert_eq!(
            fixture
                .post(USE_LOCAL_KEY, br#"{"account_action":"remove"}"#, 200)
                .await["status"],
            "completed"
        );
        assert_eq!(
            assert_one_saved_account(fixture, "Native", Value::Null, "fixture-original"),
            id
        );
        {
            assert_eq!(local_auth::mode(native_auth(fixture)), "local_key");
            assert_eq!(
                read_json(
                    &fixture
                        .directory
                        .path()
                        .join("state/local-key-subscription.json")
                ),
                json!({"status":"removed"})
            );
        }
        assert_eq!(fixture.read("/v1/models").await, local_models);

        assert_eq!(
            fixture
                .post(
                    USE_API_KEY,
                    br#"{"api_key":" fixture-api-key ","ignored":1}"#,
                    200
                )
                .await["restart_required"],
            true
        );
        {
            assert_eq!(
                read_json(native_auth(fixture)),
                json!({"auth_mode":"apikey","OPENAI_API_KEY":"fixture-api-key"})
            );
            drain_updates(fixture).await;
        }
        for path in routes {
            let denied = fixture
                .request_json(|port, _| json_request(port, path, &[], b"{"), 503)
                .await;
            assert_eq!(denied["error"]["code"], "updating");
        }
        assert_eq!(
            assert_one_saved_account(fixture, "Native", Value::Null, "fixture-original"),
            id
        );
        assert_eq!(fixture.read("/v1/models").await, models);
    });
}

async fn wait_for_login(address: SocketAddr, wire: Vec<u8>, expected: &'static str) {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let deadline = Deadline::after(test_timeout(Duration::from_secs(10)));
        crate::tests::wait_for(&deadline, || {
            let reply = runtime.block_on(exchange_before(address, &wire, false, &deadline));
            assert_status(&reply, 200);
            let status = json_body(&reply);
            assert_ne!(status["status"], "failed", "{status}");
            status["status"] == expected
        });
    })
    .await
    .unwrap();
}

fn pending_wire(reply: Vec<u8>) -> Vec<u8> {
    assert_eq!(
        String::from_utf8_lossy(&reply)
            .matches("Cache-Control: no-store\r\n")
            .count(),
        2
    );
    let expiration = json_body(&reply)["expires_at"].as_u64().unwrap();
    assert!(expiration > system_now() as u64);
    normalize_body(reply, |body| {
        body.replace(&format!("\"expires_at\":{expiration}"), "\"expires_at\":0")
    })
}

#[test]
fn submitted_login_survives_disconnect_and_completion_is_applied_once() {
    login_fixture().run_wire(async |fixture, endpoint| {
        let (fixture, address) = (fixture, endpoint);
        for [start, status, cancel] in [NATIVE, ACCOUNTS] {
            let original_auth = local_auth::read(native_auth(fixture)).unwrap();
            {
                let body = br#"{"method":"browser","name":"Cancelled fixture"}"#;
                let reply = exchange_wire(
                    address,
                    &json_request(fixture.port(), start, &[&fixture.session()], body),
                    false,
                )
                .await;
                assert_status(&reply, 200);
                wait_for_login(
                    address,
                    json_request(fixture.port(), status, &[&fixture.session()], b"{}"),
                    "pending",
                )
                .await;
            }
            let replay = fixture
                .request_checked(
                    |port, session| {
                        json_request(
                            port,
                            start,
                            &[session],
                            br#"{"method":"ignored while pending"}"#,
                        )
                    },
                    200,
                    pending_wire,
                )
                .await;
            assert_eq!(replay["method"], "browser");
            assert_eq!(
                fixture.post(cancel, b"{}", 200).await["status"],
                "cancelled"
            );
            {
                std::fs::write(fixture.directory.path().join("login-control"), "complete").unwrap();
            }
            assert_eq!(
                fixture.post(status, b"{}", 200).await["status"],
                "cancelled"
            );
            assert_eq!(
                local_auth::read(native_auth(fixture)).unwrap(),
                original_auth
            );
            {
                assert!(accounts(fixture).is_empty());
                std::fs::remove_file(fixture.directory.path().join("login-control")).unwrap();
            }

            let importing = start == ACCOUNTS[0];
            let mut clients = Vec::new();
            {
                let mut client = TcpStream::connect(address).await.unwrap();
                let body = br#"{"method":false,"name":" Fixture login ","ignored":42}"#;
                client
                    .write_all(&json_request(
                        fixture.port(),
                        start,
                        &[&fixture.session()],
                        body,
                    ))
                    .await
                    .unwrap();
                wait_for_login(
                    address,
                    json_request(fixture.port(), status, &[&fixture.session()], b"{}"),
                    "pending",
                )
                .await;
                clients.push(client);
            }
            let pending = fixture
                .request_checked(
                    |port, session| json_request(port, status, &[session], b"{}"),
                    200,
                    pending_wire,
                )
                .await;
            assert_eq!(pending["method"], "device");
            assert_eq!(pending["user_code"], "ABCD-EFGH");
            if !importing {
                for path in [USE_API_KEY, USE_ACCOUNT, USE_LOCAL_KEY] {
                    conflict(fixture, path, b"{}", "login_busy").await;
                }
            }
            for client in clients {
                client.set_zero_linger().unwrap();
            }
            {
                std::fs::write(fixture.directory.path().join("login-control"), "complete").unwrap();
                wait_for_login(
                    address,
                    json_request(fixture.port(), status, &[&fixture.session()], b"{}"),
                    "completed",
                )
                .await;
            }

            let id = importing.then(|| {
                assert_one_saved_account(
                    fixture,
                    "Fixture login",
                    json!("emp_login"),
                    "fixture-access",
                )
            });
            let written = || {
                let auth = native_auth(fixture).to_path_buf();
                let mut paths = vec![auth];
                if let Some(id) = &id {
                    paths.push(fixture.directory.path().join("config.json"));
                    paths.push(
                        fixture
                            .directory
                            .path()
                            .join("accounts")
                            .join(id)
                            .join("auth.json.enc"),
                    );
                }
                paths
                    .into_iter()
                    .map(|path| {
                        (
                            std::fs::metadata(&path).unwrap().ino(),
                            std::fs::read(path).unwrap(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let before = written();
            let native = read_json(native_auth(fixture));
            assert_eq!(native["tokens"]["access_token"], "fixture-access");
            assert_eq!(native["tokens"]["account_id"], "fixture-login");
            let progress = fixture.post(status, b"{}", 200).await;
            assert!(progress.get("account_id").is_none());
            let claim = json!({"attempt_id":pending["attempt_id"]}).to_string();
            let mut interrupted = TcpStream::connect(address).await.unwrap();
            interrupted
                .write_all(&json_request(
                    fixture.port(),
                    status,
                    &[&fixture.session()],
                    claim.as_bytes(),
                ))
                .await
                .unwrap();
            assert_eq!(interrupted.read_u8().await.unwrap(), b'H');
            interrupted.set_zero_linger().unwrap();
            drop(interrupted);
            let done = fixture.post(status, claim.as_bytes(), 200).await;
            assert_eq!(done["status"], "completed");
            assert_eq!(done["restart_required"], !importing);
            if let Some(id) = &id {
                assert_eq!(done["account_id"], id.as_str());
            }
            assert_eq!(fixture.post(status, b"{}", 200).await, progress);
            assert_eq!(fixture.post(status, claim.as_bytes(), 200).await, done);
            let confirm = json!({"attempt_id":pending["attempt_id"],"confirm":true}).to_string();
            assert_eq!(
                fixture.post(status, confirm.as_bytes(), 200).await,
                progress
            );
            assert_eq!(fixture.post(status, claim.as_bytes(), 200).await, progress);
            assert_eq!(written(), before);
            {
                std::fs::remove_file(fixture.directory.path().join("login-control")).unwrap();
            }
        }
    });
}
