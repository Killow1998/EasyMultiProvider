use super::*;
use crate::e2e::modules_v3::fixture::{Observation, sideband};
use crate::support::modules::{Fault, HeldResponse, ModuleRelease};
use std::io::Read;
use std::net::SocketAddrV4;

const MODE: &str = "EMP_AERO_HANDOFF_FIXTURE";
const GATE: &str = "EMP_AERO_HANDOFF_GATE";
const DB: &str = "EMP_AERO_HANDOFF_DB";
const CHILD: &str = "e2e::aero::api3::handoff::child_process";

fn worker(workspace: &Workspace, mode: &str, gate: SocketAddr) -> BuiltModule {
    let path = workspace.root.join(mode);
    let db = workspace.root.join("aero/sessions.sqlite3");
    let exe = std::env::current_exe().unwrap();
    emp_test_support::write_executable(
        &path,
        &format!(
            "#!/bin/sh\n{MODE}={mode} {GATE}={gate} {DB}='{}' exec '{}' --exact {CHILD} --nocapture 3>&1 1>&2\n",
            db.display(),
            exe.display(),
        ),
    );
    if is_api2(mode) {
        BuiltModule::from_binary(&path, "aero")
    } else {
        BuiltModule::from_api3_binary(&path, "aero", candidate_version(mode))
    }
}

fn is_api2(mode: &str) -> bool {
    matches!(
        mode,
        "previous" | "candidate-v2" | "broken-control" | "broken-hello"
    )
}

fn candidate_version(mode: &str) -> &'static str {
    match mode {
        "missing-catalog" => "0.10.3-beta",
        "missing-history" => "0.10.6-beta",
        "compatible" | "editable" => "0.10.19-beta",
        _ => "0.10.23-beta",
    }
}

#[test]
fn child_process() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    let mut output = fs::OpenOptions::new()
        .write(true)
        .open("/dev/fd/3")
        .unwrap();
    let input = BufReader::new(io::stdin());
    let gate: SocketAddrV4 = std::env::var(GATE).unwrap().parse().unwrap();
    let db = PathBuf::from(std::env::var_os(DB).unwrap());
    let version = if mode == "previous" {
        "0.10.14-beta"
    } else if is_api2(&mode) {
        "0.10.16-beta"
    } else {
        candidate_version(&mode)
    };
    if is_api2(&mode) {
        use std::io::BufRead;
        if mode == "broken-hello" && db.parent().unwrap().exists() {
            std::process::exit(7);
        }
        writeln!(
            output,
            "{}",
            json!({"module":"aero","version":version,
            "module_version":version,"protocol":1,"host_api":2})
        )
        .unwrap();
        for line in input.lines() {
            let line = line.unwrap();
            let command: Value = serde_json::from_str(&line).unwrap();
            if mode == "broken-control" && command["command"] == "aero_start" {
                writeln!(output, "invalid control reply").unwrap();
                return;
            }
            assert_eq!(command["command"], "read_panel");
            writeln!(
                output,
                "{}",
                json!({"value":"export default {}","error":null})
            )
            .unwrap();
        }
        let marker = db.with_extension("retired");
        if mode != "previous" || marker.exists() || !db.parent().unwrap().exists() {
            return;
        }
        fs::write(marker, []).unwrap();
        writeln!(io::stderr(), "API2 Aero retiring").unwrap();
        let deadline = Deadline::after(io_timeout());
        let mut barrier = deadline.connect(gate.into()).unwrap();
        writeln!(deadline.io(&barrier), "{}", json!({"retiring":true})).unwrap();
        let mut action = [0];
        barrier.read_exact(&mut action).unwrap();
        match action[0] {
            b'x' => std::process::exit(7),
            b'b' => fs::write(&db, []).unwrap(),
            action => {
                let connection = rusqlite::Connection::open(&db).unwrap();
                connection
                    .execute(
                        "INSERT INTO sessions VALUES ('last-turn', ?1)",
                        [char::from(action).to_string()],
                    )
                    .unwrap();
            }
        }
        barrier.write_all(b"d").unwrap();
        return;
    }

    let deadline = Deadline::after(io_timeout());
    let mut handlers = Handlers::default();
    let data = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = data.local_addr().unwrap().port();
    let mut capabilities = json!({"lifecycle":1,"aero_catalog":1,"aero_history":1});
    let migration = mode.starts_with("migration-");
    let fault = || emp_modules::peer::ResponseError {
        code: -32603,
        message: "candidate failure".into(),
        data: None,
    };
    match mode.as_str() {
        "missing-catalog" => {
            capabilities.as_object_mut().unwrap().remove("aero_catalog");
        }
        "missing-history" => {
            capabilities.as_object_mut().unwrap().remove("aero_history");
        }
        "wrong-catalog" => capabilities["aero_catalog"] = json!(2),
        "wrong-history" | "migration-probe" => capabilities["aero_history"] = json!(2),
        "compatible" => {}
        _ => capabilities["state_check"] = json!(1),
    }
    let latest = mode == "migration-latest";
    let stage = mode == "staged" || latest;
    let contributions = if mode == "editable" {
        handlers.register(
            emp_modules::manifest::settings::NORMALIZE,
            |params, _, _| Ok(json!({"value":params["proposed"]})),
        );
        json!([{"type":"settings_section","section":"aero_profiles"}])
    } else {
        json!([])
    };
    let fail_initialize = mode == "migration-initialize";
    handlers.register(INITIALIZE, move |_, _, _| {
        if fail_initialize {
            return Err(fault());
        }
        if stage {
            let mut barrier = deadline.io(deadline.connect(gate.into()).unwrap());
            writeln!(barrier, "{}", json!({"initializing":true})).unwrap();
            let mut release = [0];
            barrier.read_exact(&mut release).unwrap();
            assert_eq!(release, [b'g']);
        }
        Ok(json!({"data_port":port,"manifest":{"id":"aero",
            "module_version":version,"host_api":{"major":3,"min_minor":u16::from(migration)},
            "capabilities":capabilities,"contributions":contributions}}))
    });
    let fail_drain = mode == "migration-drain";
    handlers.register(emp_modules::handshake::AERO_DRAIN, move |_, _, _| {
        Ok(json!(!fail_drain))
    });
    if migration {
        let first = std::sync::atomic::AtomicBool::new(true);
        handlers.register(
            emp_modules::handshake::AERO_LEGACY_PAIRS,
            move |profiles, _, _| {
                if latest && first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    assert_eq!(profiles[0]["planner"]["model"], "responses/model");
                }
                Ok(json!(
                    profiles
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|pair| pair["planner"] == pair["executor"])
                        .map(|pair| json!({"id":pair["id"],"name":pair["name"]}))
                        .collect::<Vec<_>>()
                ))
            },
        );
    }
    handlers.register(
        emp_modules::handshake::AERO_ACTIVATE,
        move |params, _, _| {
            if mode == "migration-activate" {
                return Err(fault());
            }
            if migration {
                return Ok(json!(
                    emp_modules::handshake::AeroActivated::MigrateLegacyPairs
                ));
            }
            if matches!(
                mode.as_str(),
                "compatible"
                    | "editable"
                    | "staged"
                    | "missing-catalog"
                    | "missing-history"
                    | "wrong-catalog"
                    | "wrong-history"
            ) {
                return Ok(Value::Null);
            }
            if mode == "reject" {
                let mut event = deadline.io(deadline.connect(gate.into()).unwrap());
                writeln!(event, "{}", json!({"activating":true})).unwrap();
                return Err(emp_modules::peer::ResponseError {
                    code: -32603,
                    message: "candidate activation failure".into(),
                    data: None,
                });
            }
            let path = PathBuf::from(params.as_str().unwrap()).join("sessions.sqlite3");
            let committed = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap()
            .query_row(
                "SELECT state FROM sessions WHERE id = 'last-turn'",
                [],
                |row| row.get::<_, String>(0),
            );
            let mut barrier = deadline.io(deadline.connect(gate.into()).unwrap());
            writeln!(barrier, "{}", json!({"committed":committed.is_ok()})).unwrap();
            match committed.as_deref() {
                Ok("c") | Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Value::Null),
                Ok("r") => Err(emp_modules::peer::ResponseError {
                    code: -32603,
                    message: "candidate activation failure".into(),
                    data: None,
                }),
                _ => Err(emp_modules::peer::ResponseError {
                    code: -32010,
                    message: "Aero state unavailable".into(),
                    data: None,
                }),
            }
        },
    );
    Peer::connect(Side::Module, input, output, handlers)
        .unwrap()
        .wait()
        .unwrap();
    drop(data);
}

