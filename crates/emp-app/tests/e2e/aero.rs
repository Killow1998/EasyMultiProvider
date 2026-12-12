mod api3;
mod claude;

use crate::support::modules::{BuiltModule, ModuleRelease, eventually};
use crate::support::{Emp, Upstream, Workspace};
#[cfg(target_os = "linux")]
use crate::support::{NATIVE_TOKEN, http};
use emp_test_support::{Deadline, test_timeout};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::Duration;

fn report(emp: &Emp, path: &str) -> Value {
    let response = emp.get(path);
    assert_eq!(response.status, 200, "{path}: {}", response.text());
    response.json()
}

fn response(id: &str, output: Value, input: u64, generated: u64) -> Value {
    json!({"id":id, "object":"response", "status":"completed", "model":"aero-upstream",
        "output":[output], "usage":{"input_tokens":input, "output_tokens":generated,
        "total_tokens":input+generated}})
}

fn message(id: &str, text: &str) -> Value {
    json!({"id":id, "type":"message", "role":"assistant", "status":"completed",
        "content":[{"type":"output_text", "text":text, "annotations":[]}]})
}

fn catalog(emp: &Emp) -> Vec<Value> {
    report(emp, "/v1/models?client_version=0.169.0")["models"]
        .as_array()
        .expect("client model catalog")
        .clone()
}

fn version(api3: bool) -> &'static str {
    let worker = if api3 {
        include_str!("../../../../modules/aero/worker_api3.py")
    } else {
        include_str!("../../../../modules/aero/worker.py")
    };
    worker
        .lines()
        .find_map(|line| line.strip_prefix("VERSION = \"")?.strip_suffix('"'))
        .expect("Aero package source version")
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e with EMP_AERO_PYTHON"]
fn m04_packaged_aero_hands_off_streams_attributes_usage_and_stops() {
    packaged_handoff(false);
}

#[test]
#[ignore = "needs packaged API3 Aero; run cargo xtask module-e2e --aero-only"]
fn m04_packaged_api3_routes_roles_and_records_actual_outbound_usage() {
    packaged_handoff(true);
}

fn packaged_module(api3: bool) -> BuiltModule {
    let package = if api3 {
        api3::package()
    } else {
        PathBuf::from(std::env::var_os("EMP_E2E_AERO_PACKAGE").expect(
            "设置 EMP_AERO_PYTHON 指向装有 PyInstaller 的 Python，然后运行 cargo xtask module-e2e",
        ))
    };
    let module = if api3 {
        BuiltModule::from_api3_binary(&package, "aero", version(true))
    } else {
        BuiltModule::from_binary(&package, "aero")
    };
    assert_eq!(module.version, version(api3), "stale Aero package");
    let checksum = std::fs::read_to_string(package.with_file_name(format!(
        "{}.sha256",
        package.file_name().expect("package filename").to_string_lossy()
    )))
    .expect("package checksum");
    assert_eq!(
        checksum.split_whitespace().next(),
        Some(module.digest.as_str())
    );
    module
}

#[derive(Clone, Copy, Debug)]
enum ParentTransport {
    Buffered,
    Sse,
    WebSocket,
}

fn packaged_handoff(api3: bool) {
    let module = packaged_module(api3);
    for transport in [
        ParentTransport::Sse,
        ParentTransport::Buffered,
        ParentTransport::WebSocket,
    ] {
        eprintln!("M04 API{} {transport:?}", if api3 { 3 } else { 2 });
        packaged_transport_handoff(&module, api3, transport);
    }
}

