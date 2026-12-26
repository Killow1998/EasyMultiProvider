#![cfg(unix)]

use super::*;
use crate::services::accounts::{
    AccountState, account_allows_refresh, import_emp_login_account_state,
};
use crate::services::quota::{consume_quota_reset_for_account, refresh_account_serialized};
use std::os::unix::fs::PermissionsExt;

struct QuotaFixture {
    server: ServerHandle,
    auth_path: PathBuf,
    engine: TempDir,
    _directory: TempDir,
}

impl QuotaFixture {
    fn start(source: Option<&str>) -> Self {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = credential_root(&directory);
        let config_path = root.join("config.json");
        let auth_path = root.join("state/accounts/demo/auth.json.enc");
        let mut account = json!({"id":"demo","name":"Demo","prefix":"demo","auth_file":auth_path});
        if let Some(source) = source {
            account["credential_source"] = source.into();
        }
        std::fs::write(&config_path, json!({"accounts":[account]}).to_string()).unwrap();
        let engine = tempfile::Builder::new()
            .prefix("emp-other-auth-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        let script = engine.path().join("codex");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, os, pathlib, socket, sys
root = pathlib.Path(__file__).parent
home = pathlib.Path(os.environ['CODEX_HOME'])
mode = (root / 'mode').read_text()
refresh = False
for line in sys.stdin:
    request = json.loads(line)
    method = request.get('method')
    if method == 'initialize':
        result = {}
    elif method == 'account/read':
        refresh = request['params']['refreshToken']
        auth = json.loads((home / 'auth.json').read_text())
        with (root / 'calls').open('a') as log:
            log.write(json.dumps({'auth':auth, 'refresh':refresh}) + '\n')
        if mode == 'native-race' and auth['tokens']['access_token'] == 'native-racing':
            with socket.create_connection(('127.0.0.1', int((root / 'race-port').read_text())), timeout=5) as gate:
                gate.sendall(b'R')
                assert gate.recv(1) == b'W'
            print(json.dumps({'id':request['id'], 'error':{'message':'fixture failed: 401 Unauthorized; content-type=application/json'}}), flush=True)
            continue
        if mode in ('rate-limited', 'network'):
            message = 'fixture failed: 429 Too Many Requests; content-type=application/json' if mode == 'rate-limited' else 'workspace routing discovery timed out'
            print(json.dumps({'id':request['id'], 'error':{'message':message}}), flush=True)
            continue
        if mode == 'routing':
            print(json.dumps({'id':request['id'], 'error':{'message':'workspace routing discovery failed'}}), flush=True)
            continue
        if refresh or mode == 'success':
            auth['tokens']['access_token'] = 'rotated-access'
            auth['tokens']['refresh_token'] = 'rotated-refresh'
            (home / 'auth.json').write_text(json.dumps(auth))
        result = {'account':{'email':'fixture@example.test','planType':'plus'}}
    elif method in ('account/rateLimits/read', 'account/rateLimitResetCredit/consume'):
        if mode == 'expired' or (mode == 'retry' and not refresh):
            print(json.dumps({'id':request['id'], 'error':{'message':'chatgpt authentication required to read rate limits'}}), flush=True)
            continue
        result = {'outcome':'reset'} if method.endswith('/consume') else {'rateLimits':{'primary':{'usedPercent':7}}}
    else:
        continue
    print(json.dumps({'id':request['id'], 'result':result}), flush=True)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(engine.path().join("mode"), "success").unwrap();
        let server = ServerHandle::start_with_config_options(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            0,
            &config_path,
            script.to_str().unwrap(),
            root.join("codex/auth.json"),
        )
        .unwrap();
        server
            .state
            .backend
            .configuration
            .vault
            .write_encrypted_json(
                &auth_path,
                &json!({
                    "auth_mode":"chatgpt", "refresh_token":"top-level-refresh",
                    "tokens":{"access_token":"original-access","refresh_token":"original-refresh","account_id":"fixture"},
                    "last_refresh":"2020-01-01T00:00:00Z"
                }),
            )
            .unwrap();
        Self {
            server,
            auth_path,
            engine,
            _directory: directory,
        }
    }

    fn mode(&self, mode: &str) {
        std::fs::write(self.engine.path().join("mode"), mode).unwrap();
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(self.engine.path().join("calls"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn reset(&self) -> Result<String, emp_codex::quota::QuotaError> {
        consume_quota_reset_for_account(
            &self.server.state,
            "demo",
            "12345678-1234-4123-8123-123456789abc",
            None,
        )
    }

    fn account(&self) -> Value {
        self.server.state.backend.configuration.snapshot().unwrap()["accounts"][0].clone()
    }
}

#[test]
fn pending_account_edit_keeps_refreshed_quota_and_rejects_a_competing_edit() {
    let fixture = QuotaFixture::start(None);
    let server = &fixture.server;
    let cookie = session_header(server);
    let mut draft =
        super::catalog_api_contract::parsed_body(&request(server, "/api/config", &[&cookie]));
    draft["draft_changes"] = json!({"accounts":{"demo":"edit"}});
    let save = |body: &Value| {
        post(
            server,
            "/api/config",
            &serde_json::to_vec(body).unwrap(),
            &[&cookie],
        )
    };
    let refreshed = refresh_account_serialized(&server.state, "demo").unwrap();
    assert_ne!(refreshed["quota"], draft["accounts"][0]["quota"]);
    draft["accounts"][0]["name"] = json!("Renamed");
    let saved = save(&draft);
    assert!(saved.starts_with("HTTP/1.1 200"), "{saved}");
    assert_eq!(fixture.account()["quota"], refreshed["quota"]);
    assert_eq!(fixture.account()["credential_status"], "valid");
    draft["accounts"][0]["name"] = json!("Stale");
    assert!(save(&draft).starts_with("HTTP/1.1 409"));
    assert_eq!(fixture.account()["name"], "Renamed");
    fixture.server.shutdown().unwrap();
}

/// Fails if a shared quota read/reset exposes a refresh credential or saves a helper mutation.
#[test]
fn shared_quota_reads_and_resets_use_snapshots_without_persisting() {
    for (source, team_shared) in [
        (None, false),
        (Some("auth_json"), false),
        (Some("future-source"), false),
        (Some("emp_login"), true),
    ] {
        let fixture = QuotaFixture::start(source);
        if team_shared {
            fixture
                .server
                .state
                .backend
                .configuration
                .test_config()
                .lock()
                .unwrap()["accounts"][0]["workspace_shared"] = true.into();
        }
        let original = std::fs::read(&fixture.auth_path).unwrap();
        let failing_path = fixture.auth_path.to_str().unwrap().to_owned();
        AccountState::test_fail_rotation_saves_to(&failing_path, true);
        let read = refresh_account_serialized(&fixture.server.state, "demo");
        let reset = fixture.reset();
        AccountState::test_fail_rotation_saves_to(&failing_path, false);
        assert!(read.is_ok(), "{read:?}");
        assert_eq!(reset.unwrap(), "reset");
        assert_eq!(fixture.account()["credential_status"], "valid");
        let calls = fixture.calls();
        assert_eq!(calls.len(), 2);
        for call in calls {
            assert_eq!(call["refresh"], false);
            assert_eq!(call["auth"]["auth_mode"], "chatgptAuthTokens");
            assert_eq!(call["auth"]["tokens"]["refresh_token"], "");
            assert!(call["auth"].get("refresh_token").is_none());
            assert_eq!(call["auth"]["tokens"]["access_token"], "original-access");
        }
        assert_eq!(std::fs::read(&fixture.auth_path).unwrap(), original);
        assert!(
            fixture
                .server
                .state
                .backend
                .accounts
                .test_pending_rotations_empty()
        );
        fixture.server.shutdown().unwrap();
    }
}

/// Fails if expired shared credentials trigger a refresh retry or remain marked usable.
#[test]
fn shared_quota_auth_failures_invalidate_without_retrying() {
    let fixture = QuotaFixture::start(None);
    let original = std::fs::read(&fixture.auth_path).unwrap();
    fixture.mode("expired");
    let error = refresh_account_serialized(&fixture.server.state, "demo").unwrap_err();
    assert_eq!(error.code(), "quota_auth_required");
    assert_eq!(fixture.account()["credential_status"], "invalid");
    fixture
        .server
        .state
        .backend
        .configuration
        .test_config()
        .lock()
        .unwrap()["accounts"][0]["credential_status"] = "valid".into();
    assert_eq!(fixture.reset().unwrap_err().code(), "quota_auth_required");
    assert_eq!(fixture.account()["credential_status"], "invalid");
    fixture.mode("routing");
    let error = refresh_account_serialized(&fixture.server.state, "demo").unwrap_err();
    assert!(error.should_retry_imported_refresh());
    let calls = fixture.calls();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|call| call["refresh"] == false));
    assert_eq!(std::fs::read(&fixture.auth_path).unwrap(), original);
    fixture.server.shutdown().unwrap();
}

#[test]
fn cancelled_quota_retry_does_not_read_credentials_again() {
    let fixture = QuotaFixture::start(Some("emp_login"));
    fixture.mode("routing");
    let state = &fixture.server.state;
    let cancelled = crate::services::accounts::quota_refresh_cancellation(state, "demo").unwrap();
    let auth_path = fixture.auth_path.clone();
    *state.lifecycle.test_hooks.quota_retry.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(auth_path, b"unreadable credentials").unwrap();
        cancelled.store(true, std::sync::atomic::Ordering::Release);
    }));
    let error = refresh_account_serialized(state, "demo").unwrap_err();
    assert_eq!(error.code(), "quota_cancelled", "{error}");
    assert_eq!(fixture.calls().len(), 1);
    fixture.server.shutdown().unwrap();
}

