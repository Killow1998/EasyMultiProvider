use super::{
    ServerHandle, assert_wire, budget, change_module, fixture_dir, json_body, json_request,
    observed, request, team_host::payload, with_runtime_fixture,
};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header},
    response::Response,
};
use emp_modules::{
    handshake::{OPERATION_HEADER, ROUTE_ID_HEADER},
    manifest::HookPhase,
    team_host::{
        COMMAND_ROUTE, COMPLETE_OPERATION, LoginState, MANAGEMENT_ROUTES, OperationId, STATE_READ,
        STATE_SAVE,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs,
    io::{self, BufRead, Read, Write},
    net::{Ipv4Addr, TcpListener},
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

const WORKSPACE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MEMBER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SHARE: &str = "cccccccccccccccccccccccccccccccc";
const DEVICE: &str = "dddddddddddddddddddddddddddddddd";
const SCOPE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:dddddddddddddddddddddddddddddddd";

#[derive(Default)]
struct Workspace {
    gates: Mutex<HashMap<&'static str, VecDeque<oneshot::Sender<Captured>>>>,
    charged: Mutex<BTreeSet<String>>,
    requests: Mutex<Vec<String>>,
    exhausted: std::sync::atomic::AtomicBool,
}

struct Captured {
    token: Option<String>,
    body: Value,
    reply: oneshot::Sender<Reply>,
}

enum Reply {
    Default,
    Reject,
    Disconnect,
    Offline,
    Json(StatusCode, Value),
}

impl Workspace {
    fn gate(&self, path: &'static str) -> oneshot::Receiver<Captured> {
        let (sender, receiver) = oneshot::channel();
        self.gates
            .lock()
            .unwrap()
            .entry(path)
            .or_default()
            .push_back(sender);
        receiver
    }
}

fn identity() -> Value {
    json!({"workspace":{"id":WORKSPACE},"member":{"id":MEMBER,"role":"team_admin","sync":true,"publish":true}})
}

async fn upstream(
    State(workspace): State<Arc<Workspace>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().strip_prefix("/workspace/v1/").unwrap();
    let token = headers.get(header::AUTHORIZATION).map(|value| {
        value
            .to_str()
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap()
            .to_owned()
    });
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    workspace.requests.lock().unwrap().push(path.into());
    let gate = workspace
        .gates
        .lock()
        .unwrap()
        .get_mut(path)
        .and_then(VecDeque::pop_front);
    let action = if let Some(gate) = gate {
        let (reply, response) = oneshot::channel();
        gate.send(Captured {
            token,
            body: body.clone(),
            reply,
        })
        .ok()
        .unwrap();
        response.await.unwrap()
    } else {
        Reply::Default
    };
    let inserted = if path == "report" && !matches!(action, Reply::Offline) {
        body["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| {
                workspace
                    .charged
                    .lock()
                    .unwrap()
                    .insert(event["id"].as_str().unwrap().into())
            })
            .count()
    } else {
        0
    };
    let budget = if workspace
        .exhausted
        .load(std::sync::atomic::Ordering::Acquire)
    {
        json!({"day":1,"used":100,"limit":100})
    } else {
        json!({"day":1,"used":0,"limit":null})
    };
    let (status, body) = match (action, path) {
        (Reply::Disconnect | Reply::Offline, _) => {
            return Response::new(Body::from_stream(futures_util::stream::once(async {
                Err::<Bytes, _>(std::io::Error::other("lost receipt"))
            })));
        }
        (Reply::Json(status, body), _) => (status, body),
        (Reply::Reject, _) => (
            StatusCode::UNAUTHORIZED,
            json!({"error":{"code":"workspace_authentication_required"}}),
        ),
        (_, "login") => {
            assert_eq!(body["device"], DEVICE);
            let mut response = identity();
            response["token"] = body["name"].clone();
            (StatusCode::OK, response)
        }
        (_, "status") => (StatusCode::OK, identity()),
        (_, "budget-status") => (StatusCode::OK, budget),
        (_, "report") => (StatusCode::OK, json!({"inserted":inserted,"budget":budget})),
        (_, "publish-version") => (StatusCode::OK, json!({"version":4})),
        (_, "publish") => (StatusCode::OK, json!({"version":5})),
        (_, "shares") => (
            StatusCode::OK,
            json!({"workspace_id":WORKSPACE,
                "shares":[{"id":SHARE,"version":1,"payload":payload("shared-account")}]
            }),
        ),
        (_, "backup") => (
            StatusCode::OK,
            json!({"backup":"x".repeat(17 * 1024 * 1024)}),
        ),
        (_, "members") => (StatusCode::OK, json!({"members":[]})),
        (_, "heartbeat" | "logout" | "member-access" | "overview") => (StatusCode::OK, json!({})),
        _ => panic!("unexpected VPS request {path}"),
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

pub(super) fn install(root: &Path, dual: bool) {
    install_candidate(root, dual, "team-api3");
}

fn install_candidate(root: &Path, dual: bool, mode: &str) {
    install_candidate_with_env(root, dual, mode, "");
}

fn install_candidate_with_env(root: &Path, dual: bool, mode: &str, env: &str) {
    let directory = root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let settings = directory.join("modules.json");
    let mut installs = if dual {
        let marker = root.join("api2-started");
        let api2 = super::install_worker_fixture(
            root,
            super::TEAM_MODULE,
            "panel",
            "while read -r line; do :; done",
        );
        let script = fs::read_to_string(directory.join(format!("team-{api2}"))).unwrap();
        let script = script.replacen(
            "#!/bin/sh\n",
            &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
            1,
        );
        let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
        emp_test_support::write_executable(&directory.join(format!("team-{digest}")), &script);
        let mut installs: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        installs["team"]["artifact"]["digest"] = json!(digest);
        installs
    } else {
        json!({"team":{"enabled":true,"versions":{}}})
    };
    let executable = std::env::current_exe().unwrap();
    let executable = executable.to_str().unwrap().replace('\'', "'\\''");
    let marker = root.join("api3-pids");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$$\" >> '{}'\n{env} EMP_TEST_API3_HANDSHAKE={mode} exec '{executable}' --exact tests::module_process_contract::module_fixture --nocapture 3>&1 1>&2\n",
        marker.display(),
    );
    let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
    emp_test_support::write_executable(&directory.join(format!("team-{digest}")), &script);
    installs["team"]["by_host_api"]["3"]["artifact"] = json!({"digest":digest,"version":"0.1.0"});
    fs::write(settings, installs.to_string()).unwrap();
}

fn fixture(
    joined: bool,
    dual: bool,
    check: impl AsyncFnOnce(&ServerHandle, &Path, &Workspace, &str),
) {
    let workspace = Arc::<Workspace>::default();
    let heartbeat = joined.then(|| workspace.gate("heartbeat"));
    fixture_candidate(
        joined,
        dual,
        "team-api3",
        workspace,
        async move |server, root, workspace, base| {
            if let Some(heartbeat) = heartbeat {
                observed(heartbeat)
                    .await
                    .reply
                    .send(Reply::Default)
                    .ok()
                    .unwrap();
            }
            check(server, root, workspace, base).await;
        },
    );
}

fn fixture_candidate(
    joined: bool,
    dual: bool,
    mode: &str,
    workspace: Arc<Workspace>,
    check: impl AsyncFnOnce(&ServerHandle, &Path, &Workspace, &str),
) {
    fixture_with_install(
        joined,
        workspace,
        |root, _| install_candidate(root, dual, mode),
        check,
    );
}

fn fixture_with_install(
    joined: bool,
    workspace: Arc<Workspace>,
    install: impl FnOnce(&Path, &str),
    check: impl AsyncFnOnce(&ServerHandle, &Path, &Workspace, &str),
) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    install(root, &base);
    let session = if joined {
        json!({"base":base,"token":"old","identity":identity()})
    } else {
        Value::Null
    };
    let imported = if joined {
        json!({(format!("team-{SHARE}")):{"workspace":WORKSPACE,"share":SHARE,"version":1,"available":true,"expires_at":4_102_444_800_i64}})
    } else {
        json!({})
    };
    let vault = emp_state::VaultStore::from_sources(None, &root.join("state/master.key")).unwrap();
    vault
        .write_encrypted_json(
            &root.join("state/team-profile.json"),
            &json!({
                "session":session,"imported":imported,
            }),
        )
        .unwrap();
    fs::write(root.join("state/team-device-id"), DEVICE).unwrap();
    fs::write(
        root.join("config.json"),
        json!({"account_store_path":root.join("accounts")}).to_string(),
    )
    .unwrap();
    fs::write(
        root.join("auth.json"),
        payload("personal-account")
            .subscription
            .unwrap()
            .auth_document()
            .to_string(),
    )
    .unwrap();
    with_runtime_fixture(dir, async |server, root| {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let router = Router::new()
            .fallback(upstream)
            .with_state(workspace.clone());
        let vps = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        check(server, root, workspace.as_ref(), &base).await;
        vps.abort();
    });
}

fn active(server: &ServerHandle) -> Arc<crate::modules::registry::ActiveModule> {
    server.state.backend.modules.registry.get("team").unwrap()
}

#[test]
fn team_handshake_declares_a_settings_panel_with_background_and_post_reads() {
    use emp_modules::manifest::panel::PanelRequest;

    fixture(false, false, async |server, _, _, _| {
        let active = active(server);
        let panel = &active.panels["settings"];
        assert!(panel.uses.settings && panel.uses.background);
        for operation in ["team.list_members", "team.usage"] {
            let request = PanelRequest::ManagementRead {
                operation: operation.into(),
            };
            assert!(panel.requests.contains(&request), "{operation}");
            assert_eq!(request.descriptor()["method"], "POST");
        }
    });
}

fn running_digest(server: &ServerHandle) -> String {
    server
        .state
        .backend
        .modules
        .registry
        .running(super::TEAM_MODULE)
        .runtime
        .unwrap()
        .artifact()
        .unwrap()
        .digest
        .clone()
}

async fn post(server: &ServerHandle, op: &str, body: Value, status: u16) -> Value {
    let address = server.local_addr();
    let key = format!("X-EMP-Session: {}", server.session_token());
    let wire = json_request(
        address.port(),
        &format!("/api/team/{op}"),
        &[&key],
        body.to_string().as_bytes(),
    );
    json_body(&assert_wire(address, &wire, false, status).await)
}

async fn status(server: &ServerHandle, expected: u16) -> Value {
    get(server, "status", expected).await
}

async fn get(server: &ServerHandle, path: &str, expected: u16) -> Value {
    let address = server.local_addr();
    let key = format!("X-EMP-Session: {}", server.session_token());
    let wire = request(
        address.port(),
        "GET",
        &format!("/api/team/{path}"),
        &[&key],
        b"",
    );
    json_body(&assert_wire(address, &wire, false, expected).await)
}

async fn login(server: &ServerHandle, base: &str, name: &str) {
    let reply = post(
        server,
        "login?source=fixture",
        json!({"base":base,"name":name,"password":"fixture"}),
        200,
    )
    .await;
    assert_eq!(
        reply,
        json!({"joined":true,"base":base,"identity":identity()})
    );
}

#[test]
fn team_invite_result_and_login_credentials_stay_out_of_the_core_journal() {
    const INVITE: &str = "invite-only-for-s12d-fixture";
    const PASSWORD: &str = "password-only-for-s12d-fixture";
    const TOKEN: &str = "token-only-for-s12d-fixture";
    fixture(false, false, async |server, root, workspace, base| {
        let login = workspace.gate("login");
        let (signed_in, ()) = tokio::join!(
            post(
                server,
                "login",
                json!({"base":base,"name":"fixture-user","password":PASSWORD}),
                200
            ),
            async {
                let request = observed(login).await;
                assert_eq!(request.body["password"], PASSWORD);
                let mut response = identity();
                response["token"] = json!(TOKEN);
                assert!(
                    request
                        .reply
                        .send(Reply::Json(StatusCode::OK, response))
                        .is_ok()
                );
            }
        );
        assert_eq!(signed_in["joined"], true);
        let issue = workspace.gate("join-code");
        let (invited, ()) = tokio::join!(post(server, "issue_invite", json!({}), 200), async {
            let request = observed(issue).await;
            assert_eq!(request.token.as_deref(), Some(TOKEN));
            assert!(
                request
                    .reply
                    .send(Reply::Json(StatusCode::OK, json!({"code":INVITE})))
                    .is_ok()
            );
        });
        assert_eq!(invited["code"], INVITE);
        super::change_module(server, "team", "disable", 200).await;
        let journal = crate::tests::internal_events_contract::flushed_journal(root, &server.state);
        let journal = serde_json::to_string(&journal).unwrap();
        for value in [INVITE, PASSWORD, TOKEN, "Content-Length:"] {
            assert!(!journal.contains(value));
        }
    });
}

async fn check_access(server: &ServerHandle, shared: bool) -> Value {
    budget_request(active(server).connection.clone(), shared).await
}

async fn budget_request(peer: emp_modules::peer::PeerHandle, shared: bool) -> Value {
    let id = if shared {
        format!("team-{SHARE}")
    } else {
        "personal".into()
    };
    tokio::task::spawn_blocking(move || peer.call(HookPhase::CheckAccess.method(), json!({
        "operation_id":null,"caller_id":null,"input":{
            "caller":null,"operation":"search","route_source":"subscription_account","selected_account":id,
            "credential_source":{"id":id,"shared":shared,"projected":false,"identity":null},
            "model":"fixture","forwarded_tier":null,"english":true
        }
    }), budget()).unwrap()).await.unwrap()["value"].clone()
}

fn queue(server: &ServerHandle, scope: &str, request: &str) -> String {
    server
        .state
        .backend
        .usage
        .ledger
        .record_completion(
            &json!({"route":"responses","attempts":1,"request_id":request,"observation_id":request,
            "upstream_model":"demo/model","team_usage":{"scope":scope,"share":SHARE}}),
            2.0,
            1.0,
            2.0,
        )
        .unwrap();
    request.into()
}

fn outbox(server: &ServerHandle, scope: &str) -> Vec<(String, Value)> {
    server
        .state
        .backend
        .usage
        .ledger
        .team_events(scope)
        .unwrap()
}

#[test]
fn api3_desktop_management_preserves_validation_and_commit_order() {
    fixture(false, false, async |server, root, workspace, base| {
        let address = server.local_addr();
        let bad = json_request(address.port(), "/api/team/login", &[], b"broken");
        assert_wire(address, &bad, false, 401).await;
        assert_eq!(
            post(server, "unsupported", json!({}), 401).await["error"]["code"],
            "workspace_login_required"
        );
        assert_eq!(
            post(server, "login", json!({}), 400).await["error"]["code"],
            "invalid_workspace_request"
        );
        login(server, base, "new").await;
        assert_eq!(status(server, 200).await["joined"], true);

        let publish = workspace.gate("publish");
        let (reply, ()) = tokio::join!(post(server, "publish", json!({}), 200), async {
            let capture = observed(publish).await;
            assert_eq!(capture.token.as_deref(), Some("new"));
            assert_eq!(capture.body["expected_version"], 4);
            assert_eq!(
                capture.body["payload"]["subscription"]["account_id"],
                "personal-account"
            );
            capture.reply.send(Reply::Default).ok().unwrap();
        });
        assert_eq!(reply["version"], 5);
        assert_eq!(
            post(server, "sync", json!({}), 200).await,
            json!({"synced":1,"unchanged":0,"skipped_native":0})
        );
        let path = root.join(format!("accounts/team-{SHARE}/auth.json.enc"));
        let first = fs::read(&path).unwrap();
        let shares = workspace.gate("shares");
        let config = &server.state.backend.configuration;
        let quota = json!({"plan_type":"plus"});
        let (reply, ()) = tokio::join!(post(server, "sync", json!({}), 200), async {
            let snapshot = observed(shares).await;
            config.test_config().lock().unwrap()["accounts"][0]["quota"] = quota.clone();
            snapshot.reply.send(Reply::Default).ok().unwrap();
        });
        assert_eq!(reply, json!({"synced":0,"unchanged":1,"skipped_native":0}));
        assert_eq!(config.read().unwrap()["accounts"][0]["quota"], quota);
        assert_eq!(fs::read(&path).unwrap(), first);
        assert_eq!(
            post(server, "logout", json!({}), 200).await["joined"],
            false
        );
        assert!(!path.exists());
    });
}

#[test]
fn api3_backup_uses_private_http_for_payloads_larger_than_a_control_frame() {
    fixture(true, false, async |server, _, workspace, _| {
        let reply = post(server, "backup", json!({}), 200).await;
        assert_eq!(reply["backup"].as_str().unwrap().len(), 17 * 1024 * 1024);
        let size = 96 * 1024 * 1024 - br#"{"backup":""}"#.len();
        let gate = workspace.gate("backup");
        let (reply, ()) = tokio::join!(post(server, "backup", json!({}), 200), async {
            observed(gate)
                .await
                .reply
                .send(Reply::Json(
                    StatusCode::OK,
                    json!({"backup":"x".repeat(size)}),
                ))
                .ok()
                .unwrap();
        });
        assert_eq!(reply["backup"].as_str().unwrap().len(), size);
    });
}

#[test]
fn api3_large_write_receipt_fetches_the_result_without_replaying_the_command() {
    fixture(true, false, async |server, root, workspace, _| {
        use std::io::Write;
        let worker = active(server);
        let proxy = crate::tests::OneShotUpstream::serve(1, {
            let worker = worker.clone();
            move |stream| {
                worker.team_client.probes.result_port.lock().unwrap().take();
                stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{",
                ).unwrap();
            }
        });
        *worker.team_client.probes.result_port.lock().unwrap() = url::Url::parse(&proxy.base_url())
            .unwrap()
            .port()
            .and_then(std::num::NonZeroU16::new);
        let operation = track_command(&worker);
        let gate = workspace.gate("member-access");
        let size = 16 * 1024 * 1024 - 32;
        let (reply, ()) = tokio::join!(
            post(server, "member_access", json!({"id":MEMBER}), 200),
            async {
                observed(gate)
                    .await
                    .reply
                    .send(Reply::Json(
                        StatusCode::OK,
                        json!({"data":"x".repeat(size)}),
                    ))
                    .ok()
                    .unwrap();
            }
        );
        let operation = observed(operation).await;
        assert!(
            crate::tests::flushed_journal(root, &server.state)
                .iter()
                .any(|record| {
                    record["event"] == "team_operation_completed"
                        && record["fields"]["operation_id"] == operation
                        && record["fields"]["status"] == 200
                        && record["fields"]["via_http"] == true
                })
        );
        let (_, headers, _) = proxy.observed();
        assert_eq!(headers[emp_modules::handshake::OPERATION_HEADER], operation);
        assert_eq!(worker.team_client.terminal(&operation), None);
        assert_eq!(reply["data"].as_str().unwrap().len(), size);
        assert_eq!(
            workspace
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|path| *path == "member-access")
                .count(),
            1
        );
    });
}

