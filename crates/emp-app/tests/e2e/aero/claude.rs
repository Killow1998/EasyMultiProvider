use super::api3::{aero_install, save_modules};
use crate::{
    e2e::modules_v3::fixture,
    support::{
        NATIVE_TOKEN, Response, Workspace, http, io_timeout,
        modules::{ModuleEmp, eventually},
    },
};
use emp_modules::handshake::OPERATION_HEADER;
use emp_test_support::{Deadline, DeadlineIo, OwnedChild, test_timeout, write_executable};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::PathBuf,
    process::Command,
    time::Duration,
};

const MODEL: &str = "local-claude/sonnet";
const RESPONSES: &str = "/v1/responses";
const COMPACT: &str = "/v1/responses/compact";

struct Cli {
    side: TcpListener,
    workspace: Workspace,
    bin: PathBuf,
}

struct Gate {
    socket: BufReader<DeadlineIo<TcpStream>>,
    event: Value,
}

impl Gate {
    fn send(&mut self, action: Value) {
        writeln!(self.socket.get_mut(), "{action}").unwrap();
    }

    fn read(&mut self, deadline: &Deadline) -> Value {
        self.socket.get_mut().set_deadline(deadline);
        let mut line = String::new();
        self.socket.read_line(&mut line).unwrap();
        serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("fake Claude event {line:?}: {error}"))
    }

    fn assert_closed(&mut self, deadline: &Deadline) {
        self.socket.get_mut().set_deadline(deadline);
        assert_eq!(
            self.socket.read(&mut [0]).unwrap(),
            0,
            "fake CLI process tree still owns its control socket"
        );
    }
}

impl Cli {
    fn new() -> Self {
        let workspace = Workspace::new();
        let side = fixture::sideband();
        let bin = workspace.root.join("bin");
        fs::create_dir(&bin).unwrap();
        let mut interpreter =
            Command::new(std::env::var_os("EMP_AERO_PYTHON").expect("module-e2e Python"));
        interpreter.args(["-c", "import sys; print(sys.executable)"]);
        let output = OwnedChild::output(interpreter, deadline()).unwrap();
        assert!(output.status.success(), "{output:?}");
        let python = std::str::from_utf8(&output.stdout).unwrap().trim();
        let fixture = bin.join("fake_claude.py");
        fs::write(&fixture, include_str!("fake_claude.py")).unwrap();
        let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
        write_executable(
            &bin.join("claude"),
            &format!(
                "#!/bin/sh
exec {} {} {} \"$@\"
",
                quote(python),
                quote(fixture.to_str().unwrap()),
                side.local_addr().unwrap().port()
            ),
        );
        workspace.write_config(json!({
            "auto_enable_on_start":false,
            "providers":[{"id":"local-claude","auth_mode":"claude_login",
                "protocol":"anthropic_messages","execution_backend":"claude_cli"}],
            "models":[
                {"id":MODEL,"provider":"local-claude","upstream_id":"sonnet","enabled":true},
                {"id":"local-claude/haiku","provider":"local-claude","upstream_id":"haiku","enabled":true}
            ],
            "aero_profiles":[
                {"id":"aero/claude","name":"Claude","planner":{"model":MODEL},"executor":{"model":"local-claude/haiku"}},
                {"id":"aero/waiting","name":"Waiting","planner":{"model":MODEL},"executor":{"model":"local-claude/haiku"}}
            ]
        }));
        Self {
            side,
            workspace,
            bin,
        }
    }

