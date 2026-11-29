use super::*;
use crate::e2e::modules_v3::fixture::{Observation, sideband};
use crate::support::modules::ModuleRelease;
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
    if mode == "previous" {
        BuiltModule::from_binary(&path, "aero")
    } else {
        BuiltModule::from_api3_binary(&path, "aero", candidate_version(mode))
    }
}

fn candidate_version(mode: &str) -> &'static str {
    if mode == "compatible" {
        "0.10.19-beta"
    } else {
        super::super::version(true)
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
    let deadline = Deadline::after(io_timeout());
    let gate: SocketAddrV4 = std::env::var(GATE).unwrap().parse().unwrap();
    let db = PathBuf::from(std::env::var_os(DB).unwrap());
    let version = if mode == "previous" {
        super::super::version(false)
    } else {
        candidate_version(&mode)
    };
    if mode == "previous" {
        use std::io::BufRead;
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
            assert_eq!(command["command"], "read_panel");
            writeln!(
                output,
                "{}",
                json!({"value":"export default {}","error":null})
            )
            .unwrap();
        }
        let marker = db.with_extension("retired");
        if marker.exists() || !db.parent().unwrap().exists() {
            return;
        }
        fs::write(marker, []).unwrap();
        writeln!(io::stderr(), "API2 Aero retiring").unwrap();
        let mut barrier = deadline.io(deadline.connect(gate.into()).unwrap());
        writeln!(barrier, "{}", json!({"retiring":true})).unwrap();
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

    let mut handlers = Handlers::default();
    let data = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = data.local_addr().unwrap().port();
    let capabilities = if mode == "compatible" {
        json!({"lifecycle":1})
    } else {
        json!({"lifecycle":1,"state_check":1})
    };
    handlers.register(INITIALIZE, move |_, _, _| {
        Ok(json!({"data_port":port,"manifest":{"id":"aero",
            "module_version":version,"host_api":{"major":3,"min_minor":0},
            "capabilities":capabilities,"contributions":[]}}))
    });
    handlers.register(emp_modules::handshake::AERO_DRAIN, |_, _, _| {
        Ok(json!(true))
    });
    handlers.register(
        emp_modules::handshake::AERO_ACTIVATE,
        move |params, _, _| {
            if mode == "compatible" {
                return Ok(Value::Null);
            }
            if mode == "reject" {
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
        check_handoff(action);
    }
}

#[test]
fn api3_upgrade_does_not_publish_after_abnormal_api2_exit() {
    check_handoff(b'x');
}

#[test]
fn aero_fallback_does_not_republish_corrupt_shared_state() {
    check_handoff(b'b');
}

#[test]
fn aero_handoff_deadline_releases_change_and_shutdown_can_reap_the_old_process() {
    check_handoff(b't');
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

fn check_handoff(action: u8) {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let gate = sideband();
    let address = gate.local_addr().unwrap();
    let old = worker(&workspace, "previous", address);
    let candidate = worker(&workspace, "candidate", address);
    let candidate_digest = candidate.digest.clone();
    let release = ModuleRelease::start(&[candidate]);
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
                assert_eq!(
                    Observation::next(&gate, &wait).value["committed"],
                    action != b'b'
                );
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
            assert_eq!(response.json()["error"]["code"], "module exit unavailable");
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
    let records: Vec<Value> = fs::read_dir(workspace.root.join("state/logs"))
        .unwrap()
        .flat_map(|entry| {
            fs::read_to_string(entry.unwrap().path())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect::<Vec<_>>()
        })
        .collect();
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
    let candidate = if fail {
        let gate = sideband();
        worker(&workspace, "reject", gate.local_addr().unwrap())
    } else {
        super::super::packaged_module(true)
    };
    let release = ModuleRelease::start(&[candidate]);
    let installs = json!({"aero":aero_install(&workspace, false)});
    save_modules(&workspace, &installs);
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    release.configure_command(&mut command);
    let emp = ModuleEmp::spawn(&workspace, command);
    let first = post_inference(
        &emp,
        "/v1/responses",
        "s12d-session",
        &json!({"model":"aero/Inference","input":"old turn"}),
    );
    assert_eq!(first.status, 200, "{}", first.text());
    upstream.next_forwarded();
    let previous = first.json()["id"].clone();
    if fail {
        let response = emp.post("/api/modules", &json!({"id":"aero","action":"update"}));
        assert_eq!(response.status, 409, "{}", response.text());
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
    assert_ne!(continued.json()["id"], previous);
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