fn packaged_transport_handoff(module: &BuiltModule, api3: bool, transport: ParentTransport) {
    let planner = Upstream::start();
    let executor = Upstream::start();
    let plan = "Implement the requested change and verify the result";
    planner.reply_response_script(&[
        response(
            "resp-m04-plan",
            json!({"id":"fc-plan", "type":"function_call", "name":"exit_plan_mode",
                "call_id":"call-m04-plan", "arguments":json!({"plan":plan}).to_string(),
                "status":"completed"}),
            7,
            3,
        ),
        response(
            "resp-m04-review",
            message("msg-review", "M04_AERO_COMPLETE"),
            7,
            3,
        ),
    ]);
    executor.reply_response_script(&[response(
        "resp-m04-execute",
        message("msg-execute", "M04_EXECUTOR_VERIFIED"),
        11,
        5,
    )]);
    let workspace = Workspace::new();
    let mut config = json!({"codex_base_url":planner.base_url(), "auto_enable_on_start":false,
        "providers":[], "models":[]});
    for (id, upstream, model) in [
        ("planner-api", &planner, "planner-model"),
        ("executor-api", &executor, "executor-model"),
    ] {
        config["providers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":id,
            "base_url":upstream.base_url(), "protocol":"responses", "auth_mode":"api_key",
            "api_key":format!("{id}-key")}));
        config["models"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":format!("{id}/model"),
            "provider":id, "upstream_id":model, "enabled":true}));
    }
    let pair = json!([{"id":"aero/m04", "name":"M04 Pair",
        "planner":{"model":"planner-api/model", "effort":"low"},
        "executor":{"model":"executor-api/model", "effort":"high"}}]);
    let (emp, pids, release) = if api3 {
        config["aero_profiles"] = pair;
        workspace.write_config(config);
        let emp = api3::start_aero(&workspace, true, false);
        let pids = emp.active_processes(module);
        (emp, pids, None)
    } else {
        workspace.write_config(config);
        let release = ModuleRelease::start(std::slice::from_ref(module));
        let emp = release.start_emp(&workspace);
        assert_eq!(emp.status("aero")["active"], false);
        emp.change("aero", "install");
        let pids = emp.active_processes(module);
        assert!(
            release.downloads() > 0,
            "install must download the actual package"
        );
        let mut config = report(&emp, "/api/config");
        config["aero_profiles"] = pair;
        let saved = emp.post("/api/config", &config);
        assert_eq!(saved.status, 200, "{}", saved.text());
        (emp, pids, Some(release))
    };
    assert!(
        catalog(&emp)
            .iter()
            .any(|row| row["slug"] == "aero/M04 Pair")
    );

    let session = "m04-session";
    let prompt = "Implement and verify the change";
    let body = json!({"model":"aero/M04 Pair", "input":prompt,
        "reasoning":{"effort":"medium"}});
    let final_response = match transport {
        ParentTransport::Buffered => {
            let reply = api3::post_inference(&emp, "/v1/responses", session, &body);
            assert_eq!(reply.status, 200, "{}", reply.text());
            assert!(
                reply
                    .header("content-type")
                    .unwrap()
                    .contains("application/json")
            );
            assert!(
                !reply.text().contains("exit_plan_mode"),
                "internal handoff leaked"
            );
            reply.json()
        }
        ParentTransport::Sse | ParentTransport::WebSocket => {
            let mut body = body;
            let events = if matches!(transport, ParentTransport::Sse) {
                body["stream"] = json!(true);
                let reply = api3::post_inference(&emp, "/v1/responses", session, &body);
                assert_eq!(reply.status, 200, "{}", reply.text());
                assert!(
                    reply
                        .header("content-type")
                        .unwrap()
                        .contains("text/event-stream")
                );
                assert!(
                    !reply.text().contains("exit_plan_mode"),
                    "internal handoff leaked"
                );
                reply.sse_events()
            } else {
                let deadline = Deadline::after(crate::support::io_timeout());
                let mut ws = crate::support::WebSocket::connect_with_thread(
                    emp.port,
                    &format!("thread-id: {session}\r\n"),
                );
                body["type"] = json!("response.create");
                ws.send_json(&body, &deadline);
                let mut events = Vec::new();
                loop {
                    let event = ws.next_json(&deadline).unwrap().expect("Aero WS event");
                    let terminal = matches!(
                        event["type"].as_str(),
                        Some(
                            "error"
                                | "response.failed"
                                | "response.incomplete"
                                | "response.completed"
                        )
                    );
                    events.push(event);
                    if terminal {
                        break;
                    }
                }
                ws.close(&deadline);
                assert!(
                    !json!(events).to_string().contains("exit_plan_mode"),
                    "internal handoff leaked"
                );
                events
            };
            let streamed: String = events
                .iter()
                .filter(|event| event["type"] == "response.output_text.delta")
                .filter_map(|event| event["delta"].as_str())
                .collect();
            for text in ["M04_EXECUTOR_VERIFIED", "M04_AERO_COMPLETE"] {
                assert!(
                    streamed.contains(text),
                    "missing streamed {text}: {events:?}"
                );
            }
            assert!(!events.iter().any(|event| matches!(
                event["type"].as_str(),
                Some("error" | "response.failed" | "response.incomplete")
            )));
            let completed: Vec<_> = events
                .iter()
                .filter(|event| event["type"] == "response.completed")
                .collect();
            assert_eq!(completed.len(), 1, "{events:?}");
            assert_eq!(events.last().unwrap()["type"], "response.completed");
            completed[0]["response"].clone()
        }
    };
    assert_eq!(final_response["status"], "completed", "{final_response}");
    assert_eq!(final_response["model"], "aero/M04 Pair");
    assert_eq!(final_response["usage"]["input_tokens"], 25);
    assert_eq!(final_response["usage"]["output_tokens"], 11);
    assert!(
        final_response["output"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["phase"] == "final_answer"
                && item["content"][0]["text"] == "M04_AERO_COMPLETE")
    );
    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    let calls = eventually(&deadline, "three completed role calls", || {
        let response = emp.get_before("/api/calls?start=0&end=4102444800", &deadline);
        assert_eq!(response.status, 200, "{}", response.text());
        let calls = response.json();
        let records = calls["records"].as_array().expect("call ledger records");
        (records.len() >= 3 && records.iter().all(|row| row["state"] == "completed"))
            .then_some(calls)
    });
    let records = calls["records"].as_array().expect("call ledger records");
    assert_eq!(records.len(), 3, "{calls}");
    for (upstream, provider, model, role, count, input, output) in [
        (&planner, "planner-api", "planner-model", "planner", 2, 7, 3),
        (
            &executor,
            "executor-api",
            "executor-model",
            "executor",
            1,
            11,
            5,
        ),
    ] {
        let source = format!("{provider}/model");
        let suffix = format!("{:x}", Sha256::digest(serde_json::to_vec(&source).unwrap()));
        let child_session = format!("{session}:{}", &suffix[..12]);
        let mut request_ids = Vec::new();
        for role_call in 0..count {
            let request = upstream.next_forwarded();
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/v1/responses");
            assert_eq!(
                request.headers["authorization"],
                format!("Bearer {provider}-key")
            );
            let body = request.body.expect("role request body");
            assert_eq!(body["model"], model, "{body}");
            assert_eq!(body["stream"], true);
            assert_eq!(
                body["reasoning"]["effort"],
                if role == "planner" { "low" } else { "high" },
                "{body}"
            );
            let input_items = body["input"].as_array().expect("portable request input");
            let instructions = body["instructions"]
                .as_str()
                .expect("portable request instructions");
            let reviewing = role == "planner" && role_call == 1;
            let role_context = format!("\n\nCurrent role: {role}");
            let expected_context = if role == "executor" || reviewing {
                format!("{role_context}\nLatest implementation plan:\n{plan}")
            } else {
                role_context
            };
            assert!(instructions.ends_with(&expected_context), "{body}");
            assert_eq!(
                instructions.contains("\n\n[plan review] "),
                reviewing,
                "{body}"
            );
            assert!(
                input_items.iter().all(|item| item["role"] != "developer"),
                "{body}"
            );
            let tool = if role == "planner" {
                "exit_plan_mode"
            } else {
                "enter_plan_mode"
            };
            assert!(
                body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["name"] == tool),
                "{body}"
            );
            if role == "planner" {
                let mut users = input_items.iter().filter(|item| item["role"] == "user");
                let user = users
                    .next()
                    .expect("planner input must include the user message");
                assert!(users.next().is_none(), "{body}");
                assert_eq!(
                    user["content"],
                    json!([{"type":"input_text", "text":prompt}]),
                    "{body}"
                );
            } else {
                assert!(
                    input_items
                        .iter()
                        .any(|item| item["type"] == "function_call_output"
                            && item["call_id"] == "call-m04-plan"),
                    "{body}"
                );
            }
            if reviewing {
                assert!(
                    input_items.iter().any(|item| {
                        item["role"] == "assistant"
                            && item["content"]
                                .to_string()
                                .contains("M04_EXECUTOR_VERIFIED")
                    }),
                    "{body}"
                );
            }
            let request_id = &request.headers["x-emp-request-id"];
            let row = records
                .iter()
                .find(|row| row["request_id"] == *request_id)
                .expect("role request in the public ledger");
            for (field, expected) in [
                ("provider_id", provider),
                ("model_id", source.as_str()),
                ("client_kind", "aero"),
                ("caller_id", "local"),
                ("session_id", child_session.as_str()),
                ("state", "completed"),
            ] {
                assert_eq!(row[field], expected, "{row}");
            }
            assert_eq!(row["input_tokens"], input, "{row}");
            assert_eq!(row["output_tokens"], output, "{row}");
            request_ids.push(request_id.clone());
        }
        request_ids.sort();
        request_ids.dedup();
        assert_eq!(
            request_ids.len(),
            count,
            "each role call needs its own receipt"
        );
        upstream.assert_idle();
    }
    let usage = report(&emp, "/api/usage?start=0&end=4102444800");
    assert_eq!(usage["totals"]["requests"], 3, "{usage}");
    assert_eq!(usage["totals"]["input_tokens"], 25, "{usage}");
    assert_eq!(usage["totals"]["output_tokens"], 11, "{usage}");
    let mut workers = pids;
    workers.extend(emp.active_processes(module));
    workers.sort();
    workers.dedup();
    emp.change("aero", "disable");
    for pid in workers {
        emp.assert_gone(pid);
    }
    assert_eq!(emp.status("aero")["active"], false);
    assert!(!catalog(&emp).iter().any(|row| {
        row["slug"]
            .as_str()
            .is_some_and(|slug| slug.starts_with("aero/"))
    }));
    emp.stop();
    if let Some(release) = release {
        release
            .finish()
            .expect("module release server worker panicked");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn m01_aero_callback_completes_with_public_slots_full_and_during_drain() {
    callback_completes_with_public_slots_full_and_during_drain(false);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs packaged API3 Aero"]
fn m01_packaged_api3_callback_completes_with_public_slots_full_and_during_drain() {
    callback_completes_with_public_slots_full_and_during_drain(true);
}

#[cfg(target_os = "linux")]
fn callback_completes_with_public_slots_full_and_during_drain(api3: bool) {
    use crate::support::{Response, SseClient};
    use emp_test_support::write_executable;
    use std::{
        io::{Read, Write},
        net::TcpStream,
        thread,
    };

    let workspace = Workspace::new();
    let upstream = Upstream::start();
    let public_upstream = Upstream::start();
    let public_completed = response(
        "resp-public-slot",
        message("msg-public-slot", "Holding a public slot"),
        1,
        1,
    );
    let public_first = format!(
        "data: {}\n\n",
        json!({"type":"response.output_text.delta", "item_id":"msg-public-slot",
               "output_index":0, "content_index":0, "delta":"Holding a public slot"})
    );
    let public_tail = format!(
        "data: {}\n\n",
        json!({"type":"response.completed", "response":public_completed})
    );
    let completed = response(
        "resp-aero-saturation",
        message("msg-saturation", "AERO_CALLBACK_COMPLETED"),
        3,
        2,
    );
    let gate = upstream.gate_stream(
        ": waiting\n\n".into(),
        Some(format!(
            "data: {}\n\n",
            json!({"type":"response.completed", "response":completed})
        )),
    );
    workspace.write_config(json!({
        "auto_enable_on_start": false,
        "providers": [
            {"id":"fixture","base_url":upstream.base_url(),"protocol":"responses","auth_mode":"api_key","api_key":"fixture-provider-key"},
            {"id":"public","base_url":public_upstream.base_url(),"protocol":"responses","auth_mode":"api_key","api_key":"fixture-provider-key"}
        ],
        "models": [
            {"id":"fixture/model","provider":"fixture","upstream_id":"callback-upstream","enabled":true},
            {"id":"public/model","provider":"public","upstream_id":"public-upstream","enabled":true}
        ],
        "aero_profiles": [{"id":"aero/saturation","name":"Saturation","planner":{"model":"fixture/model"},"executor":{"model":"fixture/model"}}]
    }));
    let (emp, workers, release) = if api3 {
        let emp = api3::start_aero(&workspace, true, false);
        let module = BuiltModule::from_api3_binary(&api3::package(), "aero", version(true));
        let workers = emp.active_processes(&module);
        (emp, workers, None)
    } else {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../modules/aero/worker.py")
            .canonicalize()
            .unwrap();
        let launcher = workspace.root.join("aero-worker");
        let pid_file = workspace.root.join("aero-pid");
        let source = source.to_str().unwrap().replace('\'', "'\\''");
        write_executable(
            &launcher,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{}'\nexec python3 -B '{source}'\n",
                pid_file.display()
            ),
        );
        let module = BuiltModule::from_binary(&launcher, "aero");
        let release = ModuleRelease::start(std::slice::from_ref(&module));
        let emp = release.start_emp(&workspace);
        emp.change("aero", "install");
        assert_eq!(emp.status("aero")["active"], true);
        let pid: u32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let command = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        assert!(String::from_utf8_lossy(&command).contains("modules/aero/worker.py"));
        (emp, vec![i32::try_from(pid).unwrap()], Some(release))
    };
    assert_eq!(emp.status("aero")["active"], true);
    let port = emp.port;
    let address = ("127.0.0.1", port);
    let public_body = json!({"model":"public/model","input":"Hold a public slot","stream":true});
    let held = (0..255)
        .map(|_| {
            let release = public_upstream.hold_stream(public_first.clone(), public_tail.clone());
            let stream = SseClient::responses(port, &public_body);
            assert_eq!(
                public_upstream.next_forwarded().body.unwrap()["model"],
                "public-upstream"
            );
            (stream, release)
        })
        .collect::<Vec<_>>();
    let aero_body =
        br#"{"model":"aero/Saturation","input":"Check callback admission","stream":true}"#;
    let mut parent = TcpStream::connect(address).unwrap();
    write!(
        parent,
        "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {NATIVE_TOKEN}\r\nContent-Type: application/json\r\nsession-id: saturation-fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        aero_body.len()
    ).unwrap();
    let assert_public_pool_full = || {
        let mut ordinary = TcpStream::connect(address).unwrap();
        ordinary
            .set_read_timeout(Some(test_timeout(Duration::from_secs(2)).duration()))
            .unwrap();
        let _ = write!(
            ordinary,
            "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
        );
        let rejected = ordinary.read(&mut [0]);
        assert!(
            matches!(rejected, Ok(0))
                || rejected.is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset)
        );
    };
    assert_public_pool_full();
    parent.write_all(aero_body).unwrap();
    let callback = upstream.next_forwarded();
    assert_eq!(callback.path, "/v1/responses");
    assert_eq!(callback.body.unwrap()["model"], "callback-upstream");
    assert_public_pool_full();
    gate.finish();
    let reply = Response::read_from(parent).expect("read parent response");
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(reply.sse_events().iter().any(|event| {
        event["type"] == "response.completed"
            && event["response"]["output"][0]["content"][0]["text"] == "AERO_CALLBACK_COMPLETED"
    }));
    let deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    thread::scope(|scope| {
        for (_, release) in &held {
            release.send(()).expect("release this public upstream tail");
        }
        for (index, (mut stream, _)) in held.into_iter().enumerate() {
            let deadline = &deadline;
            scope.spawn(move || {
                let mut completed = false;
                while let Some(event) = stream.next_event(deadline).unwrap_or_else(|error| {
                    panic!("released public SSE stream {index}, completion received: {completed}: {error}")
                }) {
                    completed |= event["type"] == "response.completed";
                }
                assert!(completed, "public stream {index} ended without completion");
                stream
                    .expect_eof(deadline)
                    .unwrap_or_else(|error| panic!("public SSE stream {index} EOF: {error}"));
            });
        }
    });

    let start_call = |session: &'static str| {
        thread::spawn(move || {
            http(
                port,
                "POST",
                "/v1/responses",
                &[
                    ("Authorization", &format!("Bearer {NATIVE_TOKEN}")),
                    ("Content-Type", "application/json"),
                    ("session-id", session),
                ],
                aero_body,
            )
        })
    };
    let mut idle = crate::support::WebSocket::connect(port);
    let plan = response(
        "resp-aero-drain-plan",
        json!({
            "type":"function_call","name":"exit_plan_mode","call_id":"call-drain-plan",
            "arguments":r#"{"plan":"Complete the admitted Aero call"}"#,"status":"completed"
        }),
        3,
        2,
    );
    let gate = upstream.gate_stream(
        ": waiting\n\n".into(),
        Some(format!(
            "data: {}\n\n",
            json!({"type":"response.completed", "response":plan})
        )),
    );
    let result = start_call("drain-fixture");
    assert_eq!(upstream.next_forwarded().path, "/v1/responses");
    upstream.reply_response_script(&[
        response(
            "resp-aero-drain-execute",
            message("msg-drain-execute", "AERO_EXECUTED"),
            3,
            2,
        ),
        response(
            "resp-aero-drain-review",
            message("msg-drain-review", "AERO_DRAIN_COMPLETED"),
            3,
            2,
        ),
    ]);
    let session = emp.session.clone();
    let quit = thread::spawn(move || {
        http(
            port,
            "POST",
            "/api/quit",
            &[
                ("X-EMP-Session", &session),
                ("Content-Type", "application/json"),
            ],
            b"{}",
        )
    });
    assert_eq!(
        idle.next_json(&Deadline::after(test_timeout(Duration::from_secs(5))))
            .unwrap(),
        None,
        "quit drains the idle WebSocket"
    );
    gate.finish();
    let reply = result.join().unwrap();
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(
        reply.sse_events().iter().any(|event| {
            event["type"] == "response.completed"
                && event["response"]["output"]
                    .as_array()
                    .is_some_and(|output| {
                        output
                            .iter()
                            .any(|item| item["content"][0]["text"] == "AERO_DRAIN_COMPLETED")
                    })
        }),
        "{}",
        reply.text()
    );
    for _ in 0..2 {
        assert_eq!(upstream.next_forwarded().path, "/v1/responses");
    }
    assert_eq!(quit.join().unwrap().json(), json!({"status":"stopping"}));
    for pid in workers {
        eventually(
            &Deadline::after(test_timeout(Duration::from_secs(5))),
            "Aero process survived shutdown",
            || (!std::path::Path::new(&format!("/proc/{pid}")).exists()).then_some(()),
        );
    }

    emp.stop();
    if let Some(release) = release {
        release
            .finish()
            .expect("module release server worker panicked");
    }
}