    fn start(&self, api3: bool, control: Option<&TcpListener>) -> ModuleEmp {
        let workspace = &self.workspace;
        let mut modules = json!({"aero":aero_install(workspace, api3)});
        if control.is_some() {
            let gateway = fixture::v3(workspace, "gateway", "valid");
            modules["gateway"] =
                json!({"enabled":true,"versions":{},"by_host_api":{"3":{"artifact":gateway}}});
        }
        save_modules(workspace, &modules);
        let mut command = workspace.command();
        command
            .args(workspace.serve_arguments())
            .env("PATH", &self.bin)
            .env("CLAUDE_CONFIG_DIR", workspace.root.join("home/.claude"))
            .env_remove("NVM_DIR")
            .env_remove("NVM_HOME")
            .env_remove("NPM_CONFIG_PREFIX")
            .env_remove("npm_config_prefix")
            .env_remove("HOMEBREW_PREFIX");
        if let Some(control) = control {
            command.env(fixture::CONTROL, control.local_addr().unwrap().to_string());
        }
        ModuleEmp::spawn(workspace, command)
    }

    fn accept(&self, deadline: &Deadline) -> Gate {
        let stream = eventually(deadline, "fake Claude sideband", || {
            match self.side.accept() {
                Ok((stream, _)) => Some(stream),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
                Err(error) => panic!("fake Claude sideband: {error}"),
            }
        });
        let mut gate = Gate {
            socket: BufReader::new(deadline.io(stream)),
            event: Value::Null,
        };
        gate.event = gate.read(deadline);
        gate
    }

    fn turn(&self, deadline: &Deadline, model: &str) -> Gate {
        let mut auth = self.accept(deadline);
        assert_eq!(auth.event["phase"], "auth");
        auth.send(json!("continue"));
        let turn = self.accept(deadline);
        assert_eq!(turn.event["phase"], "turn");
        assert_eq!(turn.event["model"], model);
        turn
    }

