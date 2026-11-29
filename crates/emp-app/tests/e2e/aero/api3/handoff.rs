use super::*;
use crate::e2e::modules_v3::fixture::{Observation, sideband};
use crate::support::{NATIVE_TOKEN, http::send_request, modules::ModuleRelease};

fn worker(workspace: &Workspace, api3: bool, extra: &str) -> BuiltModule {
    let module = if api3 { "worker_api3" } else { "worker" };
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../modules/aero");
    let script = workspace.root.join(format!("{module}.py"));
    fs::write(&script, format!("import sys\nsys.path.insert(0, {source:?})\nimport {module} as worker\n{extra}\nworker.main()\n")).unwrap();
    let launcher = workspace.root.join(module);
    emp_test_support::write_executable(
        &launcher,
        &format!("#!/bin/sh\nexec python3 -B '{}'\n", script.display()),
    );
    if api3 {
        BuiltModule::from_api3_binary(&launcher, "aero", super::super::version(true))
    } else {
        BuiltModule::from_binary(&launcher, "aero")
    }
}

#[test]
fn api3_upgrade_waits_for_the_last_api2_commit_and_restores_api2_on_failure() {
    for fail in [false, true] {
        let upstream = Upstream::start();
        let workspace = inference_fixture(&upstream);
        let commit = sideband();
        let retiring = sideband();
        let activation = sideband();
        let python = format!(
            r#"
import socket
import json
from gateway import Store
put = Store.put
def gated(self, key, state):
    if self.path.with_suffix('.gate').exists():
        return put(self, key, state)
    with socket.create_connection(('127.0.0.1', {})) as gate:
        gate.sendall(json.dumps({{'commit':'entered','response_id':state['response']['id']}}).encode() + b'\n')
        assert gate.recv(1) == b'c'
        put(self, key, state)
        self.path.with_suffix('.gate').touch()
        gate.sendall(b'd')
Store.put = gated
close = worker.Runtime.close
def retiring(self):
    if self.server is not None:
        print('API2 Aero retiring', file=sys.stderr, flush=True)
        with socket.create_connection(('127.0.0.1', {})) as gate:
            gate.sendall(b'{{"retiring":true}}\n')
    close(self)
worker.Runtime.close = retiring
"#,
            commit.local_addr().unwrap().port(),
            retiring.local_addr().unwrap().port()
        );
        let old = worker(&workspace, false, &python);
        let python = format!(
            r#"
import json
import socket
from pathlib import Path
from peer import RpcError
activate = worker.Runtime.activate
def observe(self, directory, cancelled, peer):
    with socket.create_connection(('127.0.0.1', {})) as gate:
        saved = (Path(directory) / 'sessions.gate').is_file()
        gate.sendall(json.dumps({{'committed':saved}}).encode() + b'\n')
    if {}:
        raise RpcError(-32603, 'candidate activation failure')
    activate(self, directory, cancelled, peer)
worker.Runtime.activate = observe
"#,
            activation.local_addr().unwrap().port(),
            if fail { "True" } else { "False" }
        );
        let candidate = worker(&workspace, true, &python);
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
        let mut command = workspace.command();
        command.args(workspace.serve_arguments());
        release.configure_command(&mut command);
        let emp = ModuleEmp::spawn(&workspace, command);
        let completed = |id| {
            super::super::response(
                id,
                super::super::message("msg_s12d", "Committed history"),
                2,
                3,
            )
        };
        upstream.reply_response_script(&[completed("resp_s12d_old"), completed("resp_s12d_next")]);
        let wait = Deadline::after(io_timeout());
        let connection = send_request(
            emp.port,
            "POST",
            "/v1/responses",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &format!("Bearer {NATIVE_TOKEN}")),
                ("session-id", "s12d-session"),
            ],
            br#"{"model":"aero/Inference","input":"old turn","stream":true}"#,
            &wait,
        )
        .unwrap();
        let mut gate = Observation::next(&commit, &wait);
        assert_eq!(gate.value["commit"], "entered");
        let previous = gate.value["response_id"].as_str().unwrap().to_owned();
        drop(connection);
        std::thread::scope(|scope| {
            let update =
                scope.spawn(|| emp.post("/api/modules", &json!({"id":"aero","action":"update"})));
            assert_eq!(Observation::next(&retiring, &wait).value["retiring"], true);
            let status = emp.status("aero");
            assert_eq!(status["draining"], true, "{status}");
            assert_eq!(status["active_revision"], old.digest);
            gate.send(b'c', &wait);
            assert_eq!(gate.read(&wait), Some(b'd'));
            assert_eq!(
                Observation::next(&activation, &wait).value["committed"],
                true
            );
            let response = update.join().unwrap();
            assert_eq!(
                response.status,
                if fail { 409 } else { 200 },
                "{}",
                response.text()
            );
        });
        let status = emp.status("aero");
        assert_eq!(
            status["active_revision"],
            if fail {
                old.digest.as_str()
            } else {
                candidate_digest.as_str()
            }
        );
        if fail {
            assert_eq!(fs::read(directory.join("modules.json")).unwrap(), settings);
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
                entry["event"] == "module_retiring"
                    && entry["fields"]["reason"] == "protocol_upgrade"
            })
            .unwrap();
        let generation = &retiring["fields"]["generation"];
        assert!(records.iter().any(|entry| entry["event"] == "module_stderr"
            && &entry["fields"]["generation"] == generation
            && entry["fields"]["version"] == old.version
            && entry["fields"]["phase"] == "retiring"
            && entry["fields"]["message"] == "API2 Aero retiring"));
        assert!(
            records
                .iter()
                .any(|entry| entry["event"] == "module_process_exit"
                    && &entry["fields"]["generation"] == generation
                    && entry["fields"]["exit_code"] == 0)
        );
    }
}

#[test]
fn aero_corrupt_sqlite_is_unavailable_and_is_preserved() {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let database = workspace.root.join("aero/sessions.sqlite3");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    for api3 in [false, true] {
        fs::write(&database, [b'x'; 256]).unwrap();
        let artifact = worker(&workspace, api3, "").stage(&directory);
        let mut install = json!({"enabled":true,"versions":{}});
        if api3 {
            install["by_host_api"] = json!({"3":{"artifact":artifact}});
        } else {
            install["artifact"] = artifact;
        }
        let installs = json!({"aero":install});
        let emp = start_with_modules(&workspace, &installs);
        let status = emp.status("aero");
        assert_eq!(status["active"], false, "{status}");
        assert_eq!(status["error"], "aero_runtime_unavailable");
        emp.stop();
        assert_eq!(fs::read(&database).unwrap(), [b'x'; 256]);
        fs::remove_file(&database).unwrap();
        let emp = start_with_modules(&workspace, &installs);
        assert_eq!(emp.status("aero")["active"], true);
        emp.stop();
    }
}