async fn intercept_results(
    server: &ServerHandle,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::mpsc::UnboundedReceiver<(String, oneshot::Sender<Response>)>,
) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    *active(server)
        .team_client
        .probes
        .result_port
        .lock()
        .unwrap() = std::num::NonZeroU16::new(listener.local_addr().unwrap().port());
    let (request, requests) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(move |headers: HeaderMap| {
        let request = request.clone();
        async move {
            let (reply, response) = oneshot::channel();
            let key = headers[OPERATION_HEADER].to_str().unwrap().to_owned();
            request.send((key, reply)).unwrap();
            response
                .await
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }
    });
    let proxy = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (proxy, requests)
}

async fn cached_result(
    state: &crate::app::ServerState,
    module: &crate::modules::registry::ActiveModule,
    key: &str,
) -> emp_transport::HttpResponse {
    let endpoint = module.data_endpoint.as_ref().unwrap();
    let (path, _, _) = MANAGEMENT_ROUTES
        .into_iter()
        .find(|(_, _, id)| *id == COMMAND_ROUTE)
        .unwrap();
    state
        .backend
        .transport
        .client
        .open(
            emp_transport::HttpMethod::Get,
            &format!("http://127.0.0.1:{}{path}", endpoint.port),
            [
                (
                    "Authorization".into(),
                    endpoint.authorization.to_str().unwrap().into(),
                ),
                (ROUTE_ID_HEADER.into(), COMMAND_ROUTE.into()),
                (OPERATION_HEADER.into(), key.into()),
            ]
            .into(),
            None,
            false,
        )
        .await
        .unwrap()
}

type AckReader = tokio::io::BufReader<tokio::net::TcpStream>;

fn with_result_acks(check: impl AsyncFnOnce(&ServerHandle, &Workspace, AckReader)) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let workspace = Arc::<Workspace>::default();
    let heartbeat = workspace.gate("heartbeat");
    fixture_with_install(
        true,
        workspace,
        |root, _| {
            install_candidate_with_env(
                root,
                false,
                "team-api3-ack",
                &format!("{}={address}", super::super::SIDEBAND),
            );
        },
        async move |server, _, workspace, _| {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let acks = AckReader::new(super::super::accept_sideband(&listener).await);
            observed(heartbeat)
                .await
                .reply
                .send(Reply::Default)
                .ok()
                .unwrap();
            check(server, workspace, acks).await;
        },
    );
}

async fn result_ack(acks: &mut AckReader, id: &OperationId) -> Value {
    use tokio::io::AsyncBufReadExt;

    let mut frame = String::new();
    tokio::time::timeout(budget(), acks.read_line(&mut frame))
        .await
        .unwrap()
        .unwrap();
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame["operation"], json!(id));
    frame["ack"].clone()
}

fn pause_deadline(
    worker: &crate::modules::registry::ActiveModule,
) -> (oneshot::Sender<()>, oneshot::Receiver<()>) {
    let (expire, expires) = oneshot::channel();
    let (elapsed, expired) = oneshot::channel();
    assert!(
        worker
            .team_client
            .probes
            .deadline
            .lock()
            .unwrap()
            .replace((elapsed, expires))
            .is_none()
    );
    (expire, expired)
}

async fn complete_backup(gate: oneshot::Receiver<Captured>) {
    observed(gate)
        .await
        .reply
        .send(Reply::Json(StatusCode::OK, json!({"backup":"fixture"})))
        .ok()
        .unwrap();
}

#[test]
fn api3_expired_results_reclaim_each_operation_in_the_same_generation() {
    with_result_acks(async |server, workspace, mut acks| {
        let (proxy, mut transfers) = intercept_results(server).await;
        let worker = active(server);
        for _ in 0..4 {
            let (receipt, complete) = worker.team_client.probes.pause();
            let (expire_forwarding, forwarding_elapsed) = pause_deadline(&worker);
            let gate = workspace.gate("backup");
            let (reply, id) = tokio::join!(post(server, "backup", json!({}), 503), async {
                complete_backup(gate).await;
                observed(receipt).await;
                expire_forwarding.send(()).unwrap();
                observed(forwarding_elapsed).await;
                let (expire_first, elapsed_first) = pause_deadline(&worker);
                complete.send(()).unwrap();
                let (operation_id, _first) = tokio::time::timeout(budget(), transfers.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let client = Arc::clone(&worker.team_client);
                tokio::task::spawn_blocking(move || {
                    crate::tests::websocket_capacity_contract::wait_for(
                        &emp_test_support::Deadline::after(emp_test_support::test_timeout(
                            std::time::Duration::from_secs(5),
                        )),
                        || client.probes.deadline.lock().unwrap().is_none(),
                    );
                })
                .await
                .unwrap();
                let (expire_second, elapsed_second) = pause_deadline(&worker);
                expire_first.send(()).unwrap();
                observed(elapsed_first).await;
                let (retried, _second) = tokio::time::timeout(budget(), transfers.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(retried, operation_id);
                expire_second.send(()).unwrap();
                observed(elapsed_second).await;
                let id = OperationId {
                    generation: worker.generation,
                    operation_id,
                };
                assert_eq!(result_ack(&mut acks, &id).await["error"]["code"], 410);
                id
            });
            assert_eq!(reply["error"]["code"], "module_timeout");
            assert_eq!(
                worker.team_client.operation_count(),
                0,
                "{}",
                id.operation_id
            );
        }
        proxy.abort();
    });
}

#[test]
fn api3_recovers_empty_and_mismatched_results_under_the_original_id() {
    with_result_acks(async |server, workspace, mut acks| {
        let (proxy, mut transfers) = intercept_results(server).await;
        let worker = active(server);
        let gate = workspace.gate("backup");
        let (reply, id) = tokio::join!(post(server, "backup", json!({}), 200), async {
            complete_backup(gate).await;
            let mut operation = None;
            for failure in [
                Response::new(Body::empty()),
                Response::builder()
                    .status(503)
                    .header(
                        header::CONTENT_LENGTH,
                        emp_modules::team_host::management_result_limit(true) + 1,
                    )
                    .body(Body::from_stream(futures_util::stream::pending::<
                        io::Result<Bytes>,
                    >()))
                    .unwrap(),
            ] {
                let (key, send) = tokio::time::timeout(budget(), transfers.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(&key, operation.get_or_insert_with(|| key.clone()));
                send.send(failure).ok().unwrap();
            }
            let (operation_id, send) = tokio::time::timeout(budget(), transfers.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(operation.as_ref(), Some(&operation_id));
            let saved = cached_result(&server.state, &worker, &operation_id).await;
            assert_eq!(saved.status(), 200);
            send.send(Response::new(Body::from(saved.read_all().await.unwrap())))
                .ok()
                .unwrap();
            OperationId {
                generation: worker.generation,
                operation_id,
            }
        });
        assert_eq!(reply["backup"], "fixture");
        assert_eq!(
            result_ack(&mut acks, &id).await.get("result"),
            Some(&Value::Null)
        );
        let state = server.state.clone();
        tokio::task::spawn_blocking(move || {
            crate::tests::websocket_capacity_contract::wait_for(
                &emp_test_support::Deadline::after(emp_test_support::test_timeout(
                    std::time::Duration::from_secs(5),
                )),
                || {
                    state
                        .backend
                        .transport
                        .runtime
                        .block_on(cached_result(&state, &worker, &id.operation_id))
                        .status()
                        == 404
                },
            );
        })
        .await
        .unwrap();
        assert_eq!(
            workspace
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|path| *path == "backup")
                .count(),
            1
        );
        proxy.abort();
    });
}

#[test]
fn api3_unreceived_timeout_retains_the_successful_terminal_until_reconciled() {
    with_result_acks(async |server, workspace, mut acks| {
        let (proxy, mut transfers) = intercept_results(server).await;
        let worker = active(server);
        let (receipt, complete) = worker.team_client.probes.pause();
        let operation = track_command(&worker);
        let gate = workspace.gate("backup");
        let client = open_command(server, "backup", json!({})).await;
        complete_backup(gate).await;
        observed(receipt).await;
        let operation = observed(operation).await;
        client.set_zero_linger().unwrap();
        drop(client);
        tokio::time::timeout(
            budget(),
            worker.team_client.wait_for_receiver_to_exit(&operation),
        )
        .await
        .unwrap();
        let (expire_first, elapsed_first) = pause_deadline(&worker);
        complete.send(()).unwrap();
        let (operation_id, _first) = tokio::time::timeout(budget(), transfers.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(operation_id, operation);
        expire_first.send(()).unwrap();
        observed(elapsed_first).await;
        let (retried, send) = tokio::time::timeout(budget(), transfers.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retried, operation_id);
        send.send(Response::new(Body::from(r#"{"backup":"fixture"}"#)))
            .ok()
            .unwrap();
        let id = OperationId {
            generation: worker.generation,
            operation_id,
        };
        assert_eq!(
            result_ack(&mut acks, &id).await.get("result"),
            Some(&Value::Null)
        );
        let registry = &server.state.backend.modules.registry;
        assert_eq!(
            registry.team_operation_terminal(&id),
            Some(Some((200, true)))
        );
        assert_eq!(registry.team_operation_terminal(&id), None);
        proxy.abort();
    });
}

async fn open_command(server: &ServerHandle, command: &str, body: Value) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;

    let address = server.local_addr();
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    let key = format!("X-EMP-Session: {}", server.session_token());
    client
        .write_all(&json_request(
            address.port(),
            &format!("/api/team/{command}"),
            &[&key],
            body.to_string().as_bytes(),
        ))
        .await
        .unwrap();
    client
}

pub(in crate::tests::module_process_contract) fn observe_ack(
    input: impl BufRead + Send + 'static,
    output: impl Write + Send + 'static,
    sideband: std::net::TcpStream,
) {
    struct Control<T> {
        io: T,
        pending: Arc<Mutex<HashMap<String, Value>>>,
    }

    impl<T: Write> Write for Control<T> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Ok(frame) = serde_json::from_slice::<Value>(bytes)
                && frame["method"] == COMPLETE_OPERATION
                && frame["params"]["result"]["kind"] == "data"
            {
                self.pending.lock().unwrap().insert(
                    frame["id"].as_str().unwrap().to_owned(),
                    frame["params"]["id"].clone(),
                );
            }
            self.io.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.io.flush()
        }
    }

    struct Input<T> {
        control: Control<T>,
        sideband: std::net::TcpStream,
    }

    impl<T: Read> Read for Input<T> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.control.io.read(bytes)
        }

        fn read_exact(&mut self, bytes: &mut [u8]) -> io::Result<()> {
            self.control.io.read_exact(bytes)?;
            let frame: Value = serde_json::from_slice(bytes)?;
            if let Some(id) = frame["id"].as_str()
                && let Some(operation) = self.control.pending.lock().unwrap().remove(id)
            {
                writeln!(
                    self.sideband,
                    "{}",
                    json!({"operation":operation,"ack":frame})
                )?;
            }
            Ok(())
        }
    }

    impl<T: BufRead> BufRead for Input<T> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            self.control.io.fill_buf()
        }

        fn consume(&mut self, bytes: usize) {
            self.control.io.consume(bytes);
        }
    }

    let pending = Arc::new(Mutex::new(HashMap::new()));
    emp_mod_team_api3::run(
        Input {
            control: Control {
                io: input,
                pending: pending.clone(),
            },
            sideband,
        },
        Control {
            io: output,
            pending,
        },
    )
    .unwrap();
}

