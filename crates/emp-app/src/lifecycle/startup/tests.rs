use super::*;
use emp_test_support::{Deadline, Observation, OwnedChild, test_timeout};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

impl ServerHandle {
    pub(super) fn start_with_config_options_inner(
        context: StartupContext<'_>,
    ) -> Result<Self, AppError> {
        Self::start_with_workers(context, Self::spawn_workers, false).map(|(handle, _)| handle)
    }

    #[cfg(unix)]
    pub(crate) fn has_worker(&self, name: &str) -> bool {
        self.workers
            .iter()
            .any(|worker| worker.thread().name() == Some(name))
    }
}

#[test]
fn prepared_api2_startup_reports_the_missing_artifact_before_a_port_conflict() {
    let fixture = emp_test_support::fixture_dir().unwrap();
    let root = fixture.path();
    let state = root.join("state");
    let modules = state.join("modules");
    std::fs::create_dir_all(&modules).unwrap();
    let config_path = root.join("config.json");
    let settings = serde_json::json!({
        "decision":{"enabled":true,"versions":{},"artifact":{"digest":"0".repeat(64),"version":"2.0.0"}}
    });
    std::fs::write(modules.join("modules.json"), settings.to_string()).unwrap();
    let occupied = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = occupied.local_addr().unwrap();
    let owner = Arc::new(ServiceOwner::acquire(&state).unwrap());
    let start = || {
        ServerHandle::start_recorded(
            StartupContext {
                host: address.ip(),
                port: address.port(),
                config_path: &config_path,
                codex_binary: "missing-test-codex",
                native_auth_path: root.join("codex/auth.json"),
                open_browser: false,
                markers: UpdateStartupMarkers::default(),
                http_client_override: None,
                admission: ConnectionAdmissionConfig::default(),
                enable_catalog_refresh_worker: false,
                external_key: false,
                official_models: emp_state::official_registry::bundled_snapshot,
            },
            Arc::new(Diagnostics::new(&state)),
            Arc::clone(&owner),
            Startup::PreparedUpdate,
        )
    };
    assert_eq!(start().err().unwrap().to_string(), "module_not_installed");

    std::fs::write(state.join("recovery-reset.json"), "{}").unwrap();
    assert_eq!(
        start().err().unwrap().to_string(),
        AppError::RecoveryIncomplete.to_string()
    );
}

#[test]
fn first_journal_part_starts_with_buffered_events_in_order() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server =
        ServerHandle::start_with_config("127.0.0.1".parse().unwrap(), 0, &root.join("config.json"))
            .unwrap();
    server.shutdown().unwrap();
    let mut parts = std::fs::read_dir(root.join("state/logs")).unwrap();
    let first = parts.next().unwrap().unwrap().path();
    assert!(
        first
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with("-p001.jsonl")
    );
    assert!(parts.next().is_none());
    let records: Vec<serde_json::Value> = std::fs::read_to_string(first)
        .unwrap()
        .lines()
        .take(3)
        .map(|record| serde_json::from_str(record).unwrap())
        .collect();
    assert_eq!(records[0]["event"], "process_start");
    assert_eq!(records[1]["event"], "descriptor_budget");
    assert_eq!(records[2]["event"], "proxy_selected");
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record["sequence"], index + 1);
    }
    assert!(records.windows(2).all(|pair| {
        pair[0]["timestamp"].as_str().unwrap() <= pair[1]["timestamp"].as_str().unwrap()
    }));
}

