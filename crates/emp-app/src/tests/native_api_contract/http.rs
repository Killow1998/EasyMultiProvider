use super::support::*;
use super::*;

#[test]
fn old_cli_app_and_editor_engines_reach_normal_route_validation() {
    let (_directory, server) = test_server();
    for originator in ["codex_cli_rs", "Codex Desktop", "codex_vscode"] {
        let response = request(
            &server,
            "/v1/version-gate-probe",
            &[&format!(
                "User-Agent: {originator}/0.155.0-alpha.9.2 (test host)"
            )],
        );
        assert!(
            response.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{response}"
        );
    }
    server.shutdown().expect("shutdown");
}

#[cfg_attr(
    windows,
    allow(
        dead_code,
        reason = "The credential refresh fixture is shared with tests gated to Unix"
    )
)]
struct RefreshUpstream {
    address: SocketAddr,
    observed: mpsc::Receiver<ObservedNativeRequest>,
    worker: Option<JoinHandle<()>>,
}

#[cfg_attr(
    windows,
    allow(
        dead_code,
        reason = "The credential refresh fixture is shared with tests gated to Unix"
    )
)]
impl RefreshUpstream {
    fn start(expected_requests: usize) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind refresh upstream");
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().expect("refresh upstream address");
        let (sender, observed) = mpsc::sync_channel(expected_requests);
        let worker = thread::spawn(move || {
            for attempt in 0..expected_requests {
                let Some(mut stream) = super::oversized::accept_fixture_connection(&listener)
                else {
                    return;
                };
                let raw = read_request_head(&mut stream).expect("refresh request head");
                let request = parse_request(&raw.head).expect("refresh HTTP request");
                let headers = request
                    .headers
                    .lines()
                    .skip(1)
                    .filter_map(|line| line.split_once(':'))
                    .map(|(name, value)| {
                        (name.trim().to_ascii_lowercase(), value.trim().to_owned())
                    })
                    .collect::<BTreeMap<_, _>>();
                let length = headers["content-length"]
                    .parse::<usize>()
                    .expect("Content-Length");
                let mut encoded = raw.body_prefix;
                while encoded.len() < length {
                    let mut chunk = [0u8; 4096];
                    let count = stream.read(&mut chunk).expect("refresh body");
                    assert!(count > 0);
                    encoded.extend_from_slice(&chunk[..count]);
                }
                encoded.truncate(length);
                let decoded =
                    decode_content(encoded, &headers["content-encoding"], 4 * 1024 * 1024, None)
                        .expect("refresh zstd");
                sender
                    .send(ObservedNativeRequest {
                        path: request.target.to_owned(),
                        headers,
                        body: serde_json::from_slice(&decoded).unwrap(),
                    })
                    .unwrap();
                let (status, body) = if attempt == 0 {
                    (401, br#"{"error":{"message":"expired"}}"#.as_slice())
                } else {
                    (200,br#"{"id":"resp_rotated","object":"response","status":"completed","model":"upstream","output":[]}"#.as_slice())
                };
                write!(stream,"HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",status_text(status),body.len()).unwrap();
                stream.write_all(body).unwrap();
            }
        });
        Self {
            address,
            observed,
            worker: Some(worker),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }
    fn next(&self) -> ObservedNativeRequest {
        self.observed
            .recv_timeout(Duration::from_secs(5))
            .expect("refresh request")
    }
}

impl Drop for RefreshUpstream {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            emp_test_support::join_check(worker, "join refresh upstream");
        }
    }
}

pub(super) fn account_server(
    base_url: &str,
    codex_binary: &str,
) -> (TempDir, ServerHandle, PathBuf) {
    let directory = emp_test_support::fixture_dir().expect("account temp dir");
    let root = crate::tests::credential_root(&directory);
    let config_path = root.join("config.json");
    let native_auth_path = root.join("codex/auth.json");
    std::fs::create_dir_all(native_auth_path.parent().unwrap()).unwrap();
    let mut config = json!({"codex_base_url":base_url,"providers":[],"models":[],
        "accounts":[{"id":"demo","name":"Demo","prefix":"demo","enabled":true,"hidden_models":[],"credential_source":"emp_login"}]});
    let auth_path = emp_state::account_auth_path(&config, "demo", &config_path).unwrap();
    config["accounts"][0]["auth_file"] = Value::String(auth_path.to_string_lossy().into_owned());
    std::fs::create_dir_all(auth_path.parent().unwrap()).unwrap();
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let server = ServerHandle::start_with_config_options(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        0,
        &config_path,
        codex_binary,
        native_auth_path,
    )
    .expect("start account EMP");
    server
        .state
        .backend
        .configuration
        .vault
        .write_encrypted_json(
            &auth_path,
            &json!({"tokens":{"access_token":"original-secret","account_id":"selected-owner"}}),
        )
        .unwrap();
    (directory, server, auth_path)
}