/// Fails if EMP-owned credentials lose the explicit refresh retry or durable rotation save.
#[test]
fn emp_login_retries_quota_reads_and_resets_and_saves_rotation() {
    for reset in [false, true] {
        let fixture = QuotaFixture::start(Some("emp_login"));
        fixture.mode("retry");
        if reset {
            assert_eq!(fixture.reset().unwrap(), "reset");
        } else {
            refresh_account_serialized(&fixture.server.state, "demo").unwrap();
        }
        let calls = fixture.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["refresh"], false);
        assert_eq!(calls[1]["refresh"], true);
        assert_eq!(
            calls[0]["auth"]["tokens"]["refresh_token"],
            "original-refresh"
        );
        let saved = fixture
            .server
            .state
            .backend
            .configuration
            .vault
            .read_encrypted_json(&fixture.auth_path)
            .unwrap();
        assert_eq!(saved["tokens"]["refresh_token"], "rotated-refresh");
        assert_eq!(fixture.account()["credential_source"], "emp_login");
        fixture.server.shutdown().unwrap();
    }
}

/// Fails if auth.json import can claim or retain EMP ownership, or login cannot restore it.
#[test]
fn credential_reimports_follow_the_current_source() {
    let fixture = QuotaFixture::start(None);
    assert!(!account_allows_refresh(&fixture.server.state, "demo"));
    let body = json!({"id":"demo","name":"Demo","prefix":"demo","credential_source":"emp_login",
        "auth_json":{"tokens":{"access_token":"replacement","account_id":"fixture"}}});
    let cookie = session_header(&fixture.server);
    let import = || {
        let response = post(
            &fixture.server,
            "/api/accounts/import",
            body.to_string().as_bytes(),
            &[&cookie],
        );
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(fixture.account().get("credential_source").is_none());
        assert!(!account_allows_refresh(&fixture.server.state, "demo"));
    };
    import();
    import_emp_login_account_state(&fixture.server.state, &body).unwrap();
    assert_eq!(fixture.account()["credential_source"], "emp_login");
    assert!(account_allows_refresh(&fixture.server.state, "demo"));
    import();
    import_emp_login_account_state(&fixture.server.state, &body).unwrap();
    assert!(account_allows_refresh(&fixture.server.state, "demo"));
    fixture.server.shutdown().unwrap();
}