#[test]
fn contender_leaves_the_owners_journal_parts_unchanged() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let config = root.join("config.json");
    let host = "127.0.0.1".parse().unwrap();
    let owner = ServerHandle::start_with_config(host, 0, &config).unwrap();
    let journal = &owner.state.backend.diagnostics.journal;
    let (entered, writing) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    journal.gate_next_event("hold_owner", move || {
        let _ = entered.send(());
        let _ = release.recv();
    });
    journal.event("info", "hold_owner", &serde_json::Value::Null);
    writing
        .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
        .unwrap();

    let parts = || {
        std::fs::read_dir(root.join("state/logs"))
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), std::fs::read(entry.path()).unwrap())
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = parts();
    assert!(!before.is_empty());
    let contender = ServerHandle::start_with_config(host, 0, &config);
    let after = parts();
    resume.send(()).unwrap();
    owner.shutdown().unwrap();
    assert!(matches!(contender, Err(AppError::ServiceOwned)));
    assert_eq!(after, before);
}

#[test]
fn worker_start_failure_closes_admission_and_signals_usage_before_the_journal_receipt() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let config_path = root.join("config.json");
    let (entered, writing) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let startup = Observation::spawn(move |probe| {
        probe.observe(|_| {
            ServerHandle::start_with_workers(
                StartupContext {
                    host: "127.0.0.1".parse().unwrap(),
                    port: 0,
                    config_path: &config_path,
                    codex_binary: "missing-test-codex",
                    native_auth_path: config_path.with_file_name("codex").join("auth.json"),
                    open_browser: false,
                    markers: UpdateStartupMarkers::default(),
                    http_client_override: None,
                    admission: ConnectionAdmissionConfig::default(),
                    enable_catalog_refresh_worker: false,
                    external_key: false,
                    official_models: emp_state::official_registry::bundled_snapshot,
                },
                |server, _, _| {
                    let state = Arc::clone(&server.state);
                    let address = server.local_addr;
                    server.state.backend.diagnostics.journal.gate_next_event(
                        "startup_failure",
                        move || {
                            let _ = entered.send((address, state));
                            let _ = release.recv();
                        },
                    );
                    Err(AppError::Io(io::ErrorKind::WouldBlock.into()))
                },
                false,
            )
            .err()
        });
    });
    let release_receipt = resume;
    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    let result = startup.begin(deadline, "worker startup failure returns after shutdown");
    let (address, state) = writing
        .recv_timeout(deadline.remaining())
        .expect("startup_failure reached the journal writer");
    assert_admission_closed_and_usage_signaled(&state, address, deadline);
    release_receipt.send(()).unwrap();
    assert!(
        matches!(result.wait().unwrap(), Some(AppError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock)
    );
    let records = crate::tests::live_journal(&root);
    assert!(
        records
            .iter()
            .any(|record| record["event"] == "startup_failure")
    );
    assert_eq!(records.last().unwrap()["event"], "shutdown_complete");
    assert!(ServiceOwner::acquire(&root.join("state")).is_ok());
}