    fn events(&self) -> Vec<Value> {
        fs::read_dir(self.workspace.root.join("state/logs"))
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| fs::read_to_string(entry.path()).ok())
            .flat_map(|data| {
                data.lines()
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

fn deadline() -> Deadline {
    Deadline::after(io_timeout())
}

fn request(
    emp: &ModuleEmp,
    path: &str,
    session: &str,
    body: &Value,
    deadline: &Deadline,
) -> TcpStream {
    http::send_request(
        emp.port,
        "POST",
        path,
        &[
            ("Authorization", &format!("Bearer {NATIVE_TOKEN}")),
            ("Content-Type", "application/json"),
            ("session-id", session),
        ],
        body.to_string().as_bytes(),
        deadline,
    )
    .unwrap()
}

fn buffered(socket: TcpStream, deadline: &Deadline) -> Value {
    let reply = Response::read_before(socket, deadline).unwrap();
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()
}

fn assert_answer(reply: &Value, answer: &str) {
    assert_eq!(reply["status"], "completed", "{reply}");
    assert!(
        reply["output"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["content"][0]["text"] == answer),
        "{reply}"
    );
}

#[test]
#[ignore = "needs the packaged API2 and API3 Aero workers and fake Claude"]
fn packaged_claude_roles_agree_and_api3_resumes_the_pending_tool() {
    let mut answers = Vec::new();
    for api3 in [false, true] {
        let cli = Cli::new();
        let emp = cli.start(api3, None);
        let wait = deadline();
        let body = json!({"model":"aero/Claude","input":"Read the fixture",
            "tools":[{"type":"function","name":"exec_command","parameters":{"type":"object","properties":{"cmd":{"type":"string"}}}}]});
        let first = request(&emp, RESPONSES, "tool-resume", &body, &wait);
        let mut turn = cli.turn(&wait, "sonnet");
        turn.send(json!({"tool":["aero_read_file",{"path":"fixture.txt","offset":1,"limit":2}]}));
        let first = buffered(first, &wait);
        let call = &first["output"][0];
        assert_eq!(call["name"], "exec_command", "{first}");
        let mut continuation = body;
        continuation["previous_response_id"] = first["id"].clone();
        continuation["input"] = json!([{"type":"function_call_output","call_id":call["call_id"],"output":"fixture evidence"}]);
        let second = request(&emp, RESPONSES, "tool-resume", &continuation, &wait);
        if api3 {
            let result = turn.read(&wait);
            assert_eq!(result["phase"], "tool_result");
            assert!(
                result["result"].to_string().contains("fixture evidence"),
                "{result}"
            );
        } else {
            turn.assert_closed(&wait);
            turn = cli.turn(&wait, "sonnet");
            assert!(
                turn.event["context"]
                    .to_string()
                    .contains("fixture evidence")
            );
        }
        turn.send(json!({"finish":"CLAUDE_FIXTURE_COMPLETE"}));
        let answer = buffered(second, &wait);
        assert_answer(&answer, "CLAUDE_FIXTURE_COMPLETE");
        answers.push(
            answer["output"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["content"].clone())
                .collect::<Vec<_>>(),
        );
        emp.stop();
    }
    assert_eq!(answers[0], answers[1]);
}

#[test]
#[ignore = "needs packaged API3 Aero and fake Claude"]
fn packaged_claude_cancelled_turn_waiter_leaves_the_holder_running() {
    let cli = Cli::new();
    let emp = cli.start(true, None);
    let wait = deadline();
    let holder = request(
        &emp,
        RESPONSES,
        "shared-role",
        &json!({"model":"aero/Claude","input":"holder"}),
        &wait,
    );
    let mut turn = cli.turn(&wait, "sonnet");
    let existing = cli.events();
    let waiter = request(
        &emp,
        RESPONSES,
        "shared-role",
        &json!({"model":"aero/Waiting","input":"waiter"}),
        &wait,
    );
    let waiting = eventually(
        &wait,
        "second parent and its callback reach execution",
        || {
            let events = cli.events();
            let requests = events
                .iter()
                .filter(|event| {
                    event["event"] == "request_phase_started"
                        && event["fields"]["phase"] == "execute_and_relay"
                        && !existing.contains(event)
                })
                .collect::<Vec<_>>();
            (requests.len() >= 2).then(|| requests[1]["fields"]["request_id"].clone())
        },
    );
    waiter.shutdown(Shutdown::Both).unwrap();
    eventually(
        &wait,
        "Claude waiter exits before the holder is released",
        || {
            cli.events()
                .iter()
                .any(|event| {
                    event["event"] == "claude_cli_request_failed"
                        && event["fields"]["error_code"] == "client_disconnected"
                        && event["fields"]["request_id"] == waiting
                })
                .then_some(())
        },
    );
    turn.send(json!({"finish":"HOLDER_COMPLETE"}));
    assert_answer(&buffered(holder, &wait), "HOLDER_COMPLETE");
    emp.stop();
}

fn begin_drain(emp: &ModuleEmp, deadline: &Deadline) {
    let mut idle = crate::support::WebSocket::connect(emp.port);
    emp.signal(libc::SIGTERM);
    assert_eq!(
        idle.next_json(deadline).unwrap(),
        None,
        "idle public WebSocket must close when soft drain starts"
    );
}

#[test]
#[ignore = "needs packaged API3 Aero and fake Claude"]
fn packaged_claude_admits_role_callbacks_after_soft_drain_begins() {
    let cli = Cli::new();
    let emp = cli.start(true, None);
    let wait = deadline();
    let parent = request(
        &emp,
        RESPONSES,
        "soft-drain",
        &json!({"model":"aero/Claude","input":"Finish during drain"}),
        &wait,
    );
    let mut planner = cli.turn(&wait, "sonnet");
    begin_drain(&emp, &wait);
    planner.send(json!({"tool":["exit_plan_mode",{"plan":"Finish during drain"}]}));
    let mut executor = cli.turn(&wait, "haiku");
    executor.send(json!({"finish":"EXECUTOR_COMPLETE"}));
    let mut review = cli.turn(&wait, "sonnet");
    review.send(json!({"finish":"DRAIN_COMPLETE"}));
    let reply = buffered(parent, &wait);
    assert_answer(&reply, "EXECUTOR_COMPLETE");
    assert_answer(&reply, "DRAIN_COMPLETE");
    emp.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero and fake Claude; observes the production drain cutoff"]
fn packaged_claude_cutoff_reaps_the_terminal_and_its_descendant() {
    let cli = Cli::new();
    let emp = cli.start(true, None);
    let wait = deadline();
    let parent = request(
        &emp,
        RESPONSES,
        "cutoff",
        &json!({"model":"aero/Claude","input":"Remain blocked at cutoff"}),
        &wait,
    );
    let mut turn = cli.turn(&wait, "sonnet");
    turn.send(json!({"hold_tree":true}));
    let tree = turn.read(&wait);
    assert_eq!(tree["phase"], "tree");
    assert!(tree["child"].as_u64().is_some());
    begin_drain(&emp, &wait);
    let cutoff = Deadline::after(test_timeout(Duration::from_secs(45)));
    turn.assert_closed(&cutoff);
    let reply = Response::read_before(parent, &cutoff);
    assert!(
        reply.is_err() || reply.is_ok_and(|reply| reply.status != 200),
        "cutoff must end an unfinished parent"
    );
    emp.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero and fake Claude"]
fn packaged_claude_keeps_undeclared_modules_denied() {
    let cli = Cli::new();
    let control = fixture::sideband();
    let emp = cli.start(true, Some(&control));
    let wait = deadline();
    let ready = fixture::Observation::next(&control, &wait);
    let key = fs::read_to_string(cli.workspace.root.join("state/gateway-key")).unwrap();
    let parent = http::send_request(
        emp.port,
        "POST",
        "/api/module-runtime/gateway/callback",
        &[("Authorization", &format!("Bearer {key}"))],
        b"",
        &wait,
    )
    .unwrap();
    let mut operation = fixture::Observation::next(&control, &wait);
    let initialize = &ready.value["initialize"];
    let bearer = format!("Bearer {}", initialize["core_bearer"].as_str().unwrap());
    let port = initialize["callback_port"]
        .as_u64()
        .unwrap()
        .try_into()
        .unwrap();
    let response = http::http(
        port,
        "POST",
        RESPONSES,
        &[
            ("Authorization", &bearer),
            (
                OPERATION_HEADER,
                operation.value["operation"].as_str().unwrap(),
            ),
            ("Content-Type", "application/json"),
        ],
        json!({"model":MODEL,"input":"undeclared module"})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(response.status, 403, "{}", response.text());
    assert_eq!(
        response.json()["error"]["code"],
        "callback_backend_unsupported"
    );
    assert!(
        cli.side
            .accept()
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
    );
    parent.shutdown(Shutdown::Both).unwrap();
    assert_eq!(operation.read(&wait), Some(b'x'));
    emp.stop();
}

#[test]
#[ignore = "needs packaged API2 and API3 Aero and fake Claude"]
fn packaged_claude_compact_preserves_each_existing_route() {
    for api3 in [false, true] {
        let cli = Cli::new();
        let emp = cli.start(api3, None);
        let wait = deadline();
        let compact = request(
            &emp,
            COMPACT,
            "compact",
            &json!({"model":"aero/Claude","input":"Summarize"}),
            &wait,
        );
        if api3 {
            let response = Response::read_before(compact, &wait).unwrap();
            assert_eq!(response.status, 403, "{}", response.text());
            assert_eq!(
                response.json()["error"]["code"],
                "callback_backend_unsupported"
            );
            assert!(
                cli.side
                    .accept()
                    .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
            );
        } else {
            let mut turn = cli.turn(&wait, "sonnet");
            turn.send(json!({"finish":"COMPACT_FIXTURE"}));
            let result = buffered(compact, &wait);
            assert!(
                result["output"][0]["encrypted_content"]
                    .as_str()
                    .unwrap()
                    .starts_with("emp1:"),
                "{result}"
            );
        }
        emp.stop();
    }
}
