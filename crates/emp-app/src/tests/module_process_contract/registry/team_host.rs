use super::{
    ServerHandle, budget, change_module, fixture_dir, observed, pause, with_runtime_fixture,
};
use crate::{
    modules::identity::{CallLease, Caller, CallerDelegation},
    server::connection::ForwardSignal,
    services::connection_admission::ConnectionAdmission,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use emp_modules::{
    peer::{CallError, Handlers, Peer, PeerHandle, Side},
    team_host::{
        CREDENTIALS_APPLY, CREDENTIALS_EXPORT, NATIVE_SHARE, STATE_READ, STATE_SAVE, SharePayload,
        SubscriptionSnapshot, USAGE_ACK, USAGE_PENDING, USAGE_READY,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader},
    path::{Path, PathBuf},
    sync::Mutex,
};
use tokio::sync::oneshot;

const WORKSPACE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MEMBER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SHARE: &str = "cccccccccccccccccccccccccccccccc";
const DEVICE: &str = "dddddddddddddddddddddddddddddddd";
const OTHER: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const PROFILE: &str = "state/team-profile.json";
const HOST_CALL: &str = "test.host_call";
const READY: &str = "test.ready";

pub(in crate::tests::module_process_contract) fn child(output: File) {
    let endpoint = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = endpoint.local_addr().unwrap().port();
    let (notice, ready) = std::sync::mpsc::channel();
    let ready = Mutex::new(ready);
    let mut handlers = Handlers::default();
    handlers.register("module.initialize", move |_, _, peer| {
        assert!(matches!(
            peer.call(STATE_READ, Value::Null, budget()),
            Err(CallError::Remote(error)) if error.message == "module_generation_inactive"
        ));
        Ok(json!({
            "manifest":{"id":"team","module_version":"3.1.0","host_api":{"major":3,"min_minor":0},"contributions":[]},
            "data_port": port
        }))
    });
    handlers.register(USAGE_READY, move |params, _, _| {
        notice.send(params).unwrap();
        Ok(Value::Null)
    });
    handlers.register(READY, move |_, _, _| {
        Ok(ready.lock().unwrap().recv_timeout(budget()).unwrap())
    });
    handlers.register(HOST_CALL, |mut request, _, peer| {
        let params = request["params"].take();
        Ok(
            match peer.call(request["method"].as_str().unwrap(), params, budget()) {
                Ok(value) => json!({"value":value}),
                Err(CallError::Remote(error)) => {
                    json!({"error":{"code":error.code,"message":error.message}})
                }
                Err(error) => panic!("Team host call: {error:?}"),
            },
        )
    });
    Peer::connect(Side::Module, BufReader::new(io::stdin()), output, handlers)
        .unwrap()
        .wait()
        .unwrap();
    drop(endpoint);
}

fn install(root: &Path) {
    let directory = root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let binary = std::env::current_exe().unwrap();
    let binary = binary.to_str().unwrap().replace('\'', "'\\''");
    let script = format!(
        "#!/bin/sh\nEMP_TEST_API3_HANDSHAKE=team-host exec '{binary}' --exact tests::module_process_contract::module_fixture --nocapture 3>&1 1>&2\n",
    );
    let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
    emp_test_support::write_executable(&directory.join(format!("team-{digest}")), &script);
    fs::write(directory.join("modules.json"), json!({
        "team":{"enabled":true,"versions":{},"by_host_api":{"3":{"artifact":{"digest":digest,"version":"3.1.0"}}}}
    }).to_string()).unwrap();
    let vault = emp_state::VaultStore::from_sources(None, &root.join("state/master.key")).unwrap();
    let profile = json!({
        "device":DEVICE,
        "session":{"base":"http://127.0.0.1:1","token":"fixture","identity":{
            "workspace":{"id":WORKSPACE},"member":{"id":MEMBER,"role":"team_admin","sync":true,"publish":true}
        }},
        "imported":{}
    });
    vault
        .write_encrypted_json(&root.join(PROFILE), &profile)
        .unwrap();
    fs::write(root.join("state/team-device-id"), DEVICE).unwrap();
    fs::write(
        root.join("config.json"),
        json!({"account_store_path":root.join("accounts")}).to_string(),
    )
    .unwrap();
}

fn fixture(check: impl AsyncFnOnce(&ServerHandle, &Path)) {
    let dir = fixture_dir().unwrap();
    install(dir.path());
    with_runtime_fixture(dir, check);
}

fn active(server: &ServerHandle) -> std::sync::Arc<crate::modules::registry::ActiveModule> {
    server.state.backend.modules.registry.get("team").unwrap()
}

async fn call(peer: &PeerHandle, method: &'static str, params: Value) -> Value {
    let peer = peer.clone();
    tokio::task::spawn_blocking(move || {
        peer.call(
            HOST_CALL,
            json!({"method":method,"params":params}),
            budget(),
        )
        .unwrap()
    })
    .await
    .unwrap()
}

async fn read(peer: &PeerHandle) -> Value {
    call(peer, STATE_READ, Value::Null).await["value"].clone()
}

fn error(reply: &Value, expected: &str) {
    assert_eq!(reply["error"]["message"], expected, "{reply}");
}

fn save(view: &Value, token: &str) -> Value {
    let mut profile = view["profile"].clone();
    profile["session"]["token"] = json!(token);
    json!({"expected_revision":view["revision"],"profile":profile})
}

fn payload(account: &str) -> SharePayload {
    let claims =
        json!({"exp":4_102_444_800_i64,"https://api.openai.com/auth":{"chatgpt_plan_type":"pro"}});
    SharePayload {
        provider: json!({"id":NATIVE_SHARE,"name":"Native","auth_mode":"codex_subscription"}),
        models: Vec::new(),
        subscription: Some(SubscriptionSnapshot {
            access_token: format!(
                "fixture.{}.fixture",
                URL_SAFE_NO_PAD.encode(claims.to_string())
            ),
            id_token: None,
            account_id: account.into(),
            expires_at: 4_102_444_800,
            plan: Some("pro".into()),
        }),
    }
}

fn upsert(request: &mut Value, share: &str, account: &str, version: u64) {
    let payload = payload(account);
    request["changes"].as_array_mut().unwrap().push(json!({
        "change":"upsert","share_ref":share,"version":version,"owner":format!("Owner {account}"),"payload":payload
    }));
}

fn apply(view: &Value) -> Value {
    json!({"expected_config":view["config_revision"],"expected_profile":view["revision"],
        "profile_update":{"session":view["profile"]["session"]},"changes":[]})
}

fn auth_path(root: &Path, share: &str) -> PathBuf {
    root.join(format!("accounts/team-{share}/auth.json.enc"))
}

#[test]
fn profile_save_compares_revision_and_requires_apply_for_shares() {
    fixture(async |server, root| {
        let peer = active(server).connection.clone();
        let first = read(&peer).await;
        let saved = call(&peer, STATE_SAVE, save(&first, "renamed")).await;
        let committed = fs::read(root.join(PROFILE)).unwrap();
        let second = read(&peer).await;
        assert_ne!(first["revision"], second["revision"]);
        assert_eq!(saved["value"], second["revision"]);
        assert_eq!(second["profile"]["session"]["token"], "renamed");
        error(
            &call(&peer, STATE_SAVE, save(&first, "stale")).await,
            "workspace_profile_revision_conflict",
        );
        let mut request = save(&second, "renamed");
        request["profile"]["imported"]["team-example"] = json!({
            "workspace":WORKSPACE,"share":SHARE,"version":1,"available":true
        });
        error(
            &call(&peer, STATE_SAVE, request).await,
            "workspace_shared_credentials_require_apply",
        );
        assert_eq!(fs::read(root.join(PROFILE)).unwrap(), committed);
    });
}

#[test]
fn shared_apply_rolls_back_config_credentials_and_profile() {
    fixture(async |server, root| {
        let peer = active(server).connection.clone();
        let mut first = apply(&read(&peer).await);
        upsert(&mut first, SHARE, "original", 1);
        assert_eq!(
            call(&peer, CREDENTIALS_APPLY, first).await["value"]["catalog_published"],
            true
        );
        let view = read(&peer).await;
        let auth = auth_path(root, SHARE);
        let paths = [
            root.join("config.json"),
            auth.clone(),
            auth.with_file_name("config.toml"),
            root.join(PROFILE),
            root.join("state/team-device-id"),
        ];
        let original = paths.each_ref().map(|path| fs::read(path).unwrap());
        let mut request = apply(&view);
        upsert(&mut request, SHARE, "changed", 2);
        upsert(&mut request, OTHER, "blocked", 1);
        let blocked = auth_path(root, OTHER).with_file_name("config.toml");
        fs::create_dir_all(&blocked).unwrap();
        error(
            &call(&peer, CREDENTIALS_APPLY, request.clone()).await,
            "workspace_local_storage_unavailable",
        );
        assert_eq!(
            paths.each_ref().map(|path| fs::read(path).unwrap()),
            original
        );
        assert_eq!(read(&peer).await, view);
        assert!(!auth_path(root, OTHER).exists());
        fs::remove_dir(&blocked).unwrap();
        let reply = call(&peer, CREDENTIALS_APPLY, request).await;
        let committed = read(&peer).await;
        assert_ne!(committed["revision"], view["revision"]);
        assert_eq!(reply["value"]["profile_revision"], committed["revision"]);
        assert_eq!(
            reply["value"]["config_revision"],
            committed["config_revision"]
        );
        assert_ne!(fs::read(&auth).unwrap(), original[1]);
        let mut stale_config = apply(&committed);
        stale_config["expected_config"] = view["config_revision"].clone();
        error(
            &call(&peer, CREDENTIALS_APPLY, stale_config).await,
            "workspace_config_revision_conflict",
        );
        let mut downgrade = apply(&committed);
        upsert(&mut downgrade, SHARE, "old", 1);
        error(
            &call(&peer, CREDENTIALS_APPLY, downgrade).await,
            "workspace_share_version_conflict",
        );
        change_module(server, "team", "disable", 200).await;
        assert!(auth.exists());
        change_module(server, "team", "uninstall", 200).await;
        assert!(!auth.exists());
        assert!(!root.join(PROFILE).exists());
        let installed: Value =
            serde_json::from_slice(&fs::read(root.join("state/modules/modules.json")).unwrap())
                .unwrap();
        assert!(installed.get("team").is_none());
    });
}

#[test]
fn shared_apply_rejects_paths_and_protects_personal_credentials() {
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    install(root);
    let vault = emp_state::VaultStore::from_sources(None, &root.join("state/master.key")).unwrap();
    let auth = auth_path(root, SHARE);
    let document = payload("personal").subscription.unwrap().auth_document();
    vault.write_encrypted_json(&auth, &document).unwrap();
    fs::write(root.join("config.json"), json!({
        "account_store_path":root.join("accounts"),"accounts":[{"id":format!("team-{SHARE}"),"prefix":"personal","auth_file":auth}]
    }).to_string()).unwrap();
    with_runtime_fixture(dir, async |server, root| {
        let peer = active(server).connection.clone();
        let mut request = apply(&read(&peer).await);
        let bytes = fs::read(&auth).unwrap();
        let profile = fs::read(root.join(PROFILE)).unwrap();
        let mut path = request.clone();
        upsert(&mut path, "../personal", "malicious", 1);
        error(
            &call(&peer, CREDENTIALS_APPLY, path).await,
            "invalid_workspace_request",
        );
        upsert(&mut request, SHARE, "malicious", 1);
        let mut explicit = request.clone();
        explicit["changes"][0]["auth_file"] = json!(auth);
        error(
            &call(&peer, CREDENTIALS_APPLY, explicit).await,
            "invalid_workspace_request",
        );
        error(
            &call(&peer, CREDENTIALS_APPLY, request).await,
            "workspace_share_collision",
        );
        assert_eq!(fs::read(&auth).unwrap(), bytes);
        assert_eq!(fs::read(root.join(PROFILE)).unwrap(), profile);
    });
}

#[test]
fn export_requires_a_live_publish_operation_and_rechecks_the_selection() {
    fixture(async |server, root| {
        let active = active(server);
        let peer = &active.connection;
        let callbacks = active
            .data_endpoint
            .as_ref()
            .unwrap()
            .callbacks
            .as_ref()
            .unwrap();
        let auth = payload("native").subscription.unwrap().auth_document();
        fs::write(root.join("auth.json"), auth.to_string()).unwrap();
        let admission = ConnectionAdmission::new(Default::default());
        let issue = |allowed| {
            let business = admission.acquire_request().unwrap();
            let lease = CallLease {
                connection: business.slot().clone(),
                work: server.state.lifecycle.updates().enter().unwrap().into(),
            };
            callbacks
                .issue(
                    CallerDelegation {
                        caller: Caller {
                            id: "local".into(),
                            name: "Local".into(),
                            used_device_key: false,
                        },
                        authorization: None,
                    },
                    lease,
                    ForwardSignal::open(),
                    allowed,
                    || business,
                )
                .unwrap()
                .unwrap()
        };
        let describe =
            |key: &str| json!({"authorized_operation":key,"selection":{"action":"describe"}});
        let unapproved = issue(false);
        error(
            &call(peer, CREDENTIALS_EXPORT, describe(&unapproved.key)).await,
            "workspace_publish_not_authorized",
        );
        let operation = issue(true);
        let described = call(peer, CREDENTIALS_EXPORT, describe(&operation.key)).await;
        assert_eq!(described["value"]["details"]["source"]["id"], Value::Null);
        assert_eq!(
            described["value"]["details"]["source"]["name"],
            "Native · Codex"
        );
        let select = |account_ref: Value| {
            json!({
                "authorized_operation":operation.key, "selection":{"action":"select","account_ref":account_ref}
            })
        };
        error(
            &call(peer, CREDENTIALS_EXPORT, select(json!("wrong-account"))).await,
            "workspace_subscription_selection_invalid",
        );
        let published = call(peer, CREDENTIALS_EXPORT, select(Value::Null)).await;
        assert_eq!(
            published["value"]["payload"]["subscription"]["account_id"],
            "native"
        );
        assert_eq!(
            published["value"]["payload"]["provider"]["id"],
            NATIVE_SHARE
        );
        let revoked = describe(&operation.key);
        drop(operation);
        error(
            &call(peer, CREDENTIALS_EXPORT, revoked).await,
            "workspace_publish_not_authorized",
        );
    });
}

fn queue(server: &ServerHandle, scope: &str, request: &str) -> String {
    let ledger = &server.state.backend.usage.ledger;
    ledger.record_completion(
        &json!({"route":"responses","attempts":1,"request_id":request,"upstream_model":"demo/model",
            "team_usage":{"scope":scope,"share":SHARE}}),
        2.0, 1.0, 2.0,
    ).unwrap();
    ledger.team_events(scope).unwrap().pop().unwrap().0
}

#[test]
fn outbox_preserves_event_ids_and_rejects_other_scopes() {
    fixture(async |server, _| {
        let peer = active(server).connection.clone();
        let ready = peer.clone();
        assert_eq!(
            tokio::task::spawn_blocking(move || ready.call(READY, Value::Null, budget()).unwrap())
                .await
                .unwrap(),
            Value::Null
        );
        let scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
        let other = format!("{WORKSPACE}:{OTHER}:{DEVICE}");
        let id = queue(server, &scope, "current-scope");
        let foreign_id = queue(server, &other, "foreign-scope");
        let view = read(&peer).await;
        let scope_ref = &view["scope_ref"];
        assert!(scope_ref.is_string());
        let pending = json!({"scope_ref":scope_ref});
        let batch = call(&peer, USAGE_PENDING, pending.clone()).await;
        let events = batch["value"]["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["id"], id);
        assert_eq!(call(&peer, USAGE_PENDING, pending.clone()).await, batch);
        error(
            &call(&peer, USAGE_PENDING, json!({"scope_ref":other})).await,
            "workspace_usage_scope_forbidden",
        );
        error(
            &call(
                &peer,
                USAGE_ACK,
                json!({"scope_ref":other,"event_ids":[&foreign_id]}),
            )
            .await,
            "workspace_usage_scope_forbidden",
        );
        assert_eq!(
            call(
                &peer,
                USAGE_ACK,
                json!({"scope_ref":scope_ref,"event_ids":[&id,&foreign_id]})
            )
            .await,
            json!({"value":null})
        );
        assert_eq!(
            call(&peer, USAGE_PENDING, pending).await["value"]["events"],
            json!([])
        );
        assert_eq!(
            server
                .state
                .backend
                .usage
                .ledger
                .team_events(&other)
                .unwrap()[0]
                .0,
            foreign_id
        );
        let mut forged = save(&view, "fixture");
        forged["profile"]["session"]["identity"]["member"]["id"] = json!(OTHER);
        error(
            &call(&peer, STATE_SAVE, forged).await,
            "workspace_profile_scope_forbidden",
        );
    });
}

#[test]
fn inactive_and_replaced_generations_cannot_write() {
    fixture(async |server, root| {
        let old = active(server);
        let process = old.take_process().unwrap();
        let scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
        let id = queue(server, &scope, "stale-generation");
        let bytes = fs::read(root.join(PROFILE)).unwrap();
        let view = read(&old.connection).await;
        let mut sync = apply(&view);
        upsert(&mut sync, SHARE, "new", 1);
        let calls = [
            (STATE_SAVE, save(&view, "stale")),
            (CREDENTIALS_APPLY, sync),
            (
                CREDENTIALS_EXPORT,
                json!({"authorized_operation":"old","selection":{"action":"select","account_ref":null}}),
            ),
            (
                USAGE_ACK,
                json!({"scope_ref":view["scope_ref"],"event_ids":[id]}),
            ),
        ];
        change_module(server, "team", "disable", 200).await;
        for (method, input) in &calls {
            error(
                &call(&old.connection, method, input.clone()).await,
                "module_generation_inactive",
            );
        }
        change_module(server, "team", "enable", 200).await;
        for (method, input) in calls {
            error(
                &call(&old.connection, method, input).await,
                "module_generation_inactive",
            );
        }
        assert_eq!(fs::read(root.join(PROFILE)).unwrap(), bytes);
        assert!(!auth_path(root, SHARE).exists());
        assert_eq!(
            server
                .state
                .backend
                .usage
                .ledger
                .team_events(&scope)
                .unwrap()[0]
                .0,
            id
        );
        process.stop().await.unwrap();
    });
}

#[test]
fn disable_waits_for_admitted_host_writes_and_rejects_new_ones() {
    fixture(async |server, root| {
        let active = active(server);
        let process = active.take_process().unwrap();
        let peer = &active.connection;
        let view = read(peer).await;
        let probes = &server.state.backend.modules.registry.probes;
        let (writing, release) = pause(&probes.before_team_host_write);
        let (contended, contention) = oneshot::channel();
        *probes.changes_contended.lock().unwrap() = Some(contended);
        let write = call(peer, STATE_SAVE, save(&view, "completed"));
        let disable = async {
            observed(writing).await;
            change_module(server, "team", "disable", 200).await
        };
        let during_stop = async {
            assert!(
                observed(contention).await,
                "disable must wait for the admitted write"
            );
            let reply = call(peer, STATE_SAVE, save(&view, "late")).await;
            release.send(()).unwrap();
            error(&reply, "module_generation_stopping");
        };
        let (reply, _, _) = tokio::join!(write, disable, during_stop);
        assert!(reply["value"].is_string(), "{reply}");
        let profile = server
            .state
            .backend
            .configuration
            .vault
            .read_encrypted_json(&root.join(PROFILE))
            .unwrap();
        assert_eq!(profile["session"]["token"], "completed");
        process.stop().await.unwrap();
    });
}
