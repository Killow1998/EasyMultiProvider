use crate::support::{Workspace, modules::eventually};
use emp_modules::{
    aggregate_plan,
    decision_plan::{DISCOVERY_PLAN, PLAN},
    gateway_plan,
    handshake::{AERO_ACTIVATE, AERO_DRAIN, INITIALIZE, Initialize, OPERATION_HEADER},
    manifest::{HookPhase, READ_PANEL},
};
use emp_test_support::{Deadline, DeadlineIo, test_timeout, write_executable};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener as Listener, TcpStream as Socket},
    task::JoinSet,
};

pub(in crate::e2e) const CONTROL: &str = "EMP_M01_CONTROL";
const MODE: &str = "EMP_M01_MODE";
const ID: &str = "EMP_M01_MODULE_ID";
const VERSION: &str = "3.1.0";
const RELEASE_VERSION: &str = "EMP_M01_RELEASE_VERSION";
const MODULE_TEST: &str = "e2e::modules_v3::fixture::child_process";
pub(super) const DEVICE_TOKEN: &str = "emp-client-m01";
pub(super) const CALLBACK_BODY: &[u8] =
    br#"{"model":"responses/model","input":"M01 callback","stream":true}"#;
pub(super) const DECISION_PANEL_SOURCE: &str = "export const activePanel = 'fixture API3';";

pub(super) fn deadline() -> Deadline {
    Deadline::after(test_timeout(Duration::from_secs(15)))
}

pub(in crate::e2e) fn sideband() -> TcpListener {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

pub(in crate::e2e) struct Observation {
    channel: BufReader<DeadlineIo<TcpStream>>,
    pub value: Value,
}

impl Observation {
    #[track_caller]
    pub fn next(listener: &TcpListener, deadline: &Deadline) -> Self {
        let caller = std::panic::Location::caller();
        let socket = eventually(
            deadline,
            &format!("module fixture sideband at {caller}"),
            || match listener.accept() {
                Ok((socket, _)) => Some(socket),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
                Err(error) => panic!("module fixture sideband: {error}"),
            },
        );
        socket.set_nonblocking(false).unwrap();
        let mut channel = BufReader::new(deadline.io(socket));
        let mut line = String::new();
        channel
            .read_line(&mut line)
            .unwrap_or_else(|error| panic!("read module fixture sideband at {caller}: {error}"));
        let value = serde_json::from_str(&line).unwrap();
        Self { channel, value }
    }

    pub fn send(&mut self, byte: u8, deadline: &Deadline) {
        self.channel.get_mut().set_deadline(deadline);
        self.channel.get_mut().write_all(&[byte]).unwrap();
    }

    pub fn read(&mut self, deadline: &Deadline) -> Option<u8> {
        self.channel.get_mut().set_deadline(deadline);
        let mut byte = [0];
        (self.channel.read(&mut byte).unwrap() == 1).then_some(byte[0])
    }
}

fn shell_argument(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

pub(in crate::e2e) fn v3(workspace: &Workspace, id: &str, mode: &str) -> Value {
    let mut artifact = v3_release(workspace, id, mode, VERSION);
    artifact["version"] = json!("3.0.0");
    artifact
}

pub(super) fn v3_release(workspace: &Workspace, id: &str, mode: &str, version: &str) -> Value {
    let binary = shell_argument(&std::env::current_exe().unwrap());
    let script = format!(
        "#!/bin/sh\n{MODE}={mode} {ID}={id} {RELEASE_VERSION}={version} exec {binary} --exact {MODULE_TEST} --nocapture 3>&1 1>&2\n"
    );
    store(workspace, id, &script, version)
}

pub(super) fn v2(workspace: &Workspace, id: &str, stopped_first: bool) -> Value {
    v2_release(workspace, id, stopped_first, "2.0.0")
}

pub(super) fn v2_release(
    workspace: &Workspace,
    id: &str,
    stopped_first: bool,
    version: &str,
) -> Value {
    let child = shell_argument(&workspace.root.join("failed-v3.pid"));
    let mark = shell_argument(&workspace.root.join(format!("v2-{id}.starts")));
    let guard = if stopped_first {
        format!("read -r old < {child}\nif kill -0 \"$old\" 2>/dev/null; then exit 1; fi\n")
    } else {
        String::new()
    };
    let hello = json!({"module":id,"version":env!("CARGO_PKG_VERSION"),"module_version":version,
        "protocol":1,"host_api":2});
    let panel = json!({"value":"export const protocol = 2;"});
    let decision = json!({"value":{"Ok":{"provider":"responses","protocol":"systemone",
        "model":{"default":"m01-decision-model"},"headers":[]}}});
    let second = json!({"value":{"Ok":{"provider":"second","protocol":"openrouter",
        "model":{"default":"decision-model"},"headers":["images"]}}});
    let first = json!({"value":{"Ok":{"provider":"first","protocol":"openrouter",
        "model":{"default":"decision-model"},"headers":[]}}});
    let discovery = json!({"value":{"check_key":true,"filter_decisions":true}});
    let unchosen = json!({"value":{"Err":"provider_required"}});
    let disabled = json!({"value":{"Err":"provider_disabled"}});
    let workspace_provider = json!({"value":{"Err":"workspace_provider"}});
    if id == "gateway" {
        let binary = shell_argument(&std::env::current_exe().unwrap());
        let script = format!(
            r#"#!/bin/sh
{guard}printf '%s\n' "$$" >> {mark}
printf '%s\n' '{hello}'
{MODE}=api2-gateway exec {binary} --exact {MODULE_TEST} --nocapture 3>&1 1>&2
"#
        );
        return store(workspace, id, &script, version);
    }
    let script = format!(
        r#"#!/bin/sh
{guard}printf '%s\n' "$$" >> {mark}
printf '%s\n' '{hello}'
while IFS= read -r line; do
    case "$line" in
        *'"command":"read_panel"'*) printf '%s\n' '{panel}' ;;
        *'"command":"decision"'*'"default_service":null,"override_service":null'*) printf '%s\n' '{unchosen}' ;;
        *'"command":"decision"'*'"default_service":{{"id":"exit"'*) exit 0 ;;
        *'"command":"decision"'*'"operation":"discover"'*) printf '%s\n' '{discovery}' ;;
        *'"command":"decision"'*'"override_service":{{"id":"disabled-service","access":"disabled"}}'*) printf '%s\n' '{disabled}' ;;
        *'"command":"decision"'*'"override_service":{{"id":"team-'*'"access":"workspace"}}'*) printf '%s\n' '{workspace_provider}' ;;
        *'"command":"decision"'*'"override_service":{{"id":"first"'*) printf '%s\n' '{first}' ;;
        *'"command":"decision"'*'"default_service":{{"id":"second"'*) printf '%s\n' '{second}' ;;
        *'"command":"decision"'*'"operation":"plan"'*) printf '%s\n' '{decision}' ;;
        *) printf '%s\n' '{{"value":null,"error":"invalid_module_command"}}' ;;
    esac
