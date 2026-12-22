use emp_modules::peer::{CallError, Handlers, Peer, Side};
use emp_test_support::{Deadline, OwnedChild, fixture_dir, http::read_message, test_timeout};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

fn worker() -> Command {
    let mut worker = Command::new(env!("CARGO_BIN_EXE_empmod-aero-api3"));
    worker.stdin(Stdio::piped()).stderr(Stdio::piped());
    worker
}

fn connect(dir: &Path) -> (Peer, OwnedChild) {
    let (output, writer) = io::pipe().unwrap();
    let mut command = worker();
    command.current_dir(dir).stdout(writer);
    let mut child = OwnedChild::spawn(command).unwrap();
    let peer = Peer::connect(
        Side::Host,
        BufReader::new(output),
        child.take_stdin().unwrap(),
        Handlers::default(),
    )
    .unwrap();
    (peer, child)
}

fn rpc(peer: &Peer, method: &str, params: Value) -> Result<Value, CallError> {
    peer.handle().call(
        method,
        params,
        test_timeout(Duration::from_secs(5)).duration(),
    )
}

fn assert_error(result: Result<Value, CallError>, code: i32, message: &str) {
    assert!(
        matches!(&result, Err(CallError::Remote(error)) if error.code == code && error.message == message),
        "{result:?}"
    );
}

fn finish(peer: Peer, mut child: OwnedChild) {
    peer.handle().close_output();
    let output = child
        .wait_until(Deadline::after(test_timeout(Duration::from_secs(5))))
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
}

#[test]
fn probe_manifest_panel_and_activation() {
    let dir = fixture_dir().unwrap();
    let store = dir.path().join("sessions.sqlite3");
    fs::write(&store, b"not a database").unwrap();
    let (peer, child) = connect(dir.path());
    let mut initialize = json!({"host_api":{"major":2,"minor":0}, "state_dir":dir.path(),
        "callback_port":null, "module_bearer":"private", "core_bearer":""});
    assert_error(
        rpc(&peer, "module.initialize", initialize.clone()),
        -32602,
        "unsupported host API",
    );
    initialize["host_api"]["major"] = json!(3);
    assert_error(
        rpc(&peer, "module.initialize", initialize.clone()),
        -32602,
        "unsupported host API",
    );
    initialize["host_api"]["minor"] = json!(1);
    let probe = rpc(&peer, "module.initialize", initialize.clone()).unwrap();
    assert_eq!(
        probe["manifest"],
        json!({
            "id":"aero", "module_version":env!("CARGO_PKG_VERSION"),"host_api":{"major":3,"min_minor":1},
            "capabilities":{"lifecycle":1,"diagnostics":1,"state_check":1,"aero_catalog":1,"aero_history":1},
            "contributions":[
                {"type":"inference_backend","id":"aero","responses":"/v1/responses","compact":"/v1/responses/compact"},
                {"type":"claude_cli_callbacks"},{"type":"catalog"},{"type":"hook","phase":"project_catalog"},
                {"type":"settings_section","section":"aero_profiles"},
                {"type":"panel","id":"settings","entry":"panel.js","revision":"1","format":"esm",
                 "uses":{"settings":true,"catalog_edit":true,"toolbar":"model-routes"},
                 "requests":[{"kind":"settings.read"},{"kind":"settings.write"},{"kind":"notification.show"}]}
            ]
        })
    );
    assert_error(
        rpc(&peer, "module.initialize", initialize),
        -32602,
        "Aero cannot initialize",
    );
    assert_error(
        rpc(&peer, "module.panel.read", json!({"entry":"other.js"})),
        404,
        "Aero panel unavailable",
    );
    let panel = rpc(&peer, "module.panel.read", json!({"entry":"panel.js"})).unwrap();
    assert_eq!(panel.as_str().unwrap(), include_str!("../web/panel.js"));
    assert_eq!(rpc(&peer, "aero.drain", json!(0)).unwrap(), true);
    assert_eq!(fs::read(&store).unwrap(), b"not a database");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_error(
        rpc(&peer, "aero.activate", Value::Null),
        -32010,
        "Aero state unavailable",
    );
    assert_eq!(fs::read(&store).unwrap(), b"not a database");

    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    let port = u16::try_from(probe["data_port"].as_u64().unwrap()).unwrap();
    let socket = deadline
        .connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .unwrap();
    let missing = dir.path().join("missing");
    assert_eq!(
        rpc(&peer, "aero.activate", json!(missing)).unwrap(),
        "migrate_legacy_pairs"
    );
    assert!(!missing.exists());
    let mut stream = deadline.io(socket);
    stream.write_all(b"POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer private\r\nContent-Length: 0\r\n\r\n").unwrap();
    let (status, _, body) = read_message(&mut stream, false).unwrap();
    assert!(status.starts_with("HTTP/1.1 503"), "{status}");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
        "aero_runtime_unavailable"
    );
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    assert_eq!(rpc(&peer, "aero.drain", json!(5000)).unwrap(), true);
    finish(peer, child);
}