#[test]
fn quota_sampler_pauses_expired_credentials_but_can_be_retried() {
    let fixture = QuotaFixture::start(None);
    let state = &fixture.server.state;
    let native_path = &state.backend.codex.auth_path;
    std::fs::create_dir_all(native_path.parent().unwrap()).unwrap();
    let native_auth =
        |token| json!({"tokens":{"access_token":token,"account_id":"native-fixture"}});
    std::fs::write(native_path, native_auth("native-original").to_string()).unwrap();
    let sample = |sampled, failed, calls| {
        assert_eq!(
            sample_quotas_once(state),
            QuotaSampleCounts { sampled, failed }
        );
        assert_eq!(fixture.calls().len(), calls);
    };

    fixture.mode("expired");
    sample(0, 2, 2);
    sample(0, 0, 2);
    let session = session_header(&fixture.server);
    fixture.mode("success");
    let manual = post(
        &fixture.server,
        "/api/accounts/demo/quota",
        b"{}",
        &[&session],
    );
    assert!(manual.starts_with("HTTP/1.1 200"), "{manual}");
    sample(1, 0, 4);

    std::fs::write(native_path, native_auth("native-replaced").to_string()).unwrap();
    fixture.mode("network");
    sample(0, 2, 6);
    fixture.mode("rate-limited");
    sample(0, 2, 8);
    fixture.mode("success");
    sample(2, 0, 10);

    fixture.mode("expired");
    sample(0, 2, 12);
    sample(0, 0, 12);
    let original = state
        .backend
        .configuration
        .vault
        .read_encrypted_json(&fixture.auth_path)
        .unwrap();
    let same_credential = json!({"id":"demo","name":"Demo","prefix":"demo","auth_json":original});
    let imported = post(
        &fixture.server,
        "/api/accounts/import",
        same_credential.to_string().as_bytes(),
        &[&session],
    );
    assert!(imported.starts_with("HTTP/1.1 200"), "{imported}");
    fixture.mode("success");
    sample(1, 0, 13);
    assert_eq!(fixture.account()["credential_status"], "valid");

    fixture.mode("native-race");
    std::fs::write(native_path, native_auth("native-racing").to_string()).unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::fs::write(
        fixture.engine.path().join("race-port"),
        listener.local_addr().unwrap().port().to_string(),
    )
    .unwrap();
    let worker = Observation::spawn({
        let state = std::sync::Arc::clone(state);
        move |probe| {
            probe.observe(|_| sample_quotas_once(&state));
        }
    });
    let deadline = Deadline::after(test_timeout(Duration::from_secs(10)));
    let in_flight = worker.begin(deadline, "prior native credential returns 401");
    let connection = accept_before(&listener, &deadline);
    let mut connection = deadline.io(&connection);
    let mut ready = [0];
    connection.read_exact(&mut ready).unwrap();
    assert_eq!(&ready, b"R");
    std::fs::write(native_path, native_auth("native-after-race").to_string()).unwrap();
    connection.write_all(b"W").unwrap();
    assert_eq!(
        in_flight.wait().unwrap(),
        QuotaSampleCounts {
            sampled: 1,
            failed: 1
        }
    );
    sample(2, 0, 17);
    fixture.server.shutdown().unwrap();

    let rotating = QuotaFixture::start(Some("emp_login"));
    rotating.mode("expired");
    assert_eq!(sample_quotas_once(&rotating.server.state).failed, 1);
    assert_eq!(rotating.calls().len(), 2);
    assert_eq!(
        rotating
            .server
            .state
            .backend
            .configuration
            .vault
            .read_encrypted_json(&rotating.auth_path)
            .unwrap()["tokens"]["access_token"],
        "rotated-access"
    );
    assert_eq!(
        sample_quotas_once(&rotating.server.state),
        QuotaSampleCounts::default()
    );
    assert_eq!(rotating.calls().len(), 2);
    rotating.server.shutdown().unwrap();
}