done
"#
    );
    store(workspace, id, &script, version)
}

fn store(workspace: &Workspace, id: &str, script: &str, version: &str) -> Value {
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
    write_executable(&directory.join(format!("{id}-{digest}")), script);
    json!({"digest":digest,"version":version})
}

#[test]
fn child_process() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    let mut output = OpenOptions::new().write(true).open("/dev/fd/3").unwrap();
    if mode == "api2-gateway" {
        for line in io::stdin().lock().lines() {
            let command: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let reply = match command["command"].as_str() {
                Some("read_panel") => json!({"value":"export const protocol = 2;"}),
                Some("gateway") if command["request"]["operation"] == "identify" => {
                    let request = &command["request"];
                    let digest = request["digest"].as_str().unwrap();
                    let caller = request["candidates"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|candidate| candidate["digest"] == digest)
                        .map(|candidate| json!({"id":candidate["id"],"name":candidate["name"]}));
                    json!({"value":caller})
                }
                _ => json!({"value":null,"error":"invalid_module_command"}),
            };
            writeln!(output, "{reply}").unwrap();
            output.flush().unwrap();
        }
        return;
    }
    let id = std::env::var(ID).unwrap();
    let mut input = BufReader::new(io::stdin());
    let request = read_control(&mut input).unwrap();
    assert_eq!(request["method"], INITIALIZE);
    let initialize: Initialize = serde_json::from_value(request["params"].clone()).unwrap();
    if mode == "m03-catalog" {
        let root = initialize.state_dir.ancestors().nth(4).unwrap();
        let delta = root.join("catalog-delta.json");
        let completed = root.join("call-finished.json");
        let mut notifications = Vec::new();
        let manifest = json!({"id":id,"module_version":"3.0.0","host_api":{"major":3,"min_minor":0},"capabilities":{"lifecycle":1},
            "contributions":[{"type":"catalog"},{"type":"hook","phase":"project_catalog"},
                {"type":"hook","phase":"call_finished"}]});
        write_control(&mut output, &request["id"], json!({"manifest":manifest}));
        while let Some(request) = read_control(&mut input) {
            if request["id"].is_null() {
                if request["method"] == HookPhase::CallFinished.method() {
                    notifications
                        .push(json!({"pid":std::process::id(),"notification":request["params"]}));
                    emp_state::atomic_write_private_state(
                        &completed,
                        &serde_json::to_vec(&notifications).unwrap(),
                    )
                    .unwrap();
                }
                continue;
            }
            assert_eq!(request["method"], HookPhase::ProjectCatalog.method());
            let projection: Value = serde_json::from_slice(&fs::read(&delta).unwrap()).unwrap();
            write_control(
                &mut output,
                &request["id"],
                json!({"status":"claimed","value":projection}),
            );
        }
        return;
    }
    if mode == "wrong-id" {
        let workspace = initialize.state_dir.ancestors().nth(4).unwrap();
        fs::write(
            workspace.join("failed-v3.pid"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
    }
    let control = std::env::var(CONTROL).unwrap().parse().unwrap();
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let listener = Listener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut ready = if id == "aero" { None } else { Some(Socket::connect(control).await.unwrap()) };
        let aggregate = mode.starts_with("aggregate-");
        let decision = mode.starts_with("decision-");
        let gateway = mode.starts_with("gateway-");
        let gated_drain = mode == "history-drain-gate";
        let history_backend = mode == "history-backend" || gated_drain;
        let mut manifest = json!({
            "id":if mode == "wrong-id" { "wrong-id" } else { &id },
            "module_version":std::env::var(RELEASE_VERSION).as_deref().unwrap_or(VERSION),
            "host_api":{"major":3,"min_minor":0},"capabilities":if mode == "missing-capability" { json!({}) } else { json!({"lifecycle":1}) },
            "contributions":if decision && mode != "decision-undeclared" { json!([{"type":"decision_plan"}]) }
            else if aggregate && mode != "aggregate-undeclared" { json!([{"type":"aggregate_plan"}]) }
            else if gateway { json!([{"type":"gateway_plan"}]) }
            else if aggregate || decision || mode == "control-only" { json!([]) } else { json!([
                {"type":"http_route","id":"probe","method":"GET","path":"/probe","auth":"management"},
                {"type":"http_route","id":"stream","method":"GET","path":"/stream","auth":"local_proxy"},
                {"type":"http_route","id":"callback","method":"POST","path":"/callback","auth":"local_proxy"}
            ]) }
        });
        if id == "aero" {
            manifest["capabilities"] = json!({"lifecycle":1,"aero_catalog":1,"aero_history":1});
        }
        if history_backend {
            manifest["contributions"].as_array_mut().unwrap().extend([
                json!({"type":"catalog"}),
                json!({"type":"hook","phase":"project_catalog"}),
                json!({"type":"inference_backend","id":"history","responses":"/inference","compact":"/inference"}),
            ]);
        }
        if mode == "claude-declared" {
            manifest["contributions"].as_array_mut().unwrap().push(json!({
                "type":"claude_cli_callbacks"
            }));
        }
        if matches!(mode.as_str(), "decision-panel" | "decision-empty-panel" | "decision-classic-panel" | "decision-legacy-panel") {
            let mut panel = json!({
                "type":"panel","id":"settings","entry":"decision-settings.js","revision":VERSION
            });
            if mode != "decision-legacy-panel" {
                panel["format"] = json!(if mode == "decision-classic-panel" { "classic" } else { "esm" });
                panel["uses"] = json!({"settings":true});
                panel["requests"] = json!([{"kind":"settings.write"}]);
            }
            manifest["contributions"].as_array_mut().unwrap().push(panel);
        }
        let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":{
            "manifest":manifest,"data_port":(!aggregate && !decision && !gateway && mode != "control-only").then(|| listener.local_addr().unwrap().port())
        }}).to_string();
        let mut started = json!({"pid":std::process::id(),"initialize":initialize});
        if let Some(ready) = &mut ready {
            ready.write_all(format!("{started}\n").as_bytes()).await.unwrap();
        }
        write!(output, "Content-Length: {}\r\n\r\n{reply}", reply.len()).unwrap();
        output.flush().unwrap();
        if id == "aero" {
            let request = read_control(&mut input).unwrap();
            assert_eq!(request["method"], AERO_DRAIN);
            write_control(&mut output, &request["id"], json!(true));
            let Some(activation) = read_control(&mut input) else {
                return;
            };
            assert_eq!(activation["method"], AERO_ACTIVATE);
            started["state_dir"] = activation["params"].clone();
            let mut activated = Socket::connect(control).await.unwrap();
            activated.write_all(format!("{started}\n").as_bytes()).await.unwrap();
            ready = Some(activated);
            write_control(&mut output, &activation["id"], Value::Null);
        }
        let mut ready = ready.unwrap();
        if aggregate || decision || matches!(mode.as_str(), "gateway-gated-http" | "gateway-gated-ws") {
            serve_plans(&mut input, &mut output, &mode, &mut ready).await;
            return;
        }
        if gateway {
            let request = read_control(&mut input).unwrap();
            assert_eq!(request["method"], gateway_plan::PLAN);
            let reply = json!({"jsonrpc":"2.0","id":request["id"],
                "result":{"Ok":{"id":"wrong-device","name":"Probe device"}}}).to_string();
            write!(output, "Content-Length: {}\r\n\r\n{reply}", reply.len()).unwrap();
            output.flush().unwrap();
            let _ = ready.read_u8().await;
            return;
        }
        let mut tasks = JoinSet::new();
        let initialize = Arc::new(initialize);
        let mut eof = (id == "aero" || history_backend).then(|| {
            tokio::task::spawn_blocking(move || {
                if !history_backend {
                    while let Some(request) = read_control(&mut input) {
                        assert_eq!(request["method"], AERO_DRAIN);
                        write_control(&mut output, &request["id"], json!(true));
                    }
                    return;
                }
                while let Some(request) = read_control(&mut input) {
                    if request["id"].is_null() {
                        continue;
                    }
                    if gated_drain && request["method"] == AERO_DRAIN {
                        let deadline = Deadline::after(test_timeout(Duration::from_secs(50)));
                        let mut gate = deadline.io(deadline.connect(control).unwrap());
                        writeln!(gate, "{}", json!({"draining":std::process::id()})).unwrap();
                        gate.read_exact(&mut [0]).unwrap();
                        write_control(&mut output, &request["id"], json!(true));
                        gate.write_all(b"d").unwrap();
                        continue;
                    }
                    assert_eq!(request["method"], HookPhase::ProjectCatalog.method());
                    write_control(&mut output, &request["id"], json!({"status":"claimed","value":{
                        "hide":[],
                        "add":[{
                            "id":"fixture-history/model","owner":id,"model":{"display_name":"Fixture history"},
                            "family_id":"fixture-history","source_ids":["responses/model"],"backend_route_id":"history/snapshot"
                        }],
                    }}));
                }
            })
        });
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    tasks.spawn(serve(accepted.unwrap().0, initialize.clone(), control));
                }
                _ = async {
                    match &mut eof {
                        Some(wait) => wait.await.unwrap(),
                        None => std::future::pending().await,
                    }
                } => return,
                _ = ready.read_u8() => return,
                Some(result) = tasks.join_next() => result.unwrap(),
            }
        }
    });
}