struct ScenarioUpstream {
    address: SocketAddr,
    observed: mpsc::Receiver<ObservedNativeRequest>,
    worker: Option<JoinHandle<()>>,
}

impl ScenarioUpstream {
    fn start(case: &'static str, expected_requests: usize) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind scenario upstream");
        let address = listener.local_addr().unwrap();
        let (sender, observed) = mpsc::sync_channel(expected_requests);
        let worker = thread::spawn(move || {
            for attempt in 0..expected_requests {
                let (mut stream, _) = listener.accept().expect("accept scenario upstream");
                let request = receive_native_request(&mut stream);
                let has_effort = request.body.get("reasoning_effort").is_some();
                sender.send(request).unwrap();
                if case == "network" && attempt == 0 {
                    continue;
                }
                let (status,body)=match case {
                    "reasoning" if has_effort => (400,br#"{"error":{"message":"unknown field reasoning_effort"}}"#.as_slice()),
                    "rate" => (429,br#"{"error":{"message":"rate limited"}}"#.as_slice()),
                    "gateway" => (504,br#"{"error":{"message":"gateway timeout"}}"#.as_slice()),
                    "context" => (400,br#"{"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}}"#.as_slice()),
                    "forward401" => (401,br#"{"error":{"message":"unauthorized"}}"#.as_slice()),
                    _ => (200,br#"{"id":"resp_scenario","object":"response","status":"completed","model":"upstream","output":[]}"#.as_slice()),
                };
                let retry = if case == "rate" {
                    "Retry-After: 1.2\r\n"
                } else {
                    ""
                };
                write!(stream,"HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{retry}Connection: close\r\n\r\n",status_text(status),body.len()).unwrap();
                stream.write_all(body).unwrap();
            }
        });
        Self {
            address,
            observed,
            worker: Some(worker),
        }
    }
    fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }
    fn requests(&self, count: usize) -> Vec<ObservedNativeRequest> {
        (0..count)
            .map(|_| {
                self.observed
                    .recv_timeout(Duration::from_secs(5))
                    .expect("scenario request")
            })
            .collect()
    }
}
impl Drop for ScenarioUpstream {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            emp_test_support::join_check(worker, "join scenario upstream");
        }
    }
}

#[test]
fn native_responses_endpoint_forwards_zstd_owner_credentials_and_codex_metadata() {
    let upstream = NativeUpstream::start(2);
    let directory = emp_test_support::fixture_dir().expect("native temp dir");
    let root = crate::tests::credential_root(&directory);
    let config_path = root.join("config.json");
    let native_auth_path = root.join("codex/auth.json");
    std::fs::create_dir_all(native_auth_path.parent().unwrap()).expect("native directory");
    let mut config = json!({
        "codex_base_url":upstream.base_url(),
        "providers":[{
            "id":"native-forward","name":"Native Forward","base_url":upstream.base_url(),
            "protocol":"responses","auth_mode":"forward"
        }],
        "accounts":[{
            "id":"demo","name":"工作","prefix":"demo",
            "enabled":true,"hidden_models":[]
        }],
        "models":[]
    });
    let auth_path = emp_state::account_auth_path(&config, "demo", &config_path)
        .expect("managed account auth path");
    config["accounts"][0]["auth_file"] = Value::String(auth_path.to_string_lossy().into_owned());
    std::fs::create_dir_all(auth_path.parent().unwrap()).expect("account directory");
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).expect("native config");
    let server = ServerHandle::start_with_config_options(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        0,
        &config_path,
        "missing-test-codex",
        native_auth_path,
    )
    .expect("start Rust EMP");
    server
        .state
        .backend
        .configuration
        .vault
        .write_encrypted_json(
            &auth_path,
            &json!({"tokens":{"access_token":"fixture.eyJlbWFpbCI6InNlbGVjdGVkQGZpeHR1cmUuaW52YWxpZCJ9.sig","account_id":"selected-owner"}}),
        )
        .expect("encrypted account fixture");

    let body = |model: &str| {
        serde_json::to_vec(&json!({
            "model":model,"input":[
                {"type":"additional_tools","id":"at_fixture","role":"developer","tools":[
                    {"type":"namespace","name":"files","tools":[{"type":"function","name":"read","parameters":{"type":"object"},"defer_loading":true}]},
                    {"type":"tool_search","execution":"client","parameters":{"type":"object"}}
                ]},
                {"type":"tool_search_call","execution":"client","call_id":"search","arguments":{"query":"read"}},
                {"type":"tool_search_output","execution":"client","call_id":"search","status":"completed","tools":[]}
            ],"stream":false,
            "future_request_field":{"opaque":true}
        }))
        .unwrap()
    };
    let cookie = session_header(&server);
    let context = [
        "Authorization: Bearer caller-secret",
        "chatgpt-account-id: caller-owner",
        "thread-id: thread-fixture",
        "x-openai-subagent: subagent-fixture",
        "x-codex-routing-hint: model=NativeName/upstream;tier=priority",
        &cookie,
    ];
    let forward = post(&server, "/v1/responses", &body("upstream"), &context);
    let gateway = format!("Authorization: Bearer {}", server.state.backend.gateway_key);
    let account = post(
        &server,
        "/v1/responses",
        &body("%E5%B7%A5%E4%BD%9C/upstream"),
        &[
            &gateway,
            "Host: localhost:14200",
            "thread-id: thread-fixture",
            "x-openai-subagent: subagent-fixture",
            "x-codex-routing-hint: model=%E5%B7%A5%E4%BD%9C/upstream;tier=priority",
        ],
    );

    for wire in [&forward, &account] {
        let (head, returned) = response_parts(wire);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert_eq!(returned, upstream.raw_response);
        assert_eq!(
            response_header(head, "x-codex-turn-state"),
            Some("fixture-turn"),
            "{head}"
        );
        let etag = response_header(head, "x-models-etag").expect("catalog ETag");
        assert_ne!(etag, "stale-upstream-etag");
    }
    assert_eq!(
        response_header(response_parts(&forward).0, "openai-model"),
        Some("upstream")
    );
    assert_eq!(
        response_header(response_parts(&account).0, "openai-model"),
        Some("demo/upstream")
    );

    let forward = upstream.next();
    let account = upstream.next();
    for observed in [&forward, &account] {
        assert_eq!(observed.path, "/v1/responses");
        assert_eq!(observed.headers["content-encoding"], "zstd");
        assert_eq!(observed.headers["thread-id"], "thread-fixture");
        assert_eq!(observed.headers["x-openai-subagent"], "subagent-fixture");
        assert_eq!(
            observed.headers["x-codex-routing-hint"],
            "model=upstream;tier=priority"
        );
        assert_eq!(observed.body["model"], "upstream");
        assert_eq!(observed.body["future_request_field"]["opaque"], true);
        let original: Value = serde_json::from_slice(&body("upstream")).unwrap();
        assert_eq!(
            observed.body["input"], original["input"],
            "native incremental tools stay opaque"
        );
    }
    assert_eq!(forward.headers["authorization"], "Bearer caller-secret");
    assert_eq!(forward.headers["chatgpt-account-id"], "caller-owner");
    assert_eq!(
        account.headers["authorization"],
        "Bearer fixture.eyJlbWFpbCI6InNlbGVjdGVkQGZpeHR1cmUuaW52YWxpZCJ9.sig"
    );
    assert_eq!(account.headers["chatgpt-account-id"], "selected-owner");
    let saved = server.state.backend.usage.ledger.account_labels().unwrap();
    let owner = emp_state::usage::account_owner(&account.headers);
    let label = saved
        .iter()
        .find(|row| row["owner"] == owner)
        .expect("selected owner label");
    assert_eq!(label["category"], "subscription");
    assert_eq!(label["local_id"], "demo");
    assert_eq!(label["name"], "工作");
    assert_eq!(label["email"], "s***@fixture.invalid");
    assert!(
        !serde_json::to_string(&saved)
            .unwrap()
            .contains("selected@fixture.invalid")
    );
    server.shutdown().expect("shutdown Rust EMP");
}

#[test]
fn gateway_requests_use_native_api_keys_and_subscription_credentials_separately() {
    let upstream = NativeUpstream::start(2);
    let root = emp_test_support::fixture_dir().unwrap();
    let catalog = root.path().join("models_cache.json");
    std::fs::write(
        &catalog,
        br#"{"models":[{"slug":"upstream","supported_in_api":true}]}"#,
    )
    .unwrap();
    let config_path = root.path().join("config.json");
    let config = json!({"codex_base_url":upstream.base_url(),"native_catalog_path":catalog});
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let auth_path = root.path().join("auth.json");
    let server = ServerHandle::start_with_config_options(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        0,
        &config_path,
        "missing-test-codex",
        auth_path.clone(),
    )
    .unwrap();
    let gateway = format!("Authorization: Bearer {}", server.state.backend.gateway_key);
    let body = json!({"model":"upstream","input":"fixture","stream":false});
    for (auth, expected, account) in [
        (
            json!({"auth_mode":"apikey","OPENAI_API_KEY":"sk-native-fixture"}),
            "Bearer sk-native-fixture",
            None,
        ),
        (
            json!({"tokens":{"access_token":"subscription-fixture","account_id":"native-owner"}}),
            "Bearer subscription-fixture",
            Some("native-owner"),
        ),
    ] {
        emp_state::atomic_write_private_state(&auth_path, &serde_json::to_vec(&auth).unwrap())
            .unwrap();
        server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap()["codex_base_url"] = json!("https://chatgpt.com/backend-api/codex");
        let route = crate::services::request_preparation::prepare_request(
            &server.state,
            body.clone(),
            crate::services::request_preparation::RequestOperation::Responses,
            crate::modules::AccessContext::default(),
        )
        .unwrap()
        .route;
        assert_eq!(
            route.provider.value()["base_url"],
            if account.is_some() {
                "https://chatgpt.com/backend-api/codex"
            } else {
                "https://api.openai.com/v1"
            }
        );
        server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap()["codex_base_url"] = json!(upstream.base_url());
        let response = post(
            &server,
            "/v1/responses",
            &serde_json::to_vec(&body).unwrap(),
            &[
                &gateway,
                "Host: localhost:14200",
                "chatgpt-account-id: ignored-caller",
            ],
        );
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let observed = upstream.next();
        assert_eq!(observed.headers["authorization"], expected);
        assert_eq!(
            observed
                .headers
                .get("chatgpt-account-id")
                .map(String::as_str),
            account
        );
        assert!(
            !observed
                .headers
                .values()
                .any(|value| value.contains(&server.state.backend.gateway_key))
        );
    }
    server.shutdown().unwrap();
}

#[cfg(unix)]
/// Fails if a shared account's inference 401 starts a quota refresh before returning rejection.
#[test]
fn shared_account_401_never_enters_credential_refresh() {
    for stream in [false, true] {
        let upstream = RefreshUpstream::start(1);
        let (directory, server, auth_path) =
            account_server(&upstream.base_url(), "missing-test-codex");
        server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap()["accounts"][0]
            .as_object_mut()
            .unwrap()
            .remove("credential_source");
        let original = std::fs::read(&auth_path).unwrap();
        let body = json!({"model":"demo/upstream","input":"hello","stream":stream}).to_string();
        let response = post(
            &server,
            "/v1/responses",
            body.as_bytes(),
            &[&session_header(&server)],
        );
        assert!(
            response.starts_with("HTTP/1.1 401 Unauthorized"),
            "{response}"
        );
        assert_eq!(
            upstream.next().headers["authorization"],
            "Bearer original-secret"
        );
        assert_eq!(std::fs::read(&auth_path).unwrap(), original);
        server.shutdown().unwrap();
        let events = crate::tests::internal_events_contract::final_journal(directory.path());
        assert!(!events.iter().any(|event| event["event"] == "quota_refresh"));
    }
}

#[cfg(unix)]
pub(super) fn rotating_codex_fixture() -> (TempDir, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let target = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("target");
    std::fs::create_dir_all(&target).unwrap();
    let script_root = tempfile::Builder::new()
        .prefix("emp-native-endpoint-codex-")
        .tempdir_in(target)
        .expect("fake Codex root");
    let script = script_root.path().join("fake-codex");
    std::fs::write(&script,r#"#!/usr/bin/env python3
import json, os, pathlib, sys
home=pathlib.Path(os.environ['CODEX_HOME'])
assert sys.argv[1:]==['app-server','--stdio']
for line in sys.stdin:
    request=json.loads(line); method=request.get('method')
    if method=='initialize': print(json.dumps({'id':request['id'],'result':{}}),flush=True)
    elif method=='initialized': pass
    elif method=='account/read':
        auth=json.loads((home/'auth.json').read_text()); auth['tokens']['access_token']='rotated-secret'; (home/'auth.json').write_text(json.dumps(auth))
        print(json.dumps({'id':request['id'],'result':{'account':{'email':'user@example.com','planType':'pro'}}}),flush=True)
    elif method=='account/rateLimits/read':
        print(json.dumps({'id':request['id'],'result':{'rateLimits':{'limitId':'codex','primary':{'usedPercent':7}}}}),flush=True)
"#).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    (script_root, script)
}

#[cfg(unix)]
#[test]
fn api3_buffered_401_rechecks_access_and_retries_with_refreshed_credentials() {
    use super::images::team_hooks::install_hooks;

    let (_script_root, script) = rotating_codex_fixture();
    let upstream = RefreshUpstream::start(2);
    let (root, server, _) = account_server(&upstream.base_url(), script.to_str().unwrap());
    let (sent, operations) = mpsc::channel();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        json!({"status":"claimed","value":{"permissions":{},"credentials":{}}}),
        json!({"status":"claimed","value":{"decision":"allow","usage_attachment":null}}),
        move |params| {
            if params["params"]["input"]["operation"].is_string() {
                sent.send(params["params"]["input"]["operation"].clone())
                    .unwrap();
            }
            Ok(Value::Null)
        },
    );
    let response = post(
        &server,
        "/v1/responses",
        br#"{"model":"demo/upstream","input":"hello","stream":false}"#,
        &[&session_header(&server)],
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert_eq!(
        upstream.next().headers["authorization"],
        "Bearer original-secret"
    );
    assert_eq!(
        upstream.next().headers["authorization"],
        "Bearer rotated-secret"
    );
    assert_eq!(
        operations.try_iter().collect::<Vec<_>>(),
        [json!("responses"), json!("refresh"), json!("responses")]
    );
    server.shutdown().unwrap();
    drop(team);
}

#[cfg(unix)]
#[test]
fn native_account_401_refreshes_once_and_failed_refresh_keeps_original_rejection() {
    let successful = RefreshUpstream::start(2);
    let (_script_root, script) = rotating_codex_fixture();
    let (directory, server, auth_path) =
        account_server(&successful.base_url(), script.to_str().unwrap());
    let cookie = session_header(&server);
    let body = serde_json::to_vec(&json!({"model":"demo/upstream","input":"hello","stream":false}))
        .unwrap();
    let response = post(
        &server,
        "/v1/responses",
        &body,
        &[&cookie, "Authorization: Bearer caller"],
    );
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    let first = successful.next();
    let second = successful.next();
    assert_eq!(first.headers["authorization"], "Bearer original-secret");
    assert_eq!(second.headers["authorization"], "Bearer rotated-secret");
    assert_eq!(
        first.body, second.body,
        "retry must reuse one projected request"
    );
    assert_eq!(
        server
            .state
            .backend
            .configuration
            .vault
            .read_encrypted_json(&auth_path)
            .unwrap()["tokens"]["access_token"],
        "rotated-secret"
    );
    server.shutdown().unwrap();

    let failed = RefreshUpstream::start(1);
    let decisions: Vec<_> = crate::tests::internal_events_contract::final_journal(directory.path())
        .into_iter()
        .filter(|record| record["event"] == "native_retry_decision")
        .collect();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["fields"]["reason"], "account_refresh");
    assert_eq!(decisions[0]["fields"]["retry"], true);
    let (directory, server, _) = account_server(&failed.base_url(), "missing-test-codex");
    let cookie = session_header(&server);
    let response = post(
        &server,
        "/v1/responses",
        &body,
        &[&cookie, "Authorization: Bearer caller"],
    );
    assert!(
        response.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
        "{response}"
    );
    assert_eq!(
        failed.next().headers["authorization"],
        "Bearer original-secret"
    );
    server.shutdown().unwrap();
    let decisions: Vec<_> = crate::tests::internal_events_contract::final_journal(directory.path())
        .into_iter()
        .filter(|record| record["event"] == "native_retry_decision")
        .collect();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["fields"]["retry"], false);
}

#[test]
fn native_endpoint_matches_retry_and_terminal_error_decisions() {
    for (case, expected_status, attempts) in [
        ("reasoning", 200, 2usize),
        ("rate", 429, 1),
        ("gateway", 504, 1),
        ("context", 413, 1),
        ("forward401", 401, 1),
        ("network", 200, 2),
    ] {
        let upstream = ScenarioUpstream::start(case, attempts);
        let (directory, server) = forward_server(&upstream.base_url());
        let cookie = session_header(&server);
        let mut body = json!({"model":"upstream","input":"hello","stream":false});
        if case == "reasoning" {
            body["reasoning_effort"] = json!("low");
        }
        let wire = post(
            &server,
            "/v1/responses",
            &serde_json::to_vec(&body).unwrap(),
            &[&cookie, "Authorization: Bearer caller"],
        );
        let status: u16 = wire.split_whitespace().nth(1).unwrap().parse().unwrap();
        assert_eq!(status, expected_status, "scenario {case}: {wire}");
        let decisions: Vec<_> = crate::tests::flushed_journal(directory.path(), &server.state)
            .into_iter()
            .filter(|record| record["event"] == "native_retry_decision")
            .collect();
        assert_eq!(decisions.len(), attempts - 1, "scenario {case}");
        if let Some(decision) = decisions.first() {
            assert_eq!(decision["fields"]["retry"], true);
            assert_eq!(
                decision["fields"]["reason"],
                if case == "reasoning" {
                    "reasoning_fallback"
                } else {
                    "network"
                }
            );
        }
        if case == "rate" {
            assert_eq!(
                response_header(response_parts(&wire).0, "retry-after"),
                Some("2"),
                "{wire}"
            );
            let error =
                serde_json::from_slice::<Value>(response_parts(&wire).1).unwrap()["error"].clone();
            assert_eq!(error["code"], "rate_limit_exceeded");
            let message = error["message"].as_str().unwrap();
            assert!(message.contains("Selected source 'native' and model 'upstream'"));
            assert!(message.contains("rate limit"));
            assert!(!message.contains("insufficient quota"));
        }
        let requests = upstream.requests(attempts);
        if case == "reasoning" {
            assert!(requests[0].body.get("reasoning_effort").is_some());
            assert!(requests[1].body.get("reasoning_effort").is_none());
            let mut first = requests[0].body.clone();
            first.as_object_mut().unwrap().remove("reasoning_effort");
            assert_eq!(
                first, requests[1].body,
                "fallback changes only reasoning_effort"
            );
        } else if attempts == 2 {
            assert_eq!(
                requests[0].body, requests[1].body,
                "network retry reuses projected body"
            );
        }
        server.shutdown().unwrap();
    }
}

#[test]
fn native_compact_endpoint_preserves_opaque_response_and_owned_headers() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, observed) = mpsc::sync_channel(1);
    let raw=br#"{ "type":"compaction", "encrypted_content":"opaque-ciphertext", "future":{"kept":true} }"#.to_vec();
    let returned = raw.clone();
    let worker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        sender.send(receive_native_request(&mut stream)).unwrap();
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nOpenAI-Model: upstream\r\nX-Models-Etag: stale-compact\r\nConnection: close\r\n\r\n",returned.len()).unwrap();
        stream.write_all(&returned).unwrap();
    });
    let (_directory, server) = native_alias_server(&format!("http://{address}/v1"));
    let cookie = session_header(&server);
    let body=serde_json::to_vec(&json!({"model":"native/alias","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"history"}]}]})).unwrap();
    let response = post(
        &server,
        "/v1/responses/compact",
        &body,
        &[
            &cookie,
            "Authorization: Bearer caller",
            "thread-id: compact-thread",
        ],
    );
    let (head, body) = response_parts(&response);
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert_eq!(body, raw);
    assert_eq!(
        response_header(head, "openai-model"),
        Some("native/alias"),
        "{head}"
    );
    assert!(!head.contains("stale-compact"));
    let request = observed.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(request.path, "/v1/responses/compact");
    assert_eq!(request.headers["content-encoding"], "zstd");
    assert_eq!(request.headers["thread-id"], "compact-thread");
    assert_eq!(request.body["model"], "upstream");
    server.shutdown().unwrap();
    worker.join().unwrap();
}

#[test]
fn native_rejections_preserve_specific_cause_and_matching_diagnostics() {
    for (stream, detail_envelope) in [(false, false), (true, false), (true, true)] {
        let mut raw = json!({"error":{
            "code":"unsupported_parameter", "param":"reasoning.effort",
            "message":"Unsupported parameter: reasoning.effort. Authorization: Bearer fixture-private-credential-123456",
            "debug":{"api_key":"must-not-be-forwarded"}
        }});
        if detail_envelope {
            raw = json!({"detail":raw["error"]["message"],
                "debug":{"api_key":"must-not-be-forwarded"}});
        }
        let upstream = OneShotUpstream::start_wire(
            400,
            "application/json",
            None,
            vec![serde_json::to_vec(&raw).unwrap()],
        );
        let (directory, server) = forward_server(&upstream.base_url());
        let wire = post(
            &server,
            "/v1/responses",
            &serde_json::to_vec(&json!({"model":"upstream","input":"hello","stream":stream}))
                .unwrap(),
            &[&session_header(&server), "Authorization: Bearer caller"],
        );
        assert!(wire.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{wire}");
        let body: Value = serde_json::from_slice(response_parts(&wire).1).unwrap();
        let message = body["error"]["message"].as_str().unwrap();
        for expected in [
            "HTTP 400",
            "reasoning.effort",
            "Unsupported parameter",
            "Selected source",
        ] {
            assert!(message.contains(expected), "missing {expected}: {message}");
        }
        assert!(
            !wire.contains("fixture-private-credential-123456"),
            "{wire}"
        );
        assert!(!wire.contains("must-not-be-forwarded"), "{wire}");
        server.shutdown().unwrap();
        let records = crate::tests::internal_events_contract::final_journal(directory.path());
        let detail = records
            .iter()
            .find(|row| row["event"] == "upstream_request_rejected")
            .expect("recorded rejection cause");
        assert_eq!(detail["fields"]["status"], 400);
        assert_eq!(
            detail["fields"]["error_code"],
            if detail_envelope {
                "upstream_rejected"
            } else {
                "unsupported_parameter"
            }
        );
        assert!(
            detail["fields"]["upstream_message"]
                .as_str()
                .unwrap()
                .contains("Unsupported parameter")
        );
        assert!(
            !detail
                .to_string()
                .contains("fixture-private-credential-123456")
        );
        let finished = records
            .iter()
            .find(|row| row["event"] == "request_finished")
            .unwrap();
        assert_eq!(
            detail["fields"]["request_id"],
            finished["fields"]["request_id"]
        );
    }
}

#[test]
fn imported_account_model_refusal_keeps_the_upstream_status_and_diagnostics() {
    let upstream = OneShotUpstream::start_wire(403, "application/json", None, vec![serde_json::to_vec(&json!({"error":{"type":"invalid_request_error","code":"model_not_allowed","message":"This account cannot use gpt-6.1-sol."}})).unwrap()]);
    let (directory, server, _) = account_server(&upstream.base_url(), "missing-test-codex");
    let wire = post(
        &server,
        "/v1/responses",
        &serde_json::to_vec(&json!({"model":"demo/gpt-6.1-sol","input":"hello","stream":false}))
            .unwrap(),
        &[&session_header(&server)],
    );
    assert!(wire.starts_with("HTTP/1.1 403"), "{wire}");
    let body: Value = serde_json::from_slice(response_parts(&wire).1).unwrap();
    assert_eq!(body["error"]["code"], "auth_rejected");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("This account cannot use gpt-6.1-sol.")
    );
    server.shutdown().unwrap();
    let records = crate::tests::internal_events_contract::final_journal(directory.path());
    let rejection = records
        .iter()
        .find(|row| row["event"] == "upstream_request_rejected")
        .unwrap();
    assert_eq!(rejection["fields"]["status"], 403);
    assert_eq!(rejection["fields"]["error_code"], "model_not_allowed");
}
