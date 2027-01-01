use super::{
    ServerHandle, budget, change_module, fixture_dir, observed, pause, with_runtime_fixture,
};
use crate::{
    modules::{
        callbacks::OperationRef,
        identity::{CallLease, Caller, CallerDelegation},
    },
    server::connection::ForwardSignal,
    services::connection_admission::ConnectionAdmission,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use emp_modules::{
    handshake::Initialize,
    manifest::HookPhase,
    peer::{CallError, Handlers, Peer, PeerHandle, ResponseError, Side},
    team_host::{
        ACTIVATE, BEGIN_OPERATION, COMMAND_ROUTE, CREDENTIALS_APPLY, CREDENTIALS_EXPORT, DRAIN,
        END_OPERATION, LoginState, NATIVE_SHARE, NOTICES_ROUTE, STATE_CLEAR, STATE_READ,
        STATE_SAVE, STATUS_ROUTE, SharePayload, SubscriptionSnapshot, USAGE_ACK, USAGE_PENDING,
        USAGE_READY, USAGE_TAIL,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::oneshot;

const WORKSPACE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MEMBER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SHARE: &str = "cccccccccccccccccccccccccccccccc";
const DEVICE: &str = "dddddddddddddddddddddddddddddddd";
const OTHER: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const PROFILE: &str = "state/team-profile.json";
const HOST_CALL: &str = "test.host_call";
const CANCEL_HOST_CALL: &str = "test.cancel_host_call";
pub(super) const READY: &str = "test.ready";

pub(in crate::tests::module_process_contract) fn child(output: File) {
    let endpoint = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = endpoint.local_addr().unwrap().port();
    let (notice, ready) = std::sync::mpsc::channel();
    let ready = Mutex::new(ready);
    let mut handlers = Handlers::default();
    handlers.register("module.initialize", move |params, _, peer| {
        let initialize: Initialize = serde_json::from_value(params).unwrap();
        if std::env::var_os("EMP_TEST_PROBE_STATE").is_some() {
            let _ = fs::write(initialize.state_dir.join("probe-write"), b"probe");
        }
        if std::env::var_os(super::super::SIDEBAND).is_some() {
            let mut side = emp_test_support::Deadline::after(emp_test_support::test_timeout(std::time::Duration::from_secs(5)))
                .io(super::super::sideband());
            writeln!(side, "{} {}", initialize.callback_port.unwrap(), initialize.core_bearer).unwrap();
            side.read_exact(&mut [0]).unwrap();
        }
        assert!(matches!(
            peer.call(STATE_READ, Value::Null, budget()),
            Err(CallError::Remote(error)) if error.message == "module_generation_inactive"
        ));
        let mut response = json!({
            "manifest":{"id":"team","module_version":"3.1.0","host_api":{"major":3,"min_minor":0},
                "capabilities":{"lifecycle":1,"team_operations":2,"team_notice":1},"contributions":[
                {"type":"hook","phase":"project_accounts"},
                {"type":"hook","phase":"check_access"},
                {"type":"hook","phase":"project_catalog"},
                {"type":"http_route","id":STATUS_ROUTE,"path":"/status","method":"GET","auth":"management"},
                {"type":"http_route","id":NOTICES_ROUTE,"path":"/notices","method":"GET","auth":"management"},
                {"type":"http_route","id":COMMAND_ROUTE,"path":"/command","method":"POST","auth":"management"}
            ]},
            "data_port": port
        });
        let manifest = &mut response["manifest"];
        match std::env::var("EMP_TEST_TEAM_CONTRACT").as_deref() {
            Ok("missing") => { manifest["capabilities"].as_object_mut().unwrap().remove("team_operations"); }
            Ok("version") => manifest["capabilities"]["team_operations"] = json!(1),
            Ok("hook") => { manifest["contributions"].as_array_mut().unwrap().remove(1); }
            Ok("route") => { manifest["contributions"].as_array_mut().unwrap().pop(); }
            _ => {}
        }
        Ok(response)
    });
    for hook in [
        HookPhase::ProjectAccounts,
        HookPhase::CheckAccess,
        HookPhase::ProjectCatalog,
    ] {
        handlers.register(hook.method(), |_, _, _| Ok(json!({"status":"declined"})));
    }
    handlers.register(emp_modules::team_host::WRITER_PROBE, |_, _, _| {
        Ok(Value::Null)
    });
    handlers.register(ACTIVATE, |_, _, peer| {
        assert!(matches!(
            peer.call(STATE_SAVE, Value::Null, budget()),
            Err(CallError::Remote(error)) if error.message == "module_generation_inactive"
        ));
        if std::env::var_os(super::super::SIDEBAND).is_some() {
            let mut response = [0];
            emp_test_support::Deadline::after(emp_test_support::test_timeout(
                std::time::Duration::from_secs(5),
            ))
            .io(super::super::sideband())
            .read_exact(&mut response)
            .unwrap();
            if response == [b'f'] {
                return Err(ResponseError {
                    code: 500,
                    message: "fixture activation failed".into(),
                    data: None,
                });
            }
        }
        Ok(Value::Null)
    });
    handlers.register(DRAIN, |_, _, _| Ok(Value::Null));
    handlers.register(USAGE_READY, move |params, _, peer| {
        let params = if std::env::var_os("EMP_TEST_USAGE_VPS").is_some() {
            json!(report_fixture_usage(peer))
        } else {
            params
        };
        notice.send(params).unwrap();
        Ok(Value::Null)
    });
    let notified = Arc::new(AtomicBool::new(false));
    let inspecting = notified.clone();
    handlers.register(READY, move |params, _, _| {
        if params == "inspect" {
            let sent = inspecting.load(Ordering::Acquire);
            if sent {
                ready.lock().unwrap().recv_timeout(budget()).unwrap();
            }
            return Ok(json!(sent));
        }
        Ok(ready.lock().unwrap().recv_timeout(budget()).unwrap())
    });
    handlers.register(CANCEL_HOST_CALL, |id, _, peer| {
        peer.notify("$/cancelRequest", json!({"id":id})).unwrap();
        Ok(Value::Null)
    });
    handlers.register(HOST_CALL, |mut request, _, peer| {
        let params = request["params"].take();
        let method = request["method"].as_str().unwrap();
        let reply = if request["wait_for_reply"] == true {
            peer.start_request(method, params)
                .and_then(|pending| pending.wait_until(None))
        } else {
            peer.call(method, params, budget())
        };
        Ok(match reply {
            Ok(value) => json!({"value":value}),
            Err(CallError::Remote(error)) => {
                json!({"error":{"code":error.code,"message":error.message}})
            }
            Err(error) => panic!("Team host call: {error:?}"),
        })
    });
    Peer::connect_observing_frames(
        Side::Module,
        BufReader::new(io::stdin()),
        output,
        handlers,
        move |message, _| {
            if serde_json::to_value(message).unwrap()["method"] == USAGE_READY {
                notified.store(true, Ordering::Release);
            }
        },
    )
    .unwrap()
    .wait()
    .unwrap();
    drop(endpoint);
}

fn report_fixture_usage(peer: &PeerHandle) -> bool {
    let lease = match peer.call(BEGIN_OPERATION, json!({"callback":"usage"}), budget()) {
        Ok(lease) => lease,
        Err(CallError::Remote(error)) if error.message == "module_generation_inactive" => {
            return false;
        }
        Err(error) => panic!("report admission: {error:?}"),
    };
    let call = |method, params| {
        peer.call(method, json!({"lease":lease,"params":params}), budget())
            .unwrap()
    };
    let profile = call(STATE_READ, Value::Null);
    let scope = &profile["scope_ref"];
    let pending = call(USAGE_PENDING, json!({"scope_ref":scope}));
    let deadline = emp_test_support::Deadline::after(emp_test_support::test_timeout(
        std::time::Duration::from_secs(5),
    ));
    let address = std::env::var("EMP_TEST_USAGE_VPS")
        .unwrap()
        .parse()
        .unwrap();
    let mut stream = deadline.io(deadline.connect(address).unwrap());
    let payload = pending.to_string();
    write!(stream, "POST /workspace/v1/report HTTP/1.1\r\nHost: {address}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    let ids: Vec<_> = pending["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| &event["id"])
        .collect();
    call(USAGE_ACK, json!({"scope_ref":scope,"event_ids":ids}));
    peer.notify(END_OPERATION, lease).unwrap();
    true
}

pub(in crate::tests::module_process_contract) fn aero_activation_child(output: File) {
    let mut handlers = Handlers::default();
    handlers.register("module.initialize", |_, _, _| {
        if std::env::var_os("EMP_TEST_AERO_HANDSHAKE_FAIL").is_some() {
            let deadline = emp_test_support::Deadline::after(emp_test_support::test_timeout(
                std::time::Duration::from_secs(5),
            ));
            let mut gate = deadline.io(super::super::sideband());
            gate.read_exact(&mut [0]).unwrap();
            return Err(ResponseError { code: 500, message: "fixture handshake failed".into(), data: None });
        }
        Ok(json!({
            "manifest":{"id":"aero","module_version":"3.1.0","host_api":{"major":3,"min_minor":0},"capabilities":{"lifecycle":1,"aero_catalog":1,"aero_history":1},"contributions":[]},
            "data_port": 1
        }))
    });
    handlers.register(emp_modules::handshake::AERO_DRAIN, |_, _, _| {
        Ok(json!(true))
    });
    handlers.register(emp_modules::handshake::AERO_ACTIVATE, |_, _, _| {
        if std::env::var_os("EMP_TEST_AERO_ACTIVATION_IO").is_some() {
            return Err(ResponseError {
                code: -32011,
                message: "Aero state unavailable".into(),
                data: None,
            });
        }
        let deadline = emp_test_support::Deadline::after(emp_test_support::test_timeout(
            std::time::Duration::from_secs(5),
        ));
        let mut gate = deadline.io(super::super::sideband());
        gate.read_exact(&mut [0]).unwrap();
        Err(ResponseError {
            code: 500,
            message: "fixture activation failed".into(),
            data: None,
        })
    });
    Peer::connect(Side::Module, BufReader::new(io::stdin()), output, handlers)
        .unwrap()
        .wait()
        .unwrap();
}

#[test]
fn failed_update_recovery_does_not_release_team_usage_or_acknowledge_events() {
    use crate::{services::modules::Startup, tests::OneShotUpstream};
    use tokio::io::AsyncWriteExt;

    let dir = fixture_dir().unwrap();
    let root = dir.path();
    install_with_activation_gate(root, None);
    let directory = root.join("state/modules");
    let path = directory.join("modules.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let vps = OneShotUpstream::serve(1, |stream| {
        let _ =
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    });
    let team = &mut saved["team"]["by_host_api"]["3"]["artifact"];
    let script =
        fs::read_to_string(directory.join(format!("team-{}", team["digest"].as_str().unwrap())))
            .unwrap();
    let script = script.replace(
        "EMP_TEST_API3_HANDSHAKE",
        &format!(
            "EMP_TEST_USAGE_VPS={} EMP_TEST_API3_HANDSHAKE",
            vps.base_url()
                .trim_start_matches("http://")
                .trim_end_matches("/v1"),
        ),
    );
    let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
    emp_test_support::write_executable(&directory.join(format!("team-{digest}")), &script);
    team["digest"] = json!(digest);
    saved["team"]["enabled"] = json!(false);
    fs::write(&path, saved.to_string()).unwrap();

    let aero_gate = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    aero_gate.set_nonblocking(true).unwrap();
    let address = aero_gate.local_addr().unwrap();
    let binary = std::env::current_exe().unwrap();
    let binary = binary.to_str().unwrap().replace('\'', "'\\''");
    let script = format!(
        "#!/bin/sh\n{}={address} EMP_TEST_AERO_HANDSHAKE_FAIL=1 EMP_TEST_API3_HANDSHAKE=aero-activation exec '{binary}' --exact tests::module_process_contract::module_fixture --nocapture 3>&1 1>&2\n",
        super::super::SIDEBAND,
    );
    let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
    emp_test_support::write_executable(&directory.join(format!("aero-{digest}")), &script);
    saved["aero"] = json!({"enabled":true,"versions":{},
        "by_host_api":{"3":{"artifact":{"digest":digest,"version":"3.1.0"}}}});
    saved["team"]["enabled"] = json!(true);
    with_runtime_fixture(dir, async |server, _| {
        let backend = &server.state.backend;
        let scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
        let event = queue(server, &scope, "pending-at-startup");
        *backend.modules.registry.saved.lock().unwrap() = serde_json::from_value(saved).unwrap();
        let aero_gate = tokio::net::TcpListener::from_std(aero_gate).unwrap();
        let modules = backend.modules.clone();
        let recovering = tokio::task::spawn_blocking(move || {
            modules.recover_startup(Startup::PreparedUpdate, None, || Ok(()))
        });
        let (mut gate, _) = tokio::time::timeout(budget(), aero_gate.accept())
            .await
            .unwrap()
            .unwrap();
        let peer = active(server).connection.clone();
        let notified =
            tokio::task::spawn_blocking(move || peer.call(READY, json!("inspect"), budget()))
                .await
                .unwrap();
        gate.write_all(b"f").await.unwrap();
        let error = recovering.await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), "incompatible_module");
        assert_eq!(notified.unwrap(), false);
        assert!(vps.observed.try_recv().is_err());
        let pending = backend.usage.ledger.team_events(&scope).unwrap();
        assert_eq!(
            pending.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
            [event]
        );
    });
}

