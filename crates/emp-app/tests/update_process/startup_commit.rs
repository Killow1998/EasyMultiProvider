use super::*;
use crate::support::{Upstream, Workspace, http, modules::eventually, write_file};
use emp_updater::worker::UPDATE_READY_WAIT;
use serde_json::{Value, json};
use std::{cell::Cell, fs, path::PathBuf};

mod migration;

const DEVICE_KEY: &str =
    "emp-client-0000000000000000000000000000000000000000000000000000000000000001";
const TEAM_VERSION: &str = "0.1.14";
const TEAM_WORKSPACE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TEAM_MEMBER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const NONCE: &str = "startup-commit-fixture";

#[test]
fn candidate_process() {
    let Ok(mode) = std::env::var("EMP_TEST_CONFIRM_MODULE") else {
        return;
    };
    if let Ok(address) = std::env::var("EMP_TEST_CONFIRM_BARRIER") {
        let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
        let mut stream = deadline.io(deadline.connect(address.parse().unwrap()).unwrap());
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    }
    let mut output = fs::OpenOptions::new()
        .write(true)
        .open("/dev/fd/3")
        .unwrap();
    let input = BufReader::new(std::io::stdin());
    if mode == "team" {
        return emp_mod_team_api3::run(input, output).unwrap();
    }
    let version = api2_version(&mode);
    writeln!(
        output,
        "{}",
        json!({"module":mode,"version":version,
        "module_version":version,"protocol":1,"host_api":2})
    )
    .unwrap();
    for line in input.lines() {
        let command: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let reply = if command["command"] == "read_panel" {
            Ok(json!("fixture panel"))
        } else {
            match mode.as_str() {
                "gateway" => emp_mod_gateway::handle(serde_json::from_value(command).unwrap()),
                "aggregate" => emp_mod_aggregate::handle(serde_json::from_value(command).unwrap()),
                _ => panic!("unexpected fixture candidate {mode}"),
            }
        };
        match reply {
            Ok(value) => write!(output, "{}", json!({"value":value,"error":null})),
            Err(error) => write!(output, "{}", json!({"value":null,"error":error})),
        }
        .unwrap();
        writeln!(output).unwrap();
    }
}

fn api2_version(id: &str) -> &'static str {
    let (source, prefix) = match id {
        "aero" => (
            include_str!("../../../../modules/aero/worker.py"),
            "VERSION = \"",
        ),
        "gateway" => (
            include_str!("../../../emp-mod-gateway/Cargo.toml"),
            "version = \"",
        ),
        "aggregate" => (
            include_str!("../../../emp-mod-aggregate/Cargo.toml"),
            "version = \"",
        ),
        _ => panic!("unexpected API2 fixture candidate {id}"),
    };
    source
        .lines()
        .find_map(|line| line.strip_prefix(prefix)?.strip_suffix('"'))
        .expect("API2 package version")
}

struct UpdateFixture {
    workspace: Workspace,
    target: PathBuf,
    job: PathBuf,
    modules: PathBuf,
    port: Cell<Option<u16>>,
    legacy_prepared: bool,
    required: Vec<Value>,
    pending: Vec<&'static str>,
}

