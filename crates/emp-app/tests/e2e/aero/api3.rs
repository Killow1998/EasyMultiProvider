use crate::support::{
    Upstream, Workspace, io_timeout,
    modules::{BuiltModule, ModuleEmp},
};
use emp_modules::{
    handshake::{INITIALIZE, Initialize, Initialized},
    manifest::HOST_API_V3,
    peer::{CallError, Handlers, Peer, Side},
};
use emp_test_support::{Deadline, OwnedChild};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufReader, PipeReader, PipeWriter, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, mpsc},
};

fn package() -> PathBuf {
    std::env::var_os("EMP_E2E_AERO_API3_PACKAGE")
        .expect("API3 Aero package from module-e2e")
        .into()
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_cold_start_and_disable() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["aero_profiles"] = json!([{"id":"aero/cold","name":"Cold",
        "planner":{"model":"responses/model"},"executor":{"model":"responses/model"}}]);
    workspace.write_config(config);
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let mut api2 = BuiltModule::from_binary(
        &PathBuf::from(std::env::var_os("EMP_E2E_AERO_PACKAGE").unwrap()),
        "aero",
    );
    let (old, starts) = api2.stage_with_start_log(&directory);
    let api3 = BuiltModule::from_api3_binary(&package(), "aero", super::version());
    let current = api3.stage(&directory);
    fs::write(
        directory.join("modules.json"),
        json!({"aero":{"enabled":true,"versions":{},"artifact":old,
            "by_host_api":{"3":{"artifact":current}}}})
        .to_string(),
    )
    .unwrap();
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    let emp = ModuleEmp::spawn(&workspace, command);
    let workers = emp.active_processes(&api3);
    assert!(workspace.root.join("aero/sessions.sqlite3").is_file());
    assert!(!directory.join("api3/aero/sessions.sqlite3").exists());
    assert_eq!(fs::read(&starts).unwrap(), b"", "API2 worker started");
    let models = super::catalog(&emp);
    assert!(
        models
            .iter()
            .any(|model| model["slug"] == "responses/model")
    );
    assert!(!models.iter().any(|model| model["slug"] == "aero/Cold"));

    emp.change("aero", "disable");
    assert_eq!(emp.status("aero")["active"], false);
    emp.assert_not_running(&api3);
    for pid in workers {
        emp.assert_gone(pid);
    }
    emp.stop();
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_unusable_aero_state_leaves_core_routes_available() {
    let workspace = unusable_state_leaves_core_routes_available(|workspace| {
        fs::write(workspace.root.join("aero"), b"not a directory").unwrap();
        let directory = workspace.root.join("state/modules");
        fs::create_dir_all(&directory).unwrap();
        directory
    });
    assert_eq!(
        fs::read(workspace.root.join("aero")).unwrap(),
        b"not a directory"
    );
}

#[cfg(unix)]
#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_symlinked_module_root_leaves_core_routes_available() {
    unusable_state_leaves_core_routes_available(|workspace| {
        let elsewhere = workspace.root.join("modules-elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::create_dir_all(workspace.root.join("state")).unwrap();
        let directory = workspace.root.join("state/modules");
        std::os::unix::fs::symlink(&elsewhere, &directory).unwrap();
        directory
    });
}

/// An unusable Aero state location makes Aero unavailable without stopping Core's cold start.
fn unusable_state_leaves_core_routes_available(
    prepare: impl FnOnce(&Workspace) -> PathBuf,
) -> Workspace {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let directory = prepare(&workspace);
    let api3 = BuiltModule::from_api3_binary(&package(), "aero", super::version());
    let artifact = api3.stage(&directory);
    fs::write(
        directory.join("modules.json"),
        json!({"aero":{"enabled":true,"versions":{},"by_host_api":{"3":{"artifact":artifact}}}})
            .to_string(),
    )
    .unwrap();

    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    let emp = ModuleEmp::spawn(&workspace, command);
    let status = emp.status("aero");
    assert_eq!(status["active"], false);
    assert_eq!(status["error"], "module_directory_unavailable");
    assert!(
        super::catalog(&emp)
            .iter()
            .any(|model| model["slug"] == "responses/model")
    );
    emp.assert_not_running(&api3);
    emp.stop();
    workspace
}

fn launch(mut command: Command) -> (OwnedChild, BufReader<PipeReader>, PipeWriter) {
    let (input, writer) = io::pipe().unwrap();
    let (reader, output) = io::pipe().unwrap();
    command.stdin(input).stdout(output).stderr(Stdio::piped());
    let child = OwnedChild::spawn(command).unwrap();
    (child, BufReader::new(reader), writer)
}

fn initialize(peer: &Peer, state_dir: &Path, deadline: &Deadline) -> SocketAddr {
    let params = serde_json::to_value(Initialize {
        host_api: HOST_API_V3,
        state_dir: state_dir.to_owned(),
        callback_port: None,
        module_bearer: "aero-fixture-inbound".into(),
        core_bearer: "aero-fixture-core".into(),
    })
    .unwrap();
    let result = peer
        .handle()
        .call(INITIALIZE, params, deadline.remaining())
        .unwrap();
    let initialized: Initialized = serde_json::from_value(result).unwrap();
    assert_eq!(initialized.manifest.id, "aero");
    assert_eq!(initialized.manifest.module_version, super::version());
    assert!(initialized.manifest.contributions.is_empty());
    ([127, 0, 0, 1], initialized.data_port.unwrap().get()).into()
}

fn files(directory: &Path) -> Vec<(PathBuf, std::time::SystemTime)> {
    let mut snapshot = fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                PathBuf::from(entry.file_name()),
                entry.metadata().unwrap().modified().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    snapshot.sort_unstable();
    snapshot
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_candidate_is_read_only_and_exits_on_eof() {
    let workspace = Workspace::new();
    let directory = workspace.root.join("aero");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("events.jsonl"), b"existing log\n").unwrap();
    let before = files(&directory);
    let (mut child, reader, writer) = launch(Command::new(package()));
    let peer = Peer::connect(Side::Host, reader, writer, Handlers::default()).unwrap();
    let deadline = Deadline::after(io_timeout());
    let address = initialize(&peer, &directory, &deadline);
    assert_eq!(files(&directory), before, "candidate touched Aero state");
    drop(
        deadline
            .connect(address)
            .expect("candidate bound data port"),
    );
    peer.handle().close_output();
    let output = child
        .wait_until(deadline)
        .expect("Aero exit after Core closes stdin");
    assert!(output.status.success(), "{output:?}");
    peer.wait().unwrap();
    assert_eq!(files(&directory), before);
    let error = Deadline::after(io_timeout())
        .connect(address)
        .expect_err("retired data port still open");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
}

fn rejects_frame(frame: &[u8], eof: bool, error: &str) {
    let workspace = Workspace::new();
    let (mut child, reader, mut writer) = launch(Command::new(package()));
    let peer = Peer::connect(
        Side::Host,
        reader,
        writer.try_clone().unwrap(),
        Handlers::default(),
    )
    .unwrap();
    let deadline = Deadline::after(io_timeout());
    initialize(&peer, &workspace.root.join("aero"), &deadline);
    peer.handle().close_output();
    writer.write_all(frame).unwrap();
    let writer = (!eof).then_some(writer);
    let output = child
        .wait_until(deadline)
        .expect("Aero exit after invalid frame");
    assert!(!output.status.success(), "accepted invalid frame {frame:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(error),
        "{output:?}"
    );
    drop(writer);
    peer.wait().unwrap();
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_rejects_truncated_body() {
    rejects_frame(b"Content-Length: 10\r\n\r\n{", true, "truncated frame");
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_rejects_oversized_frame_before_reading_body() {
    rejects_frame(
        b"Content-Length: 16777216\r\n\r\n",
        false,
        "invalid frame length",
    );
}

fn peer_fixture() -> Command {
    let mut command = Command::new(std::env::var_os("EMP_AERO_PYTHON").unwrap());
    command
        .args([
            "-B",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/e2e/aero/peer_fixture.py"
            ),
        ])
        .env(
            "PYTHONPATH",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../modules/aero"),
        );
    command
}

#[test]
#[ignore = "needs the Aero packager Python; run cargo xtask module-e2e"]
fn api3_peer_disconnects_on_reply_without_a_result_or_error() {
    let (mut child, reader, mut writer) = launch(peer_fixture());
    let (sent, observed) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let deadline = Deadline::after(io_timeout());
    let mut handlers = Handlers::default();
    handlers.register("test.event", move |value, _, _| {
        sent.send(value.clone()).unwrap();
        let _ = held.lock().unwrap().recv_timeout(deadline.remaining());
        Ok(value)
    });
    let peer = Peer::connect(Side::Host, reader, writer.try_clone().unwrap(), handlers).unwrap();
    let pending = peer
        .handle()
        .start_request("test.roundtrip", json!("held"))
        .unwrap();
    assert_eq!(observed.recv_timeout(deadline.remaining()).unwrap(), "held");
    let frame = br#"{"jsonrpc":"2.0","id":"m:1"}"#;
    write!(writer, "Content-Length: {}\r\n\r\n", frame.len()).unwrap();
    writer.write_all(frame).unwrap();
    let result = pending.wait(deadline.remaining());
    drop(release);
    assert!(matches!(result, Err(CallError::Disconnected)), "{result:?}");
    let output = child.wait_until(deadline).unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("invalid reply"),
        "{output:?}"
    );
    peer.wait().unwrap();
}

#[test]
#[ignore = "needs the Aero packager Python; run cargo xtask module-e2e"]
fn api3_peer_correlates_concurrent_requests_and_cancels_the_running_handler() {
    let (mut child, reader, writer) = launch(peer_fixture());
    let (send, events) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let held = Mutex::new(held);
    let deadline = Deadline::after(io_timeout());
    let mut handlers = Handlers::default();
    handlers.register("test.event", move |value, _, _| {
        send.send(value.clone()).unwrap();
        if value == "held" {
            let _ = held.lock().unwrap().recv_timeout(deadline.remaining());
        }
        Ok(value)
    });
    let peer = Peer::connect(Side::Host, reader, writer, handlers).unwrap();
    let handle = peer.handle();
    let pending = handle
        .start_request("test.roundtrip", json!("held"))
        .unwrap();
    assert_eq!(events.recv_timeout(deadline.remaining()).unwrap(), "held");
    assert_eq!(
        handle
            .call("test.roundtrip", json!("并发"), deadline.remaining())
            .unwrap(),
        "并发"
    );
    assert_eq!(events.recv_timeout(deadline.remaining()).unwrap(), "并发");
    release.send(()).unwrap();
    assert_eq!(pending.wait(deadline.remaining()).unwrap(), "held");
    let first = handle.start_request("test.wait", json!("first")).unwrap();
    assert_eq!(events.recv_timeout(deadline.remaining()).unwrap(), "first");
    let second = handle.start_request("test.wait", json!("second")).unwrap();
    assert_eq!(events.recv_timeout(deadline.remaining()).unwrap(), "second");
    second.canceller().cancel();
    assert!(matches!(
        second.wait(deadline.remaining()),
        Err(CallError::Cancelled)
    ));
    assert_eq!(
        events.recv_timeout(deadline.remaining()).unwrap(),
        "cancelled:second"
    );
    first.canceller().cancel();
    assert!(matches!(
        first.wait(deadline.remaining()),
        Err(CallError::Cancelled)
    ));
    assert_eq!(
        events.recv_timeout(deadline.remaining()).unwrap(),
        "cancelled:first"
    );
    handle.close_output();
    let output = child.wait_until(deadline).unwrap();
    assert!(output.status.success(), "{output:?}");
    peer.wait().unwrap();
}