fn read_control(input: &mut impl BufRead) -> Option<Value> {
    let mut line = String::new();
    if input.read_line(&mut line).unwrap() == 0 {
        return None;
    }
    let length = line
        .trim_end()
        .strip_prefix("Content-Length: ")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    line.clear();
    input.read_line(&mut line).unwrap();
    assert_eq!(line, "\r\n");
    Some(serde_json::from_reader(input.take(length)).unwrap())
}

fn write_control(output: &mut impl Write, id: &Value, result: Value) {
    let reply = json!({"jsonrpc":"2.0","id":id,"result":result}).to_string();
    write!(output, "Content-Length: {}\r\n\r\n{reply}", reply.len()).unwrap();
    output.flush().unwrap();
}

async fn serve_plans(
    input: &mut impl BufRead,
    output: &mut impl Write,
    mode: &str,
    sideband: &mut Socket,
) {
    let mut identify_count = 0;
    let mut held_identify = None;
    while let Some(request) = read_control(input) {
        if request["id"].is_null() {
            continue;
        }
        let params = &request["params"];
        let mut hold = false;
        let result = match request["method"].as_str().unwrap() {
            gateway_plan::PLAN => {
                use gateway_plan::Request::{Identify, Remove, Replace};
                Some(match serde_json::from_value(params.clone()).unwrap() {
                    Identify { digest, candidates } => {
                        if digest != "gateway-probe" {
                            identify_count += 1;
                            hold = identify_count == if mode == "gateway-gated-ws" { 2 } else { 1 };
                        }
                        let caller = candidates
                            .into_iter()
                            .find(|candidate| candidate.digest == digest)
                            .map(|candidate| gateway_plan::Caller {
                                id: candidate.id,
                                name: candidate.name,
                            });
                        json!({"Ok":caller})
                    }
                    Remove { id, device_ids } => {
                        let keep: Vec<_> = device_ids
                            .iter()
                            .enumerate()
                            .filter_map(|(index, candidate)| (candidate != &id).then_some(index))
                            .collect();
                        json!({"Ok":{"keep":keep}})
                    }
                    Replace { id, device_ids } => {
                        let index = device_ids
                            .iter()
                            .position(|candidate| candidate == &id)
                            .unwrap();
                        json!({"Ok":{"index":index}})
                    }
                    _ => panic!("unexpected Gateway request: {params}"),
                })
            }
            aggregate_plan::PLAN => {
                let candidates = params["candidates"].as_array().unwrap();
                let ids: Vec<_> = candidates
                    .iter()
                    .map(|candidate| &candidate["id"])
                    .collect();
                let is_probe = ids == [&json!("probe/model")];
                let ids = if is_probe {
                    json!(["probe/model"])
                } else {
                    assert_eq!(
                        ids,
                        [
                            &json!("first/model"),
                            &json!("first/alias"),
                            &json!("second/model")
                        ]
                    );
                    let owners: Vec<_> = candidates
                        .iter()
                        .map(|candidate| &candidate["owner_id"])
                        .collect();
                    assert_eq!(owners, [&json!("o0"), &json!("o0"), &json!("o1")]);
                    match mode {
                        "aggregate-unknown" => json!(["second/model", "unknown/model"]),
                        "aggregate-duplicate-owner" => json!(["first/model", "first/alias"]),
                        "aggregate-empty" => json!([]),
                        _ => json!(["second/model"]),
                    }
                };
                if matches!(
                    (mode, is_probe),
                    ("aggregate-positional-probe", true) | ("aggregate-positional", false)
                ) {
                    Some(json!({"Ok":[ids,false]}))
                } else {
                    Some(json!({"Ok":{"candidate_ids":ids,"rotate":false}}))
                }
            }
            READ_PANEL if *params == json!({"entry":"decision-settings.js"}) => match mode {
                "decision-panel" => Some(json!(DECISION_PANEL_SOURCE)),
                "decision-empty-panel" => Some(json!("")),
                _ => None,
            },
            PLAN if mode != "decision-plan-missing" => {
                let service = if params["override_service"].is_null() {
                    &params["default_service"]
                } else {
                    &params["override_service"]
                };
                let provider = service["id"].as_str();
                let is_probe = provider == Some("decision-probe");
                match provider {
                    None => Some(json!({"Err":"provider_required"})),
                    Some(_)
                        if mode == "decision-business-errors"
                            && service["access"] == "disabled" =>
                    {
                        Some(json!({"Err":"provider_disabled"}))
                    }
                    Some(_)
                        if mode == "decision-business-errors"
                            && service["access"] == "workspace" =>
                    {
                        Some(json!({"Err":"workspace_provider"}))
                    }
                    Some(provider) => {
                        if !is_probe && mode == "decision-gated" {
                            sideband.write_u8(b'?').await.unwrap();
                            if !matches!(sideband.read_u8().await, Ok(b'!')) {
                                return;
                            }
                        }
                        if !is_probe && mode == "decision-disconnect" {
                            return;
                        }
                        if !is_probe && mode == "decision-bad-frame" {
                            output.write_all(b"Content-Length: 1\r\n\r\n{").unwrap();
                            output.flush().unwrap();
                            return;
                        }
                        let endpoint = if !is_probe && mode == "decision-origin" {
                            params["default_service"]["access"]["api_key"]["base"]
                                .as_str()
                                .unwrap()
                                .strip_prefix("http:")
                                .unwrap()
                                .replace("/v1", "/alpha/decisions")
                        } else {
                            "../alpha/decisions".into()
                        };
                        let mut plan = json!({"Ok":{
                            "provider":if !is_probe && mode == "decision-outside" { "first" } else { provider },
                            "protocol":if is_probe {"openai"} else {"openrouter"},
                            "model":{"default":if is_probe {"decision-probe-model"} else {"decision-model"}},
                            "headers":params["context"]
                        }});
                        if matches!(
                            (mode, is_probe),
                            ("decision-positional-probe", true) | ("decision-positional", false)
                        ) {
                            let plan = &plan["Ok"];
                            Some(json!({"Ok":[plan["provider"],plan["protocol"],
                                plan["model"],plan["headers"],endpoint]}))
                        } else {
                            if mode != "decision-api2-reply"
                                && (is_probe || mode != "decision-invalid-reply")
                            {
                                plan["Ok"]["endpoint"] = json!(endpoint);
                            }
                            Some(plan)
                        }
                    }
                }
            }
            DISCOVERY_PLAN if mode != "decision-discovery-missing" => {
                let openrouter = params["protocol"] == "openrouter";
                if mode == "decision-discovery-array"
                    || openrouter && mode == "decision-runtime-discovery-array"
                {
                    Some(json!([true, false]))
                } else {
                    Some(json!({
                        "check_key":openrouter && mode != "decision-filter-only",
                        "filter_decisions":openrouter
                    }))
                }
            }
            _ => None,
        };
        let response = match result {
            Some(result) => json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
            None => json!({"jsonrpc":"2.0","id":request["id"],"error":{
                "code":-32601,"message":"method not found"
            }}),
        }
        .to_string();
        if hold {
            held_identify = Some(response);
            sideband.write_u8(b'?').await.unwrap();
            continue;
        }
        write!(
            output,
            "Content-Length: {}\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
        output.flush().unwrap();
        if let Some(response) = held_identify.take() {
            assert_eq!(sideband.read_u8().await.unwrap(), b'!');
            write!(
                output,
                "Content-Length: {}\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
            output.flush().unwrap();
        }
    }
}

async fn serve(mut client: Socket, initialize: Arc<Initialize>, control: std::net::SocketAddr) {
    let mut target = String::new();
    let mut authorization = String::new();
    let mut operation = String::new();
    let mut length = 0;
    let mut read = tokio::io::BufReader::new(&mut client);
    read.read_line(&mut target).await.unwrap();
    loop {
        let mut line = String::new();
        if read.read_line(&mut line).await.unwrap() == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.trim_end().split_once(':') {
            if key.eq_ignore_ascii_case("authorization") {
                authorization = value.trim().to_owned();
            } else if key.eq_ignore_ascii_case(OPERATION_HEADER) {
                operation = value.trim().to_owned();
            } else if key.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
    }
    assert_eq!(
        authorization,
        format!("Bearer {}", initialize.module_bearer)
    );
    let target = target.split_whitespace().nth(1).unwrap();
    if target == "/inference" {
        let mut body = vec![0; length];
        read.read_exact(&mut body).await.unwrap();
    }
    if target == "/probe" {
        let _ = client
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nAPI3")
            .await;
        return;
    }

    let mut side = Socket::connect(control).await.unwrap();
    let message = json!({"target":target,"operation":operation});
    side.write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
    let (mut input, mut output) = client.split();
    let closed = tokio::select! {
        result = input.read_u8() => result,
        _ = async {
            if target == "/stream" {
                output.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nf\r\ndata: \"first\"\n\n\r\n").await?;
                assert_eq!(side.read_u8().await?, b'f');
                output.write_all(b"e\r\ndata: \"tail\"\n\n\r\n0\r\n\r\n").await?;
            } else if target == "/inference" {
                assert_eq!(side.read_u8().await?, b'f');
                output.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await?;
            } else {
                assert_eq!(side.read_u8().await?, b'c');
                let port = initialize.callback_port.unwrap().get();
                let mut callback = Socket::connect((Ipv4Addr::LOCALHOST, port)).await?;
                let head = format!(
                    "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\n{OPERATION_HEADER}: {operation}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    initialize.core_bearer, CALLBACK_BODY.len()
                );
                callback.write_all(head.as_bytes()).await?;
                callback.write_all(CALLBACK_BODY).await?;
                if target == "/callback?wait" {
                    assert_eq!(side.read_u8().await?, b'f');
                }
                tokio::io::copy(&mut callback, &mut output).await?;
            }
            Ok::<_, io::Error>(())
        } => {
            let _ = output.shutdown().await;
            input.read_u8().await
        }
    };
    assert!(closed.is_err_and(|error| matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
    )));
    let _ = side.write_all(b"x").await;
}