#[test]
fn api3_upgrade_waits_for_the_last_api2_commit_and_restores_api2_on_failure() {
    for action in [b'c', b'r'] {
        check_handoff(action, false);
    }
}

#[test]
fn api3_upgrade_does_not_publish_after_abnormal_api2_exit() {
    check_handoff(b'x', false);
}

#[test]
fn aero_fallback_does_not_republish_corrupt_shared_state() {
    check_handoff(b'b', false);
}

#[test]
fn aero_handoff_deadline_releases_change_and_core_shutdown_reaps_before_closing_the_log() {
    check_handoff(b't', false);
}

#[test]
fn compatible_api3_aero_leaves_a_zero_byte_database_unchanged() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let gate = sideband();
    let candidate = worker(&workspace, "compatible", gate.local_addr().unwrap());
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let artifact = candidate.stage(&directory);
    let db = workspace.root.join("aero/sessions.sqlite3");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    fs::write(&db, []).unwrap();
    let emp = start_with_modules(
        &workspace,
        &json!({"aero":{"enabled":true,"versions":{},
        "by_host_api":{"3":{"artifact":artifact}}}}),
    );
    let status = emp.status("aero");
    assert_eq!(status["active"], false);
    assert_eq!(status["error"], "aero_runtime_unavailable");
    assert_eq!(status["installed_version"], "0.10.19-beta");
    emp.stop();
    assert_eq!(fs::read(db).unwrap(), b"");
}