#[test]
fn api3_receipt_after_the_caller_left_is_reconcilable_while_its_first_fetch_waits() {
    fixture(true, false, async |server, _, workspace, _| {
        let (proxy, mut transfers) = intercept_results(server).await;
        let worker = active(server);
        let operation = track_command(&worker);
        let gate = workspace.gate("backup");
        let client = open_command(server, "backup", json!({})).await;
        let backup = observed(gate).await;
        let operation = observed(operation).await;
        client.set_zero_linger().unwrap();
        drop(client);
        tokio::time::timeout(
            budget(),
            worker.team_client.wait_for_receiver_to_exit(&operation),
        )
        .await
        .unwrap();
        backup
            .reply
            .send(Reply::Json(StatusCode::OK, json!({"backup":"fixture"})))
            .ok()
            .unwrap();
        let (operation_id, blocked) = tokio::time::timeout(budget(), transfers.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(operation_id, operation);
        let id = OperationId {
            generation: worker.generation,
            operation_id,
        };
        let registry = &server.state.backend.modules.registry;
        assert_eq!(
            registry.team_operation_terminal(&id),
            Some(Some((200, true)))
        );
        assert_eq!(registry.team_operation_terminal(&id), None);
        drop(blocked);
        proxy.abort();
    });
}

#[test]
fn api3_disconnected_result_releases_its_generation_for_enable() {
    fixture(true, false, async |server, _, _, _| {
        let (proxy, mut transfers) = intercept_results(server).await;
        let worker = active(server);
        let (generation, connection) = (worker.generation, worker.connection.clone());
        let (reply, (id, blocked)) = tokio::join!(post(server, "backup", json!({}), 503), async {
            let (operation_id, blocked) = tokio::time::timeout(budget(), transfers.recv())
                .await
                .unwrap()
                .unwrap();
            connection.close();
            let id = OperationId {
                generation,
                operation_id,
            };
            (id, blocked)
        });
        assert_eq!(reply["error"]["code"], "module_unavailable");
        let registry = &server.state.backend.modules.registry;
        assert_eq!(
            worker.team_client.terminal(&id.operation_id),
            Some(Some((200, true)))
        );
        drop(worker);
        change_module(server, "team", "enable", 200).await;
        assert_ne!(active(server).generation, id.generation);
        assert_eq!(registry.team_operation_terminal(&id), None);
        drop(blocked);
        proxy.abort();
    });
}

#[test]
fn api3_result_timeout_resumes_the_original_operation_and_frees_its_cache() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let workspace = Arc::<Workspace>::default();
    let heartbeat = workspace.gate("heartbeat");
    fixture_with_install(
        true,
        workspace,
        |root, _| {
            install_candidate_with_env(
                root,
                false,
                "team-api3-ack",
                &format!("{}={address}", super::super::SIDEBAND),
            );
        },
        async move |server, _, workspace, _| {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let mut acks = BufReader::new(super::super::accept_sideband(&listener).await);
            observed(heartbeat)
                .await
                .reply
                .send(Reply::Default)
                .ok()
                .unwrap();
            let (proxy, mut transfers) = intercept_results(server).await;
            let worker = active(server);
            *server
                .state
                .backend
                .modules
                .registry
                .probes
                .team_forward_timeout
                .lock()
                .unwrap() = Some(budget());
            let gate = workspace.gate("backup");
            let command = post(server, "backup", json!({}), 503);
            tokio::pin!(command);
            let first_transfer = async {
                observed(gate)
                    .await
                    .reply
                    .send(Reply::Json(StatusCode::OK, json!({"backup":"fixture"})))
                    .ok()
                    .unwrap();
                transfers.recv().await.unwrap()
            };
            let (first, _blocked) = tokio::select! {
                transfer = first_transfer => transfer,
                _ = &mut command => panic!("backup returned before its result was requested"),
            };
            let cached = cached_result(&server.state, &worker, &first).await;
            assert_eq!(cached.status(), 200);
            let body = cached.read_all().await.unwrap();
            let (retried, send) = tokio::time::timeout(
                emp_test_support::test_timeout(std::time::Duration::from_secs(10)).duration(),
                transfers.recv(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(retried, first);
            assert_eq!(command.await["error"]["code"], "module_timeout");
            assert_eq!(
                server
                    .state
                    .backend
                    .modules
                    .registry
                    .team_operation_terminal(&OperationId {
                        generation: worker.generation,
                        operation_id: first.clone(),
                    }),
                Some(Some((200, true)))
            );
            send.send(Response::new(Body::from(body))).ok().unwrap();
            let mut frame = String::new();
            tokio::time::timeout(budget(), acks.read_line(&mut frame))
                .await
                .unwrap()
                .unwrap();
            let frame: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(frame["operation"]["operation_id"], first);
            assert_eq!(frame["operation"]["generation"], worker.generation);
            assert_eq!(frame["ack"].get("result"), Some(&Value::Null), "{frame}");
            assert!(frame["ack"].get("error").is_none(), "{frame}");
            let state = server.state.clone();
            tokio::task::spawn_blocking(move || {
                crate::tests::websocket_capacity_contract::wait_for(
                    &emp_test_support::Deadline::after(emp_test_support::test_timeout(
                        std::time::Duration::from_secs(5),
                    )),
                    || {
                        state
                            .backend
                            .transport
                            .runtime
                            .block_on(cached_result(&state, &worker, &first))
                            .status()
                            == 404
                    },
                );
            })
            .await
            .unwrap();
            assert_eq!(
                workspace
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|path| *path == "backup")
                    .count(),
                1
            );
            proxy.abort();
        },
    );
}

#[test]
fn api3_blocked_result_allows_other_management_commands() {
    fixture(true, false, async |server, _, workspace, base| {
        let (proxy, mut transfers) = intercept_results(server).await;
        let backup = workspace.gate("backup");
        let (body, ()) = tokio::join!(post(server, "backup", json!({}), 200), async {
            observed(backup)
                .await
                .reply
                .send(Reply::Json(StatusCode::OK, json!({"backup":"fixture"})))
                .ok()
                .unwrap();
            let (_, send) = tokio::time::timeout(budget(), transfers.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                post(
                    server,
                    "login",
                    json!({"base":base,"name":"parallel","password":"fixture"}),
                    200
                )
                .await["joined"],
                true
            );
            post(server, "overview", json!({}), 200).await;
            assert_eq!(
                post(server, "list_members", json!({}), 200).await["members"],
                json!([])
            );
            send.send(Response::new(Body::from(r#"{"backup":"fixture"}"#)))
                .ok()
                .unwrap();
        });
        assert_eq!(body["backup"], "fixture");
        proxy.abort();
    });
}

#[test]
fn api3_list_members_polling_does_not_retain_delivered_operations() {
    fixture(true, false, async |server, _, _, _| {
        let worker = active(server);
        let mut operations = Vec::new();
        for _ in 0..1000 {
            let operation = track_command(&worker);
            assert_eq!(
                post(server, "list_members", json!({}), 200).await["members"],
                json!([])
            );
            operations.push(observed(operation).await);
        }
        for operation in operations {
            assert_eq!(worker.team_client.terminal(&operation), None);
        }
    });
}

#[test]
fn api3_oversize_cached_result_is_fetched_only_once() {
    fixture(true, false, async |server, _, workspace, _| {
        let (proxy, mut transfers) = intercept_results(server).await;
        let worker = active(server);
        let size = emp_modules::team_host::management_result_limit(false)
            - br#"{"data":"","members":[]}"#.len();
        let members = json!({"members":[],"data":"x".repeat(size)});
        for _ in 0..4 {
            let gate = workspace.gate("members");
            let command = post(server, "list_members", json!({}), 503);
            tokio::pin!(command);
            let prime = async {
                observed(gate)
                    .await
                    .reply
                    .send(Reply::Json(StatusCode::OK, members.clone()))
                    .ok()
                    .unwrap();
                let (key, send) = tokio::time::timeout(budget(), transfers.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let cached = cached_result(&server.state, &active(server), &key).await;
                assert_eq!(cached.status(), 200);
                let bytes = cached.read_all().await.unwrap();
                assert!(bytes.len() > emp_modules::team_host::management_result_limit(false));
                send.send(Response::new(Body::from(bytes))).ok().unwrap();
            };
            tokio::select! {
                () = prime => {}
                _ = &mut command => panic!("command finished before its cached result"),
            }
            tokio::select! {
                reply = command => assert_eq!(reply["error"]["code"], "workspace_connection_failed"),
                _ = transfers.recv() => panic!("oversize body was fetched again"),
            }
            assert_eq!(worker.team_client.operation_count(), 0);
        }
        proxy.abort();
    });
}

#[test]
fn api3_oversize_reply_and_reclamation_share_the_operation_lock() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};

    fixture(true, false, async |server, _, workspace, _| {
        let (proxy, mut transfers) = intercept_results(server).await;
        let worker = active(server);
        let (written, reached) = oneshot::channel();
        let (release, resumed) = std::sync::mpsc::channel();
        server.state.lifecycle.test_hooks.observe_team_reply(
            "/api/team/list_members",
            b"workspace_connection_failed",
            move || {
                written.send(()).unwrap();
                let _ = resumed.recv();
            },
        );
        let members = workspace.gate("members");
        let mut client =
            tokio::io::BufReader::new(open_command(server, "list_members", json!({})).await);
        let size = emp_modules::team_host::management_result_limit(false)
            - br#"{"data":"","members":[]}"#.len();
        observed(members)
            .await
            .reply
            .send(Reply::Json(
                StatusCode::OK,
                json!({"members":[],"data":"x".repeat(size)}),
            ))
            .ok()
            .unwrap();
        let (operation, send) = tokio::time::timeout(budget(), transfers.recv())
            .await
            .unwrap()
            .unwrap();
        let cached = cached_result(&server.state, &worker, &operation).await;
        assert_eq!(cached.status(), 200);
        let bytes = cached.read_all().await.unwrap();
        assert!(bytes.len() > emp_modules::team_host::management_result_limit(false));
        send.send(Response::new(Body::from(bytes))).ok().unwrap();
        observed(reached).await;
        let response = tokio::time::timeout(budget(), async {
            let mut wire = String::new();
            while !wire.ends_with("\r\n\r\n") {
                assert_ne!(client.read_line(&mut wire).await.unwrap(), 0);
            }
            let length = wire
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            let mut wire = wire.into_bytes();
            let start = wire.len();
            wire.resize(start + length, 0);
            client.read_exact(&mut wire[start..]).await.unwrap();
            wire
        })
        .await
        .unwrap();
        assert_eq!(
            json_body(&response)["error"]["code"],
            "workspace_connection_failed"
        );
        assert_eq!(worker.team_client.unlocked_operation_count(), None);
        release.send(()).unwrap();
        assert_eq!(worker.team_client.operation_count(), 0);
        proxy.abort();
    });
}

#[test]
fn api3_unchanged_status_refresh_reads_a_concurrently_cleared_session() {
    fixture(true, false, async |server, _, workspace, _| {
        let identity_check = workspace.gate("status");
        let budget_check = workspace.gate("budget-status");
        let (refreshed, ()) = tokio::join!(post(server, "status", json!({}), 200), async {
            let identity = observed(identity_check).await;
            let (decision, ()) = tokio::join!(check_access(server, true), async {
                observed(budget_check)
                    .await
                    .reply
                    .send(Reply::Reject)
                    .ok()
                    .unwrap();
            });
            assert_eq!(decision["decision"], "deny");
            assert_eq!(status(server, 200).await["joined"], false);
            identity.reply.send(Reply::Default).ok().unwrap();
        });
        assert_eq!(refreshed["joined"], false);
    });
}

#[test]
fn api3_vps_unauthorized_clears_only_the_request_session() {
    fixture(true, false, async |server, _, workspace, base| {
        let old_budget = workspace.gate("budget-status");
        let (decision, ()) = tokio::join!(check_access(server, true), async {
            let old = observed(old_budget).await;
            assert_eq!(old.token.as_deref(), Some("old"));
            login(server, base, "new").await;
            old.reply.send(Reply::Reject).ok().unwrap();
        });
        assert_eq!(decision["error"]["code"], "workspace_permission_required");
        assert_eq!(status(server, 200).await["joined"], true);
        let new_budget = workspace.gate("budget-status");
        let (decision, ()) = tokio::join!(check_access(server, true), async {
            let current = observed(new_budget).await;
            assert_eq!(current.token.as_deref(), Some("new"));
            current.reply.send(Reply::Reject).ok().unwrap();
        });
        assert_eq!(decision["error"]["code"], "workspace_permission_required");
        assert_eq!(status(server, 200).await["joined"], false);
    });
}

#[test]
fn api3_budget_waits_for_its_initial_outbox_while_background_drains_new_usage() {
    fixture(true, false, async |server, _, workspace, _| {
        let expected = (0..100)
            .map(|index| queue(server, SCOPE, &format!("initial-{index}")))
            .collect::<Vec<_>>();
        let initial_tail = queue(server, SCOPE, "initial-tail");
        let first = workspace.gate("report");
        let second = workspace.gate("report");
        let late = workspace.gate("report");
        let (decision, late_id) = tokio::join!(check_access(server, true), async {
            let batch = observed(first).await;
            let ids = batch.body["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["id"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(ids, expected);
            let late_id = queue(server, SCOPE, "arrived-during-budget");
            crate::modules::host::usage_ready(&active(server));
            batch.reply.send(Reply::Default).ok().unwrap();
            let tail = observed(second).await;
            assert_eq!(tail.body["events"].as_array().unwrap().len(), 1);
            assert_eq!(tail.body["events"][0]["id"], initial_tail);
            tail.reply.send(Reply::Default).ok().unwrap();
            late_id
        });
        assert_eq!(decision["decision"], "allow");
        assert_eq!(decision["usage_attachment"]["scope"], SCOPE);
        let report = observed(late).await;
        assert_eq!(report.body["events"].as_array().unwrap().len(), 1);
        assert_eq!(report.body["events"][0]["id"], late_id);
        report.reply.send(Reply::Default).ok().unwrap();
    });
}

#[test]
fn api3_replays_lost_receipts_with_the_same_events_and_scope() {
    fixture(true, false, async |server, _, workspace, _| {
        let admitted = check_access(server, true).await;
        assert_eq!(admitted["decision"], "allow");
        let offline = workspace.gate("report");
        queue(server, SCOPE, "pending-after-vps-loss");
        queue(server, "other:member:device", "unrelated");
        let initial = outbox(server, SCOPE)[0].0.clone();
        let first = workspace.gate("report");
        let replay = workspace.gate("report");
        crate::modules::host::usage_ready(&active(server));
        let unavailable = observed(offline).await;
        assert_eq!(unavailable.body["events"][0]["id"], initial);
        crate::modules::host::usage_ready(&active(server));
        unavailable.reply.send(Reply::Offline).ok().unwrap();
        let report = observed(first).await;
        assert_eq!(report.body, unavailable.body);
        assert_eq!(report.body["events"][0]["id"], initial);
        crate::modules::host::usage_ready(&active(server));
        report.reply.send(Reply::Disconnect).ok().unwrap();
        let repeated = observed(replay).await;
        assert_eq!(repeated.body, report.body);
        let (decision, ()) = tokio::join!(check_access(server, true), async {
            repeated.reply.send(Reply::Default).ok().unwrap();
        });
        assert_eq!(decision["decision"], "allow");
        assert_eq!(workspace.charged.lock().unwrap().len(), 1);
        assert!(outbox(server, SCOPE).is_empty());
        assert_eq!(outbox(server, "other:member:device").len(), 1);
    });
}

#[test]
fn api3_disable_drains_the_active_writer_then_enable_starts_a_new_process() {
    fixture(true, false, async |server, root, workspace, _| {
        let writer = active(server);
        let generation = writer.generation;
        let view = host_call(server, &writer, STATE_READ, Value::Null).unwrap();
        let digest = running_digest(server);
        let report = workspace.gate("report");
        queue(server, SCOPE, "accepted-before-disable");
        crate::modules::host::usage_ready(&active(server));
        let report = observed(report).await;
        let (started, draining) = oneshot::channel();
        *server
            .state
            .backend
            .modules
            .registry
            .probes
            .team_drain_started
            .lock()
            .unwrap() = Some(started);
        let disable = change_module(server, "team", "disable", 200);
        tokio::pin!(disable);
        let close_and_release = async {
            observed(draining).await;
            status(server, 404).await;
            let competing = change_module(server, "team", "enable", 409).await;
            assert_eq!(competing["error"]["code"], "module_busy");
            assert_eq!(outbox(server, SCOPE).len(), 1);
            let mut profile = view["profile"].clone();
            profile["session"]["token"] = json!("late-write");
            let write = host_call(
                server,
                &writer,
                STATE_SAVE,
                json!({"expected_revision":view["revision"],"profile":profile}),
            );
            report.reply.send(Reply::Default).ok().unwrap();
            assert_eq!(write, Err("module_generation_stopping".into()));
        };
        tokio::select! {
            _ = &mut disable => panic!("Team was disabled while a report was still blocked"),
            () = close_and_release => {}
        }
        disable.await;
        assert!(outbox(server, SCOPE).is_empty());
        assert!(server.state.backend.modules.registry.get("team").is_none());
        let report_count = || {
            workspace
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|path| *path == "report")
                .count()
        };
        let reports_at_disable = report_count();
        queue(server, SCOPE, "queued-while-disabled");
        let policy = crate::modules::legacy_policy(&server.state);
        assert!(policy.refresh_access(&format!("team-{SHARE}")).is_err());
        assert!(policy.refresh_access("personal").is_ok());
        assert_eq!(report_count(), reports_at_disable);
        let resumed = workspace.gate("report");
        change_module(server, "team", "enable", 200).await;
        assert_ne!(active(server).generation, generation);
        assert_eq!(running_digest(server), digest);
        let pids = fs::read_to_string(root.join("api3-pids")).unwrap();
        let pids = pids.lines().collect::<Vec<_>>();
        assert_eq!(pids.len(), 2);
        assert_ne!(pids[0], pids[1]);
        let resumed = observed(resumed).await;
        assert_eq!(resumed.body["events"][0]["id"], outbox(server, SCOPE)[0].0);
        resumed.reply.send(Reply::Default).ok().unwrap();
    });
}

#[test]
fn api3_dual_record_cold_start_never_launches_the_api2_worker() {
    fixture(false, true, async |server, root, _, _| {
        assert!(
            crate::modules::legacy_runtime("team")
                .hold_for_test(&server.state.backend.modules)
                .is_none()
        );
        assert_eq!(status(server, 200).await["joined"], false);
        assert!(!root.join("api2-started").exists());
        assert!(server.has_worker("emp-team-usage"));
        assert!(!server.state.backend.modules.team_legacy_background());
    });
}

fn host_call(
    server: &ServerHandle,
    active: &crate::modules::registry::ActiveModule,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    use emp_modules::peer::{CallError, Handlers, Peer, Side};
    use std::io::{BufReader, pipe};
    let (host_input, module_output) = pipe().unwrap();
    let (module_input, host_output) = pipe().unwrap();
    let handlers = crate::modules::host::handlers(
        &server.state.backend.modules.registry,
        "team",
        &active.team_client,
    )
    .unwrap();
    let host = Peer::connect(
        Side::Host,
        BufReader::new(host_input),
        host_output,
        handlers,
    )
    .unwrap();
    let module = Peer::connect(
        Side::Module,
        BufReader::new(module_input),
        module_output,
        Handlers::default(),
    )
    .unwrap();
    let result = module.handle().call(method, params, budget());
    drop((module, host));
    result.map_err(|error| match error {
        CallError::Remote(error) => error.message,
        error => panic!("unexpected Team host call error {error:?}"),
    })
}

#[test]
fn api3_disable_restores_the_same_writer_on_save_or_drain_failure() {
    fixture(false, false, async |server, root, _, _| {
        use std::sync::atomic::Ordering;
        let original = active(server).generation;
        let digest = running_digest(server);
        let probes = &server.state.backend.modules.registry.probes;
        let path = root.join("state/modules/modules.json");
        let before = fs::read(&path).unwrap();
        probes
            .fail_after_install_save
            .store(true, Ordering::Release);
        change_module(server, "team", "disable", 409).await;
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(status(server, 200).await["joined"], false);
        assert_eq!(active(server).generation, original);

        probes.fail_after_team_drain.store(true, Ordering::Release);
        change_module(server, "team", "disable", 409).await;
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(status(server, 200).await["joined"], false);
        assert_eq!(active(server).generation, original);
        assert_eq!(running_digest(server), digest);
        assert_eq!(
            fs::read_to_string(root.join("api3-pids"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    });
}

#[test]
fn api3_hook_only_candidate_falls_back_to_api2_at_cold_start() {
    fixture_candidate(
        false,
        true,
        "team-hooks-only",
        Arc::default(),
        async |server, root, _, _| {
            assert_eq!(status(server, 200).await["joined"], false);
            assert!(root.join("api2-started").exists());
            assert!(server.has_worker("emp-team-usage"));
            assert!(server.state.backend.modules.registry.get("team").is_none());
        },
    );
}

#[test]
fn incompatible_team_contract_keeps_the_running_generation() {
    for defect in ["missing", "version", "hook", "route"] {
        fixture(false, false, async |server, root, _, _| {
            let old = active(server);
            let path = root.join("state/modules/modules.json");
            let original = fs::read(&path).unwrap();
            install_candidate_with_env(
                root,
                false,
                "team-host",
                &format!("EMP_TEST_TEAM_CONTRACT={defect}"),
            );
            let saved = &server.state.backend.modules.registry.saved;
            *saved.lock().unwrap() = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let failure = change_module(server, "team", "enable", 409).await;
            assert_eq!(failure["error"]["code"], "incompatible_module", "{defect}");
            assert!(Arc::ptr_eq(&active(server), &old), "{defect}");
            assert!(!*old.disconnected.borrow());
            assert_eq!(status(server, 200).await["joined"], false);
            fs::write(path, &original).unwrap();
            *saved.lock().unwrap() = serde_json::from_slice(&original).unwrap();
        });
    }
}

#[test]
fn cold_start_rejects_incompatible_team_contract_and_uses_recorded_fallback() {
    for (defect, previous) in [
        ("missing", true),
        ("version", false),
        ("hook", true),
        ("route", false),
    ] {
        fixture_with_install(
            false,
            Arc::default(),
            |root, _| {
                let path = root.join("state/modules/modules.json");
                install(root, false);
                let good: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                install_candidate_with_env(
                    root,
                    !previous,
                    "team-host",
                    &format!("EMP_TEST_TEAM_CONTRACT={defect}"),
                );
                if previous {
                    let mut saved: Value =
                        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    saved["team"]["by_host_api"]["3"]["previous"] =
                        good["team"]["by_host_api"]["3"]["artifact"].clone();
                    fs::write(path, saved.to_string()).unwrap();
                }
            },
            async |server, root, _, _| {
                let saved: Value = serde_json::from_slice(
                    &fs::read(root.join("state/modules/modules.json")).unwrap(),
                )
                .unwrap();
                if previous {
                    assert_eq!(
                        running_digest(server),
                        saved["team"]["by_host_api"]["3"]["previous"]["digest"]
                            .as_str()
                            .unwrap(),
                        "{defect}"
                    );
                } else {
                    assert!(root.join("api2-started").exists(), "{defect}");
                    assert!(server.state.backend.modules.registry.get("team").is_none());
                }
                assert_eq!(status(server, 200).await["joined"], false);
            },
        );
    }
}

#[test]
fn api3_login_can_replace_the_session_just_cleared_by_its_401() {
    fixture(true, false, async |server, _, workspace, base| {
        let old_budget = workspace.gate("budget-status");
        let pending_login = workspace.gate("login");
        let (cleared, committed) = oneshot::channel();
        let (decision, (), ()) = tokio::join!(
            async {
                let decision = check_access(server, true).await;
                cleared.send(()).unwrap();
                decision
            },
            login(server, base, "replacement"),
            async {
                let old = observed(old_budget).await;
                let replacement = observed(pending_login).await;
                old.reply.send(Reply::Reject).ok().unwrap();
                observed(committed).await;
                assert_eq!(status(server, 200).await["joined"], false);
                replacement.reply.send(Reply::Default).ok().unwrap();
            }
        );
        assert_eq!(decision["error"]["code"], "workspace_permission_required");
        let view = host_call(server, &active(server), STATE_READ, Value::Null).unwrap();
        assert_eq!(view["profile"]["session"]["token"], "replacement");
    });
}

#[test]
fn api3_late_login_cannot_overwrite_another_login_commit() {
    fixture(true, false, async |server, _, workspace, base| {
        let pending = workspace.gate("login");
        let body = json!({"base":base,"name":"late","password":"fixture"});
        let (reply, ()) = tokio::join!(post(server, "login", body, 409), async {
            let late = observed(pending).await;
            let view = host_call(server, &active(server), STATE_READ, Value::Null).unwrap();
            crate::modules::legacy_policy(&server.state).commit_team_login_for_test(LoginState {
                authorized_operation: String::new(),
                expected_revision: view["revision"].as_str().unwrap().into(),
                session: json!({"base":base,"token":"winner","identity":identity()}),
            });
            late.reply.send(Reply::Default).ok().unwrap();
        });
        assert_eq!(
            reply["error"]["code"],
            "workspace_profile_revision_conflict"
        );
        let view = host_call(server, &active(server), STATE_READ, Value::Null).unwrap();
        assert_eq!(view["profile"]["session"]["token"], "winner");
    });
}

#[test]
fn api3_old_401_does_not_clear_a_new_revision_with_the_same_token() {
    fixture(true, false, async |server, _, workspace, _| {
        let old_budget = workspace.gate("budget-status");
        let (decision, ()) = tokio::join!(check_access(server, true), async {
            let stale = observed(old_budget).await;
            assert_eq!(stale.token.as_deref(), Some("old"));
            let writer = active(server);
            let view = host_call(server, &writer, STATE_READ, Value::Null).unwrap();
            let mut profile = view["profile"].clone();
            profile["session"]["identity"]["workspace"]["name"] = json!("refreshed");
            host_call(
                server,
                &writer,
                STATE_SAVE,
                json!({"expected_revision":view["revision"],"profile":profile}),
            )
            .unwrap();
            stale.reply.send(Reply::Reject).ok().unwrap();
        });
        assert_eq!(decision["error"]["code"], "workspace_permission_required");
        assert_eq!(
            status(server, 200).await["identity"]["workspace"]["name"],
            "refreshed"
        );
    });
}

#[test]
fn api3_timed_out_queued_member_write_never_reaches_vps() {
    fixture(true, false, async |server, _, workspace, _| {
        let gate = workspace.gate("backup");
        let (_, ()) = tokio::join!(post(server, "backup", json!({}), 200), async {
            let backup = observed(gate).await;
            *server
                .state
                .backend
                .modules
                .registry
                .probes
                .team_forward_timeout
                .lock()
                .unwrap() = Some(std::time::Duration::from_millis(100));
            let error = post(
                server,
                "member_access",
                json!({"id":MEMBER,"sync":false}),
                503,
            )
            .await;
            assert_eq!(error["error"]["code"], "module_unavailable");
            backup.reply.send(Reply::Default).ok().unwrap();
        });
        post(server, "overview", json!({}), 200).await;
        assert!(
            !workspace
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|path| path == "member-access")
        );
    });
}

#[test]
fn api3_drain_wins_against_a_queued_member_write() {
    fixture(true, false, async |server, _, workspace, _| {
        let gate = workspace.gate("overview");
        tokio::join!(post(server, "overview", json!({}), 200), async {
            let first = observed(gate).await;
            let (queued, pending) = oneshot::channel();
            *active(server).team_client.probes.enqueued.lock().unwrap() = Some(queued);
            let second = post(server, "member_access", json!({"id":MEMBER}), 503);
            tokio::pin!(second);
            tokio::select! {
                _ = observed(pending) => {},
                _ = &mut second => panic!("command finished before it was queued"),
            }
            let (started, draining) = oneshot::channel();
            *server
                .state
                .backend
                .modules
                .registry
                .probes
                .team_drain_started
                .lock()
                .unwrap() = Some(started);
            let disable = change_module(server, "team", "disable", 200);
            tokio::pin!(disable);
            tokio::select! {
                () = observed(draining) => {},
                _ = &mut disable => panic!("retired before the started command finished"),
            };
            let result = tokio::time::timeout(budget(), second).await;
            let draining = post(server, "member_access", json!({"id":MEMBER}), 503).await;
            assert_eq!(draining["error"]["code"], "module_unavailable");
            first.reply.send(Reply::Default).ok().unwrap();
            disable.await;
            assert_eq!(result.unwrap()["error"]["code"], "module_unavailable");
            let disabled = post(server, "member_access", json!({"id":MEMBER}), 404).await;
            assert_eq!(disabled["error"]["code"], "module_disabled");
        });
        assert!(
            !workspace
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|path| path == "member-access")
        );
    });
}

fn track_command(worker: &crate::modules::registry::ActiveModule) -> oneshot::Receiver<String> {
    let (queued, operation) = oneshot::channel();
    *worker.team_client.probes.enqueued.lock().unwrap() = Some(queued);
    operation
}

fn assert_committed_receipt(server: &ServerHandle, root: &Path, generation: u64) {
    assert!(
        crate::tests::flushed_journal(root, &server.state)
            .iter()
            .any(|record| {
                record["event"] == "team_operation_completed"
                    && record["fields"]["generation"] == generation
                    && record["fields"]["via_http"] == false
            })
    );
}

#[test]
fn api3_committed_login_returns_the_receipt_after_the_inner_deadline() {
    fixture(false, false, async |server, root, _, base| {
        let profile = root.join("state/team-profile.json");
        let original = fs::read(&profile).unwrap();
        let worker = active(server);
        let (receipt, release) = active(server).team_client.probes.pause();
        let (expire, expires) = oneshot::channel();
        let (expired, elapsed) = oneshot::channel();
        *worker.team_client.probes.deadline.lock().unwrap() = Some((expired, expires));
        let command = post(
            server,
            "login",
            json!({"base":base,"name":"committed","password":"fixture"}),
            200,
        );
        let (reply, ()) = tokio::join!(command, async {
            tokio::time::timeout(budget(), receipt)
                .await
                .unwrap()
                .expect("login receipt");
            assert_ne!(fs::read(profile).unwrap(), original);
            expire.send(()).unwrap();
            tokio::time::timeout(budget(), elapsed)
                .await
                .unwrap()
                .expect("injected deadline");
            release.send(()).unwrap();
        });
        assert_eq!(
            reply,
            json!({"joined":true,"base":base,"identity":identity()})
        );
        assert_committed_receipt(server, root, worker.generation);
    });
}

#[test]
fn api3_management_completes_after_the_public_caller_disconnects() {
    fixture(false, false, async |server, root, workspace, base| {
        let profile = root.join("state/team-profile.json");
        let original = fs::read(&profile).unwrap();
        let gate = workspace.gate("login");
        let worker = active(server);
        let operation = track_command(&worker);
        let (receipt, release) = worker.team_client.probes.pause();
        let (writing, resume) = server
            .state
            .lifecycle
            .test_hooks
            .pause_response_write("/api/team/login", b"HTTP/1.1 200 OK");
        let client = open_command(
            server,
            "login",
            json!({"base":base,"name":"disconnected","password":"fixture"}),
        )
        .await;
        let operation = observed(operation).await;
        let login = observed(gate).await;
        login.reply.send(Reply::Default).ok().unwrap();
        observed(receipt).await;
        assert_management_admission_held(server);
        let claim = server.state.backend.modules.registry.claim("team").unwrap();
        let drain = claim.pause().unwrap();
        assert_eq!(drain.wait(std::time::Instant::now()), Err("module_busy"));
        drop((drain, claim));
        release.send(()).unwrap();
        observed(writing).await;
        let (finished, public_finished) = oneshot::channel();
        server
            .state
            .backend
            .diagnostics
            .journal
            .gate_next_event("http_request_completed", move || finished.send(()).unwrap());
        client.set_zero_linger().unwrap();
        drop(client);
        assert!(
            server
                .state
                .lifecycle
                .admission
                .quiesce(0, std::time::Duration::ZERO)
                .is_none()
        );
        resume.send(()).unwrap();
        observed(public_finished).await;
        change_module(server, "team", "disable", 200).await;
        assert_committed_receipt(server, root, worker.generation);
        assert!(
            crate::tests::flushed_journal(root, &server.state)
                .iter()
                .any(|record| {
                    record["event"] == "team_operation_completed"
                        && record["fields"]["operation_id"] == operation
                        && record["fields"]["status"] == 200
                })
        );
        let terminal = OperationId {
            generation: worker.generation,
            operation_id: operation,
        };
        let registry = &server.state.backend.modules.registry;
        assert_eq!(
            registry.team_operation_terminal(&terminal),
            Some(Some((200, false)))
        );
        assert_eq!(registry.team_operation_terminal(&terminal), None);
        assert_ne!(fs::read(profile).unwrap(), original);
        drop(worker);
        change_module(server, "team", "enable", 200).await;
    });
}

fn assert_management_admission_held(server: &ServerHandle) {
    let lifecycle = &server.state.lifecycle;
    assert!(
        lifecycle
            .admission
            .quiesce(0, std::time::Duration::ZERO)
            .is_none()
    );
    assert!(
        lifecycle
            .admission
            .quiesce_work(0, std::time::Duration::ZERO)
            .is_none()
    );
    assert!(lifecycle.updates().drain_blocked_for_test());
}

#[test]
fn api3_management_keeps_global_admission_after_reset_before_vps_reply() {
    fixture(false, false, async |server, root, workspace, base| {
        let profile = root.join("state/team-profile.json");
        let original = fs::read(&profile).ok();
        let worker = active(server);
        let operation = track_command(&worker);
        let login = workspace.gate("login");
        let (receipt, finish) = worker.team_client.probes.pause();
        let client = open_command(
            server,
            "login",
            json!({"base":base,"name":"before-vps","password":"fixture"}),
        )
        .await;
        let login = observed(login).await;
        let operation = observed(operation).await;
        let (finished, public_finished) = oneshot::channel();
        server
            .state
            .backend
            .diagnostics
            .journal
            .gate_next_event("http_request_completed", move || finished.send(()).unwrap());
        client.set_zero_linger().unwrap();
        drop(client);
        tokio::time::timeout(
            budget(),
            worker.team_client.wait_for_receiver_to_exit(&operation),
        )
        .await
        .unwrap();
        observed(public_finished).await;
        assert_management_admission_held(server);
        login.reply.send(Reply::Default).ok().unwrap();
        observed(receipt).await;
        assert_management_admission_held(server);
        let (logged, completed) = oneshot::channel();
        server
            .state
            .backend
            .diagnostics
            .journal
            .gate_next_event("team_operation_completed", move || logged.send(()).unwrap());
        finish.send(()).unwrap();
        observed(completed).await;
        let state = server.state.clone();
        tokio::task::spawn_blocking(move || {
            assert!(state.lifecycle.admission.quiesce(0, budget()).is_some());
        })
        .await
        .unwrap();
        assert_committed_receipt(server, root, worker.generation);
        let id = OperationId {
            generation: worker.generation,
            operation_id: operation,
        };
        assert_eq!(
            server
                .state
                .backend
                .modules
                .registry
                .team_operation_terminal(&id),
            Some(Some((200, false)))
        );
        assert_ne!(fs::read(&profile).ok(), original);
    });
}

#[test]
fn api3_management_replies_to_a_write_half_closed_client() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fixture(true, false, async |server, _, workspace, _| {
        let gate = workspace.gate("members");
        let mut client = open_command(server, "list_members", json!({})).await;
        let members = observed(gate).await;
        client.shutdown().await.unwrap();
        members.reply.send(Reply::Default).ok().unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(budget(), client.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        super::assert_status(&response, 200);
        assert_eq!(json_body(&response)["members"], json!([]));
    });
}

#[test]
fn api3_terminal_can_only_be_reconciled_after_a_failed_public_write() {
    with_result_acks(async |server, workspace, mut acks| {
        let (proxy, mut transfers) = intercept_results(server).await;
        let worker = active(server);
        let (writing, resume) = server
            .state
            .lifecycle
            .test_hooks
            .pause_response_write("/api/team/backup", b"HTTP/1.1 200 OK");
        let gate = workspace.gate("backup");
        let client = open_command(server, "backup", json!({})).await;
        complete_backup(gate).await;
        let (operation_id, send) = tokio::time::timeout(budget(), transfers.recv())
            .await
            .unwrap()
            .unwrap();
        let id = OperationId {
            generation: worker.generation,
            operation_id,
        };
        let registry = &server.state.backend.modules.registry;
        assert_eq!(registry.team_operation_terminal(&id), None);
        send.send(Response::new(Body::from(r#"{"backup":"fixture"}"#)))
            .ok()
            .unwrap();
        observed(writing).await;
        assert_eq!(
            result_ack(&mut acks, &id).await.get("result"),
            Some(&Value::Null)
        );
        assert_eq!(registry.team_operation_terminal(&id), None);
        let (finished, public_finished) = oneshot::channel();
        server
            .state
            .backend
            .diagnostics
            .journal
            .gate_next_event("http_request_completed", move || finished.send(()).unwrap());
        client.set_zero_linger().unwrap();
        drop(client);
        resume.send(()).unwrap();
        observed(public_finished).await;
        assert_eq!(
            registry.team_operation_terminal(&id),
            Some(Some((200, true)))
        );
        assert_eq!(registry.team_operation_terminal(&id), None);
        proxy.abort();
    });
}

#[test]
fn api3_business_failure_records_the_operation_status() {
    fixture(false, false, async |server, root, workspace, base| {
        let worker = active(server);
        let operation = track_command(&worker);
        let login = workspace.gate("login");
        let (reply, ()) = tokio::join!(
            post(
                server,
                "login",
                json!({"base":base,"name":"rejected","password":"fixture"}),
                401
            ),
            async {
                observed(login)
                    .await
                    .reply
                    .send(Reply::Reject)
                    .ok()
                    .unwrap()
            }
        );
        assert_eq!(reply["error"]["code"], "workspace_authentication_required");
        let operation = observed(operation).await;
        assert!(
            crate::tests::flushed_journal(root, &server.state)
                .iter()
                .any(|record| {
                    record["event"] == "team_operation_completed"
                        && record["fields"]["operation_id"] == operation
                        && record["fields"]["status"] == 401
                })
        );
        assert_eq!(worker.team_client.terminal(&operation), None);
    });
}

#[test]
fn api3_generation_disconnect_marks_a_committed_command_unconfirmed() {
    fixture(false, false, async |server, root, workspace, base| {
        let profile = root.join("state/team-profile.json");
        let original = fs::read(&profile).unwrap();
        let worker = active(server);
        let operation = track_command(&worker);
        let (receipt, release) = worker.team_client.probes.pause();
        let (generation, connection) = (worker.generation, worker.connection.clone());
        drop(worker);
        let (logged, unconfirmed) = oneshot::channel();
        let (result, committed) = tokio::join!(
            post(
                server,
                "login",
                json!({"base":base,"name":"unconfirmed","password":"fixture"}),
                503
            ),
            async {
                observed(receipt).await;
                server
                    .state
                    .backend
                    .diagnostics
                    .journal
                    .gate_next_event("team_operation_unconfirmed", move || {
                        logged.send(()).unwrap()
                    });
                let committed = fs::read(&profile).unwrap();
                assert_ne!(original, committed);
                connection.close();
                observed(unconfirmed).await;
                let _ = release.send(());
                committed
            }
        );
        assert_eq!(result["error"]["code"], "module_unavailable");
        let operation = observed(operation).await;
        let registry = &server.state.backend.modules.registry;
        let id = OperationId {
            generation,
            operation_id: operation,
        };
        assert_eq!(registry.team_operation_terminal(&id), Some(None));
        assert_eq!(registry.team_operation_terminal(&id), None);
        change_module(server, "team", "enable", 200).await;
        assert_eq!(fs::read(&profile).unwrap(), committed);
        assert_eq!(
            workspace
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|path| *path == "login")
                .count(),
            1
        );
    });
}

#[test]
fn api3_exhausted_foreground_budget_persists_and_pushes_one_notice() {
    let workspace = Arc::<Workspace>::default();
    workspace
        .exhausted
        .store(true, std::sync::atomic::Ordering::Release);
    let background = workspace.gate("status");
    let heartbeat = workspace.gate("heartbeat");
    fixture_candidate(
        true,
        false,
        "team-api3",
        workspace,
        async move |server, root, _, _| {
            let background = observed(background).await;
            assert!(outbox(server, SCOPE).is_empty());
            assert_eq!(get(server, "notices", 200).await, json!([]));

            let probes = &server.state.backend.modules.registry.probes;
            let (pushing, release) = super::pause(&probes.before_team_host_write);
            let (decision, ()) = tokio::join!(check_access(server, true), async {
                observed(pushing).await;
                release.send(()).unwrap();
            });
            assert_eq!(decision["error"]["code"], "workspace_budget_reached");
            let history = get(server, "notices", 200).await;
            assert_eq!(history.as_array().unwrap().len(), 1);
            assert_eq!(history[0]["reached"], true);
            assert_eq!(history[0]["used"], 100);
            assert!(root.join("state/team-budget-notices.json").is_file());

            background.reply.send(Reply::Default).ok().unwrap();
            observed(heartbeat)
                .await
                .reply
                .send(Reply::Default)
                .ok()
                .unwrap();
            assert_eq!(get(server, "notices", 200).await, history);
        },
    );
}

#[test]
fn api3_publish_without_account_uses_the_retained_subscription_and_still_requires_choice() {
    fixture(true, false, async |server, root, workspace, _| {
        let vault = &server.state.backend.configuration.vault;
        let mut accounts = Vec::new();
        for id in ["account-a", "account-b"] {
            let auth = root.join("accounts").join(id).join("auth.json.enc");
            let document = payload(id).subscription.unwrap().auth_document();
            vault.write_encrypted_json(&auth, &document).unwrap();
            accounts.push(json!({"id":id,"prefix":id,"name":id,"auth_file":auth}));
        }
        server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap()["accounts"] = json!(accounts);
        fs::write(root.join("auth.json"), br#"{"auth_mode":"apikey","OPENAI_API_KEY":"emp-local-fixture","emp_local_connection":true}"#).unwrap();
        let selection = post(server, "publish", json!({}), 409).await;
        assert_eq!(
            selection["error"]["code"],
            "workspace_subscription_selection_required"
        );
        post(server, "publish", json!({"account_id":"account-a"}), 200).await;
        let publish = workspace.gate("publish");
        let (reply, ()) = tokio::join!(post(server, "publish", json!({}), 200), async {
            let request = observed(publish).await;
            assert_eq!(
                request.body["payload"]["subscription"]["account_id"],
                "account-a"
            );
            request.reply.send(Reply::Default).ok().unwrap();
        });
        assert_eq!(reply["version"], 5);
    });
}

#[test]
fn api3_team_write_errors_match_api2() {
    fixture(false, false, async |server, _, workspace, base| {
        let signed_out = post(server, "missing", json!({}), 401).await;
        assert_eq!(signed_out["error"]["code"], "workspace_login_required");
        login(server, base, "old").await;
        for &(path, body, status, code) in crate::tests::TEAM_WRITE_VALIDATION_ERRORS {
            let reply = post(server, path, serde_json::from_str(body).unwrap(), status).await;
            assert_eq!(reply["error"]["code"], code, "{path}");
        }
        let malformed = workspace.gate("shares");
        let (reply, ()) = tokio::join!(post(server, "sync", json!({}), 502), async {
            observed(malformed).await.reply.send(Reply::Json(StatusCode::OK,
                json!({"workspace_id":WORKSPACE,"shares":[{"id":"invalid","version":1,"payload":payload("shared-account")}]}),
            )).ok().unwrap();
        });
        assert_eq!(reply["error"]["code"], "invalid_workspace_share");

        let overview = workspace.gate("overview");
        let (rejected, ()) = tokio::join!(post(server, "overview", json!({}), 401), async {
            observed(overview)
                .await
                .reply
                .send(Reply::Reject)
                .ok()
                .unwrap();
        });
        assert_eq!(
            rejected["error"]["code"],
            "workspace_authentication_required"
        );
        crate::server::http::tests::team_writes::assert_team_write_gate_errors(server).await;
    });
}

#[test]
fn api3_login_returns_committed_session_while_catalog_contribution_times_out() {
    fixture(false, false, async |server, root, _, base| {
        use crate::tests::native_api_contract::images::team_hooks::install_contract;
        let (entered, observing) = oneshot::channel();
        let entered = Mutex::new(Some(entered));
        let contributor = std::thread::scope(|threads| {
            threads
                .spawn(|| {
                    install_contract(
                        server,
                        root,
                        "catalog-fixture",
                        1,
                        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
                        json!({(HookPhase::ProjectCatalog.method()):"block"}),
                        move |event| {
                            if event["method"] == HookPhase::ProjectCatalog.method()
                                && let Some(entered) = entered.lock().unwrap().take()
                            {
                                entered.send(()).unwrap();
                            }
                            Ok(Value::Null)
                        },
                    )
                })
                .join()
                .unwrap()
        });
        let path = crate::services::catalog::generated_catalog_path(&server.state);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, br#"{"unpublished":true}"#).unwrap();

        login(server, base, "committed").await;
        assert_eq!(status(server, 200).await["joined"], true);
        assert_eq!(fs::read(&path).unwrap(), br#"{"unpublished":true}"#);

        let state = server.state.clone();
        let publication = tokio::task::spawn_blocking(move || {
            crate::services::catalog::publish_pending_for_test(&state)
        });
        observed(observing).await;
        assert!(publication.await.unwrap().is_err());
        contributor
            .connection()
            .call("module.release", Value::Null, budget())
            .unwrap();
        assert_eq!(fs::read(path).unwrap(), br#"{"unpublished":true}"#);
        let events = crate::tests::internal_events_contract::flushed_journal(root, &server.state);
        assert!(
            events
                .iter()
                .any(|event| event["event"] == "module_hook_failed"
                    && event["fields"]["phase"] == HookPhase::ProjectCatalog.method()
                    && event["fields"]["reason"] == "Timeout"),
            "{events:?}"
        );
    });
}

#[cfg(unix)]
#[test]
fn api3_login_catalog_is_published_by_the_background_worker() {
    fixture(false, false, async |server, _, _, base| {
        use crate::services::catalog;

        catalog::forget_pending_catalog_publication(&server.state);
        let path = catalog::generated_catalog_path(&server.state);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, br#"{"unpublished":true}"#).unwrap();
        let (entered, waiting) = oneshot::channel();
        *server
            .state
            .lifecycle
            .test_hooks
            .before_catalog_wait
            .lock()
            .unwrap() = Some(Box::new(move || entered.send(()).unwrap()));
        let state = server.state.clone();
        let worker = std::thread::spawn(move || catalog::run_refresh_worker(&state));
        let published = async {
            observed(waiting).await;
            assert_eq!(fs::read(&path).unwrap(), br#"{"unpublished":true}"#);
            login(server, base, "background-publication").await;
            server.state.catalog.wait_until_idle(budget())
        }
        .await;
        server.state.request_shutdown();
        catalog::stop_refresh_worker(&server.state);
        worker.join().unwrap();
        assert!(
            published,
            "catalog login publication exceeded the test deadline"
        );
        let published: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(published["models"].is_array(), "{published}");
    });
}

fn with_callback_host(
    configure: impl FnOnce(&mut emp_modules::peer::Handlers),
    check: impl AsyncFnOnce(&emp_modules::peer::PeerHandle, &Path, &Workspace),
) {
    use emp_modules::{
        peer::Handlers,
        team_host::{ACTIVATE, END_OPERATION, USAGE_TAIL},
    };

    let root = fixture_dir().unwrap();
    let workspace = Arc::<Workspace>::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .fallback(upstream)
            .with_state(workspace.clone());
        let vps = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        let mut handlers = Handlers::default();
        handlers.register(STATE_READ, move |_, _, _| {
            Ok(json!({
                "revision":"fixture","config_revision":"fixture","device":DEVICE,
                "recovery_required":false,"scope_ref":SCOPE,"english":true,
                "profile":{"session":{"base":base,"token":"fixture","identity":identity()},
                    "imported":{(format!("team-{SHARE}")):{
                        "workspace":WORKSPACE,"share":SHARE,"version":1,"available":true,
                        "expires_at":4_102_444_800_i64,
                    }}}
            }))
        });
        handlers.register(END_OPERATION, |_, _, _| Ok(Value::Null));
        handlers.register(USAGE_TAIL, |_, _, _| Ok(Value::Null));
        configure(&mut handlers);
        let (process, _) = super::ModuleProcess::start(
            super::fixture("team-api3"),
            root.path(),
            handlers,
            budget(),
            None,
        )
        .await
        .unwrap();
        let peer = process.connection();
        let notices = root.path().join("notices.json");
        peer.call(ACTIVATE, json!(notices), budget()).unwrap();
        check(&peer, &notices, workspace.as_ref()).await;
        process.stop().await.unwrap();
        vps.abort();
    });
}

#[test]
fn api3_background_retries_a_rejected_usage_lease_and_reports_the_event() {
    use emp_modules::{
        peer::ResponseError,
        team_host::{BEGIN_OPERATION, USAGE_ACK, USAGE_PENDING, USAGE_READY},
    };

    let (failed, rejected) = oneshot::channel();
    let (acked, receipt) = oneshot::channel();
    with_callback_host(
        |handlers| {
            let failed = Mutex::new(Some(failed));
            handlers.register(BEGIN_OPERATION, move |params, _, _| {
                if params["callback"] == "usage" {
                    if let Some(failed) = failed.lock().unwrap().take() {
                        failed.send(()).unwrap();
                        return Err(ResponseError {
                            code: 503,
                            message: "lease unavailable".into(),
                            data: None,
                        });
                    }
                    return Ok(json!("usage"));
                }
                Err(ResponseError {
                    code: 503,
                    message: "poll unavailable".into(),
                    data: None,
                })
            });
            let acked = Arc::new(Mutex::new(Some(acked)));
            let pending = acked.clone();
            handlers.register(USAGE_PENDING, move |params, _, _| {
                assert_eq!(params["lease"], "usage");
                assert_eq!(params["params"]["scope_ref"], SCOPE);
                let events = if pending.lock().unwrap().is_some() {
                    json!([{"id":"durable-event"}])
                } else {
                    json!([])
                };
                Ok(json!({"events":events}))
            });
            handlers.register(USAGE_ACK, move |params, _, _| {
                assert_eq!(params["params"]["scope_ref"], SCOPE);
                acked
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(params["params"]["event_ids"].clone())
                    .unwrap();
                Ok(Value::Null)
            });
        },
        async |peer, _, workspace| {
            let report = workspace.gate("report");
            peer.notify(USAGE_READY, Value::Null).unwrap();
            observed(rejected).await;
            peer.notify(USAGE_READY, Value::Null).unwrap();
            let sent = observed(report).await;
            assert_eq!(sent.body["events"], json!([{"id":"durable-event"}]));
            sent.reply.send(Reply::Default).ok().unwrap();
            assert_eq!(observed(receipt).await, json!(["durable-event"]));
        },
    );
}

#[test]
fn api3_budget_notice_is_retried_without_duplicate_history() {
    use emp_modules::{
        peer::ResponseError,
        team_host::{BEGIN_OPERATION, DISPLAY_NOTICE},
    };

    let pushes = Arc::new(Mutex::new(Vec::new()));
    let captured = pushes.clone();
    with_callback_host(
        |handlers| {
            handlers.register(BEGIN_OPERATION, |_, _, _| Ok(json!("usage")));
            handlers.register(DISPLAY_NOTICE, move |params, _, _| {
                let mut pushes = captured.lock().unwrap();
                pushes.push(params["params"].clone());
                if pushes.len() == 1 {
                    return Err(ResponseError {
                        code: 503,
                        message: "display unavailable".into(),
                        data: None,
                    });
                }
                Ok(Value::Null)
            });
        },
        async |peer, history, workspace| {
            workspace
                .exhausted
                .store(true, std::sync::atomic::Ordering::Release);
            let check = || budget_request(peer.clone(), true);
            assert_eq!(check().await["error"]["code"], "workspace_budget_reached");
            let first = fs::read(history).unwrap();
            let recorded: Value = serde_json::from_slice(&first).unwrap();
            assert_eq!(recorded.as_array().unwrap().len(), 1);
            assert_eq!(pushes.lock().unwrap().len(), 1);
            assert_eq!(check().await["error"]["code"], "workspace_budget_reached");
            {
                let pushes = pushes.lock().unwrap();
                assert_eq!(pushes.len(), 2);
                assert_eq!(pushes[0], pushes[1]);
                assert!(
                    pushes[0]["title"]
                        .as_str()
                        .is_some_and(|title| !title.is_empty())
                );
                assert_eq!(
                    pushes[0]["id"],
                    format!("team-budget-{WORKSPACE}-{MEMBER}-1-true")
                );
            }
            assert_eq!(check().await["error"]["code"], "workspace_budget_reached");
            assert_eq!(pushes.lock().unwrap().len(), 2);
            let mut displayed = recorded;
            displayed[0]["displayed"] = json!(true);
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(history).unwrap()).unwrap(),
                displayed
            );
        },
    );
}

const OTHER_MEMBER: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

fn exhaust_budget(workspace: &Workspace) {
    workspace
        .exhausted
        .store(true, std::sync::atomic::Ordering::Release);
}

fn notice_history(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(root.join("state/team-budget-notices.json")).unwrap()).unwrap()
}

#[test]
fn api3_failed_notice_does_not_follow_a_different_member() {
    fixture(true, false, async |server, root, workspace, base| {
        let probes = &server.state.backend.modules.registry.probes;
        probes
            .reject_next_notice
            .store(true, std::sync::atomic::Ordering::Release);
        exhaust_budget(workspace);
        assert_eq!(
            check_access(server, true).await["error"]["code"],
            "workspace_budget_reached"
        );
        assert_eq!(notice_history(root)[0]["displayed"], false);

        post(server, "logout", json!({}), 200).await;
        let login = workspace.gate("login");
        let mut other = identity();
        other["member"]["id"] = json!(OTHER_MEMBER);
        other["token"] = json!("other-member");
        tokio::join!(
            post(
                server,
                "login",
                json!({"base":base,"name":"other-member","password":"fixture"}),
                200
            ),
            async {
                observed(login)
                    .await
                    .reply
                    .send(Reply::Json(StatusCode::OK, other))
                    .ok()
                    .unwrap();
            }
        );
        let status = workspace.gate("status");
        let mut other = identity();
        other["member"]["id"] = json!(OTHER_MEMBER);
        let (synced, ()) = tokio::join!(post(server, "sync", json!({}), 200), async {
            observed(status)
                .await
                .reply
                .send(Reply::Json(StatusCode::OK, other))
                .ok()
                .unwrap();
        });
        assert_eq!(synced["synced"], 1);
        assert_eq!(
            check_access(server, true).await["error"]["code"],
            "workspace_budget_reached"
        );
        let history = notice_history(root);
        assert_eq!(history.as_array().unwrap().len(), 2);
        assert_eq!(history[0]["member"], MEMBER);
        assert_eq!(history[0]["displayed"], false);
        assert_eq!(history[1]["member"], OTHER_MEMBER);
        assert_eq!(history[1]["displayed"], true);
    });
}

#[test]
fn api3_failed_notice_is_restored_after_disable_and_enable() {
    fixture(true, false, async |server, root, workspace, _| {
        let probes = &server.state.backend.modules.registry.probes;
        probes
            .reject_next_notice
            .store(true, std::sync::atomic::Ordering::Release);
        exhaust_budget(workspace);
        assert_eq!(
            check_access(server, true).await["error"]["code"],
            "workspace_budget_reached"
        );
        let mut history = notice_history(root);
        assert_eq!(history[0]["displayed"], false);

        change_module(server, "team", "disable", 200).await;
        change_module(server, "team", "enable", 200).await;
        assert_eq!(
            check_access(server, true).await["error"]["code"],
            "workspace_budget_reached"
        );
        history[0]["displayed"] = json!(true);
        assert_eq!(notice_history(root), history);
    });
}

#[test]
fn api3_notice_is_displayed_once_when_core_receipt_is_lost() {
    fixture(true, false, async |server, root, workspace, _| {
        let probes = &server.state.backend.modules.registry.probes;
        let accepted = Arc::new(Mutex::new(Vec::new()));
        let observed = accepted.clone();
        *probes.notice_receipt.lock().unwrap() = Some(Box::new(move |displayed| {
            let mut attempts = observed.lock().unwrap();
            attempts.push(displayed);
            attempts.len() != 1
        }));
        exhaust_budget(workspace);
        assert_eq!(
            check_access(server, true).await["error"]["code"],
            "workspace_budget_reached"
        );
        assert_eq!(notice_history(root)[0]["displayed"], false);
        assert_eq!(
            check_access(server, true).await["error"]["code"],
            "workspace_budget_reached"
        );
        assert_eq!(notice_history(root)[0]["displayed"], true);
        assert_eq!(*accepted.lock().unwrap(), [true, false]);
    });
}

#[test]
fn team_notice_v1_round_trips_its_five_fields() {
    use emp_modules::team_host::DisplayNotice;
    let wire = json!({"id":"notice","workspace":WORKSPACE,"member":MEMBER,"title":"Budget","message":"Limit reached"});
    let notice: DisplayNotice = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(notice).unwrap(), wire);
    let mut extra = wire;
    extra["version"] = json!(1);
    assert!(serde_json::from_value::<DisplayNotice>(extra).is_err());
}

fn shared_access_facts() -> crate::modules::AccessFacts {
    let id = format!("team-{SHARE}");
    serde_json::from_value(json!({
        "caller":null,"operation":"search","route_source":"subscription_account","selected_account":id,
        "credential_source":{"id":id,"shared":true,"projected":false,"identity":null},
        "model":"fixture","forwarded_tier":null,"english":true
    })).unwrap()
}

#[test]
fn admitted_check_access_claims_its_parent_lease_during_drain() {
    fixture(true, false, async |server, _, _, _| {
        let worker = active(server);
        let (claiming, release) = worker.team_client.probes.pause_claim();
        let state = &server.state;
        let policy = crate::modules::legacy_policy(state);
        let hooks = policy.call_hooks(None, None);
        let context = crate::modules::AccessContext::default().with_hooks(&hooks);
        let check = policy.check_access(shared_access_facts(), context);
        tokio::pin!(check);
        tokio::select! {
            () = observed(claiming) => {}
            _ = &mut check => panic!("access returned before claiming its lease"),
        }
        let claim = state.backend.modules.registry.claim("team").unwrap();
        let drain = claim.pause().unwrap();
        assert_eq!(drain.wait(std::time::Instant::now()), Err("module_busy"));
        release.send(()).unwrap();
        assert!(check.await.unwrap().flatten().is_some());
        drain.wait(std::time::Instant::now()).unwrap();
    });
}

#[test]
fn disconnected_access_acks_only_its_dispatched_batch_and_allows_drain() {
    use crate::server::disconnect::{DisconnectMonitor, UpstreamCancel};

    fixture(true, false, async |server, _, workspace, _| {
        for index in 0..101 {
            queue(server, SCOPE, &format!("cancelled-batch-{index}"));
        }
        let first = workspace.gate("report");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let caller = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let mut cancel = UpstreamCancel::HttpPeer(DisconnectMonitor::start(&socket).unwrap());
        let headers = Default::default();
        let state = &server.state;
        let policy = crate::modules::legacy_policy(state);
        let hooks = policy.call_hooks(None, None);
        let context =
            crate::modules::AccessContext::new(&headers, Some(&mut cancel)).with_hooks(&hooks);
        let check = policy.check_access(shared_access_facts(), context);
        tokio::pin!(check);
        let sent = tokio::select! {
            sent = observed(first) => sent,
            _ = &mut check => panic!("access returned before its report"),
        };
        assert_eq!(sent.body["events"].as_array().unwrap().len(), 100);
        let connection = active(server).connection.clone();
        let state = state.clone();
        let (started, draining) = oneshot::channel();
        let drained = tokio::task::spawn_blocking(move || {
            let claim = state.backend.modules.registry.claim("team").unwrap();
            let drain = claim.pause().unwrap();
            started.send(()).unwrap();
            drain.wait(std::time::Instant::now() + budget()).unwrap();
            drain.finish();
        });
        observed(draining).await;
        drop(caller);
        assert_eq!(check.await.unwrap_err().status, 499);
        tokio::task::spawn_blocking(move || {
            connection
                .call(emp_modules::team_host::WRITER_PROBE, Value::Null, budget())
                .unwrap()
        })
        .await
        .unwrap();
        sent.reply.send(Reply::Default).ok().unwrap();
        drained.await.unwrap();
        assert_eq!(
            outbox(server, SCOPE)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            ["cancelled-batch-100"]
        );
        assert_eq!(workspace.charged.lock().unwrap().len(), 100);
    });
}

#[test]
fn cancelled_access_keeps_its_inherited_lease_through_usage_ack() {
    fixture(true, false, async |server, _, workspace, _| {
        let event = queue(server, SCOPE, "cancelled-access");
        let report = workspace.gate("report");
        let state = &server.state;
        let policy = crate::modules::legacy_policy(state);
        let hooks = policy.call_hooks(None, None);
        let context = crate::modules::AccessContext::default().with_hooks(&hooks);
        let check = policy.check_access(shared_access_facts(), context);
        tokio::pin!(check);
        let report = tokio::select! {
            report = observed(report) => report,
            _ = &mut check => panic!("access check returned before the usage report"),
        };
        hooks.operation.as_ref().unwrap().cancel();
        assert!(check.await.is_err());
        let state = state.clone();
        let (started, draining) = oneshot::channel();
        let drain = tokio::task::spawn_blocking(move || {
            let claim = state.backend.modules.registry.claim("team").unwrap();
            let drain = claim.pause().unwrap();
            assert_eq!(drain.wait(std::time::Instant::now()), Err("module_busy"));
            started.send(()).unwrap();
            drain.wait(std::time::Instant::now() + budget()).unwrap();
        });
        observed(draining).await;
        report.reply.send(Reply::Default).ok().unwrap();
        drain.await.unwrap();
        assert!(outbox(server, SCOPE).is_empty());
        assert_eq!(
            workspace
                .charged
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            [event]
        );
    });
}

#[test]
fn admitted_team_hook_can_read_its_profile_after_drain_starts() {
    fixture(true, false, async |server, _, workspace, _| {
        let report = workspace.gate("report");
        queue(server, SCOPE, "held-background-report");
        crate::modules::host::usage_ready(&active(server));
        let report = observed(report).await;
        let (projected, projection_ready) = oneshot::channel();
        let state = server.state.clone();
        let hook = tokio::task::spawn_blocking(move || {
            let hooks = crate::modules::legacy_policy(&state).call_hooks(None, None);
            let claim = state.backend.modules.registry.claim("team").unwrap();
            let mut drain = None;
            let projection = hooks
                .operation
                .unwrap()
                .dispatch(
                    HookPhase::ProjectAccounts,
                    || {
                        drain = Some(claim.pause().unwrap());
                        json!({"accounts":{}})
                    },
                    |_, projection: Value| Ok(Some(projection)),
                )
                .expect("the admitted hook can read during drain");
            assert!(projection.is_some());
            projected.send(()).unwrap();
            drain
                .unwrap()
                .wait(std::time::Instant::now() + budget())
                .unwrap();
        });
        observed(projection_ready).await;
        report.reply.send(Reply::Default).ok().unwrap();
        hook.await.unwrap();
    });
}

#[test]
fn api2_fallback_reads_notices_written_by_the_old_api3_generation() {
    fixture(true, true, async |server, root, workspace, _| {
        exhaust_budget(workspace);
        assert_eq!(
            check_access(server, true).await["error"]["code"],
            "workspace_budget_reached"
        );
        let api3 = get(server, "notices", 200).await;
        assert_eq!(api3.as_array().unwrap().len(), 1);
        change_module(server, "team", "disable", 200).await;
        let modules = root.join("state/modules");
        let saved: Value =
            serde_json::from_slice(&fs::read(modules.join("modules.json")).unwrap()).unwrap();
        let digest = saved["team"]["by_host_api"]["3"]["artifact"]["digest"]
            .as_str()
            .unwrap();
        fs::rename(
            modules.join(format!("team-{digest}")),
            modules.join("disabled-api3"),
        )
        .unwrap();
        change_module(server, "team", "enable", 200).await;
        assert_eq!(get(server, "notices", 200).await[0]["id"], api3[0]["id"]);
    });
}

#[test]
fn api2_fallback_keeps_the_notice_history_when_reloading_it_fails() {
    fixture(true, true, async |server, root, workspace, _| {
        exhaust_budget(workspace);
        check_access(server, true).await;
        let api3 = get(server, "notices", 200).await;
        change_module(server, "team", "disable", 200).await;
        let modules = root.join("state/modules");
        let saved: Value =
            serde_json::from_slice(&fs::read(modules.join("modules.json")).unwrap()).unwrap();
        let digest = saved["team"]["by_host_api"]["3"]["artifact"]["digest"]
            .as_str()
            .unwrap();
        fs::rename(
            modules.join(format!("team-{digest}")),
            modules.join("disabled-api3"),
        )
        .unwrap();
        let notices = root.join("state/team-budget-notices.json");
        let written = fs::read(&notices).unwrap();
        let parked = root.join("state/parked-notices.json");
        fs::rename(&notices, &parked).unwrap();
        fs::create_dir(&notices).unwrap();
        let refused = change_module(server, "team", "enable", 409).await;
        assert_eq!(refused["error"]["code"], "module_start_failed");
        fs::remove_dir(&notices).unwrap();
        fs::rename(&parked, &notices).unwrap();
        change_module(server, "team", "enable", 200).await;
        assert_eq!(fs::read(&notices).unwrap(), written);
        assert_eq!(get(server, "notices", 200).await, api3);
    });
}

#[test]
fn api3_started_management_keeps_its_generation_until_commit() {
    fixture(true, false, async |server, root, workspace, base| {
        let profile = root.join("state/team-profile.json");
        let installs = root.join("state/modules/modules.json");
        let original = fs::read(&profile).unwrap();
        let installed = fs::read(&installs).unwrap();
        let old = active(server);
        let gate = workspace.gate("login");
        let (receipt, release) = active(server).team_client.probes.pause();
        let login = post(
            server,
            "login",
            json!({"base":base,
            "name":"drained-login","password":"fixture"}),
            200,
        );
        let change = async {
            let vps = observed(gate).await;
            let (started, draining) = oneshot::channel();
            *server
                .state
                .backend
                .modules
                .registry
                .probes
                .team_drain_started
                .lock()
                .unwrap() = Some(started);
            let disable = change_module(server, "team", "disable", 200);
            tokio::pin!(disable);
            tokio::select! {
                biased;
                () = observed(draining) => {},
                _ = &mut disable => panic!("retired Team before its management command completed"),
            };
            let busy = change_module(server, "team", "enable", 409).await;
            assert_eq!(busy["error"]["code"], "module_busy");
            assert_eq!(fs::read(&profile).unwrap(), original);
            assert_eq!(fs::read(&installs).unwrap(), installed);
            vps.reply.send(Reply::Default).ok().unwrap();
            tokio::select! {
                () = observed(receipt) => {},
                _ = &mut disable => panic!("retired Team before recording its completion receipt"),
            };
            assert_eq!(fs::read(&installs).unwrap(), installed);
            release.send(()).unwrap();
            disable.await;
        };
        let (result, ()) = tokio::join!(login, change);
        assert_committed_receipt(server, root, old.generation);
        assert_eq!(result["joined"], true);
        assert_ne!(fs::read(&profile).unwrap(), original);
        assert!(server.state.backend.modules.registry.get("team").is_none());
        change_module(server, "team", "enable", 200).await;
        assert_ne!(active(server).generation, old.generation);
        assert_eq!(status(server, 200).await["joined"], true);
    });
}

#[test]
fn cold_start_save_failure_keeps_both_team_reporters_parked() {
    use crate::services::usage::UsageState;

    for api3 in [false, true] {
        fixture_with_install(
            true,
            Arc::default(),
            |root, base| {
                if api3 {
                    install_candidate_with_env(
                        root,
                        false,
                        "team-host",
                        &format!("EMP_TEST_USAGE_VPS={}", base.trim_start_matches("http://")),
                    );
                } else {
                    install_reporting_api2(root, base);
                }
                super::obstruct_install_save(root);
                UsageState::new(&root.join("state"), Arc::default()).ledger.record_completion(
                &json!({"route":"responses","attempts":1,"request_id":"cold","observation_id":"cold",
                    "upstream_model":"demo/model","team_usage":{"scope":SCOPE,"share":SHARE}}),
                2.0, 1.0, 2.0,
            ).unwrap();
            },
            async |server, _, workspace, _| {
                let modules = &server.state.backend.modules;
                assert_eq!(
                    modules.registry_error(),
                    Some("module_directory_unavailable")
                );
                assert!(
                    modules
                        .registry
                        .running(super::TEAM_MODULE)
                        .runtime
                        .is_some()
                );
                assert!(!modules.team_legacy_background());
                let (processed, pass) = oneshot::channel();
                *server
                    .state
                    .lifecycle
                    .test_hooks
                    .team_background
                    .lock()
                    .unwrap() = Some(processed);
                crate::modules::legacy_policy(&server.state)
                    .completion_recorded(&json!({"team_usage":{}}));
                assert!(!observed(pass).await);
                assert!(workspace.requests.lock().unwrap().is_empty());
                let pending = outbox(server, SCOPE);
                assert_eq!(pending.len(), 1);
                if api3 {
                    let team = active(server);
                    crate::modules::host::usage_ready(&team);
                    let result = tokio::task::spawn_blocking(move || {
                        team.connection
                            .call(super::team_host::READY, Value::Null, budget())
                            .unwrap()
                    })
                    .await
                    .unwrap();
                    assert_eq!(
                        result, false,
                        "the mod's own wakeup must not obtain a reporter"
                    );
                } else {
                    let state = server.state.clone();
                    let denied = tokio::task::spawn_blocking(move || {
                        let owner = crate::modules::AccessContext::default().budget_owner(&state);
                        crate::modules::legacy_policy(&state)
                            .subscription_budget(&format!("team-{SHARE}"), &owner, || None)
                            .unwrap_err()
                            .public_error(&state)
                    })
                    .await
                    .unwrap();
                    assert_eq!(denied.body["error"]["code"], "workspace_budget_unavailable");
                }
                assert!(workspace.requests.lock().unwrap().is_empty());
                assert_eq!(outbox(server, SCOPE), pending);
            },
        );
    }
}

fn install_reporting_api2(root: &Path, base: &str) {
    let budget = json!({"value":{"url":format!("{base}/workspace/v1/budget-status"),
                "method":"get","announcement_origin":null},"error":null});
    let report = json!({"url":format!("{base}/workspace/v1/report"),
                "method":"post","announcement_origin":null});
    let handler = format!(
        r#"
                while read -r line; do
                    case "$line" in
                        *'"action":"report"'*)
                            events=${{line#*\"events\":}}
                            printf '%s%s%s\n' '{{"value":{{"endpoint":{report},"report":{{"events":' "${{events%??}}" '}}}},"error":null}}'
                            ;;
                        *) printf '%s\n' '{budget}' ;;
                    esac
                done
            "#
    );
    super::install_worker_fixture(root, super::TEAM_MODULE, "panel", &handler);
}

#[test]
fn api2_frontend_budget_leases_the_writer_through_its_ack() {
    fixture_with_install(
        true,
        Arc::default(),
        install_reporting_api2,
        async |server, root, workspace, _| {
            crate::modules::legacy_policy(&server.state).isolate_team_for_test();
            queue(server, SCOPE, "queued-for-frontend-budget");
            let pending = outbox(server, SCOPE);
            let gate = workspace.gate("report");
            let state = server.state.clone();
            let budget = tokio::task::spawn_blocking(move || {
                let context = crate::modules::AccessContext::default();
                let owner = context.budget_owner(&state);
                crate::modules::legacy_policy(&state)
                    .subscription_budget(&format!("team-{SHARE}"), &owner, || None)
                    .is_ok()
            });
            let report = observed(gate).await;
            assert_eq!(report.body["events"][0]["id"], pending[0].0);
            let path = root.join("state/modules/modules.json");
            let before = fs::read(&path).unwrap();
            let (started, draining) = oneshot::channel();
            *server
                .state
                .backend
                .modules
                .registry
                .probes
                .team_drain_started
                .lock()
                .unwrap() = Some(started);
            let disable = change_module(server, "team", "disable", 200);
            tokio::pin!(disable);
            tokio::select! {
                biased;
                () = observed(draining) => {},
                _ = &mut disable => panic!("retired the API2 writer before the VPS receipt"),
            }
            let busy = change_module(server, "team", "enable", 409).await;
            assert_eq!(busy["error"]["code"], "module_busy");
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(outbox(server, SCOPE), pending);
            report.reply.send(Reply::Default).ok().unwrap();
            assert!(budget.await.unwrap());
            disable.await;
            assert!(outbox(server, SCOPE).is_empty());
            assert!(workspace.charged.lock().unwrap().contains(&pending[0].0));
        },
    );
}

#[test]
fn team_enable_rejects_history_damaged_after_core_start() {
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    install_candidate(root, false, "team-api3");
    let installs = root.join("state/modules/modules.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&installs).unwrap()).unwrap();
    saved["team"]["enabled"] = json!(false);
    fs::write(&installs, saved.to_string()).unwrap();
    let history = root.join("state/team-budget-notices.json");
    super::with_runtime_fixture(dir, async |server, _| {
        let damaged = b"{broken history";
        fs::write(&history, damaged).unwrap();
        let failed = super::change_module(server, "team", "enable", 409).await;
        assert_eq!(
            failed["error"]["code"],
            "workspace_local_storage_unavailable"
        );
        assert!(server.state.backend.modules.registry.get("team").is_none());
        assert_eq!(fs::read(&installs).unwrap(), saved.to_string().as_bytes());
        assert_eq!(fs::read(&history).unwrap(), damaged);
    });
}

#[test]
fn repeat_team_activation_rejects_the_call_before_reading_the_new_path() {
    fixture(false, false, async |server, root, _, _| {
        let new_path = root.join("unreadable-notices");
        fs::create_dir(&new_path).unwrap();
        let active = active(server);
        let reply =
            active
                .connection
                .call(emp_modules::team_host::ACTIVATE, json!(new_path), budget());
        assert!(matches!(reply,
            Err(emp_modules::peer::CallError::Remote(error))
                if error.code == -32602 && error.message == "Team already activated"
        ));
    });
}

#[test]
fn concurrent_team_activation_reports_invalid_params_for_the_losing_call() {
    use crate::modules::process::ModuleProcess;
    use emp_modules::{peer::Handlers, team_host::ACTIVATE};

    super::with_registry_server(async |_, root| {
        let first = super::test_fifo(root.join("first-notices"));
        let second = super::test_fifo(root.join("second-notices"));
        let (process, _) = ModuleProcess::start(
            super::fixture("team-api3"),
            root,
            Handlers::default(),
            budget(),
            None,
        )
        .await
        .unwrap();
        let peer = process.connection();
        let winner = peer.start_request(ACTIVATE, json!(first)).unwrap();
        let loser = peer.start_request(ACTIVATE, json!(second)).unwrap();
        let (mut first_writer, mut second_writer) = tokio::join!(
            super::wait_for_fifo_reader(first),
            super::wait_for_fifo_reader(second),
        );
        first_writer.write_all(b"[]").unwrap();
        drop(first_writer);
        assert_eq!(winner.wait(budget()).unwrap(), Value::Null);
        second_writer.write_all(b"[]").unwrap();
        drop(second_writer);
        assert!(matches!(loser.wait(budget()),
            Err(emp_modules::peer::CallError::Remote(error))
                if error.code == -32602 && error.message == "Team already activated"
        ));
        process.stop().await.unwrap();
    });
}
