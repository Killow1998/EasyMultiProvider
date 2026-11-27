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
use emp_modules::manifest::HookPhase;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs,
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
    let budget = json!({"day":1,"used":0,"limit":null});
    let (status, body) = match (action, path) {
        (Reply::Disconnect | Reply::Offline, _) => {
            return Response::new(Body::from_stream(futures_util::stream::once(async {
                Err::<Bytes, _>(std::io::Error::other("lost receipt"))
            })));
        }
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
        (_, "heartbeat" | "logout") => (StatusCode::OK, json!({})),
        _ => panic!("unexpected VPS request {path}"),
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn install(root: &Path, dual: bool) {
    let directory = root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let settings = directory.join("modules.json");
    let mut installs = if dual {
        let marker = root.join("api2-started");
        super::install_worker_fixture(
            root,
            super::TEAM_MODULE,
            "panel",
            &format!(
                "touch '{}'; while read -r line; do :; done",
                marker.display()
            ),
        );
        serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap()
    } else {
        json!({"team":{"enabled":true,"versions":{}}})
    };
    let executable = std::env::current_exe().unwrap();
    let executable = executable.to_str().unwrap().replace('\'', "'\\''");
    let marker = root.join("api3-pids");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$$\" >> '{}'\nEMP_TEST_API3_HANDSHAKE=team-api3 exec '{executable}' --exact tests::module_process_contract::module_fixture --nocapture 3>&1 1>&2\n",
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
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    install(root, dual);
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
    let workspace = Arc::new(Workspace::default());
    let heartbeat = joined.then(|| workspace.gate("heartbeat"));
    with_runtime_fixture(dir, async |server, root| {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let router = Router::new()
            .fallback(upstream)
            .with_state(workspace.clone());
        let vps = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        if let Some(heartbeat) = heartbeat {
            observed(heartbeat)
                .await
                .reply
                .send(Reply::Default)
                .ok()
                .unwrap();
        }
        check(server, root, workspace.as_ref(), &base).await;
        vps.abort();
    });
}

fn active(server: &ServerHandle) -> Arc<crate::modules::registry::ActiveModule> {
    server.state.backend.modules.registry.get("team").unwrap()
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
    let address = server.local_addr();
    let key = format!("X-EMP-Session: {}", server.session_token());
    let wire = request(address.port(), "GET", "/api/team/status", &[&key], b"");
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

async fn check_access(server: &ServerHandle, shared: bool) -> Value {
    let peer = active(server).connection.clone();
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

fn queue(server: &ServerHandle, scope: &str, request: &str) {
    server.state.backend.usage.ledger.record_completion(
        &json!({"route":"responses","attempts":1,"request_id":request,"upstream_model":"demo/model",
            "team_usage":{"scope":scope,"share":SHARE}}), 2.0, 1.0, 2.0,
    ).unwrap();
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
        assert_eq!(
            post(server, "sync", json!({}), 200).await,
            json!({"synced":0,"unchanged":1,"skipped_native":0})
        );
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
    fixture(true, false, async |server, _, _, _| {
        let reply = post(server, "backup", json!({}), 200).await;
        assert_eq!(reply["backup"].as_str().unwrap().len(), 17 * 1024 * 1024);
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
        for index in 0..101 {
            queue(server, SCOPE, &format!("initial-{index}"));
        }
        let first = workspace.gate("report");
        let second = workspace.gate("report");
        let late = workspace.gate("report");
        let (decision, ()) = tokio::join!(check_access(server, true), async {
            let batch = observed(first).await;
            let ids = batch.body["events"].as_array().unwrap();
            assert_eq!(ids.len(), 100);
            queue(server, SCOPE, "arrived-during-budget");
            crate::modules::host::usage_ready(&active(server));
            batch.reply.send(Reply::Default).ok().unwrap();
            let tail = observed(second).await;
            assert_eq!(tail.body["events"].as_array().unwrap().len(), 1);
            assert!(!ids.contains(&tail.body["events"][0]));
            tail.reply.send(Reply::Default).ok().unwrap();
        });
        assert_eq!(decision["decision"], "allow");
        assert_eq!(decision["usage_attachment"]["scope"], SCOPE);
        let report = observed(late).await;
        assert_eq!(report.body["events"].as_array().unwrap().len(), 1);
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
        let generation = active(server).generation;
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
            assert_eq!(outbox(server, SCOPE).len(), 1);
            report.reply.send(Reply::Default).ok().unwrap();
        };
        tokio::select! {
            _ = &mut disable => panic!("Team was disabled while a report was still blocked"),
            () = close_and_release => {}
        }
        disable.await;
        assert!(outbox(server, SCOPE).is_empty());
        assert!(server.state.backend.modules.registry.get("team").is_none());
        let charged = workspace.charged.lock().unwrap().len();
        queue(server, SCOPE, "queued-while-disabled");
        let policy = crate::modules::legacy_policy(&server.state);
        assert!(policy.refresh_access(&format!("team-{SHARE}")).is_err());
        assert!(policy.refresh_access("personal").is_ok());
        assert_eq!(workspace.charged.lock().unwrap().len(), charged);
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
        assert!(!server.has_worker("emp-team-usage"));
    });
}