#[test]
fn aero_official_install_rejects_incomplete_contracts_at_probe() {
    for (mode, status) in [
        ("missing-catalog", 409),
        ("missing-history", 409),
        ("wrong-catalog", 409),
        ("wrong-history", 409),
        ("compatible", 200),
    ] {
        let workspace = Workspace::new();
        workspace.write_config(json!({}));
        let gate = sideband();
        let candidate = worker(&workspace, mode, gate.local_addr().unwrap());
        let release = ModuleRelease::start(std::slice::from_ref(&candidate));
        let emp = release.start_emp(&workspace);
        let response = emp.post("/api/modules", &json!({"id":"aero","action":"install"}));
        assert_eq!(response.status, status, "{mode}: {}", response.text());
        assert_eq!(release.downloads(), 1, "{mode}");
        let state = emp.status("aero");
        if status == 200 {
            assert_eq!(state["active_revision"], candidate.digest);
        } else {
            assert_eq!(response.json()["error"]["code"], "incompatible_module");
            assert_eq!(state["active"], false);
            assert!(state["installed_version"].is_null());
        }
        emp.stop();
    }
}

#[test]
fn aero_cold_start_skips_incompatible_api3_and_uses_previous_then_api2() {
    for (mode, previous) in [
        ("missing-catalog", true),
        ("missing-history", false),
        ("wrong-catalog", false),
        ("wrong-history", true),
    ] {
        let workspace = Workspace::new();
        workspace.write_config(json!({}));
        let gate = sideband();
        let address = gate.local_addr().unwrap();
        let directory = workspace.root.join("state/modules");
        fs::create_dir_all(&directory).unwrap();
        let current = worker(&workspace, mode, address).stage(&directory);
        let api2 = worker(&workspace, "candidate-v2", address).stage(&directory);
        let mut installs = json!({"aero":{"enabled":true,"versions":{},"artifact":api2,
            "by_host_api":{"3":{"artifact":current}}}});
        let expected = if previous {
            let fallback = worker(&workspace, "compatible", address).stage(&directory);
            installs["aero"]["by_host_api"]["3"]["previous"] = fallback.clone();
            fallback
        } else {
            api2
        };
        let emp = start_with_modules(&workspace, &installs);
        let state = emp.status("aero");
        assert_eq!(
            state["active_revision"], expected["digest"],
            "{mode}: {state}"
        );
        assert_eq!(state["active_version"], expected["version"], "{mode}");
        emp.stop();
    }
}

#[test]
fn api2_update_rechecks_state_after_the_previous_worker_exits() {
    check_handoff(b'b', true);
}

fn check_handoff(action: u8, same_generation: bool) {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let gate = sideband();
    let address = gate.local_addr().unwrap();
    let old = worker(&workspace, "previous", address);
    let candidate = worker(
        &workspace,
        if same_generation {
            "candidate-v2"
        } else {
            "candidate"
        },
        address,
    );
    let candidate_digest = candidate.digest.clone();
    let release = ModuleRelease::start(&[]);
    release.publish(&candidate, Fault::None);
    let background = (!same_generation).then(|| release.hold_release_list());
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let old_artifact = old.stage(&directory);
    save_modules(
        &workspace,
        &json!({"aero":{"enabled":true,"versions":{},"artifact":old_artifact}}),
    );
    let settings = fs::read(directory.join("modules.json")).unwrap();
    let database = workspace.root.join("aero/sessions.sqlite3");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, state TEXT NOT NULL)",
            [],
        )
        .unwrap();
    let mut command = workspace.command();
    command
        .env("PATH", workspace.root.join("empty-bin"))
        .args(workspace.serve_arguments());
    release.configure_command(&mut command);
    let emp = ModuleEmp::spawn(&workspace, command);
    let _background = background.map(HeldResponse::await_migration);
    assert_eq!(emp.status("aero")["active"], true);
    let wait = Deadline::after(io_timeout());
    let timed_out = std::thread::scope(|scope| {
        let update =
            scope.spawn(|| emp.post("/api/modules", &json!({"id":"aero","action":"update"})));
        let mut exiting = Observation::next(&gate, &wait);
        assert_eq!(exiting.value["retiring"], true);
        let status = emp.status("aero");
        assert_eq!(status["draining"], true, "{status}");
        assert_eq!(status["active_revision"], old.digest);
        if action != b't' {
            exiting.send(action, &wait);
            if action != b'x' {
                assert_eq!(exiting.read(&wait), Some(b'd'));
                if !same_generation {
                    assert_eq!(
                        Observation::next(&gate, &wait).value["committed"],
                        action != b'b'
                    );
                }
            }
        }
        let response = update.join().unwrap();
        assert_eq!(
            response.status,
            if action == b'c' { 200 } else { 409 },
            "{}",
            response.text()
        );
        if action == b't' {
            assert_eq!(
                response.json()["error"]["code"],
                "module exit unavailable",
                "{:?}",
                journal_records(&workspace)
            );
        }
        (action == b't').then_some(exiting)
    });
    let status = emp.status("aero");
    if let Some(mut old_process) = timed_out {
        assert_eq!(status["active"], false, "{status}");
        assert!(status["active_revision"].is_null(), "{status}");
        assert_eq!(fs::read(directory.join("modules.json")).unwrap(), settings);
        let retry = emp.post("/api/modules", &json!({"id":"aero","action":"enable"}));
        assert_eq!(retry.status, 409, "{}", retry.text());
        assert_eq!(retry.json()["error"]["code"], "module exit unavailable");
        emp.stop();
        assert_eq!(old_process.read(&wait), None);
        let records = journal_records(&workspace);
        let generation = records
            .iter()
            .find(|entry| {
                entry["event"] == "module_retiring"
                    && entry["fields"]["reason"] == "protocol_upgrade"
            })
            .unwrap()["fields"]["generation"]
            .clone();
        let exit = records
            .iter()
            .position(|entry| {
                entry["event"] == "module_process_exit"
                    && entry["fields"]["generation"] == generation
            })
            .expect("retired Aero exit must appear in the journal");
        let shutdown = records
            .iter()
            .position(|entry| entry["event"] == "shutdown_complete")
            .unwrap();
        assert!(exit < shutdown, "{records:?}");
        return;
    }
    if action == b'b' {
        assert_eq!(status["active"], false, "{status}");
        assert_eq!(status["error"], "aero_runtime_unavailable");
        assert_eq!(fs::read(&database).unwrap(), b"");
    } else {
        assert_eq!(status["active"], true, "{status}");
        assert_eq!(
            status["active_revision"],
            if action == b'c' {
                candidate_digest.as_str()
            } else {
                old.digest.as_str()
            }
        );
    }
    if action != b'c' {
        assert_eq!(fs::read(directory.join("modules.json")).unwrap(), settings);
    }
    emp.stop();
    if same_generation {
        return;
    }
    let records = journal_records(&workspace);
    let retiring = records
        .iter()
        .find(|entry| {
            entry["event"] == "module_retiring" && entry["fields"]["reason"] == "protocol_upgrade"
        })
        .unwrap();
    let generation = &retiring["fields"]["generation"];
    assert!(
        records
            .iter()
            .any(|entry| entry["event"] == "module_stderr_summary"
                && &entry["fields"]["generation"] == generation
                && entry["fields"]["version"] == old.version
                && entry["fields"]["phase"] == "retiring"
                && entry["fields"]["lines"].as_u64().unwrap() >= 1)
    );
    assert!(
        !records
            .iter()
            .any(|entry| entry.to_string().contains("API2 Aero retiring"))
    );
    assert!(
        records
            .iter()
            .any(|entry| entry["event"] == "module_process_exit"
                && &entry["fields"]["generation"] == generation
                && entry["fields"]["exit_code"] == if action == b'x' { 7 } else { 0 })
    );
}