#[test]
fn price_worker_start_failure_closes_admission_and_signals_usage_before_the_journal_receipt() {
    const CHILD_FLAG: &str = "EMP_TEST_PRICE_WORKER_START_FAILURE_CHILD";
    const CHILD_PASSED: &str = "EMP_TEST_PRICE_WORKER_START_FAILURE_PASSED";
    const TEST_NAME: &str = "lifecycle::startup::tests::price_worker_start_failure_closes_admission_and_signals_usage_before_the_journal_receipt";
    if std::env::var_os(CHILD_FLAG).is_none() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([TEST_NAME, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD_FLAG, "1");
        let output = OwnedChild::output(
            command,
            Deadline::after(test_timeout(Duration::from_secs(10))),
        )
        .unwrap_or_else(|error| panic!("price worker startup child: {error}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.lines().any(|line| line == CHILD_PASSED),
            "price worker startup child exited with {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        return;
    }

    let directory = emp_test_support::fixture_dir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let config_path = root.join("config.json");
    let (entered, writing) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let startup = Observation::spawn(move |probe| {
        probe.observe(|_| {
            ServerHandle::start_with_workers(
                local_startup(&config_path),
                |server, _, _| {
                    let state = Arc::clone(&server.state);
                    let address = server.local_addr;
                    let hooks = &server.state.lifecycle.test_hooks;
                    *hooks.price_spawn_failure.lock().unwrap() = Some(Box::new(move |journal| {
                        journal.gate_next_event("startup_failure", move || {
                            let _ = entered.send((state, address));
                            let _ = release.recv();
                        });
                        io::ErrorKind::WouldBlock.into()
                    }));
                    Ok(())
                },
                true,
            )
        });
    });
    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    let result = startup.begin(
        deadline,
        "price worker startup failure returns after shutdown",
    );
    let (state, address) = writing
        .recv_timeout(deadline.remaining())
        .expect("startup_failure reached the journal writer");
    assert_admission_closed_and_usage_signaled(&state, address, deadline);
    resume.send(()).unwrap();
    assert!(
        matches!(result.wait().unwrap(), Err(AppError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock)
    );
    let records = crate::tests::live_journal(&root);
    assert!(
        !records
            .iter()
            .any(|record| record["event"] == "usage_scan_started")
    );
    assert!(
        records
            .iter()
            .any(|record| record["event"] == "startup_failure"
                && record["fields"]["stage"] == "background_workers")
    );
    assert_eq!(records.last().unwrap()["event"], "shutdown_complete");
    assert!(ServiceOwner::acquire(&root.join("state")).is_ok());
    println!("\n{CHILD_PASSED}");
}

fn local_startup(config_path: &Path) -> StartupContext<'_> {
    StartupContext {
        host: "127.0.0.1".parse().unwrap(),
        port: 0,
        config_path,
        codex_binary: "missing-test-codex",
        native_auth_path: config_path.with_file_name("codex").join("auth.json"),
        open_browser: false,
        markers: UpdateStartupMarkers::default(),
        http_client_override: None,
        admission: ConnectionAdmissionConfig::default(),
        enable_catalog_refresh_worker: false,
        external_key: false,
        official_models: emp_state::official_registry::bundled_snapshot,
    }
}

fn assert_admission_closed_and_usage_signaled(
    state: &ServerState,
    address: SocketAddr,
    deadline: Deadline,
) {
    assert!(state.backend.diagnostics.journal.flush_pending_for_test());
    assert!(state.lifecycle.admission.acquire_request().is_none());
    assert!(state.backend.usage.history.stop.load(Ordering::Acquire));
    let mut reply = Vec::new();
    let request = (|| -> io::Result<()> {
        let mut stream = deadline.io(deadline.connect(address)?);
        write!(
            stream,
            "GET /healthz HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )?;
        stream.read_to_end(&mut reply)?;
        Ok(())
    })();
    match request {
        Ok(()) => assert!(reply.is_empty(), "{reply:?}"),
        Err(error) => assert!(
            matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
            ),
            "{error}"
        ),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn required_thread_failure_rolls_back_before_ready() {
    thread_failure_rolls_back_before_ready(
        "lifecycle::startup::tests::required_thread_failure_rolls_back_before_ready",
        false,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn price_thread_failure_rolls_back_before_ready() {
    thread_failure_rolls_back_before_ready(
        "lifecycle::startup::tests::price_thread_failure_rolls_back_before_ready",
        true,
    );
}

#[cfg(target_os = "linux")]
fn thread_failure_rolls_back_before_ready(test: &str, prices: bool) {
    use rustix::event::{PollFd, PollFlags, poll};
    use std::{fs, net::UdpSocket};

    const ROOT: &str = "EMP_TEST_THREAD_READY_ROOT";
    const REPORT: &str = "EMP_TEST_THREAD_READY_REPORT";
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let report = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", test, "--nocapture"])
            .env(ROOT, &root)
            .env(REPORT, report.local_addr().unwrap().to_string())
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("xdg"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("CODEX_HOME", root.join("codex"))
            .env_remove("EMP_UPDATE_READY")
            .env_remove("EMP_UPDATE_RESULT");
        if prices {
            command.env("EMP_TEST_UPDATE_PRICE_FAILURE", "1");
        }
        let output = OwnedChild::output(command, deadline).unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        for expected in [b"spawn failed", b"HTTP/1.1 200"] {
            let mut fds = [PollFd::new(&report, PollFlags::IN)];
            let timeout = deadline.remaining().try_into().unwrap();
            assert_eq!(poll(&mut fds, Some(&timeout)).unwrap(), 1);
            let mut reply = [0; 12];
            assert_eq!(report.recv(&mut reply).unwrap(), reply.len());
            assert_eq!(&reply, expected);
            assert!(output.status.success(), "{stderr}");
        }
        return;
    };
    let job = root.join(".emp-update-thread-test");
    let marker = std::env::var_os("EMP_UPDATE_READY").map(PathBuf::from);
    let target = root.join("EMP");
    if marker.is_some() || std::env::var_os("EMP_UPDATE_RESULT").is_some() {
        let fail = marker.is_some();
        let report = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        report.connect(std::env::var(REPORT).unwrap()).unwrap();
        if fail && prices {
            let result = super::super::run_server(
                Some(&root.join("config.json")),
                "127.0.0.1".parse().unwrap(),
                0,
                false,
            );
            assert!(
                matches!(result, Err(AppError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock)
            );
            report.send(b"spawn failed").unwrap();
            return;
        }
        let server = ServerHandle::start_with_workers(
            StartupContext {
                markers: UpdateStartupMarkers {
                    ready_path: marker,
                    rolled_back: !fail,
                },
                ..local_startup(&root.join("config.json"))
            },
            |_, _, _| {
                if fail {
                    report.send(b"spawn failed").unwrap();
                    return Err(AppError::Io(io::ErrorKind::WouldBlock.into()));
                }
                Ok(())
            },
            false,
        );
        if fail {
            assert!(
                matches!(server, Err(AppError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock)
            );
            return;
        }
        let (server, _) = server.unwrap();
        let address = server.local_addr();
        assert!(address.port() >= 4300);
        let mut stream = deadline.io(deadline.connect(address).unwrap());
        write!(stream, "GET /api/modules HTTP/1.1\r\nHost: {address}\r\nX-EMP-Session: {}\r\nConnection: close\r\n\r\n", server.session_token()).unwrap();
        let mut status = [0; 12];
        stream.read_exact(&mut status).unwrap();
        server.shutdown().unwrap();
        report.send(&status).unwrap();
        return;
    }
    fs::create_dir(&job).unwrap();
    let settings = root.join("state/modules/modules.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let original = b" { }\n";
    fs::write(&settings, original).unwrap();
    let executable = std::env::current_exe().unwrap();
    let candidate = job.join("candidate");
    fs::hard_link(&executable, &candidate)
        .or_else(|_| fs::copy(&executable, &candidate).map(|_| ()))
        .unwrap();
    let old = format!(
        "#!/bin/sh\nexec {} \"$@\"\n",
        shlex::try_quote(executable.to_str().unwrap()).unwrap()
    );
    emp_test_support::write_executable(&target, &old);
    let plan = job.join("plan.json");
    let contents = serde_json::json!({
        "target":target,"candidate":candidate,"relative_binary":"","parents":[],
        "args":["--exact",test],"version":crate::VERSION,"nonce":"thread-failure",
        "modules_prepared":true,"module_preparation":{"required":[],"pending_restore":[]}
    });
    fs::write(&plan, contents.to_string()).unwrap();
    let outcome = emp_updater::worker::run(&plan).unwrap();
    assert_eq!(
        outcome, 1,
        "worker confirmed an update whose required thread failed to start"
    );
    assert!(job.join("rolled-back").is_file());
    assert!(!job.join("ready.json").exists());
    assert!(!job.join("success").exists());
    assert_eq!(fs::read(target).unwrap(), old.as_bytes());
    assert_eq!(fs::read(settings).unwrap(), original);
}