impl UpdateFixture {
    fn new(workspace: Workspace) -> Self {
        let job = workspace.root.join(".emp-update-confirmation");
        let target = workspace.root.join("EMP");
        let modules = workspace.root.join("state/modules");
        fs::create_dir_all(&job).unwrap();
        fs::create_dir_all(&modules).unwrap();
        let binary = Path::new(env!("CARGO_BIN_EXE_EMP"));
        if fs::hard_link(binary, job.join("candidate")).is_err() {
            fs::copy(binary, job.join("candidate")).unwrap();
        }
        let old = format!(
            "#!/bin/sh\nexec {} \"$@\"\n",
            shlex::try_quote(binary.to_str().unwrap()).unwrap()
        );
        emp_test_support::write_executable(&target, &old);
        Self {
            workspace,
            target,
            job,
            modules,
            port: Cell::new(None),
            legacy_prepared: false,
            required: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn stage(&mut self, id: &str, break_handshake: bool) -> Value {
        self.stage_with(id, break_handshake, "")
    }

    fn stage_with(&mut self, id: &str, break_handshake: bool, setup: &str) -> Value {
        let executable = std::env::current_exe().unwrap();
        let executable = shlex::try_quote(executable.to_str().unwrap()).unwrap();
        let starts = self.modules.join(format!("{id}.starts"));
        let starts = shlex::try_quote(starts.to_str().unwrap()).unwrap();
        let work = if break_handshake {
            "printf 'broken handshake\\n'".into()
        } else {
            format!(
                "EMP_TEST_CONFIRM_MODULE={id} exec {executable} --exact startup_commit::candidate_process --nocapture 3>&1 1>&2"
            )
        };
        let script = format!("#!/bin/sh\nprintf '%s\\n' \"$$\" >> {starts}\n{setup}\n{work}\n");
        let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
        emp_test_support::write_executable(&self.modules.join(format!("{id}-{digest}")), &script);
        let api3 = id == "team";
        let version = if api3 { TEAM_VERSION } else { api2_version(id) };
        self.required.push(
            json!({"id":id,"host_api":if api3 {3} else {2},"version":version,"digest":digest}),
        );
        json!({"version":version,"digest":digest})
    }

    fn starts(&self, id: &str) -> Vec<u32> {
        fs::read_to_string(self.modules.join(format!("{id}.starts")))
            .unwrap()
            .lines()
            .map(|pid| pid.parse().unwrap())
            .collect()
    }

    fn port(&self) -> u16 {
        self.port.get().expect("Core listener ready")
    }

    fn listeners(config: &Path) -> Vec<u16> {
        let logs = config.parent().unwrap().join("state/logs");
        let mut files: Vec<_> = fs::read_dir(&logs)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        files.sort();
        files
            .iter()
            .filter_map(|path| fs::read_to_string(path).ok())
            .flat_map(|text| {
                text.lines()
                    .filter_map(|line| {
                        let event = serde_json::from_str::<Value>(line).ok()?;
                        (event["event"] == "service_listening")
                            .then(|| event["fields"]["port"].as_u64())?
                    })
                    .collect::<Vec<_>>()
            })
            .map(|port| {
                assert!(port >= 4300, "fixture management port {port}");
                port.try_into().unwrap()
            })
            .collect()
    }

    fn observe_listener(&self, config: &Path, deadline: &Deadline) {
        let port = eventually(deadline, "Core reports its listener", || {
            Self::listeners(config).first().copied()
        });
        self.port.set(Some(port));
    }

    fn write_plan(&self) -> PathBuf {
        let path = self.job.join("plan.json");
        let mut plan = json!({
            "target":self.target,"candidate":self.job.join("candidate"),"relative_binary":"",
            "parents":[],"args":self.workspace.serve_arguments(),"version":env!("CARGO_PKG_VERSION"),"nonce":NONCE
        });
        if self.legacy_prepared {
            plan["modules_prepared"] = json!(true);
        } else if !self.required.is_empty() || !self.pending.is_empty() {
            plan["modules_prepared"] = json!(true);
            plan["module_preparation"] =
                json!({"required":self.required,"pending_restore":self.pending});
        }
        write_file(&path, &plan.to_string());
        path
    }

    fn start_candidate(&self) -> ChildGuard {
        self.start_candidate_with(|_| {})
    }

    fn start_candidate_with(&self, configure: impl FnOnce(&mut Command)) -> ChildGuard {
        self.write_plan();
        fs::rename(&self.target, self.job.join("previous")).unwrap();
        fs::rename(self.job.join("candidate"), &self.target).unwrap();
        let mut command = self.workspace.command_for(&self.target);
        command
            .args(self.workspace.serve_arguments())
            .env("EMP_UPDATE_READY", self.job.join("ready.json"))
            .stdout(Stdio::null());
        configure(&mut command);
        ChildGuard(command.spawn().unwrap())
    }

    fn validated_ready(&self, deadline: &Deadline) {
        let path = self.job.join("ready.json");
        let ready = eventually(deadline, "worker observes ready", || fs::read(&path).ok());
        let expected = json!({"nonce":NONCE,"version":env!("CARGO_PKG_VERSION")});
        assert_eq!(serde_json::from_slice::<Value>(&ready).unwrap(), expected);
        assert_eq!(ready, serde_json::to_vec(&expected).unwrap());
        write_file(
            &self.job.join("worker-status.json"),
            r#"{"phase":"complete"}"#,
        );
        self.observe_listener(&self.workspace.config_path, deadline);
    }

    fn session(&self) -> String {
        read_session(&self.workspace.config_path)
    }

    fn rich_catalog(&self) -> support::Response {
        http(
            self.port(),
            "GET",
            "/v1/models?client_version=0.166.0",
            &[(
                "Authorization",
                &format!("Bearer {}", support::NATIVE_TOKEN),
            )],
            b"",
        )
    }

    fn inference(&self, token: &str, model: &str) -> support::Response {
        http(
            self.port(),
            "POST",
            "/v1/responses",
            &[
                ("Authorization", &format!("Bearer {token}")),
                ("Content-Type", "application/json"),
                ("thread-id", "startup-confirmation"),
            ],
            &serde_json::to_vec(
                &json!({"model":model,"input":"startup confirmation","stream":false}),
            )
            .unwrap(),
        )
    }
}

fn read_session(config: &Path) -> String {
    let path = emp_state::web_session_path(config).unwrap();
    serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn rich_catalog_preserves_native_bytes_only_after_confirmation() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let source = workspace.root.join("native.json");
    let original = " {\"models\":[{\"slug\":\"native-fixture\",\"context_window\":128000}]}\n";
    write_file(&source, original.trim());
    let preserved = workspace
        .root
        .join("easy-multi-provider/native-catalog.json");
    write_file(&preserved, original);
    fs::File::open(&preserved)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let mut fixture = UpdateFixture::new(workspace);
    fixture.legacy_prepared = true;
    let _core = fixture.start_candidate();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    fixture.validated_ready(&deadline);
    assert_eq!(fs::read(&preserved).unwrap(), original.as_bytes());
    let pending = fixture.rich_catalog();
    assert_eq!(pending.status, 200, "{}", pending.text());
    assert!(pending.header("etag").is_some());
    assert!(pending.json()["models"].is_array());
    assert_eq!(fs::read(&preserved).unwrap(), original.as_bytes());
    let native = json!({"models":[{"slug":"native-fixture","context_window":256000}]});
    write_file(&source, &native.to_string());
    fs::write(fixture.job.join("success"), []).unwrap();
    eventually(
        &deadline,
        "rich catalog preserves the native source",
        || {
            let response = fixture.rich_catalog();
            if response.status == 503 {
                return None;
            }
            assert_eq!(response.status, 200, "{}", response.text());
            assert!(response.header("etag").is_some());
            let saved: Value = serde_json::from_slice(&fs::read(&preserved).unwrap()).unwrap();
            (saved == native).then_some(())
        },
    );
    assert_eq!(fs::read(&source).unwrap(), native.to_string().as_bytes());
}

#[test]
fn rich_catalog_keeps_new_native_model_routable_after_confirmation() {
    let upstream = Upstream::start();
    let model = "new-native-model";
    upstream.reply_json(&json!({
        "id":"resp_native","object":"response","status":"completed","model":model,"output":[]
    }));
    let workspace = Workspace::new();
    let source = workspace.codex_home.join("models_cache.json");
    write_file(
        &workspace.config_path,
        &json!({"codex_base_url":upstream.base_url(),"native_catalog_path":source}).to_string(),
    );
    let preserved = workspace
        .codex_home
        .join("easy-multi-provider/native-catalog.json");
    let original = r#"{"models":[{"slug":"old-native-model","context_window":128000}]}"#;
    write_file(&preserved, original);
    fs::File::open(&preserved)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    write_file(
        &source,
        &json!({"models":[{"slug":model,"supported_in_api":true,"context_window":128000}]})
            .to_string(),
    );
    let cache_catalog = |response: &support::Response| {
        let mut cached = response.json();
        cached["etag"] = json!(response.header("etag").unwrap());
        write_file(&source, &cached.to_string());
    };
    let mut fixture = UpdateFixture::new(workspace);
    fixture.legacy_prepared = true;
    let _core = fixture.start_candidate();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    fixture.validated_ready(&deadline);
    let pending = fixture.rich_catalog();
    if pending.status == 200 && pending.header("etag").is_some() {
        cache_catalog(&pending);
    }
    assert_eq!(fs::read(&preserved).unwrap(), original.as_bytes());
    fs::write(fixture.job.join("success"), []).unwrap();
    let generated = emp_state::generated_catalog_path(Some(&fixture.workspace.codex_home));
    eventually(&deadline, "confirmed Core publishes its catalog", || {
        generated.is_file().then_some(())
    });
    let confirmed = fixture.rich_catalog();
    assert_eq!(confirmed.status, 200, "{}", confirmed.text());
    cache_catalog(&confirmed);
    let response = fixture.inference(support::NATIVE_TOKEN, model);
    assert_eq!(response.status, 200, "{}", response.text());
    let forwarded = upstream.next_forwarded();
    assert_eq!(forwarded.path, "/v1/responses");
    assert_eq!(forwarded.body.unwrap()["model"], model);
    assert_eq!(pending.status, 503, "{}", pending.text());
    assert_eq!(pending.json()["error"]["code"], "updating");
    assert!(pending.header("etag").is_none());
}

#[test]
fn missing_aero_column_is_isolated_during_update_confirmation() {
    let upstream = Upstream::start();
    upstream.reply_json(&json!({"id":"resp_confirmed","object":"response","status":"completed","model":"upstream-model","output":[]}));
    let mut fixture = UpdateFixture::new(Workspace::with_routes(&upstream));
    fixture.legacy_prepared = true;
    let aero = fixture.stage("aero", false);
    let gateway = fixture.stage("gateway", false);
    let installs = json!({
        "aero":{"enabled":true,"versions":{},"artifact":aero},
        "gateway":{"enabled":true,"versions":{},"artifact":gateway}
    });
    write_file(&fixture.modules.join("modules.json"), &installs.to_string());
    let database = fixture.workspace.root.join("aero/sessions.sqlite3");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute("CREATE TABLE sessions (id TEXT PRIMARY KEY)", [])
        .unwrap();
    let original = fs::read(&database).unwrap();

    let mut core = fixture.start_candidate();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    eventually(&deadline, "Core reaches ready with damaged Aero", || {
        assert_eq!(core.0.try_wait().unwrap(), None, "Core exited before ready");
        fixture.job.join("ready.json").is_file().then_some(())
    });
    fixture.validated_ready(&deadline);
    let session = fixture.session();
    assert_eq!(fs::read(&database).unwrap(), original);
    fs::write(fixture.job.join("success"), []).unwrap();
    let modules = eventually(&deadline, "Gateway publishes after success", || {
        let rows = body_json(&request(
            fixture.port(),
            "GET",
            "/api/modules",
            Some(&session),
            None,
        ));
        let modules = rows["modules"].as_array().unwrap();
        modules
            .iter()
            .any(|row| row["id"] == "gateway" && row["active"] == true)
            .then_some(rows)
    });
    let aero = modules["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "aero")
        .unwrap();
    assert_eq!(aero["active"], false);
    assert_eq!(aero["error"], "aero_runtime_unavailable");
    assert_eq!(fs::read(&database).unwrap(), original);
    let generated = emp_state::generated_catalog_path(Some(&fixture.workspace.codex_home));
    eventually(&deadline, "confirmed Core publishes its catalog", || {
        generated.is_file().then_some(())
    });
    let response = fixture.inference(support::NATIVE_TOKEN, "responses/model");
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(upstream.next_forwarded().path, "/v1/responses");
}

#[test]
fn dead_required_candidate_rolls_back_before_ready() {
    let barrier = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    barrier.set_nonblocking(true).unwrap();
    rollback_at_ready(
        false,
        |fixture| {
            fixture.stage_with(
                "aggregate",
                false,
                &format!(
                    "export EMP_TEST_CONFIRM_BARRIER={}",
                    barrier.local_addr().unwrap()
                ),
            );
        },
        |fixture, deadline| {
            let (connection, _) = eventually(deadline, "second candidate is preparing", || {
                barrier.accept().ok()
            });
            let pid = fixture.starts("gateway")[0];
            let killed = Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status()
                .unwrap();
            assert!(killed.success());
            eventually(deadline, "first candidate has exited", || {
                fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .is_none_or(|stat| stat.rsplit_once(") ").unwrap().1.starts_with('Z'))
                    .then_some(())
            });
            drop(connection);
        },
    );
}

#[test]
fn unsnapshotable_install_table_rolls_back_before_ready() {
    rollback_at_ready(true, |_| {}, |_, _| {});
}

#[test]
fn replacement_failure_recovers_only_an_unchanged_install_table() {
    for changed in [true, false] {
        let upstream = Upstream::start();
        upstream.reply_json(&json!({"id":"resp_original","object":"response","status":"completed","model":"upstream-model","output":[]}));
        let (mut fixture, saved) = migration::seed(Workspace::with_routes(&upstream), false);
        fixture.stage_with("gateway", false, ":");
        let settings = fixture.modules.join("modules.json");
        let output = fixture.workspace.root.join("candidate.stdout");
        let original = format!(" {saved}\n");
        fs::write(&settings, &original).unwrap();
        let _core = fixture.start_candidate_with(|command| {
            command
                .env("EMP_TEST_FAIL_FILE_COMMIT", &settings)
                .stdout(fs::File::create(&output).unwrap());
            if changed {
                command.env("EMP_TEST_FAIL_FILE_COMMIT_MUTATE", "1");
            }
        });
        let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
        fixture.validated_ready(&deadline);
        fs::write(fixture.job.join("success"), []).unwrap();
        eventually(&deadline, "Core finishes update recovery", || {
            fs::read_to_string(&output)
                .ok()
                .filter(|text| text.contains("EMP listening on "))
        });
        let starts = fixture.starts("gateway");
        let gateway = migration::status_row(fixture.port(), &fixture.session(), "gateway");
        if changed {
            assert_eq!(starts.len(), 1);
            assert_eq!(
                fs::read_to_string(&settings).unwrap(),
                format!("{original}\n\n")
            );
            assert!(gateway["active_revision"].is_null(), "{gateway}");
            assert_eq!(gateway["error"], "module_start_failed");
        } else {
            assert_eq!(fs::read_to_string(&settings).unwrap(), original);
            let response = fixture.inference(DEVICE_KEY, "responses/model");
            assert_eq!(response.status, 200, "{}", response.text());
            assert_eq!(starts.len(), 2);
            assert_eq!(
                gateway["active_revision"],
                saved["gateway"]["artifact"]["digest"]
            );
            assert_eq!(upstream.next_forwarded().path, "/v1/responses");
        }
    }
}

fn rollback_at_ready(
    oversized: bool,
    prepare: impl FnOnce(&mut UpdateFixture),
    release: impl FnOnce(&UpdateFixture, &Deadline),
) {
    let upstream = Upstream::start();
    upstream.reply_json(&json!({"id":"resp_rollback","object":"response","status":"completed","model":"upstream-model","output":[]}));
    let (mut fixture, saved) = migration::seed(Workspace::with_routes(&upstream), false);
    fixture.stage_with("gateway", false, ":");
    let settings = fixture.modules.join("modules.json");
    let mut original = format!(" {saved}\n").into_bytes();
    if oversized {
        original.resize(emp_state::MAX_TRANSACTION_FILE_BYTES + 1, b' ');
    }
    fs::write(&settings, &original).unwrap();
    prepare(&mut fixture);
    let old = fs::read(&fixture.target).unwrap();
    let mut command = fixture.workspace.command();
    command.arg("--emp-apply-update").arg(fixture.write_plan());
    let mut worker = emp_test_support::OwnedChild::spawn(command).unwrap();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    release(&fixture, &deadline);
    let outcome = worker.wait_until(deadline).unwrap().status.code();
    let quit = || {
        try_request_before(
            fixture.port(),
            "POST",
            "/api/quit",
            Some(&fixture.session()),
            Some(b"{}"),
            &deadline,
        )
        .ok()
    };
    if outcome == Some(0) {
        fixture.observe_listener(&fixture.workspace.config_path, &deadline);
        eventually(&deadline, "confirmed service can shut down", || {
            quit().filter(|r| status(r) == 200)
        });
    }
    assert_eq!(
        outcome,
        Some(1),
        "worker confirmed a candidate that could not be deployed"
    );
    eventually(
        &deadline,
        "restored Gateway serves its registered clients",
        || {
            let restored = UpdateFixture::listeners(&fixture.workspace.config_path);
            fixture.port.set(Some(*restored.last()?));
            let response = try_request_before(
                fixture.port(),
                "GET",
                "/api/gateway/clients",
                Some(&fixture.session()),
                None,
                &deadline,
            )
            .ok()?;
            (status(&response) == 200).then_some(())
        },
    );
    let response = fixture.inference(DEVICE_KEY, "responses/model");
    assert_eq!(status(&quit().unwrap()), 200);
    assert!(fixture.job.join("rolled-back").is_file());
    assert!(!fixture.job.join("ready.json").exists());
    assert!(!fixture.job.join("success").exists());
    assert_eq!(fs::read(&fixture.target).unwrap(), old);
    assert_eq!(fs::read(&settings).unwrap(), original);
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(upstream.next_forwarded().path, "/v1/responses");
}

#[test]
fn second_required_candidate_failure_rolls_back_without_ready_or_install_changes() {
    for existing in [false, true] {
        let upstream = Upstream::start();
        upstream.reply_json(&json!({"id":"resp_rolled_back","object":"response","status":"completed","model":"upstream-model","output":[]}));
        let mut fixture = UpdateFixture::new(Workspace::with_routes(&upstream));
        let settings = fixture.modules.join("modules.json");
        let original = b" {  }\n";
        if existing {
            fs::write(&settings, original).unwrap();
        }
        fixture.stage("gateway", false);
        fixture.stage("aggregate", true);
        let old_config = fixture.workspace.root.join("restored/config.json");
        fs::create_dir(old_config.parent().unwrap()).unwrap();
        fs::copy(&fixture.workspace.config_path, &old_config).unwrap();
        let old_core = format!(
            "#!/bin/sh\nshift 3\nexec {} serve --config {} \"$@\"\n",
            shlex::try_quote(env!("CARGO_BIN_EXE_EMP")).unwrap(),
            shlex::try_quote(old_config.to_str().unwrap()).unwrap()
        );
        emp_test_support::write_executable(&fixture.target, &old_core);
        let old = fs::read(&fixture.target).unwrap();
        let plan = fixture.write_plan();
        let mut command = fixture.workspace.command();
        command.arg("--emp-apply-update").arg(plan);
        let worker = emp_test_support::OwnedChild::spawn(command).unwrap();
        let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
        let outcome = eventually(
            &deadline,
            "real update worker reports a candidate outcome",
            || {
                ["ready.json", "rolled-back"]
                    .into_iter()
                    .find(|marker| fixture.job.join(marker).is_file())
            },
        );
        let config = if outcome == "rolled-back" {
            &old_config
        } else {
            &fixture.workspace.config_path
        };
        fixture.observe_listener(config, &deadline);
        let health = try_request_before(fixture.port(), "GET", "/healthz", None, None, &deadline)
            .expect("restored service responds to health");
        let response = fixture.inference(support::NATIVE_TOKEN, "responses/model");
        let session = read_session(config);
        let quit = request(
            fixture.port(),
            "POST",
            "/api/quit",
            Some(&session),
            Some(b"{}"),
        );
        assert_eq!(outcome, "rolled-back");
        assert!(!fixture.job.join("ready.json").exists());
        assert_eq!(fs::read(&fixture.target).unwrap(), old);
        assert_eq!(
            fs::read(&settings).ok().as_deref(),
            existing.then_some(original.as_slice())
        );
        for id in ["gateway", "aggregate"] {
            let starts = fixture.starts(id);
            assert_eq!(starts.len(), 1);
            assert!(!Path::new(&format!("/proc/{}", starts[0])).exists());
        }
        assert_eq!(status(&health), 200);
        assert_eq!(response.status, 200, "{}", response.text());
        assert_eq!(upstream.next_forwarded().path, "/v1/responses");
        assert_eq!(status(&quit), 200);
        drop(worker);
    }
}

fn seed_team_usage(
    workspace: &Workspace,
    relay: &Upstream,
    role: &str,
) -> (emp_storage::usage::ledger::UsageLedger, String) {
    let state = workspace.root.join("state");
    let vault = VaultStore::from_sources(None, &state.join("master.key")).unwrap();
    let device = "dddddddddddddddddddddddddddddddd";
    let scope = format!("{TEAM_WORKSPACE}:{TEAM_MEMBER}:{device}");
    vault
        .write_encrypted_json(
            &state.join("team-profile.json"),
            &json!({
                "session":{"base":relay.base_url().trim_end_matches("/v1"),"token":"fixture","identity":{
                    "workspace":{"id":TEAM_WORKSPACE},"member":{"id":TEAM_MEMBER,"role":role}
                }},"imported":{}
            }),
        )
        .unwrap();
    fs::write(state.join("team-device-id"), device).unwrap();
    let ledger = emp_storage::usage::ledger::UsageLedger::new(
        state.join("usage.sqlite3"),
        Arc::new(emp_storage::usage::pricing::PriceCatalog::new(
            state.join("api_prices.json"),
            1.0,
        )),
    );
    ledger.record_completion(&json!({
        "route":"responses","attempts":1,"request_id":"pending-report","observation_id":"pending-report",
        "upstream_model":"demo/model","team_usage":{"scope":scope,"share":"fixture-share"}
    }), 2.0, 1.0, 2.0).unwrap();
    (ledger, scope)
}

#[test]
fn required_candidates_commit_only_after_success() {
    let upstream = Upstream::start();
    upstream.reply_json(&json!({"id":"resp_committed","object":"response","status":"completed","model":"upstream-model","output":[]}));
    let relay = Upstream::start();
    relay.reply_json(&json!({"inserted":1,"budget":{"day":1,"used":1,"limit":100}}));
    let mut fixture = UpdateFixture::new(Workspace::with_routes(&upstream));
    let mut config: Value =
        serde_json::from_slice(&fs::read(&fixture.workspace.config_path).unwrap()).unwrap();
    config["model_groups"] = json!([{"id":"auto/probe","policy":"priority","sources":["responses/model","native/model"]}]);
    config["auto_enable_on_start"] = json!(true);
    fixture.workspace.write_config(config);
    let gateway = fixture.stage("gateway", false);
    let aggregate = fixture.stage("aggregate", false);
    let team = fixture.stage("team", false);
    let settings = fixture.modules.join("modules.json");
    let original = format!(
        " {}\n",
        json!({"gateway":{"enabled":true,"versions":{},"artifact":gateway}})
    );
    fs::write(&settings, &original).unwrap();
    write_file(
        &fixture.workspace.root.join("state/gateway-clients.json"),
        &json!([{
            "id":"device","name":"Fixture device","created_at":1.0,
            "digest":format!("{:x}", Sha256::digest(DEVICE_KEY))
        }])
        .to_string(),
    );
    let (ledger, scope) = seed_team_usage(&fixture.workspace, &relay, "team_admin");
    let queued = ledger.team_events(&scope).unwrap();
    assert_eq!(queued.len(), 1);
    let catalog = emp_state::generated_catalog_path(Some(&fixture.workspace.codex_home));
    let before_codex = fixture.workspace.read_codex_config();

    let _core = fixture.start_candidate();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    fixture.validated_ready(&deadline);
    assert_eq!(
        http(fixture.port(), "GET", "/healthz", &[], b"").status,
        200
    );
    let session = fixture.session();
    let modules = || {
        body_json(&request(
            fixture.port(),
            "GET",
            "/api/modules",
            Some(&session),
            None,
        ))
    };
    let rows = modules();
    assert!(
        rows["modules"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["active"] == false),
        "{rows}"
    );
    assert!(matches!(
        fixture.inference(DEVICE_KEY, "responses/model").status,
        401 | 503
    ));
    assert!(matches!(
        fixture
            .inference(support::NATIVE_TOKEN, "auto/probe")
            .status,
        404 | 503
    ));
    assert_eq!(
        status(&request(
            fixture.port(),
            "POST",
            "/api/quit",
            Some(&session),
            Some(b"{}")
        )),
        503
    );
    assert_eq!(
        status(&request(
            fixture.port(),
            "POST",
            "/api/updates/install",
            Some(&session),
            Some(b"{}")
        )),
        409
    );
    let ids = ["gateway", "aggregate", "team"];
    let starts = ids.map(|id| fixture.starts(id));
    assert!(starts.iter().all(|pids| pids.len() == 1));
    assert_eq!(fs::read(&settings).unwrap(), original.as_bytes());
    assert!(!catalog.exists());
    assert_eq!(fixture.workspace.read_codex_config(), before_codex);
    assert_eq!(ledger.team_events(&scope).unwrap(), queued);
    relay.assert_idle();
    upstream.assert_idle();

    let reached = &fixture.job.join("success");
    fs::write(reached, []).unwrap();
    let committed = eventually(&deadline, "all candidates publish after success", || {
        let rows = modules();
        (rows["modules"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["active"] == true)
            .count()
            == 3)
            .then_some(rows)
    });
    for (id, artifact) in ids.into_iter().zip([gateway, aggregate, team]) {
        let row = committed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap();
        assert_eq!(row["active_revision"], artifact["digest"], "{row}");
        if id == "team" {
            assert_eq!(row["ui"]["panel"]["generation"], 2, "{row}");
        }
    }
    eventually(&deadline, "catalog is written after confirmation", || {
        catalog.is_file().then_some(())
    });
    assert_eq!(ids.map(|id| fixture.starts(id)), starts);
    assert_ne!(fs::read(&settings).unwrap(), original.as_bytes());
    let report = relay.next_request();
    assert_eq!(report.path, "/workspace/v1/report");
    assert_eq!(report.body.unwrap()["events"][0]["id"], queued[0].1["id"]);
    eventually(&deadline, "Team acknowledges the queued report", || {
        ledger.team_events(&scope).unwrap().is_empty().then_some(())
    });
    let response = fixture.inference(DEVICE_KEY, "responses/model");
    assert_eq!(response.status, 200, "{}", response.text());
    let response = fixture.inference(support::NATIVE_TOKEN, "auto/probe");
    assert_eq!(response.status, 200, "{}", response.text());
    assert_eq!(upstream.next_forwarded().path, "/v1/responses");
    assert_eq!(upstream.next_forwarded().path, "/v1/responses");
    assert_eq!(
        status(&request(
            fixture.port(),
            "POST",
            "/api/quit",
            Some(&session),
            Some(b"{}")
        )),
        200
    );
}

#[test]
fn confirmation_timeout_retires_candidate_and_keeps_previous() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let mut fixture = UpdateFixture::new(workspace);
    let artifact = fixture.stage("gateway", false);
    let settings = fixture.modules.join("modules.json");
    let original = format!(
        " {}\n",
        json!({"gateway":{"enabled":true,"versions":{},"artifact":artifact}})
    );
    fs::write(&settings, &original).unwrap();
    let _core = fixture.start_candidate();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    fixture.validated_ready(&deadline);
    let pid = fixture.starts("gateway")[0];
    let deadline =
        Deadline::after(test_timeout(Duration::from_secs(10)).with_product_wait(UPDATE_READY_WAIT));
    eventually(
        &deadline,
        "held candidate retires at confirmation timeout",
        || (!Path::new(&format!("/proc/{pid}")).exists()).then_some(()),
    );
    let logs = fixture.workspace.root.join("state/logs");
    eventually(&deadline, "confirmation timeout is recorded", || {
        fs::read_dir(&logs).ok()?.flatten().find_map(|entry| {
            fs::read_to_string(entry.path())
                .ok()?
                .contains(r#""event":"update_confirmation_timeout""#)
                .then_some(())
        })
    });
    assert_eq!(fs::read(settings).unwrap(), original.as_bytes());
    assert!(fixture.job.join("previous").is_file());
    assert!(fixture.job.join("plan.json").is_file());
    fs::write(fixture.job.join("success"), []).unwrap();
    assert_eq!(
        status(&request(
            fixture.port(),
            "POST",
            "/api/quit",
            Some(&fixture.session()),
            Some(b"{}")
        )),
        503
    );
    assert_eq!(fixture.starts("gateway"), [pid]);
    assert_eq!(
        http(fixture.port(), "GET", "/healthz", &[], b"").status,
        200
    );
}

#[test]
#[ignore = "requires a Core build with the update_process transition.inc fixture"]
fn original_v0143_plan_waits_for_success_before_saving_bundled_gateway() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    write_file(
        &workspace.root.join("state/gateway-clients.json"),
        &json!([{
            "id":"device","name":"Fixture device","created_at":1.0,
            "digest":format!("{:x}", Sha256::digest(DEVICE_KEY))
        }])
        .to_string(),
    );
    let fixture = UpdateFixture::new(workspace);
    let settings = fixture.modules.join("modules.json");
    let _core = fixture.start_candidate();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    fixture.validated_ready(&deadline);
    let session = fixture.session();
    let clients = || {
        request(
            fixture.port(),
            "GET",
            "/api/gateway/clients",
            Some(&session),
            None,
        )
    };
    assert_eq!(status(&clients()), 404);
    assert!(!settings.exists());
    fs::write(fixture.job.join("success"), []).unwrap();
    let response = eventually(&deadline, "bundled Gateway publishes after success", || {
        let response = clients();
        (status(&response) == 200).then_some(response)
    });
    assert_eq!(body_json(&response)["clients"][0]["id"], "device");
    let settings: Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
    let artifact = &settings["gateway"]["artifact"];
    assert_eq!(artifact["version"], "0.10.8-beta");
    assert_eq!(
        settings["gateway"]["versions"][env!("CARGO_PKG_VERSION")],
        artifact["digest"].as_str().unwrap()
    );
    assert_eq!(
        status(&request(
            fixture.port(),
            "POST",
            "/api/quit",
            Some(&session),
            Some(b"{}")
        )),
        200
    );
}

#[test]
#[ignore = "requires a Core build with the update_process transition.inc fixture"]
fn bundled_update_preserves_newer_api2_selection_and_previous() {
    let mut preserved = Vec::new();
    for slot in ["artifact", "previous"] {
        let workspace = Workspace::new();
        workspace.write_config(json!({}));
        let mut fixture = UpdateFixture::new(workspace);
        let artifact = fixture.stage("gateway", false);
        fixture.required.clear();
        let settings = fixture.modules.join("modules.json");
        let before = json!({"gateway":{"enabled":true,"versions":{}, (slot):artifact}});
        write_file(&settings, &before.to_string());
        let _core = fixture.start_candidate();
        let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
        fixture.validated_ready(&deadline);
        fs::write(fixture.job.join("success"), []).unwrap();
        eventually(&deadline, "confirmed update cleans up its job", || {
            (!fixture.job.exists()).then_some(())
        });
        let after: Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
        preserved.push((
            slot,
            after == before && fixture.starts("gateway").len() == 1,
        ));
    }
    assert_eq!(preserved, [("artifact", true), ("previous", true)]);
}

#[test]
#[ignore = "requires a Core build with the update_process transition.inc fixture"]
fn bundled_update_replaces_newer_api2_selection_after_failed_handshake() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let mut fixture = UpdateFixture::new(workspace);
    let newer = fixture.stage("gateway", true);
    fixture.required.clear();
    let settings = fixture.modules.join("modules.json");
    write_file(
        &settings,
        &json!({"gateway":{"enabled":true,"versions":{},"artifact":newer}}).to_string(),
    );
    let _core = fixture.start_candidate();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    fixture.validated_ready(&deadline);
    assert_eq!(fixture.starts("gateway").len(), 1);
    fs::write(fixture.job.join("success"), []).unwrap();
    eventually(&deadline, "confirmed update cleans up its job", || {
        (!fixture.job.exists()).then_some(())
    });
    let saved: Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
    let artifact = &saved["gateway"]["artifact"];
    assert_eq!(artifact["version"], "0.10.8-beta");
    assert_ne!(artifact["digest"], newer["digest"]);
    assert_eq!(
        saved["gateway"]["versions"][env!("CARGO_PKG_VERSION")],
        artifact["digest"]
    );
}

#[test]
#[ignore = "requires a Core build with EMP_TRANSITION_MANIFEST"]
fn legacy_plan_persists_empty_install_table_after_success() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    let fixture = UpdateFixture::new(workspace);
    let settings = fixture.modules.join("modules.json");
    let _core = fixture.start_candidate();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    fixture.validated_ready(&deadline);
    assert!(!settings.exists());
    fs::write(fixture.job.join("success"), []).unwrap();
    eventually(&deadline, "confirmed update cleans up its job", || {
        (!fixture.job.exists()).then_some(())
    });
    assert_eq!(
        fs::read_to_string(settings).expect("saved empty install table"),
        "{}"
    );
}