#[test]
fn invalid_frames_exit_unsuccessfully() {
    let dir = fixture_dir().unwrap();
    let duplicate = r#"{"jsonrpc":"2.0","id":"h:1","method":"aero.drain","params":{"x":1,"x":2}}"#;
    for (frame, truncated) in [
        ("Content-Length: 200\r\n\r\n{".to_owned(), true),
        ("Content-Length: 16777217\r\n\r\n".to_owned(), false),
        (
            format!("Content-Length: {}\r\n\r\n{duplicate}", duplicate.len()),
            false,
        ),
    ] {
        let mut command = worker();
        command.current_dir(dir.path()).stdout(Stdio::piped());
        let mut child = OwnedChild::spawn(command).unwrap();
        let mut input = Some(child.take_stdin().unwrap());
        input.as_mut().unwrap().write_all(frame.as_bytes()).unwrap();
        if truncated {
            drop(input.take());
        }
        let output = child
            .wait_until(Deadline::after(test_timeout(Duration::from_secs(5))))
            .unwrap();
        assert!(!output.status.success(), "{frame}");
        assert!(output.stdout.is_empty(), "{frame}");
    }
}

fn pair(id: &str, name: &str, executor: &str) -> Value {
    json!({"id":id,"name":name,"planner":{"model":"planner","effort":"none"},
        "executor":{"model":executor}, "route_names":[]})
}

#[test]
fn normalizes_names_and_projects_ordered_legacy_aliases() {
    let dir = fixture_dir().unwrap();
    let (peer, child) = connect(dir.path());
    let first = pair("aero/first", "A%", "executor");
    let second = pair("aero/second", "A%25", "missing");
    let third = pair("aero/third", "  新名称\u{3000}", "executor");
    let before = json!([first, second, pair("aero/third", "Old", "executor")]);
    let proposed = json!([first, second, third]);
    let normalize = |before, proposed| {
        rpc(
            &peer,
            "module.settings.normalize",
            json!({"before":before,"proposed":proposed}),
        )
    };
    assert_error(
        normalize(json!([]), proposed.clone()),
        400,
        "aero.duplicate_name",
    );
    let mut conflicting = proposed.clone();
    conflicting[2]["name"] = json!("A%25");
    assert_error(
        normalize(before.clone(), conflicting),
        400,
        "aero.duplicate_name",
    );
    let normalized = normalize(before, proposed).unwrap();
    assert_eq!(normalized["value"][2], {
        let mut renamed = pair("aero/third", "新名称", "executor");
        renamed["route_names"] = json!(["aero/Old"]);
        renamed
    });
    let reply = rpc(
        &peer,
        "module.catalog.project",
        json!({"input":{
            "own_settings":normalized["value"],"sources":[
                {"id":"planner","context_window":8192,"input_modalities":["image","audio","text"]},
                {"id":"executor","context_window":4096,"input_modalities":["text","image"]}
            ]
        }}),
    )
    .unwrap();
    let added = reply["value"]["add"].as_array().unwrap();
    let owner = added
        .iter()
        .find(|entry| {
            entry["id"] == "aero/A%25"
                || entry["aliases"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("aero/A%25"))
        })
        .unwrap();
    assert_eq!(owner["family_id"], "aero/first");
    assert_eq!(owner["model"]["input_modalities"], json!(["image", "text"]));
    assert_eq!(owner["model"]["context_window"], 4096);
    assert_eq!(added[1]["model"], Value::Null);
    assert_eq!(
        added[2]["aliases"],
        json!(["aero/%E6%96%B0%E5%90%8D%E7%A7%B0", "aero/Old"])
    );
    finish(peer, child);
}