#[test]
fn overlapping_team_and_aero_activation_failures_restore_original_install_bytes() {
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    let listen = || {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    };
    let team = listen();
    let aero = listen();
    let team_address = team.local_addr().unwrap();
    let aero_address = aero.local_addr().unwrap();
    install_with_activation_gate(root, Some(team_address));
    let directory = root.join("state/modules");
    let path = directory.join("modules.json");
    let binary = std::env::current_exe().unwrap();
    let binary = binary.to_str().unwrap().replace('\'', "'\\''");
    let script = format!(
        "#!/bin/sh\n{}={aero_address} EMP_TEST_API3_HANDSHAKE=aero-activation exec '{binary}' --exact tests::module_process_contract::module_fixture --nocapture 3>&1 1>&2\n",
        super::super::SIDEBAND,
    );
    let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
    emp_test_support::write_executable(&directory.join(format!("aero-{digest}")), &script);
    let mut installs: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    installs["aero"] = json!({"enabled":false,"versions":{},"by_host_api":{"3":{
        "artifact":{"digest":digest,"version":"3.1.0"}
    }}});
    installs["team"]["unmodeled"] = json!("preserve original bytes");
    let original = serde_json::to_vec_pretty(&installs).unwrap();
    fs::write(&path, &original).unwrap();

    with_runtime_fixture(dir, async |server, _| {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let team = tokio::net::TcpListener::from_std(team).unwrap();
        let aero = tokio::net::TcpListener::from_std(aero).unwrap();
        let (team_committed, team_activating) = oneshot::channel();
        let (team_reverted, team_failed) = oneshot::channel();
        let enable_team = async {
            let attempt = async {
                let (candidate, _) = tokio::time::timeout(budget(), team.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let mut candidate = tokio::io::BufReader::new(candidate);
                let mut credentials = String::new();
                tokio::time::timeout(budget(), candidate.read_line(&mut credentials))
                    .await
                    .unwrap()
                    .unwrap();
                candidate.get_mut().write_all(b"x").await.unwrap();
                let (candidate, _) = tokio::time::timeout(budget(), team.accept())
                    .await
                    .unwrap()
                    .unwrap();
                team_committed.send(candidate).unwrap();
            };
            let (result, ()) = tokio::join!(change_module(server, "team", "enable", 409), attempt);
            assert_eq!(result["error"]["code"], "incompatible_module");
            team_reverted.send(()).unwrap();
        };
        let enable_aero = async {
            let mut team_gate = observed(team_activating).await;
            let release = async {
                let (mut aero_gate, _) = tokio::time::timeout(budget(), aero.accept())
                    .await
                    .unwrap()
                    .unwrap();
                team_gate.write_all(b"f").await.unwrap();
                observed(team_failed).await;
                let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                assert_eq!(saved["team"]["enabled"], false);
                assert_eq!(saved["aero"]["enabled"], true);
                aero_gate.write_all(b"f").await.unwrap();
            };
            let (result, ()) = tokio::join!(change_module(server, "aero", "enable", 409), release);
            assert_eq!(result["error"]["code"], "incompatible_module");
        };
        tokio::join!(enable_team, enable_aero);
        assert_eq!(fs::read(path).unwrap(), original);
    });
}

#[test]
fn a_probe_cannot_write_to_an_existing_state_directory() {
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    install_with_activation_gate(root, None);
    let directory = root.join("state/modules");
    let settings = directory.join("modules.json");
    let mut installs: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    let artifact = &mut installs["team"]["by_host_api"]["3"]["artifact"];
    let script = fs::read_to_string(
        directory.join(format!("team-{}", artifact["digest"].as_str().unwrap())),
    )
    .unwrap();
    let script = script.replace(
        "EMP_TEST_API3_HANDSHAKE",
        "EMP_TEST_PROBE_STATE=1 EMP_TEST_API3_HANDSHAKE",
    );
    let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
    emp_test_support::write_executable(&directory.join(format!("team-{digest}")), &script);
    artifact["digest"] = json!(digest);
    fs::write(settings, installs.to_string()).unwrap();
    let state_dir = directory.join("api3/team");
    fs::create_dir_all(&state_dir).unwrap();
    with_runtime_fixture(dir, async |server, _| {
        assert!(server.state.backend.modules.registry.get("team").is_some());
        assert!(!state_dir.join("probe-write").exists());
    });
}

#[test]
fn failed_team_activation_rolls_back_only_its_installation() {
    use crate::server::http::tests::{assert_wire, json_request};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    for (concurrent, succeeds) in [(false, false), (true, false), (true, true)] {
        let dir = fixture_dir().unwrap();
        let root = dir.path();
        let path = super::seed_installed_api3(root);
        let gateway: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        install_with_activation_gate(root, Some(listener.local_addr().unwrap()));
        let directory = root.join("state/modules");
        let state_dir = directory.join("api3/team");
        let mut installs: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        installs["gateway"] = gateway["gateway"].clone();
        let original = serde_json::to_vec_pretty(&installs).unwrap();
        fs::write(&path, &original).unwrap();
        with_runtime_fixture(dir, async |server, root| {
            let probes = &server.state.backend.modules.registry.probes;
            let (probing, commit) = pause(&probes.before_install_save);
            let profile = fs::read(root.join(PROFILE)).unwrap();
            let activation =
                change_module(server, "team", "enable", if succeeds { 200 } else { 409 });
            let inspect = async {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let (candidate, _) = tokio::time::timeout(budget(), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let mut candidate = tokio::io::BufReader::new(candidate);
                let mut credentials = String::new();
                tokio::time::timeout(budget(), candidate.read_line(&mut credentials))
                    .await
                    .unwrap()
                    .unwrap();
                let (port, bearer) = credentials.trim().split_once(' ').unwrap();
                let port: u16 = port.parse().unwrap();
                let header = format!("Authorization: Bearer {bearer}");
                let wire = json_request(port, "/v1/responses", &[&header], b"{}");
                assert_wire(
                    (std::net::Ipv4Addr::LOCALHOST, port).into(),
                    &wire,
                    false,
                    401,
                )
                .await;
                let created_during_initialize = state_dir.exists();
                candidate.get_mut().write_all(b"x").await.unwrap();
                observed(probing).await;
                let created_during_probe = state_dir.exists();
                commit.send(()).unwrap();
                let (mut candidate, _) = tokio::time::timeout(budget(), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!created_during_initialize);
                assert!(!created_during_probe);
                assert!(state_dir.is_dir());
                let committed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                assert_eq!(committed["team"]["enabled"], true);
                let rejected = change_module(server, "team", "uninstall", 409).await;
                assert_eq!(rejected["error"]["code"], "module_busy");
                assert_eq!(fs::read(root.join(PROFILE)).unwrap(), profile);
                assert!(server.state.backend.modules.registry.get("team").is_none());
                if concurrent {
                    change_module(server, "gateway", "enable", 200).await;
                    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    assert_eq!(saved["team"]["enabled"], true);
                    assert_eq!(saved["gateway"]["enabled"], true);
                }
                candidate
                    .write_all(if succeeds { b"r" } else { b"f" })
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::join!(activation, inspect);
            if !succeeds {
                assert_eq!(result["error"]["code"], "incompatible_module");
            }
            let saved = fs::read(&path).unwrap();
            if concurrent {
                let saved: Value = serde_json::from_slice(&saved).unwrap();
                installs["gateway"]["enabled"] = json!(true);
                installs["team"]["enabled"] = json!(succeeds);
                assert_eq!(saved, installs);
            } else {
                assert_eq!(saved, original);
            }
            assert_eq!(
                server.state.backend.modules.registry.get("team").is_some(),
                succeeds
            );
            assert_eq!(fs::read(root.join(PROFILE)).unwrap(), profile);
        });
    }
}

fn install(root: &Path) {
    install_with_activation_gate(root, None);
}

fn install_with_activation_gate(root: &Path, gate: Option<std::net::SocketAddr>) {
    let directory = root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let binary = std::env::current_exe().unwrap();
    let binary = binary.to_str().unwrap().replace('\'', "'\\''");
    let gate_env = gate
        .map(|gate| format!("{}={gate} ", super::super::SIDEBAND))
        .unwrap_or_default();
    let script = format!(
        "#!/bin/sh\n{gate_env}EMP_TEST_API3_HANDSHAKE=team-host exec '{binary}' --exact tests::module_process_contract::module_fixture --nocapture 3>&1 1>&2\n",
    );
    let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
    emp_test_support::write_executable(&directory.join(format!("team-{digest}")), &script);
    fs::write(directory.join("modules.json"), json!({
        "team":{"enabled":gate.is_none(),"versions":{},"by_host_api":{"3":{"artifact":{"digest":digest,"version":"3.1.0"}}}}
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

pub(super) fn payload(account: &str) -> SharePayload {
    payload_until(account, 4_102_444_800)
}

fn payload_until(account: &str, expires_at: i64) -> SharePayload {
    let claims =
        json!({"exp":expires_at,"https://api.openai.com/auth":{"chatgpt_plan_type":"pro"}});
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
            expires_at,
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
fn profile_save_requires_apply_for_native_usage_grants() {
    fixture(async |server, root| {
        let peer = &active(server).connection;
        let first = read(peer).await;
        let grant = json!([{"account_identity":"fixture-identity","share":SHARE}]);
        let mut add = save(&first, "fixture");
        add["profile"]["session"]["identity"]["native_usage"] = grant.clone();
        let path = root.join(PROFILE);
        let original = fs::read(&path).unwrap();
        error(
            &call(peer, STATE_SAVE, add).await,
            "workspace_shared_credentials_require_apply",
        );
        assert_eq!(fs::read(&path).unwrap(), original);

        let mut update = apply(&first);
        update["profile_update"]["session"]["identity"]["native_usage"] = grant;
        assert!(call(peer, CREDENTIALS_APPLY, update).await["value"].is_object());
        let before = read(peer).await;
        assert_eq!(before["profile"]["imported"], json!({}));
        let committed = fs::read(&path).unwrap();
        for native_usage in [
            None,
            Some(json!([{"account_identity":"fixture-identity","share":OTHER}])),
        ] {
            let mut request = save(&before, "fixture");
            let identity = request["profile"]["session"]["identity"]
                .as_object_mut()
                .unwrap();
            match native_usage {
                Some(grant) => {
                    identity.insert("native_usage".into(), grant);
                }
                None => {
                    identity.remove("native_usage");
                }
            }
            error(
                &call(peer, STATE_SAVE, request).await,
                "workspace_shared_credentials_require_apply",
            );
        }
        assert_eq!(fs::read(&path).unwrap(), committed);
        let saved = call(peer, STATE_SAVE, save(&before, "new-token")).await;
        let after = read(peer).await;
        assert_eq!(saved["value"], after["revision"]);
        assert_eq!(after["profile"]["session"]["token"], "new-token");
        assert_eq!(
            after["profile"]["session"]["identity"],
            before["profile"]["session"]["identity"]
        );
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
        ];
        let original = paths.each_ref().map(|path| fs::read(path).unwrap());
        let mut request = apply(&view);
        upsert(&mut request, SHARE, "changed", 2);
        upsert(&mut request, OTHER, "added", 1);
        let device = root.join("state/team-device-id");
        fs::remove_file(&device).unwrap();
        for prior in [None, Some(b"prior device file".as_slice())] {
            if let Some(bytes) = prior {
                fs::write(&device, bytes).unwrap();
            }
            server
                .state
                .backend
                .modules
                .registry
                .probes
                .fail_team_commit
                .store(true, std::sync::atomic::Ordering::SeqCst);
            error(
                &call(&peer, CREDENTIALS_APPLY, request.clone()).await,
                "workspace_local_storage_unavailable",
            );
            assert_eq!(
                paths.each_ref().map(|path| fs::read(path).unwrap()),
                original
            );
            match prior {
                Some(bytes) => assert_eq!(fs::read(&device).unwrap(), bytes),
                None => assert!(!device.exists()),
            }
            assert_eq!(read(&peer).await, view);
            assert!(!auth_path(root, OTHER).exists());
        }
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
fn native_duplicate_cannot_claim_an_existing_credential_file() {
    fixture(async |server, root| {
        let peer = &active(server).connection;
        let native = payload("native").subscription.unwrap().auth_document();
        fs::write(root.join("auth.json"), native.to_string()).unwrap();
        let mut first = apply(&read(peer).await);
        upsert(&mut first, SHARE, "native", 1);
        assert!(call(peer, CREDENTIALS_APPLY, first).await["value"].is_object());
        let first = read(peer).await;
        assert_eq!(
            first["profile"]["imported"][format!("team-{SHARE}")]["version"],
            1
        );
        let auth = auth_path(root, SHARE);
        assert!(!auth.exists());
        server
            .state
            .backend
            .configuration
            .vault
            .write_encrypted_json(
                &auth,
                &payload("private").subscription.unwrap().auth_document(),
            )
            .unwrap();
        let original = fs::read(&auth).unwrap();
        let mut update = apply(&first);
        upsert(&mut update, SHARE, "changed", 2);
        error(
            &call(peer, CREDENTIALS_APPLY, update).await,
            "workspace_share_collision",
        );
        assert_eq!(fs::read(&auth).unwrap(), original);
        assert_eq!(read(peer).await, first);
    });
}

const LEGACY: &str = "team-cccccccccccccccccccccccccccccccc";
/// A legacy record of another workspace (MEMBER doubles as its workspace ID).
const FOREIGN: &str = "team-dddddddddddddddddddddddddddddddd";

/// One legacy record (no `expires_at`) per workspace, each with a provider and a model.
fn legacy_fixture(check: impl AsyncFnOnce(&ServerHandle, &Path)) {
    let dir = fixture_dir().unwrap();
    install(dir.path());
    super::seed_team_profile(
        dir.path(),
        json!({
            LEGACY:{"workspace":WORKSPACE,"share":SHARE,"version":1,"available":true},
            FOREIGN:{"workspace":MEMBER,"share":DEVICE,"version":1,"available":true}
        }),
    );
    let provider = |id: &str| {
        json!({"id":id,"name":id,"base_url":"http://127.0.0.1:1/v1",
        "protocol":"chat_completions","auth_mode":"api_key","api_key":"legacy"})
    };
    let model = |id: &str| json!({"id":format!("{id}/model"),"provider":id,"upstream_id":"model","enabled":true});
    fs::write(
        dir.path().join("config.json"),
        json!({"account_store_path":dir.path().join("accounts"),
            "providers":[provider(LEGACY),provider(FOREIGN)],"models":[model(LEGACY),model(FOREIGN)]})
        .to_string(),
    )
    .unwrap();
    with_runtime_fixture(dir, check);
}

fn config_ids(root: &Path, key: &str) -> Vec<String> {
    let config: Value =
        serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
    config[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn legacy_share_can_be_revoked_with_another_change() {
    let (id, elsewhere) = (LEGACY, FOREIGN);
    legacy_fixture(async |server, root| {
        let peer = &active(server).connection;
        let first = read(peer).await;
        assert_eq!(first["profile"]["imported"][id]["expires_at"], Value::Null);
        assert!(call(peer, CREDENTIALS_APPLY, apply(&first)).await["value"].is_object());
        assert_eq!(read(peer).await, first);
        let mut update = apply(&first);
        update["changes"] = json!([{"change":"revoke","share_ref":SHARE}]);
        upsert(&mut update, OTHER, "new", 1);
        let reply = call(peer, CREDENTIALS_APPLY, update).await;
        let after = read(peer).await;
        assert_eq!(reply["value"]["profile_revision"], after["revision"]);
        assert!(after["profile"]["imported"].get(id).is_none());
        assert_eq!(
            after["profile"]["imported"][elsewhere],
            first["profile"]["imported"][elsewhere]
        );
        assert_eq!(
            after["profile"]["imported"][format!("team-{OTHER}")]["version"],
            1
        );
        assert!(auth_path(root, OTHER).is_file());
        assert_eq!(config_ids(root, "providers"), [elsewhere]);
        assert_eq!(config_ids(root, "models"), [format!("{elsewhere}/model")]);
    });
}

#[test]
fn revoking_the_last_share_signs_out_despite_another_workspaces_legacy_record() {
    legacy_fixture(async |server, _| {
        let peer = &active(server).connection;
        let first = read(peer).await;
        let mut update = apply(&first);
        update["profile_update"]["session"] = Value::Null;
        update["changes"] = json!([{"change":"revoke","share_ref":SHARE}]);
        let reply = call(peer, CREDENTIALS_APPLY, update).await;
        let after = read(peer).await;
        assert_eq!(
            reply["value"]["profile_revision"], after["revision"],
            "{reply}"
        );
        assert_eq!(after["profile"]["session"], Value::Null);
        assert!(after["profile"]["imported"].get(LEGACY).is_none());
        assert_eq!(
            after["profile"]["imported"][FOREIGN],
            first["profile"]["imported"][FOREIGN]
        );
    });
}

#[test]
fn upsert_cannot_claim_another_workspaces_legacy_record() {
    legacy_fixture(async |server, root| {
        let native = payload("native").subscription.unwrap().auth_document();
        fs::write(root.join("auth.json"), native.to_string()).unwrap();
        let peer = &active(server).connection;
        let first = read(peer).await;
        let mut update = apply(&first);
        upsert(&mut update, DEVICE, "native", 2);
        error(
            &call(peer, CREDENTIALS_APPLY, update).await,
            "workspace_share_collision",
        );
        assert_eq!(read(peer).await, first);
        assert_eq!(config_ids(root, "providers"), [LEGACY, FOREIGN]);
    });
}

/// Keeps the generated catalog read-only until dropped, so a failing test still cleans up.
struct ReadOnlyCatalog {
    file: PathBuf,
    directory: PathBuf,
}

impl ReadOnlyCatalog {
    fn new(path: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let directory = path.parent().unwrap().to_owned();
        fs::set_permissions(path, fs::Permissions::from_mode(0o400)).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o500)).unwrap();
        Self {
            file: path.to_owned(),
            directory,
        }
    }
}

impl Drop for ReadOnlyCatalog {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.directory, fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(&self.file, fs::Permissions::from_mode(0o600));
    }
}

#[test]
fn unchanged_apply_retries_catalog_publication() {
    fixture(async |server, _| {
        let peer = &active(server).connection;
        let path = crate::services::catalog::generated_catalog_path(&server.state);
        let mut first = apply(&read(peer).await);
        upsert(&mut first, SHARE, "first", 1);
        assert_eq!(
            call(peer, CREDENTIALS_APPLY, first).await["value"]["catalog_published"],
            true
        );
        let stale = json!({"stale":true}).to_string();
        fs::write(&path, &stale).unwrap();
        let read_only = ReadOnlyCatalog::new(&path);
        let mut request = apply(&read(peer).await);
        upsert(&mut request, OTHER, "second", 1);
        let receipt = call(peer, CREDENTIALS_APPLY, request).await;
        assert_eq!(receipt["value"]["catalog_published"], false);
        let committed = read(peer).await;
        assert_eq!(receipt["value"]["profile_revision"], committed["revision"]);
        crate::services::catalog::forget_pending_catalog_publication(&server.state);
        let mut retry = apply(&committed);
        upsert(&mut retry, OTHER, "second", 1);
        assert_eq!(call(peer, CREDENTIALS_APPLY, retry.clone()).await, receipt);
        assert_eq!(fs::read_to_string(&path).unwrap(), stale);
        drop(read_only);
        let published = call(peer, CREDENTIALS_APPLY, retry).await;
        assert_eq!(published["value"]["catalog_published"], true);
        assert_eq!(
            published["value"]["profile_revision"],
            committed["revision"]
        );
        assert_ne!(fs::read_to_string(&path).unwrap(), stale);
    });
}

#[test]
fn replayed_older_version_conflicts_before_subscription_expiry() {
    fixture(async |server, _| {
        let peer = &active(server).connection;
        let mut current = apply(&read(peer).await);
        upsert(&mut current, SHARE, "current", 2);
        assert!(call(peer, CREDENTIALS_APPLY, current).await["value"].is_object());
        let installed = read(peer).await;
        let mut replay = apply(&installed);
        replay["changes"] = json!([{"change":"upsert","share_ref":SHARE,"version":1,
            "owner":"Owner current","payload":payload_until("current", 1_000_000_000)}]);
        error(
            &call(peer, CREDENTIALS_APPLY, replay).await,
            "workspace_share_version_conflict",
        );
        assert_eq!(read(peer).await, installed);
    });
}

#[test]
fn profile_writes_respect_the_vault_ciphertext_limit() {
    const MAX_PROFILE_JSON: usize = 12_582_831;
    fixture(async |server, root| {
        let peer = &active(server).connection;
        let call = |method, params| {
            peer.start_request(
                HOST_CALL,
                json!({"method":method,"params":params,"wait_for_reply":true}),
            )
            .unwrap()
            .wait_until(None)
            .unwrap()
        };
        let path = root.join(PROFILE);
        let vault = &server.state.backend.configuration.vault;
        for (method, character) in [(STATE_SAVE, "s"), (CREDENTIALS_APPLY, "a")] {
            let before = call(STATE_READ, Value::Null)["value"].take();
            let mut empty = before["profile"].clone();
            empty["session"]["token"] = json!("");
            let room = MAX_PROFILE_JSON - serde_json::to_vec(&empty).unwrap().len();
            let request = |length: usize| {
                let token = character.repeat(length);
                if method == STATE_SAVE {
                    save(&before, &token)
                } else {
                    let mut request = apply(&before);
                    request["profile_update"]["session"]["token"] = json!(token);
                    request
                }
            };
            let original = fs::read(&path).unwrap();
            error(
                &call(method, request(room + 1)),
                "workspace_local_storage_unavailable",
            );
            assert!(fs::read(&path).unwrap() == original);
            assert!(!call(method, request(room))["value"].is_null());
            let saved = vault.read_encrypted_json(&path).unwrap();
            assert_eq!(serde_json::to_vec(&saved).unwrap().len(), MAX_PROFILE_JSON);
            assert!(
                saved["session"]["token"]
                    .as_str()
                    .unwrap()
                    .starts_with(character)
            );
            assert_eq!(fs::metadata(&path).unwrap().len(), 16_777_211);
        }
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
        let auth = payload("native").subscription.unwrap().auth_document();
        fs::write(root.join("auth.json"), auth.to_string()).unwrap();
        let describe =
            |key: &str| json!({"authorized_operation":key,"selection":{"action":"describe"}});
        let unapproved = publish_operation(server, None);
        error(
            &call(peer, CREDENTIALS_EXPORT, describe(&unapproved.key)).await,
            "workspace_publish_not_authorized",
        );
        let operation = publish_operation(server, Some(None));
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

fn publish_operation(server: &ServerHandle, selection: Option<Option<String>>) -> OperationRef {
    let admission = ConnectionAdmission::new(Default::default());
    let business = admission.acquire_request().unwrap();
    let lease = CallLease {
        connection: business.slot().clone(),
        work: server.state.lifecycle.updates().enter().unwrap().into(),
    };
    active(server)
        .data_endpoint
        .as_ref()
        .unwrap()
        .callbacks
        .as_ref()
        .unwrap()
        .issue(
            CallerDelegation {
                caller: Caller {
                    id: "local".into(),
                    name: "Local".into(),
                    uses_caller_key: false,
                },
                authorization: None,
            },
            lease,
            ForwardSignal::open(),
            selection.map(|account| (server.state.as_ref(), account)),
            None,
            || business,
        )
        .unwrap()
        .unwrap()
}

#[test]
fn export_binds_the_confirmed_personal_account_and_its_identity() {
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    install(root);
    let vault = emp_state::VaultStore::from_sources(None, &root.join("state/master.key")).unwrap();
    let mut accounts = Vec::new();
    for id in ["account-a", "account-b"] {
        let path = root.join("accounts").join(id).join("auth.json.enc");
        vault
            .write_encrypted_json(&path, &payload(id).subscription.unwrap().auth_document())
            .unwrap();
        accounts.push(json!({"id":id,"prefix":id,"name":id,"auth_file":path}));
    }
    fs::write(
        root.join("config.json"),
        json!({
            "account_store_path":root.join("accounts"), "accounts":accounts
        })
        .to_string(),
    )
    .unwrap();
    with_runtime_fixture(dir, async |server, root| {
        fs::write(root.join("auth.json"), br#"{"auth_mode":"apikey","OPENAI_API_KEY":"emp-local-fixture","emp_local_connection":true}"#).unwrap();
        let peer = &active(server).connection;
        let retained = root.join("state/local-key-subscription.json");
        assert!(!retained.exists());
        let operation = publish_operation(server, Some(Some("account-a".into())));
        let details = call(
            peer,
            CREDENTIALS_EXPORT,
            json!({
                "authorized_operation":operation.key,"selection":{"action":"describe"}
            }),
        )
        .await;
        assert_eq!(
            details["value"]["details"]["choices"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let select = |account_ref| {
            json!({
                "authorized_operation":operation.key,"selection":{"action":"select","account_ref":account_ref}
            })
        };
        error(
            &call(peer, CREDENTIALS_EXPORT, select("account-b")).await,
            "workspace_subscription_selection_invalid",
        );
        assert!(!retained.exists());
        let path = root.join("accounts/account-a/auth.json.enc");
        for (account, accepted) in [("changed-identity", false), ("account-a", true)] {
            vault
                .write_encrypted_json(
                    &path,
                    &payload(account).subscription.unwrap().auth_document(),
                )
                .unwrap();
            let reply = call(peer, CREDENTIALS_EXPORT, select("account-a")).await;
            if accepted {
                assert_eq!(
                    reply["value"]["payload"]["subscription"]["account_id"],
                    account
                );
                let saved: Value = serde_json::from_slice(&fs::read(&retained).unwrap()).unwrap();
                assert_eq!(saved["account_id"], account);
            } else {
                error(&reply, "workspace_subscription_selection_invalid");
                assert!(!retained.exists());
            }
        }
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
        expect_ready(&peer).await;
        let scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
        let other = format!("{WORKSPACE}:{OTHER}:{DEVICE}");
        let mut grant = apply(&read(&peer).await);
        grant["profile_update"]["session"]["identity"]["native_usage"] =
            json!([{"account_identity":"fixture-identity","share":SHARE}]);
        assert!(call(&peer, CREDENTIALS_APPLY, grant).await["value"].is_object());
        let state = server.state.clone();
        let usage_scope = scope.clone();
        tokio::task::spawn_blocking(move || {
            let route = emp_domain::resolved_route_from_parts(
                "demo/model",
                json!({"id":"codex-native","protocol":"responses","auth_mode":"forward"})
                    .as_object()
                    .unwrap()
                    .clone(),
                json!({"id":"demo/model","provider":"codex-native"})
                    .as_object()
                    .unwrap()
                    .clone(),
                emp_domain::RouteSource::ImplicitNative,
            )
            .unwrap();
            let mut request = crate::services::request_outcome::RequestGuard::new(
                &state,
                &route,
                &json!({"model":"demo/model"}),
                &Default::default(),
                None,
                "responses",
            );
            request.native_credentials(&route, &Default::default(), Some("fixture-identity"));
            request.access_usage(Some(Some(crate::modules::UsageAttachment {
                scope: usage_scope,
                share: SHARE.into(),
            })));
            request.dispatch();
            request.status(200, "none");
            request.observe(&json!({"type":"response.completed","response":{
                "status":"completed","usage":{"input_tokens":2,"output_tokens":1}
            }}));
            request.finish();
        })
        .await
        .unwrap();
        expect_ready(&peer).await;
        let id = server
            .state
            .backend
            .usage
            .ledger
            .team_events(&scope)
            .unwrap()
            .pop()
            .unwrap()
            .0;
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

async fn expect_ready(peer: &PeerHandle) {
    let ready = peer.clone();
    assert_eq!(
        tokio::task::spawn_blocking(move || ready.call(READY, Value::Null, budget()).unwrap())
            .await
            .unwrap(),
        Value::Null
    );
}

#[test]
fn in_flight_outbox_read_does_not_return_after_its_workspace_is_revoked_or_replaced() {
    for (method, switch_workspace) in [(USAGE_TAIL, false), (USAGE_PENDING, true)] {
        fixture(async move |server, _| {
            let peer = active(server).connection.clone();
            expect_ready(&peer).await;
            let original_scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
            let original_id = queue(server, &original_scope, "old-workspace-event");
            let profile = read(&peer).await;
            let old_ref = &profile["scope_ref"];
            let probe = &server
                .state
                .backend
                .modules
                .registry
                .probes
                .before_team_outbox_reply;
            let (reading, resume) = pause(probe);
            let result = peer
                .start_request(
                    HOST_CALL,
                    json!({
                        "method":method,"params":{"scope_ref":old_ref},"wait_for_reply":true
                    }),
                )
                .unwrap();
            observed(reading).await;
            if switch_workspace {
                let mut session = profile["profile"]["session"].clone();
                session["identity"]["workspace"]["id"] = json!(OTHER);
                session["token"] = json!("different-workspace-test-token");
                crate::modules::module_policy(&server.state).commit_team_login_for_test(
                    LoginState {
                        authorized_operation: String::new(),
                        expected_revision: profile["revision"].as_str().unwrap().into(),
                        session,
                    },
                );
            } else {
                let revoked = call(&peer, STATE_CLEAR, json!({
                    "expected_revision":profile["revision"],"token":profile["profile"]["session"]["token"]
                })).await;
                assert_eq!(revoked, json!({"value":null}));
            }
            resume.send(()).unwrap();
            let result = tokio::task::spawn_blocking(move || result.wait(budget()).unwrap())
                .await
                .unwrap();
            error(&result, "workspace_usage_scope_forbidden");
            error(
                &call(
                    &peer,
                    USAGE_ACK,
                    json!({
                        "scope_ref":old_ref,"event_ids":[original_id]
                    }),
                )
                .await,
                "workspace_usage_scope_forbidden",
            );
            let ledger = &server.state.backend.usage.ledger;
            assert_eq!(
                ledger.team_events(&original_scope).unwrap()[0].0,
                original_id
            );
            if switch_workspace {
                let replacement_ref = read(&peer).await["scope_ref"].clone();
                assert_ne!(&replacement_ref, old_ref);
                let replacement_scope = format!("{OTHER}:{MEMBER}:{DEVICE}");
                let replacement_id = queue(server, &replacement_scope, "new-workspace-event");
                let reply = call(&peer, USAGE_PENDING, json!({"scope_ref":replacement_ref})).await;
                let events = reply["value"]["events"].as_array().unwrap();
                assert_eq!(events.len(), 1);
                assert_eq!(events[0]["id"], replacement_id);
            }
        });
    }
}

#[test]
fn cancelled_writes_waiting_for_the_change_lock_leave_state_intact() {
    fixture(async |server, root| {
        let active = active(server);
        let peer = &active.connection;
        let view = read(peer).await;
        let bytes = fs::read(root.join(PROFILE)).unwrap();
        let scope = format!("{WORKSPACE}:{MEMBER}:{DEVICE}");
        let id = queue(server, &scope, "queued-ack");
        let mut sync = apply(&view);
        upsert(&mut sync, SHARE, "shared", 1);
        let probes = &server.state.backend.modules.registry.probes;
        let (writing, release) = pause(&probes.before_team_host_write);
        let holder = peer
            .start_request(
                HOST_CALL,
                json!({
                    "method":STATE_SAVE,"params":save(&view, "fixture")
                }),
            )
            .unwrap();
        observed(writing).await;
        let mut pending = Vec::new();
        for (request_id, method, params) in [
            ("m:5", STATE_SAVE, save(&view, "cancelled")),
            ("m:6", CREDENTIALS_APPLY, sync),
            (
                "m:7",
                USAGE_ACK,
                json!({"scope_ref":view["scope_ref"],"event_ids":[id]}),
            ),
        ] {
            let (contended, contention) = oneshot::channel();
            *probes.changes_contended.lock().unwrap() = Some(contended);
            pending.push(
                peer.start_request(HOST_CALL, json!({"method":method,"params":params}))
                    .unwrap(),
            );
            assert!(observed(contention).await);
            assert_eq!(
                peer.call(CANCEL_HOST_CALL, json!(request_id), budget())
                    .unwrap(),
                Value::Null
            );
        }
        release.send(()).unwrap();
        assert_eq!(holder.wait(budget()).unwrap()["value"], view["revision"]);
        for request in pending {
            error(&request.wait(budget()).unwrap(), "module_request_cancelled");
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
        let lease = call(peer, BEGIN_OPERATION, json!({"callback":"usage"})).await["value"]
            .as_str()
            .unwrap()
            .to_owned();
        let probes = &server.state.backend.modules.registry.probes;
        let (writing, release) = pause(&probes.before_team_host_write);
        let (started, draining) = oneshot::channel();
        *probes.team_drain_started.lock().unwrap() = Some(started);
        let profile_path = root.join(PROFILE);
        let (saving, before_disable_save) = oneshot::channel();
        let path = profile_path.clone();
        *probes.before_install_save.lock().unwrap() = Some(Box::new(move || {
            saving.send(fs::read(path).unwrap()).unwrap();
        }));
        let write = call(peer, STATE_SAVE, save(&view, "completed"));
        let disable = async {
            observed(writing).await;
            change_module(server, "team", "disable", 200).await
        };
        let during_stop = async {
            observed(draining).await;
            let leased = tokio::time::timeout(
                budget(),
                call(
                    peer,
                    STATE_SAVE,
                    json!({"lease":lease,"params":save(&view, "leased")}),
                ),
            )
            .await
            .expect("a usage lease must not admit a profile write");
            error(&leased, "module_generation_stopping");
            let reply = call(peer, STATE_SAVE, save(&view, "late")).await;
            error(&reply, "module_generation_stopping");
            assert!(
                call(peer, END_OPERATION, json!(lease))
                    .await
                    .get("value")
                    .is_some()
            );
        };
        let disabled = async {
            tokio::pin!(disable);
            tokio::select! {
                biased;
                _ = &mut disable => panic!("disable returned before the admitted write finished"),
                () = during_stop => {}
            }
            release.send(()).unwrap();
            disable.await
        };
        let (reply, _) = tokio::join!(write, disabled);
        assert!(reply["value"].is_string(), "{reply}");
        assert!(
            observed(before_disable_save).await == fs::read(&profile_path).unwrap(),
            "disable saved before the admitted profile write"
        );
        let profile = server
            .state
            .backend
            .configuration
            .vault
            .read_encrypted_json(&profile_path)
            .unwrap();
        assert_eq!(profile["session"]["token"], "completed");
        process.stop().await.unwrap();
    });
}

#[test]
fn disable_after_disconnect_waits_for_the_admitted_host_write() {
    let dir = fixture_dir().unwrap();
    let root = dir.path();
    super::seed_installed_api3(root);
    let path = root.join("state/modules/modules.json");
    let gateway: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    install(root);
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["gateway"] = gateway["gateway"].clone();
    fs::write(path, saved.to_string()).unwrap();
    with_runtime_fixture(dir, async |server, root| {
        let active = active(server);
        let peer = &active.connection;
        let view = read(peer).await;
        let probes = &server.state.backend.modules.registry.probes;
        let (writing, release) = pause(&probes.before_team_host_write);
        let _write = peer
            .start_request(
                HOST_CALL,
                json!({"method":STATE_SAVE,"params":save(&view, "after-disconnect")}),
            )
            .unwrap();
        observed(writing).await;
        let (revoked, reclaim) = oneshot::channel();
        *probes.after_module_revoke.lock().unwrap() = Some(Box::new(move || {
            revoked.send(()).unwrap();
        }));
        active.take_process().unwrap().stop().await.unwrap();
        observed(reclaim).await;
        assert!(server.state.backend.modules.registry.get("team").is_none());

        let (saving_gateway, release_gateway) = pause(&probes.before_install_save);
        let gateway_enable = change_module(server, "gateway", "enable", 200);
        let verify = async {
            observed(saving_gateway).await;
            let (waiting, draining) = oneshot::channel();
            *probes.team_drain_started.lock().unwrap() = Some(waiting);
            let disable = change_module(server, "team", "disable", 200);
            tokio::pin!(disable);
            release_gateway.send(()).unwrap();
            let finish_write = async {
                observed(draining).await;
            };
            tokio::select! {
                biased;
                () = finish_write => {}
                _ = &mut disable => panic!("disable returned while a disconnected generation was writing"),
            }
            release.send(()).unwrap();
            disable.await;
        };
        tokio::join!(gateway_enable, verify);
        let profile = server
            .state
            .backend
            .configuration
            .vault
            .read_encrypted_json(&root.join(PROFILE))
            .unwrap();
        assert_eq!(profile["session"]["token"], "after-disconnect");
    });
}