#[test]
fn planned_update_recovers_unlisted_gateway_from_api2_after_success() {
    let workspace = Workspace::new();
    workspace.write_config(json!({}));
    write_file(
        &workspace.root.join("state/gateway-clients.json"),
        &json!([{"id":"device","name":"Fixture device","created_at":1.0,
            "digest":format!("{:x}", Sha256::digest(DEVICE_KEY))}])
        .to_string(),
    );
    let mut fixture = UpdateFixture::new(workspace);
    let gateway = fixture.stage("gateway", false);
    fixture.required.clear();
    fixture.stage("aggregate", false);
    let settings = fixture.modules.join("modules.json");
    let before = json!({"gateway":{"enabled":true,"versions":{},"artifact":gateway,
        "by_host_api":{"3":{"artifact":{"version":"3.0.0","digest":"0".repeat(64)}}}}});
    write_file(&settings, &before.to_string());
    let _core = fixture.start_candidate();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    fixture.validated_ready(&deadline);
    let session = fixture.session();
    let clients = || {
        request(
            fixture.port(),
            "GET",
            "/api/gateway/clients",
            Some(&session),
            None,
        )
    };
    assert_eq!(status(&clients()), 404);
    assert_eq!(fs::read_to_string(&settings).unwrap(), before.to_string());
    fs::write(fixture.job.join("success"), []).unwrap();
    let response = eventually(
        &deadline,
        "unlisted Gateway publishes after success",
        || {
            let response = clients();
            (status(&response) == 200).then_some(response)
        },
    );
    assert_eq!(body_json(&response)["clients"][0]["id"], "device");
}