fn journal_records(workspace: &Workspace) -> Vec<Value> {
    fs::read_dir(workspace.root.join("state/logs"))
        .unwrap()
        .flat_map(|entry| {
            fs::read_to_string(entry.unwrap().path())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn aero_start_failure_reports_the_hello_error_and_exit_status() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let gate = sideband();
    let broken = worker(&workspace, "broken-hello", gate.local_addr().unwrap());
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    fs::create_dir(workspace.root.join("aero")).unwrap();
    let emp = start_with_modules(
        &workspace,
        &json!({"aero":{"enabled":false,"versions":{},"artifact":broken.stage(&directory)}}),
    );

    let response = emp.post("/api/modules", &json!({"id":"aero","action":"enable"}));
    assert_eq!(response.status, 409, "{}", response.text());
    assert_eq!(response.json()["error"]["code"], "module_start_failed");
    emp.stop();

    let records = journal_records(&workspace);
    let failed = records
        .iter()
        .find(|entry| entry["event"] == "module_start_failed")
        .expect("Core must record the API2 startup error");
    let fields = &failed["fields"];
    assert_eq!(fields["module"], "aero");
    assert_eq!(fields["stage"], "receive_hello");
    assert_eq!(fields["error"], "Disconnected");
    assert!(records.iter().any(|entry| {
        entry["event"] == "module_process_exit"
            && entry["fields"]["generation"] == fields["generation"]
            && entry["fields"]["exit_code"] == 7
    }));
}

#[test]
fn aero_can_change_again_after_a_concurrent_control_failure_reaps_its_worker() {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let gate = sideband();
    let address = gate.local_addr().unwrap();
    let old = worker(&workspace, "broken-control", address);
    let candidate = worker(&workspace, "staged", address);
    let release = ModuleRelease::start(&[candidate]);
    let background = release.hold_release_list();
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let artifact = old.stage(&directory);
    save_modules(
        &workspace,
        &json!({"aero":{"enabled":true,"versions":{},"artifact":artifact}}),
    );
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    release.configure_command(&mut command);
    let emp = ModuleEmp::spawn(&workspace, command);
    let _background = HeldResponse::await_migration(background);

    for first in [true, false] {
        std::thread::scope(|scope| {
            let update =
                scope.spawn(|| emp.post("/api/modules", &json!({"id":"aero","action":"update"})));
            let deadline = Deadline::after(io_timeout());
            let mut initializing = Observation::next(&gate, &deadline);
            assert_eq!(initializing.value["initializing"], true);
            if first {
                let response = post_inference(
                    &emp,
                    "/v1/responses",
                    "handoff-control-failure",
                    &json!({"model":"aero/Inference","input":"first turn"}),
                );
                assert_ne!(response.status, 200, "{}", response.text());
            }
            initializing.send(b'g', &deadline);
            let response = update.join().unwrap();
            if first {
                assert_eq!(response.status, 409, "{}", response.text());
                assert_eq!(response.json()["error"]["code"], "module exit unavailable");
            } else {
                assert_eq!(response.status, 200, "{}", response.text());
            }
        });
        if first {
            emp.change("aero", "enable");
            assert_eq!(emp.status("aero")["active_revision"], old.digest);
        }
    }
    emp.change("aero", "disable");
    emp.change("aero", "uninstall");
    assert!(emp.status("aero")["installed_version"].is_null());
    emp.stop();
}

#[test]
fn ordinary_startup_persists_aero_fallback_even_when_its_database_is_corrupt() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let gate = sideband();
    let address = gate.local_addr().unwrap();
    let selected = worker(&workspace, "previous", address);
    let fallback = worker(&workspace, "candidate-v2", address);
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let db = workspace.root.join("aero/sessions.sqlite3");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    fs::write(&db, []).unwrap();
    let installs = json!({"aero":{"enabled":true,"versions":{},
        "artifact":{"digest":selected.digest,"version":selected.version},
        "previous":fallback.stage(&directory)}});
    let emp = start_with_modules(&workspace, &installs);
    let status = emp.status("aero");
    assert_eq!(status["active"], false);
    assert_eq!(status["error"], "aero_runtime_unavailable");
    assert_eq!(status["installed_version"], fallback.version);
    emp.stop();

    let path = directory.join("modules.json");
    let persisted: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(persisted["aero"]["artifact"]["digest"], fallback.digest);
    assert!(persisted["aero"]["previous"].is_null());
    selected.stage(&directory);
    let emp = start_with_modules(&workspace, &persisted);
    assert_eq!(emp.status("aero")["installed_version"], fallback.version);
    emp.stop();
}

#[test]
fn team_publish_releases_the_change_claim_when_history_is_a_fifo() {
    team_change_refuses_fifo("enable", "team-budget-notices.json", "module_start_failed");
}

#[test]
fn damaged_team_profile_uninstall_releases_the_change_claim_when_device_id_is_a_fifo() {
    team_change_refuses_fifo(
        "uninstall",
        "team-device-id",
        "workspace_local_storage_unavailable",
    );
}

fn team_change_refuses_fifo(action: &str, fifo: &str, error: &str) {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let executable = workspace.root.join("team-fixture");
    let version = "1.0.0";
    let hello = json!({"module":"team","protocol":1,"host_api":2,"module_version":version,"version":version});
    let panel = json!({"value":"export default {}"});
    emp_test_support::write_executable(
        &executable,
        &format!(
            "#!/bin/sh\nprintf '%s\n' '{hello}'\nwhile read -r command; do printf '%s\n' '{panel}'; done\n"
        ),
    );
    let team = BuiltModule::from_binary(&executable, "team");
    let state = workspace.root.join("state");
    let directory = state.join("modules");
    fs::create_dir_all(&directory).unwrap();
    if action == "uninstall" {
        fs::write(state.join("team-profile.json"), b"{").unwrap();
    }
    let emp = start_with_modules(
        &workspace,
        &json!({"team":{"enabled":false,"versions":{},"artifact":team.stage(&directory)}}),
    );
    assert!(
        Command::new("mkfifo")
            .arg(state.join(fifo))
            .status()
            .unwrap()
            .success()
    );
    let response = emp.post("/api/modules", &json!({"id":"team","action":action}));
    assert_eq!(response.status, 409, "{action}: {}", response.text());
    assert_eq!(response.json()["error"]["code"], error);
    assert_eq!(emp.status("team")["active"], false);
    emp.stop();
}

#[test]
fn team_profile_fifo_does_not_block_core_startup() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let profile = workspace.root.join("state/team-profile.json");
    fs::create_dir_all(profile.parent().unwrap()).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&profile)
            .status()
            .unwrap()
            .success()
    );
    let emp = workspace.start();
    assert_eq!(emp.get("/api/modules").status, 200);
    emp.stop();
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn aero_corrupt_sqlite_is_unavailable_and_is_preserved() {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let database = workspace.root.join("aero/sessions.sqlite3");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    for api3 in [false, true] {
        let installs = json!({"aero":aero_install(&workspace, api3)});
        for setup in [
            "invalid-header",
            "empty-file",
            "missing-column",
            "non-unique-id",
        ] {
            match setup {
                "invalid-header" => fs::write(&database, [b'x'; 256]).unwrap(),
                "empty-file" => fs::write(&database, []).unwrap(),
                _ => {
                    let schema = if setup == "missing-column" {
                        "CREATE TABLE sessions (id TEXT PRIMARY KEY)"
                    } else {
                        "CREATE TABLE sessions (id TEXT, state TEXT)"
                    };
                    rusqlite::Connection::open(&database)
                        .unwrap()
                        .execute(schema, [])
                        .unwrap();
                }
            }
            let original = fs::read(&database).unwrap();
            let emp = start_with_modules(&workspace, &installs);
            let status = emp.status("aero");
            assert_eq!(status["active"], false, "API3={api3}, {setup}: {status}");
            assert_eq!(status["error"], "aero_runtime_unavailable");
            emp.stop();
            assert_eq!(fs::read(&database).unwrap(), original);
            fs::remove_file(&database).unwrap();
        }
        let emp = start_with_modules(&workspace, &installs);
        assert_eq!(emp.status("aero")["active"], true);
        emp.stop();
        if database.exists() {
            fs::remove_file(&database).unwrap();
        }
    }
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_continues_a_session_committed_by_api2() {
    packaged_handoff(false);
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api2_continues_the_session_after_a_candidate_fails_to_activate() {
    packaged_handoff(true);
}

fn api3_baseline() -> BuiltModule {
    let path = PathBuf::from(std::env::var_os("EMP_E2E_AERO_API3_BASELINE_PACKAGE").unwrap());
    let version = std::env::var("EMP_E2E_AERO_API3_BASELINE_VERSION").unwrap();
    let module = BuiltModule::from_api3_binary(&path, "aero", &version);
    assert_eq!(
        module.digest,
        std::env::var("EMP_E2E_AERO_API3_BASELINE_SHA256").unwrap()
    );
    module
}

fn legacy_pair_fixture(upstream: &Upstream, profiles: Value) -> Workspace {
    let workspace = Workspace::with_routes(upstream);
    let mut configuration: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    configuration["aero_profiles"] = profiles;
    workspace.write_config(configuration);
    fs::create_dir_all(workspace.root.join("state/modules")).unwrap();
    workspace
}

fn removed_pairs(emp: &ModuleEmp) -> Value {
    super::super::report(emp, "/api/modules")["aero_removed_pairs"].clone()
}

#[test]
fn aero_candidate_failures_and_disabled_preparation_do_not_migrate_pairs() {
    let upstream = Upstream::start();
    let gate = sideband();
    for (mode, enabled, expected) in [
        ("migration-initialize", true, 409),
        ("migration-probe", true, 409),
        ("migration-drain", true, 409),
        ("migration-activate", true, 409),
        ("migration-disabled", false, 200),
    ] {
        let workspace = legacy_pair_fixture(
            &upstream,
            json!([pair("aero/old", "Old", "responses/model")]),
        );
        let address = gate.local_addr().unwrap();
        let baseline = worker(&workspace, "compatible", address);
        let candidate = worker(&workspace, mode, address);
        let directory = workspace.root.join("state/modules");
        save_modules(
            &workspace,
            &json!({"aero":{"enabled":enabled,"versions":{},
            "by_host_api":{"3":{"artifact":baseline.stage(&directory)}}}}),
        );
        let release = ModuleRelease::start(&[candidate]);
        let emp = release.start_emp(&workspace);
        let before = fs::read(&workspace.config_path).unwrap();
        let installs = fs::read(directory.join("modules.json")).unwrap();
        let reply = emp.post("/api/modules", &json!({"id":"aero","action":"update"}));
        assert_eq!(reply.status, expected, "{mode}: {}", reply.text());
        assert_eq!(fs::read(&workspace.config_path).unwrap(), before, "{mode}");
        assert!(!directory.join("aero-legacy-pairs.json").exists(), "{mode}");
        assert_eq!(removed_pairs(&emp), json!([]), "{mode}");
        if enabled {
            assert_eq!(
                fs::read(directory.join("modules.json")).unwrap(),
                installs,
                "{mode}"
            );
            let status = emp.status("aero");
            assert_eq!(status["active"], true, "{mode}");
            assert_eq!(status["active_revision"], baseline.digest, "{mode}");
        } else {
            assert_eq!(emp.status("aero")["active"], false);
            assert_eq!(emp.status("aero")["installed_version"], "0.10.23-beta");
        }
        emp.stop();
    }
}

#[test]
fn aero_pair_migration_rechecks_a_saved_revision_before_removing() {
    let upstream = Upstream::start();
    let workspace = legacy_pair_fixture(
        &upstream,
        json!([
            pair("aero/edited", "Keep after edit", "responses/model"),
            pair("aero/remove", "Remove this", "responses/model"),
        ]),
    );
    let gate = sideband();
    let address = gate.local_addr().unwrap();
    let baseline = worker(&workspace, "editable", address);
    let candidate = worker(&workspace, "migration-latest", address);
    let directory = workspace.root.join("state/modules");
    save_modules(
        &workspace,
        &json!({"aero":{"enabled":true,"versions":{},
        "by_host_api":{"3":{"artifact":baseline.stage(&directory)}}}}),
    );
    let release = ModuleRelease::start(std::slice::from_ref(&candidate));
    let emp = release.start_emp(&workspace);
    std::thread::scope(|scope| {
        let update = scope.spawn(|| emp.change("aero", "update"));
        let deadline = Deadline::after(io_timeout());
        let mut initializing = Observation::next(&gate, &deadline);
        assert_eq!(initializing.value["initializing"], true);
        assert_eq!(removed_pairs(&emp), json!([]));
        assert!(!directory.join("aero-legacy-pairs.json").exists());
        let mut config = super::super::report(&emp, "/api/config");
        config["aero_profiles"][0]["planner"]["model"] = json!("test/model");
        config["aero_profiles"][1]["name"] = json!("New name");
        let saved = emp.post("/api/config", &config);
        assert_eq!(saved.status, 200, "{}", saved.text());
        initializing.send(b'g', &deadline);
        update.join().unwrap();
    });
    assert_eq!(emp.status("aero")["active_revision"], candidate.digest);
    assert_eq!(removed_pairs(&emp), json!(["New name"]));
    let profiles = super::super::report(&emp, "/api/config")["aero_profiles"].clone();
    assert_eq!(profiles.as_array().unwrap().len(), 1);
    assert_eq!(profiles[0]["planner"]["model"], "test/model");
    emp.stop();
}

#[test]
#[ignore = "needs two API3 packages; run cargo xtask module-e2e --aero-api3-baseline PATH"]
fn packaged_api3_cross_runtime_migrates_old_pairs_once_on_enable() {
    let baseline = api3_baseline();
    let candidate = super::super::packaged_module(true);
    let migrates = supports_direct(&candidate.version);
    let mut same_level = pair("aero/high", "Both high", "responses/model");
    same_level["planner"]["effort"] = json!("high");
    same_level["executor"]["effort"] = json!("high");
    let mut mixed = pair("aero/mixed", "Default and none", "responses/model");
    mixed["executor"]["effort"] = json!("none");
    let upstream = Upstream::start();
    let workspace = legacy_pair_fixture(
        &upstream,
        json!([
            pair("aero/default", "Both default", "responses/model"),
            same_level,
            mixed,
            pair(
                "aero/retained",
                "Same model name, different routes",
                "test/model"
            ),
        ]),
    );
    let directory = workspace.root.join("state/modules");
    let installed = |module: &BuiltModule| {
        json!({"aero":{"enabled":true,"versions":{},
        "by_host_api":{"3":{"artifact":module.stage(&directory)}}}})
    };
    save_modules(&workspace, &installed(&baseline));
    let release = ModuleRelease::start(std::slice::from_ref(&candidate));
    let emp = release.start_emp(&workspace);
    emp.active_processes(&baseline);
    let profiles =
        |emp: &ModuleEmp| super::super::report(emp, "/api/config")["aero_profiles"].clone();
    assert_eq!(profiles(&emp).as_array().unwrap().len(), 4);
    assert_eq!(removed_pairs(&emp), json!([]));
    if migrates {
        emp.change("aero", "update");
    } else {
        emp.change("aero", "disable");
        emp.change("aero", "enable");
    }
    emp.active_processes(&candidate);
    let names = if migrates {
        json!(["Both default", "Both high"])
    } else {
        json!([])
    };
    assert_eq!(removed_pairs(&emp), names);
    let retained = profiles(&emp);
    assert_eq!(
        retained.as_array().unwrap().len(),
        if migrates { 2 } else { 4 }
    );
    assert_eq!(
        retained
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .take(2)
            .map(|pair| pair["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["aero/retained", "aero/mixed"]
    );
    let mut config = super::super::report(&emp, "/api/config");
    config["aero_profiles"].as_array_mut().unwrap().push(pair(
        "aero/new",
        "Created after enable",
        "responses/model",
    ));
    let saved = emp.post("/api/config", &config);
    assert_eq!(saved.status, 200, "{}", saved.text());
    let expected = saved.json()["aero_profiles"].clone();
    emp.stop();

    let emp = start_with_modules(&workspace, &installed(&candidate));
    assert_eq!(profiles(&emp), expected);
    assert_eq!(removed_pairs(&emp), names);
    emp.stop();
    save_modules(&workspace, &installed(&baseline));
    let emp = release.start_emp(&workspace);
    emp.active_processes(&baseline);
    assert_eq!(profiles(&emp), expected);
    if migrates {
        emp.change("aero", "update");
        emp.active_processes(&candidate);
        assert_eq!(profiles(&emp), expected);
        assert_eq!(removed_pairs(&emp), names);
    }
    emp.stop();
}

#[test]
#[ignore = "needs two API3 packages; run cargo xtask module-e2e --aero-api3-baseline PATH"]
fn packaged_api3_cross_runtime_python_rust_python() {
    let baseline = api3_baseline();
    let candidate = super::super::packaged_module(true);
    api3_round_trip(&[&baseline, &candidate, &baseline]);
}

#[test]
#[ignore = "needs two API3 packages; run cargo xtask module-e2e --aero-api3-baseline PATH"]
fn packaged_api3_cross_runtime_rust_writer_python_reader() {
    api3_round_trip(&[&super::super::packaged_module(true), &api3_baseline()]);
}

fn api3_round_trip(generations: &[&BuiltModule]) {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let log = workspace.root.join("aero/events.jsonl");
    let mut history = Vec::new();
    let mut previous = Value::Null;
    for (index, module) in generations.iter().enumerate() {
        let artifact = module.stage(&directory);
        let emp = start_with_modules(
            &workspace,
            &json!({"aero":{
                "enabled":true,"versions":{},"by_host_api":{"3":{"artifact":artifact}}
            }}),
        );
        emp.active_processes(module);
        let post = |body| {
            let reply = post_inference(&emp, "/v1/responses", "api3-round-trip", &body);
            assert_eq!(reply.status, 200, "{}", reply.text());
            reply.json()
        };
        if let Some((last, prefix)) = history.split_last() {
            assert_eq!(last, &previous["output"][0]);
            assert_eq!(
                post(json!({"model":"aero/Inference","input":prefix})),
                previous
            );
            upstream.assert_idle();
        }
        let user = format!("User turn {index}");
        let answer = format!("Answer written by generation {index}");
        upstream.reply_response_script(&[super::super::response(
            "resp_round_trip",
            super::super::message("msg_round_trip", &answer),
            2,
            3,
        )]);
        let mut request = json!({"model":"aero/Inference","input":user});
        if !previous.is_null() {
            request["previous_response_id"] = previous["id"].clone();
        }
        let next = post(request);
        assert_ne!(next["id"], previous["id"]);
        assert_eq!(next["output"][0]["content"][0]["text"], answer);
        let input = upstream.next_forwarded().body.unwrap()["input"].to_string();
        for earlier in 0..index {
            for marker in [
                format!("User turn {earlier}"),
                format!("Answer written by generation {earlier}"),
            ] {
                assert!(input.contains(&marker), "{input}");
            }
        }
        history.push(json!({"role":"user","content":user}));
        history.push(next["output"][0].clone());
        previous = next;
        emp.stop();
    }
    let log = fs::read_to_string(log).unwrap();
    let events: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let session = events[0]["session"].as_str().unwrap();
    assert_eq!(session.len(), 12);
    assert!(events.iter().all(|event| event["session"] == session));
    let kinds: Vec<_> = events
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["model_start", "model_done"]
            .into_iter()
            .chain((1..generations.len()).flat_map(|_| ["replay", "model_start", "model_done"]))
            .collect::<Vec<_>>()
    );
}

fn packaged_handoff(fail: bool) {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    upstream.reply_response_script(&[
        super::super::response(
            "resp_s12d_old",
            super::super::message("msg_old", "Committed history"),
            2,
            3,
        ),
        super::super::response(
            "resp_s12d_next",
            super::super::message("msg_next", "Committed history"),
            2,
            3,
        ),
    ]);
    let gate = fail.then(sideband);
    let candidate = if let Some(gate) = &gate {
        worker(&workspace, "reject", gate.local_addr().unwrap())
    } else {
        super::super::packaged_module(true)
    };
    let release = ModuleRelease::start(&[candidate]);
    let background = release.hold_release_list();
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let (installs, starts) = if fail {
        let (old, starts) = super::super::packaged_module(false).stage_with_start_log(&directory);
        (
            json!({"aero":{"enabled":true,"versions":{},"artifact":old}}),
            Some(starts),
        )
    } else {
        (json!({"aero":aero_install(&workspace, false)}), None)
    };
    save_modules(&workspace, &installs);
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    release.configure_command(&mut command);
    let emp = ModuleEmp::spawn(&workspace, command);
    let _background = HeldResponse::await_migration(background);
    let first = post_inference(
        &emp,
        "/v1/responses",
        "s12d-session",
        &json!({"model":"aero/Inference","input":"old turn"}),
    );
    assert_eq!(first.status, 200, "{}", first.text());
    upstream.next_forwarded();
    let previous = first.json()["id"].clone();
    assert!(previous.as_str().is_some_and(|id| !id.is_empty()));
    if let (Some(gate), Some(starts)) = (gate, starts) {
        let prior = fs::read_to_string(&starts).unwrap();
        let response = emp.post("/api/modules", &json!({"id":"aero","action":"update"}));
        assert_eq!(response.status, 409, "{}", response.text());
        let observed = Observation::next(&gate, &Deadline::after(io_timeout()));
        assert_eq!(observed.value["activating"], true);
        let after = fs::read_to_string(starts).unwrap();
        let restored = after.strip_prefix(&prior).unwrap();
        assert_eq!(prior.lines().count(), 1);
        assert_eq!(restored.lines().count(), 1);
        assert_ne!(prior, restored);
        assert!(emp.status("aero")["active"].as_bool().unwrap());
        assert_eq!(
            emp.status("aero")["active_revision"],
            installs["aero"]["artifact"]["digest"]
        );
    } else {
        emp.change("aero", "update");
    }
    let continued = post_inference(
        &emp,
        "/v1/responses",
        "s12d-session",
        &json!({"model":"aero/Inference","input":"next turn","previous_response_id":previous}),
    );
    assert_eq!(continued.status, 200, "{}", continued.text());
    let reply = continued.json();
    let id = reply["id"].as_str().expect("continued response ID");
    assert!(!id.is_empty());
    assert_ne!(reply["id"], previous);
    assert_eq!(
        continued.json()["output"][0]["content"][0]["text"],
        "Committed history"
    );
    let forwarded = upstream.next_forwarded().body.unwrap()["input"].to_string();
    for marker in ["old turn", "Committed history", "next turn"] {
        assert!(forwarded.contains(marker), "{forwarded}");
    }
    emp.stop();
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_reports_unreadable_sqlite_as_host_io() {
    use std::os::unix::fs::PermissionsExt;

    let workspace = Workspace::new();
    let state = workspace.root.join("aero");
    fs::create_dir(&state).unwrap();
    let database = state.join("sessions.sqlite3");
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, state TEXT NOT NULL)",
            [],
        )
        .unwrap();
    fs::set_permissions(&database, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&database).is_ok() {
        eprintln!(
            "skipping unreadable Aero database: current identity can bypass file permissions"
        );
        return;
    }
    let (mut child, reader, writer) = launch(Command::new(package()));
    let peer = Peer::connect(Side::Host, reader, writer, Handlers::default()).unwrap();
    let deadline = Deadline::after(io_timeout());
    initialize(&peer, &state, &deadline);
    let activation = peer.handle().call(
        emp_modules::handshake::AERO_ACTIVATE,
        json!(state),
        deadline.remaining(),
    );
    fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(activation, Err(CallError::Remote(error)) if error.code == -32011));
    peer.handle().close_output();
    assert!(child.wait_until(deadline).unwrap().status.success());
    peer.wait().unwrap();
}
