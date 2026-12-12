use super::{
    CATALOG_CALLS, CATALOG_RACE_MODEL, FIRST_EVENT, LAST_EVENT, accept_sideband,
    assert_stream_bytes, budget, fields, finish_sse, public_request, publish, read_head, send,
    start, start_sse,
};
use crate::{
    lifecycle::ServerHandle,
    modules::callbacks::OperationFinish,
    server::http::tests::{assert_status, assert_wire, json_body, json_request, request},
    services::connection_admission::{ConnectionAdmissionConfig, SlotLimits},
};
use emp_modules::handshake::{Initialize, OPERATION_HEADER};
use futures_util::FutureExt as _;
use serde_json::{Value, json};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

const RESPONSES: &str = "/v1/responses";
const COMPACT: &str = "/v1/responses/compact";
const STREAM: &[u8] = br#"{"model":"demo/model","stream":true,"input":"fixture"}"#;
const COMPACT_BODY: &[u8] = br#"{"model":"native/alias","input":"fixture","stream":false}"#;
const COMPACT_RESULT: &[u8] = br#"{"type":"compaction","encrypted_content":"opaque"}"#;
const LARGE_COMPACT_BYTES: usize = 256 * 1024;
const FIRST: &[u8] = b"data: {\"id\":\"chat_fixture\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":null}]}\n\n";
const LAST: &[u8] = b"data: {\"id\":\"chat_fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\ndata: [DONE]\n\n";
const PARENT_STREAM: &[u8] = b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
const PARENT_COMPLETE: &[u8] = b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

struct Credentials {
    address: SocketAddr,
    bearer: String,
    operation: String,
}

#[derive(serde::Deserialize)]
struct BackendRequest {
    body: BackendBody,
}

#[derive(serde::Deserialize)]
struct BackendBody {
    stream: Option<Value>,
}

impl Credentials {
    fn headers(&self) -> [&str; 2] {
        [&self.bearer, &self.operation]
    }

    async fn reject(&self, headers: &[&str], status: u16) {
        assert_wire(
            self.address,
            &json_request(self.address.port(), RESPONSES, headers, STREAM),
            false,
            status,
        )
        .await;
    }

    async fn send(&self, path: &str, body: &[u8]) -> BufReader<TcpStream> {
        let mut socket = TcpStream::connect(self.address).await.unwrap();
        socket
            .write_all(&json_request(
                self.address.port(),
                path,
                &self.headers(),
                body,
            ))
            .await
            .unwrap();
        BufReader::new(socket)
    }
}

pub(super) async fn child(
    mut parent: BufReader<TcpStream>,
    mut side: TcpStream,
    target: &[u8],
    head: &[u8],
    params: &Initialize,
) {
    let port = params.callback_port.expect("Core callback listener").get();
    let [operation] = fields(head, OPERATION_HEADER).try_into().unwrap();
    let credentials = Credentials {
        address: (Ipv4Addr::LOCALHOST, port).into(),
        bearer: format!("Authorization: Bearer {}", params.core_bearer),
        operation: format!("{OPERATION_HEADER}: {}", str::from_utf8(operation).unwrap()),
    };
    side.write_all(format!("{}\r\n{}\r\n\r\n", credentials.bearer, port).as_bytes())
        .await
        .unwrap();
    if target == b"/callback?echo" {
        let headers = &head[head.iter().position(|&byte| byte == b'\n').unwrap() + 1..];
        parent.write_all(b"HTTP/1.1 200 OK\r\n").await.unwrap();
        parent
            .write_all(headers.strip_suffix(b"\r\n").unwrap())
            .await
            .unwrap();
        if fields(head, "content-length").is_empty() {
            parent.write_all(b"Content-Length: 0\r\n").await.unwrap();
        }
        parent
            .write_all(b"X-Aero-Fixture: private\r\n\r\n")
            .await
            .unwrap();
        return;
    }
    let sse = if target.starts_with(b"/inference") {
        let [length]: [_; 1] = fields(head, "content-length").try_into().unwrap();
        let mut body = vec![0; str::from_utf8(length).unwrap().parse().unwrap()];
        parent.read_exact(&mut body).await.unwrap();
        let request: BackendRequest = serde_json::from_slice(&body).unwrap();
        target == b"/inference" && request.body.stream != Some(Value::Bool(false))
    } else {
        target.starts_with(b"/callback?sse")
    };
    if sse {
        parent.write_all(PARENT_STREAM).await.unwrap();
        parent.write_all(FIRST_EVENT).await.unwrap();
    }
    let gate = side.read_u8().await.unwrap();
    match gate {
        b'f' => {}
        b'g' => return,
        b'e' => {
            parent.write_all(b"HTTP/1.1 409 Conflict\r\nConnection: close\r\nX-Aero-History: thread_missing\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            return;
        }
        b'd' => {
            assert_closed(&mut parent).await;
            side.write_u8(b'x').await.unwrap();
            return;
        }
        b'h' | b'l' => {
            let mut callback = credentials.send(COMPACT, COMPACT_BODY).await;
            if gate == b'h' {
                callback.shutdown().await.unwrap();
                side.write_u8(b'a').await.unwrap();
            } else {
                assert_eq!(side.read_u8().await.unwrap(), b'f');
                parent.write_all(PARENT_COMPLETE).await.unwrap();
                assert_eq!(side.read_u8().await.unwrap(), b'r');
            }
            assert_status(&read_head(&mut callback).await.unwrap(), 200);
            let mut body = Vec::new();
            callback.read_to_end(&mut body).await.unwrap();
            let expected = if gate == b'h' {
                COMPACT_RESULT.to_vec()
            } else {
                large_compact_result()
            };
            assert_eq!(body.len(), expected.len());
            assert!(body == expected, "complete compact body");
            side.write_u8(b'z').await.unwrap();
            if gate == b'l' {
                return;
            }
        }
        b'c' => {
            let mut callback = if target.ends_with(b"buffered-disconnect") {
                credentials.send(COMPACT, COMPACT_BODY).await
            } else {
                let mut callback = credentials.send(RESPONSES, STREAM).await;
                assert_status(&read_head(&mut callback).await.unwrap(), 200);
                callback
            };
            side.write_u8(b'a').await.unwrap();
            if target.ends_with(b"disconnect") {
                assert_closed(&mut parent).await;
                side.write_u8(b'x').await.unwrap();
                assert_eq!(side.read_u8().await.unwrap(), b'r');
            } else {
                let mut response = Vec::new();
                callback.read_to_end(&mut response).await.unwrap();
                assert!(String::from_utf8_lossy(&response).contains("response.completed"));
            }
        }
        _ => panic!("unexpected callback gate"),
    }
    if target.ends_with(b"disconnect") {
        return;
    }
    parent
        .write_all(if sse { LAST_EVENT } else { PARENT_COMPLETE })
        .await
        .unwrap();
}

fn run(slots: usize, check: impl AsyncFnOnce(&ServerHandle, &Path, &TcpListener, &str, &str)) {
    run_with(slots, false, budget(), |_, _| None, check);
}

fn run_with(
    slots: usize,
    isolated_gateway: bool,
    case_budget: std::time::Duration,
    configure: impl FnOnce(&tempfile::TempDir, &mut Value) -> Option<std::path::PathBuf>,
    check: impl AsyncFnOnce(&ServerHandle, &Path, &TcpListener, &str, &str),
) {
    let root = emp_test_support::fixture_dir().unwrap();
    let upstream = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    upstream.set_nonblocking(true).unwrap();
    let base = format!("http://{}/v1", upstream.local_addr().unwrap());
    let config = root.path().join("config.json");
    let mut contents = json!({
        "codex_base_url":base,
        "providers":[
            {"id":"demo","base_url":base,"protocol":"chat_completions","auth_mode":"api_key","api_key":"fixture"},
            {"id":"local-claude","base_url":"","protocol":"anthropic_messages","auth_mode":"claude_login","execution_backend":"claude_cli"}
        ],
        "models":[
            {"id":"demo/model","provider":"demo","upstream_id":"upstream-model","enabled":true},
            {"id":"local-claude/sonnet","provider":"local-claude","upstream_id":"sonnet","enabled":true}
        ],
        "aero_profiles":[{"id":"aero/fixture","name":"fixture","planner":{"model":"demo/model"},"executor":{"model":"demo/model"}}]
    });
    let auth_file = emp_state::account_auth_path(&contents, "native", &config).unwrap();
    contents["accounts"] = json!([{
        "id":"native","name":"Callback account","prefix":"native","enabled":true,
        "hidden_models":[],"credential_source":"emp_login","auth_file":auth_file
    }]);
    let vault = emp_state::VaultStore::from_sources(
        None,
        &crate::tests::credential_root(&root).join("state/master.key"),
    )
    .unwrap();
    std::fs::create_dir_all(auth_file.parent().unwrap()).unwrap();
    vault.write_encrypted_json(
        &auth_file,
        &json!({"tokens":{"access_token":"callback-account-token","account_id":"callback-owner"}}),
    ).unwrap();
    let codex = configure(&root, &mut contents);
    crate::tests::install_legacy_planners(root.path(), &["gateway"]);
    std::fs::write(&config, contents.to_string()).unwrap();
    let limits = SlotLimits {
        initial: slots,
        maximum: slots,
        growth: 1,
    };
    let start_server = || {
        if let Some(codex) = &codex {
            ServerHandle::start_with_test_options(
                Ipv4Addr::LOCALHOST.into(),
                &config,
                root.path().join("codex/auth.json"),
                codex.to_str().unwrap(),
                None,
            )
        } else {
            ServerHandle::start_with_connection_admission_for_test(
                Ipv4Addr::LOCALHOST.into(),
                0,
                &config,
                ConnectionAdmissionConfig {
                    requests: limits,
                    websockets: limits,
                },
            )
        }
        .unwrap()
    };
    let server = start_server();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let device = runtime.block_on(async {
        let address = server.local_addr();
        let session = format!("X-EMP-Session: {}", server.session_token());
        let wire = json_request(
            address.port(),
            "/api/gateway/clients",
            &[&session],
            br#"{"name":"Parent device"}"#,
        );
        let device = json_body(&assert_wire(address, &wire, false, 200).await);
        settled(&server).await;
        device
    });
    let server = if isolated_gateway {
        server.shutdown().unwrap();
        std::fs::write(
            root.path().join("state/gateway-clients.json"),
            b"invalid gateway store",
        )
        .unwrap();
        start_server()
    } else {
        server
    };
    runtime.block_on(async {
        let upstream = TcpListener::from_std(upstream).unwrap();
        let bearer = format!(
            "Authorization: Bearer {}",
            device["api_key"].as_str().unwrap()
        );
        timeout(
            case_budget,
            check(
                &server,
                root.path(),
                &upstream,
                &bearer,
                device["id"].as_str().unwrap(),
            ),
        )
        .await
        .unwrap();
    });
    server.shutdown().unwrap();
}

async fn settled(server: &ServerHandle) {
    let state = server.state.clone();
    tokio::task::spawn_blocking(move || {
        let _idle = state
            .lifecycle
            .admission
            .quiesce(0, budget())
            .expect("all parent and callback slots released");
        assert_eq!(state.lifecycle.updates().active_for_test(), 0);
    })
    .await
    .unwrap();
}

async fn parent(
    server: &ServerHandle,
    listener: &TcpListener,
    target: &str,
    auth: &str,
) -> (BufReader<TcpStream>, BufReader<TcpStream>, Credentials) {
    let mut client = send(
        server,
        &public_request(
            server,
            "POST",
            target,
            &[auth, "X-EMP-Operation: forged"],
            b"",
        ),
    )
    .await;
    let mut side = BufReader::new(accept_sideband(listener).await);
    let head = read_head(&mut side).await.unwrap();
    assert!(
        fields(&head, "authorization")
            .iter()
            .all(|value| !auth.as_bytes().ends_with(value))
    );
    let [operation] = fields(&head, OPERATION_HEADER).try_into().unwrap();
    assert_ne!(operation, b"forged");
    assert_eq!(operation.len(), 64);
    let params = read_head(&mut side).await.unwrap();
    let mut params = str::from_utf8(&params).unwrap().lines();
    let bearer = params.next().unwrap().to_owned();
    let port = params.next().unwrap().parse().unwrap();
    assert_eq!(
        port,
        server
            .state
            .backend
            .modules
            .registry
            .callbacks
            .get()
            .unwrap()
            .port
            .get()
    );
    if target.starts_with("/callback?sse") {
        assert_status(&read_head(&mut client).await.unwrap(), 200);
        assert_stream_bytes(&mut client, b"data:a\n\n").await;
    }
    (
        client,
        side,
        Credentials {
            address: (Ipv4Addr::LOCALHOST, port).into(),
            bearer,
            operation: format!("{OPERATION_HEADER}: {}", str::from_utf8(operation).unwrap()),
        },
    )
}

async fn upstream_request(listener: &TcpListener, path: &str) -> (BufReader<TcpStream>, Vec<u8>) {
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let head = read_head(&mut socket).await.unwrap();
    assert!(
        head.starts_with(format!("POST {path} HTTP/1.1\r\n").as_bytes()),
        "{:?}",
        String::from_utf8_lossy(&head)
    );
    let [length] = fields(&head, "content-length").try_into().unwrap();
    socket
        .read_exact(&mut vec![
            0;
            str::from_utf8(length).unwrap().parse().unwrap()
        ])
        .await
        .unwrap();
    assert!(fields(&head, OPERATION_HEADER).is_empty());
    (socket, head)
}

fn large_compact_result() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "compaction",
        "encrypted_content": "a".repeat(LARGE_COMPACT_BYTES),
    }))
    .unwrap()
}

async fn respond_compact(socket: &mut BufReader<TcpStream>, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
}

async fn upstream_stream(listener: &TcpListener) -> BufReader<TcpStream> {
    let (mut socket, _) = upstream_request(listener, "/v1/chat/completions").await;
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        FIRST.len() + LAST.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(FIRST).await.unwrap();
    socket
}

async fn assert_closed(socket: &mut BufReader<TcpStream>) {
    let read = socket.read(&mut [0]).await;
    assert!(
        matches!(read, Ok(0))
            || read.is_err_and(|error| matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
            )),
        "expected peer close"
    );
}

async fn assert_public_refused(server: &ServerHandle, wire: &[u8]) {
    let refused = async {
        let mut socket = TcpStream::connect(server.local_addr()).await?;
        socket.write_all(wire).await?;
        socket.read(&mut [0]).await
    }
    .await;
    assert!(
        matches!(refused, Ok(0))
            || refused.is_err_and(|error| matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
            )),
        "expected public admission rejection"
    );
}

async fn assert_health_refused(server: &ServerHandle) {
    let wire = request(server.local_addr().port(), "GET", "/healthz", &[], b"");
    assert_public_refused(server, &wire).await;
}

async fn complete_stream(
    side: &mut BufReader<TcpStream>,
    upstream: &TcpListener,
    parent: &mut BufReader<TcpStream>,
) {
    side.write_all(b"c").await.unwrap();
    let mut socket = upstream_stream(upstream).await;
    assert_eq!(side.read_u8().await.unwrap(), b'a');
    socket.write_all(LAST).await.unwrap();
    assert_stream_bytes(parent, b"data:z\n\n").await;
    let mut tail = Vec::new();
    parent.read_to_end(&mut tail).await.unwrap();
    assert_eq!(tail, b"0\r\n\r\n");
}

fn pause_finish(
    server: &ServerHandle,
) -> (
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
    oneshot::Receiver<()>,
) {
    let (entered, at_finish) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    let (finished, revoked) = oneshot::channel();
    *server
        .state
        .lifecycle
        .test_hooks
        .module_operation_finish
        .lock()
        .unwrap() = Some((entered, release, finished));
    (at_finish, resume, revoked)
}

#[test]
fn callbacks_use_the_parent_slot_and_record_the_parent_caller() {
    run(2, async |server, root, upstream, auth, caller| {
        let (process, listener) = start(server, root, 1).await;
        let (mut other, mut other_side) = start_sse(server, &listener, "/sse").await;
        let (mut client, mut side, _) = parent(server, &listener, "/callback?sse", auth).await;
        assert_eq!(server.state.lifecycle.admission.active_requests(), 2);
        assert_eq!(server.state.lifecycle.updates().active_for_test(), 1);
        assert_health_refused(server).await;
        complete_stream(&mut side, upstream, &mut client).await;
        other_side.write_all(b"r").await.unwrap();
        assert_stream_bytes(&mut other, b"data:z\n\n").await;
        let mut tail = Vec::new();
        other.read_to_end(&mut tail).await.unwrap();
        settled(server).await;
        let ledger = &server.state.backend.usage.ledger;
        let now = crate::util::system_now();
        assert_eq!(
            ledger.query(0.0, now, "external", now, None).unwrap()["totals"]["requests"],
            1
        );
        let report = ledger.query_callers(0.0, now, None).unwrap();
        let [row] = report["rows"].as_array().unwrap().as_slice() else {
            panic!("expected one accounted callback: {report}");
        };
        assert_eq!(row["caller_id"], caller);
        assert_eq!(row["calls"], 1);
        assert_eq!(row["input_tokens"], 3);
        assert_eq!(row["output_tokens"], 2);
        process.stop().await.unwrap();
    });
}

async fn start_inference(
    server: &ServerHandle,
    root: &Path,
    prime_index: bool,
) -> (
    crate::modules::process::ModuleProcess,
    TcpListener,
    std::path::PathBuf,
) {
    let (mut command, side) = super::fixture_with_sideband("data").await;
    let count = root.join("catalog-calls");
    command.env(CATALOG_CALLS, &count);
    let process = publish(server, root, 1, command).await;
    if prime_index {
        let state = server.state.clone();
        tokio::task::spawn_blocking(move || {
            crate::services::catalog::refresh_backend_routes(&state)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(std::fs::read(&count).unwrap(), b"p");
    }
    (process, side, count)
}

#[test]
fn a_backend_route_dispatches_before_any_index_is_built() {
    run(2, async |server, root, _, auth, _| {
        let (process, listener, count) = start_inference(server, root, false).await;
        let wire = json_request(
            server.local_addr().port(),
            RESPONSES,
            &[auth],
            br#"{"model":"fixture/inference","input":"fixture","stream":true}"#,
        );
        let parent = send(server, &wire).await;
        let mut side = accept_sideband(&listener).await;
        let head = read_head(&mut side).await.unwrap();
        assert_eq!(fields(&head, OPERATION_HEADER).len(), 1);
        assert_eq!(std::fs::read(&count).unwrap(), b"p");
        drop((parent, side));
        process.stop().await.unwrap();
    });
}

#[test]
fn concurrent_http_refresh_prefers_the_published_aero_route() {
    run(2, async |server, root, _, auth, _| {
        let (mut command, listener) = super::fixture_with_sideband("data").await;
        let count = root.join("catalog-calls");
        let model = "aero/Concurrent";
        command
            .env(CATALOG_CALLS, &count)
            .env(CATALOG_RACE_MODEL, model);
        let process = publish(server, root, 1, command).await;
        let body = json!({"model":model,"input":"fixture","stream":true});
        let wire = json_request(
            server.local_addr().port(),
            RESPONSES,
            &[auth],
            body.to_string().as_bytes(),
        );
        let mut first = send(server, &wire).await;
        let mut release = accept_sideband(&listener).await;
        let mut second = send(server, &wire).await;

        for (parent, publish_won) in [(&mut second, true), (&mut first, false)] {
            assert_status(&read_head(parent).await.unwrap(), 200);
            if publish_won {
                release.write_u8(b'r').await.unwrap();
            }
            let mut side = BufReader::new(accept_sideband(&listener).await);
            let head = read_head(&mut side).await.unwrap();
            assert!(head.starts_with(b"POST /inference "));
            assert_eq!(fields(&head, OPERATION_HEADER).len(), 1);
            assert_stream_bytes(parent, b"data:a\n\n").await;
            side.write_u8(b'f').await.unwrap();
            assert_stream_bytes(parent, b"data:z\n\n").await;
            let mut tail = Vec::new();
            parent.read_to_end(&mut tail).await.unwrap();
            assert_eq!(tail, b"0\r\n\r\n");
        }
        assert_eq!(std::fs::read(&count).unwrap(), b"pp");
        process.stop().await.unwrap();
    });
}

#[test]
fn inference_backend_releases_business_at_eof_with_final_write_paused() {
    run(2, async |server, root, _, auth, _| {
        let (process, listener, _) = start_inference(server, root, true).await;
        let wire = json_request(
            server.local_addr().port(),
            RESPONSES,
            &[auth],
            br#"{"model":"fixture/inference","input":"fixture","stream":true}"#,
        );
        let (writing, resume) = server
            .state
            .lifecycle
            .test_hooks
            .pause_response_write(RESPONSES, b"data:z");
        let mut parent = send(server, &wire).await;
        let mut side = accept_sideband(&listener).await;
        let head = read_head(&mut side).await.unwrap();
        let [operation]: [_; 1] = fields(&head, OPERATION_HEADER).try_into().unwrap();
        let callback = read_head(&mut side).await.unwrap();
        let callback = std::str::from_utf8(&callback).unwrap();
        let mut lines = callback.lines();
        let credentials = Credentials {
            address: (Ipv4Addr::LOCALHOST, lines.nth(1).unwrap().parse().unwrap()).into(),
            bearer: callback.lines().next().unwrap().into(),
            operation: format!(
                "{OPERATION_HEADER}: {}",
                std::str::from_utf8(operation).unwrap()
            ),
        };
        assert_status(&read_head(&mut parent).await.unwrap(), 200);
        assert_stream_bytes(&mut parent, b"data:a\n\n").await;
        side.write_u8(b'f').await.unwrap();
        writing.await.unwrap();
        server
            .state
            .lifecycle
            .admission
            .wait_for_business_idle()
            .await;
        credentials.reject(&credentials.headers(), 403).await;
        resume.send(()).unwrap();
        assert_stream_bytes(&mut parent, b"data:z\n\n").await;
        let mut tail = Vec::new();
        parent.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, b"0\r\n\r\n");
        process.stop().await.unwrap();
    });
}

#[test]
fn inference_backend_publishes_buffered_errors_and_eof_under_the_business_handoff() {
    run(2, async |server, root, _, auth, _| {
        let (process, listener, _) = start_inference(server, root, true).await;
        let control = &server.state.lifecycle;
        let mut business_during_publication = Vec::new();
        for (gate, status) in [(b'e', 409), (b'g', 503), (b'f', 200)] {
            let streaming = gate == b'f';
            let (observed, handoff) = oneshot::channel();
            let admission = control.admission.clone();
            let probe = Box::new(move || {
                observed.send(admission.request_business_count()).unwrap();
            });
            let hook = if streaming {
                &control.test_hooks.on_stream_handoff
            } else {
                &control.test_hooks.output_queued
            };
            *hook.lock().unwrap() = Some(probe);
            let body = json!({"model":"fixture/inference","input":"fixture","stream":streaming});
            let wire = json_request(
                server.local_addr().port(),
                RESPONSES,
                &[auth],
                body.to_string().as_bytes(),
            );
            let mut client = send(server, &wire).await;
            let mut side = BufReader::new(accept_sideband(&listener).await);
            read_head(&mut side).await.unwrap();
            read_head(&mut side).await.unwrap();
            if streaming {
                assert_status(&read_head(&mut client).await.unwrap(), 200);
                assert_stream_bytes(&mut client, b"data:a\n\n").await;
            }
            side.write_u8(gate).await.unwrap();
            business_during_publication.push(handoff.await.unwrap());
            control.admission.wait_for_business_idle().await;
            let mut tail = Vec::new();
            client.read_to_end(&mut tail).await.unwrap();
            if streaming {
                assert!(tail.ends_with(b"0\r\n\r\n"));
            } else {
                assert_status(&tail, status);
                let code = if status == 409 {
                    "history_reconstruction_failed"
                } else {
                    "aero_runtime_unavailable"
                };
                assert_eq!(json_body(&tail)["error"]["code"], code);
            }
        }
        assert_eq!(
            business_during_publication,
            [None, None, None],
            "drain must wait for publication"
        );
        process.stop().await.unwrap();
    });
}

#[cfg(unix)]
#[test]
fn inference_backend_final_write_failure_cancels_an_admitted_callback() {
    run(2, async |server, root, upstream, auth, _| {
        eprintln!("starting inference fixture");
        let (process, listener, _) = start_inference(server, root, true).await;
        let hooks = &server.state.lifecycle.test_hooks;
        let (at_eof, eof) = oneshot::channel();
        *hooks.on_stream_handoff.lock().unwrap() = Some(Box::new(move || {
            let _ = at_eof.send(());
        }));
        let (capture, parent_socket) = oneshot::channel();
        *hooks.paused_response_socket.lock().unwrap() = Some(capture);
        let (writing, resume) = hooks.pause_response_write(RESPONSES, b"data:z");
        eprintln!("opening inference parent");
        let (client, mut side, credentials) =
            inference_parent(server, &listener, auth, STREAM).await;
        eprintln!("admitting callback and reading response headers");
        let mut callback = credentials.send(RESPONSES, STREAM).await;
        let mut socket = upstream_stream(upstream).await;
        assert_status(&read_head(&mut callback).await.unwrap(), 200);
        side.write_u8(b'f').await.unwrap();
        eprintln!("waiting for final write to pause");
        writing.await.unwrap();
        eprintln!("waiting for stream handoff");
        eof.await.unwrap();
        eprintln!("checking revoked credentials");
        credentials.reject(&credentials.headers(), 403).await;
        eprintln!("waiting for the parent socket reset at the server");
        reset_paused_parent(client.into_inner(), parent_socket).await;
        let _ = resume.send(());
        eprintln!("waiting for upstream close");
        assert_closed(&mut socket).await;
        eprintln!("waiting for idle admissions");
        settled(server).await;
        eprintln!("stopping inference fixture");
        process.stop().await.unwrap();
    });
}

#[cfg(unix)]
#[test]
fn inference_backend_buffered_disconnect_cancels_an_admitted_callback() {
    assert_inference_backend_disconnect_cancels(b'e', b"409 Conflict");
}

#[cfg(unix)]
#[test]
fn inference_backend_end_chunk_disconnect_cancels_an_admitted_callback() {
    assert_inference_backend_disconnect_cancels(b'f', b"0\r\n\r\n");
}

#[cfg(unix)]
fn assert_inference_backend_disconnect_cancels(gate: u8, marker: &'static [u8]) {
    run(2, async |server, root, upstream, auth, _| {
        let (process, listener, _) = start_inference(server, root, true).await;
        let hooks = &server.state.lifecycle.test_hooks;
        let (capture, parent_socket) = oneshot::channel();
        *hooks.paused_response_socket.lock().unwrap() = Some(capture);
        let (writing, resume) = hooks.pause_response_write(RESPONSES, marker);
        let body = json!({"input":"fixture","stream":gate == b'f'});
        let (client, mut side, credentials) =
            inference_parent(server, &listener, auth, body.to_string().as_bytes()).await;
        let mut callback = credentials.send(RESPONSES, STREAM).await;
        let mut socket = upstream_stream(upstream).await;
        assert_status(&read_head(&mut callback).await.unwrap(), 200);
        side.write_u8(gate).await.unwrap();
        writing.await.unwrap();
        credentials.reject(&credentials.headers(), 403).await;
        reset_paused_parent(client.into_inner(), parent_socket).await;
        let _ = resume.send(());
        assert_closed(&mut socket).await;
        settled(server).await;
        process.stop().await.unwrap();
    });
}

#[cfg(unix)]
async fn reset_paused_parent(
    client: TcpStream,
    parent_socket: oneshot::Receiver<std::net::TcpStream>,
) {
    let parent_socket = tokio::io::unix::AsyncFd::with_interest(
        parent_socket.await.unwrap(),
        tokio::io::Interest::READABLE,
    )
    .unwrap();
    client.set_zero_linger().unwrap();
    drop(client);
    let _ = parent_socket.readable().await.unwrap();
}

#[test]
fn materialization_for_other_backends_does_not_apply_the_aero_replay_limit() {
    let input = "a".repeat(emp_transport::MAX_PROXY_REQUEST_BYTES / 2);
    let body = format!(r#"{{"model":"fixture/inference","input":"{input}","stream":true}}"#);
    run(2, async |server, root, _, auth, _| {
        let (process, listener, _) = start_inference(server, root, true).await;
        let (mut client, mut side, credentials) =
            open_inference_parent(server, &listener, auth, body.as_bytes()).await;
        let mut callback = credentials
            .send(emp_modules::manifest::backend::MATERIALIZE, b"")
            .await;
        assert_status(&read_head(&mut callback).await.unwrap(), 200);
        let mut history = Vec::new();
        callback.read_to_end(&mut history).await.unwrap();
        let projected: emp_modules::manifest::backend::MaterializedHistory =
            serde_json::from_slice(&history).unwrap();
        assert!(
            projected.input.as_str() == Some(input.as_str()),
            "materialization must preserve the complete input"
        );
        assert_status(&read_head(&mut client).await.unwrap(), 200);
        assert_stream_bytes(&mut client, b"data:a\n\n").await;
        side.write_u8(b'f').await.unwrap();
        let mut tail = Vec::new();
        client.read_to_end(&mut tail).await.unwrap();
        process.stop().await.unwrap();
    });
}

async fn inference_parent(
    server: &ServerHandle,
    listener: &TcpListener,
    auth: &str,
    body: &[u8],
) -> (BufReader<TcpStream>, BufReader<TcpStream>, Credentials) {
    let mut body: Value = serde_json::from_slice(body).unwrap();
    body["model"] = json!("fixture/inference");
    let (mut client, side, credentials) =
        open_inference_parent(server, listener, auth, body.to_string().as_bytes()).await;
    if body["stream"] == true {
        assert_status(&read_head(&mut client).await.unwrap(), 200);
        assert_stream_bytes(&mut client, b"data:a\n\n").await;
    }
    (client, side, credentials)
}

async fn open_inference_parent(
    server: &ServerHandle,
    listener: &TcpListener,
    auth: &str,
    body: &[u8],
) -> (BufReader<TcpStream>, BufReader<TcpStream>, Credentials) {
    let wire = json_request(server.local_addr().port(), RESPONSES, &[auth], body);
    let client = send(server, &wire).await;
    let mut side = BufReader::new(accept_sideband(listener).await);
    let head = read_head(&mut side).await.unwrap();
    let [operation]: [_; 1] = fields(&head, OPERATION_HEADER).try_into().unwrap();
    let callback = read_head(&mut side).await.unwrap();
    let mut lines = std::str::from_utf8(&callback).unwrap().lines();
    let bearer = lines.next().unwrap().into();
    let credentials = Credentials {
        address: (Ipv4Addr::LOCALHOST, lines.next().unwrap().parse().unwrap()).into(),
        bearer,
        operation: format!(
            "{OPERATION_HEADER}: {}",
            std::str::from_utf8(operation).unwrap()
        ),
    };
    (client, side, credentials)
}

#[test]
fn catalog_http_keeps_an_independent_published_backend_after_grant_expiry() {
    use crate::tests::module_process_contract::registry::seed_team_profile;
    use crate::tests::native_api_contract::images::team_hooks::install_contract;
    use emp_modules::manifest::HookPhase::ProjectCatalog;
    use std::sync::atomic::{AtomicBool, Ordering};

    const SHARED: &str = "team-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const EXPIRY: i64 = 4_102_444_800;
    run_with(
        2,
        false,
        budget(),
        |root, config| {
            seed_team_profile(
                root.path(),
                json!({
                    (SHARED):{"workspace":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "share":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","version":1,
                        "available":true,"expires_at":EXPIRY},
                }),
            );
            config["providers"].as_array_mut().unwrap().push(json!({
                "id":SHARED,"base_url":"https://example.test/v1","protocol":"responses","api_key":"fixture",
            }));
            config["models"].as_array_mut().unwrap().push(json!({
                "id":"shared/model","provider":SHARED,"upstream_id":"model",
            }));
            None
        },
        async |server, root, _, auth, _| {
            let expired = std::sync::Arc::new(AtomicBool::new(false));
            let (team, broken) = std::thread::scope(|thread| {
                thread.spawn(|| {
                    let grant = expired.clone();
                    let team = install_contract(
                        server, root, "team", 1,
                        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
                        json!({(ProjectCatalog.method()):"host_reply"}),
                        move |_| Ok(json!({"status":"claimed","value":{
                            "hide":if grant.load(Ordering::Acquire) { vec!["shared/model"] } else { vec![] },
                            "add":[],
                        }})),
                    );
                    let fail = expired.clone();
                    let broken = install_contract(
                        server, root, "catalog-fixture", 1,
                        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
                        json!({(ProjectCatalog.method()):"host_reply"}),
                        move |_| Ok(if fail.load(Ordering::Acquire) {
                            json!({"status":"invalid"})
                        } else {
                            json!({"status":"declined"})
                        }),
                    );
                    (team, broken)
                }).join().unwrap()
            });
            let (process, listener, _) = start_inference(server, root, true).await;
            let published = server.state.catalog.backend_routes().unwrap();
            assert_eq!(published.routes.expires_at, Some(EXPIRY));
            assert!(
                published.catalog["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|model| model["slug"] == "shared/model")
            );
            expired.store(true, Ordering::Release);
            *server
                .state
                .lifecycle
                .test_hooks
                .catalog_clock
                .lock()
                .unwrap() = Some(EXPIRY as f64);

            let wire = json_request(
                server.local_addr().port(),
                RESPONSES,
                &[auth],
                br#"{"model":"fixture/inference","input":"fixture","stream":true}"#,
            );
            let mut client = send(server, &wire).await;
            assert_status(&read_head(&mut client).await.unwrap(), 200);
            let mut side = accept_sideband(&listener).await;
            assert_eq!(
                fields(&read_head(&mut side).await.unwrap(), OPERATION_HEADER).len(),
                1
            );
            side.write_u8(b'f').await.unwrap();
            let cached = server.state.catalog.cached_view().unwrap();
            assert!(
                cached.catalog["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|model| model["slug"] != "shared/model")
            );
            process.stop().await.unwrap();
            drop((team, broken));
        },
    );
}

#[test]
fn catalog_http_waits_to_publish_an_aero_pair_with_changed_sources() {
    use crate::tests::native_api_contract::images::team_hooks::install_contract;
    use emp_modules::manifest::HookPhase::ProjectCatalog;
    use std::sync::atomic::{AtomicBool, Ordering};

    run_with(
        2,
        false,
        budget(),
        |_, config| {
            config["models"].as_array_mut().unwrap().push(json!({
                "id":"demo/new-executor","provider":"demo","upstream_id":"new-executor","enabled":true,
            }));
            None
        },
        async |server, root, _, auth, _| {
            let (mut command, listener) = super::fixture_with_sideband("data").await;
            command
                .env(CATALOG_CALLS, root.join("catalog-calls"))
                .env(super::AERO_CATALOG_MODEL, "aero/fixture");
            let process = publish(server, root, 1, command).await;
            let refresh = || {
                let state = server.state.clone();
                tokio::task::spawn_blocking(move || {
                    crate::services::catalog::refresh_backend_routes(&state).unwrap()
                })
            };
            let published = refresh().await.unwrap();
            assert_eq!(
                published.routes.resolve("aero/fixture"),
                Some("aero/fixture")
            );

            let failing = std::sync::Arc::new(AtomicBool::new(true));
            let broken = std::thread::scope(|thread| {
                let failing = failing.clone();
                thread.spawn(move || install_contract(
                    server, root, "catalog-fixture", 1,
                    json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
                    json!({(ProjectCatalog.method()):"host_reply"}),
                    move |_| Ok(json!({
                        "status": if failing.load(Ordering::Acquire) { "invalid" } else { "declined" },
                    })),
                )).join().unwrap()
            });
            server.state.backend.configuration.lock().unwrap()["aero_profiles"][0]["executor"]["model"] =
                json!("demo/new-executor");
            let address = server.local_addr();
            let wire = json_request(
                address.port(),
                RESPONSES,
                &[auth],
                br#"{"model":"aero/fixture","input":"fixture","stream":true}"#,
            );
            let reply = tokio::select! {
                _ = accept_sideband(&listener) => panic!("Aero dispatched before the source change was published"),
                reply = assert_wire(address, &wire, false, 503) => reply,
            };
            assert_eq!(
                json_body(&reply)["error"]["code"],
                "aero_runtime_unavailable"
            );
            let current = server.state.catalog.backend_routes().unwrap();
            assert!(std::sync::Arc::ptr_eq(&published, &current));

            failing.store(false, Ordering::Release);
            assert!(!refresh().await.unwrap().incomplete());
            process.stop().await.unwrap();
            drop(broken);
        },
    );
}

#[test]
fn catalog_http_rechecks_a_backend_missing_from_the_cold_incomplete_view() {
    use crate::tests::native_api_contract::images::team_hooks::install_contract;
    use emp_modules::manifest::HookPhase::ProjectCatalog;

    run_with(
        2,
        false,
        ProjectCatalog.local_budget() + budget(),
        |_, _| None,
        async |server, root, _, auth, _| {
            let broken =
                std::thread::scope(|thread| {
                    thread.spawn(|| install_contract(
                server, root, "catalog-fixture", 1,
                json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
                json!({(ProjectCatalog.method()):{"status":"invalid"}}),
                |_| Ok(Value::Null),
            )).join().unwrap()
                });
            let (mut command, listener) = super::fixture_with_sideband("data").await;
            let calls = root.join("catalog-calls");
            let model = "aero/recovered";
            command
                .env(CATALOG_CALLS, &calls)
                .env(CATALOG_RACE_MODEL, model);
            let process = publish(server, root, 1, command).await;
            let state = server.state.clone();
            let initial = tokio::task::spawn_blocking(move || {
                crate::services::catalog::refresh_backend_routes(&state).unwrap()
            });
            let mut gate = accept_sideband(&listener).await;
            let initial = initial.await.unwrap();
            assert!(!initial.routes.unpublished_backend(model));
            assert!(server.state.catalog.backend_routes().is_none());
            gate.write_u8(b'r').await.unwrap();
            let body = json!({"model":model,"input":"fixture","stream":true});
            let address = server.local_addr();
            let wire = json_request(
                address.port(),
                RESPONSES,
                &[auth],
                body.to_string().as_bytes(),
            );
            let reply = assert_wire(address, &wire, false, 503).await;
            assert_eq!(
                json_body(&reply)["error"]["code"],
                "aero_runtime_unavailable"
            );
            assert_eq!(std::fs::read(calls).unwrap(), b"pp");
            process.stop().await.unwrap();
            drop(broken);
        },
    );
}

#[test]
fn cold_incomplete_catalog_returns_unavailable_for_a_declared_backend() {
    run(2, async |server, root, _, auth, _| {
        use crate::tests::native_api_contract::images::team_hooks::install_contract;
        let broken = std::thread::scope(|thread| {
            thread.spawn(|| install_contract(
            server, root, "catalog-fixture", 1,
            json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
            json!({(emp_modules::manifest::HookPhase::ProjectCatalog.method()):{"status":"invalid"}}),
            |_| Ok(Value::Null),
        )).join().unwrap()
        });
        let (process, _, _) = start_inference(server, root, false).await;
        assert!(server.state.catalog.backend_routes().is_none());
        let wire = json_request(
            server.local_addr().port(),
            RESPONSES,
            &[auth],
            br#"{"model":"fixture/inference","input":"fixture","stream":true}"#,
        );
        let reply = assert_wire(server.local_addr(), &wire, false, 503).await;
        assert_eq!(
            json_body(&reply)["error"]["code"],
            "aero_runtime_unavailable"
        );
        assert!(server.state.catalog.backend_routes().is_none());
        process.stop().await.unwrap();
        drop(broken);
    });
}

#[test]
fn incomplete_catalog_with_a_published_index_knows_the_new_backend() {
    run(2, async |server, root, _, auth, _| {
        use crate::tests::native_api_contract::images::team_hooks::install_contract;
        let state = server.state.clone();
        tokio::task::spawn_blocking(move || {
            crate::services::catalog::refresh_catalog(&state).unwrap()
        })
        .await
        .unwrap();
        let previous = server.state.catalog.backend_routes().unwrap();
        assert!(
            previous.catalog["models"]
                .as_array()
                .unwrap()
                .iter()
                .all(|model| model["slug"] != "fixture/inference")
        );
        let broken = std::thread::scope(|thread| {
            thread.spawn(|| install_contract(
                server, root, "catalog-fixture", 1,
                json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
                json!({(emp_modules::manifest::HookPhase::ProjectCatalog.method()):{"status":"invalid"}}),
                |_| Ok(Value::Null),
            )).join().unwrap()
        });
        let (process, _, _) = start_inference(server, root, false).await;
        let address = server.local_addr();
        let wire = json_request(
            address.port(),
            RESPONSES,
            &[auth],
            br#"{"model":"fixture/inference","input":"fixture","stream":true}"#,
        );
        let reply = assert_wire(address, &wire, false, 503).await;
        assert_eq!(
            json_body(&reply)["error"]["code"],
            "aero_runtime_unavailable"
        );
        assert!(std::sync::Arc::ptr_eq(
            &previous,
            &server.state.catalog.backend_routes().unwrap()
        ));

        let detail = request(
            address.port(),
            "GET",
            "/v1/models/fixture/inference",
            &[auth],
            b"",
        );
        let metadata = assert_wire(address, &detail, false, 503).await;
        assert_eq!(
            json_body(&metadata)["error"]["code"],
            "aero_runtime_unavailable"
        );

        settled(server).await;
        let session = server.session_token();
        tokio::task::spawn_blocking(move || {
            let mut socket = emp_test_support::websocket::ClientWebSocket::connect(
                &format!("ws://{address}{RESPONSES}"),
                &std::collections::BTreeMap::from([
                    ("x-emp-session".into(), session),
                    ("originator".into(), "codex".into()),
                ]),
                budget(),
            ).unwrap();
            socket.send_json(&json!({"type":"response.create","model":"fixture/inference","input":"fixture"})).unwrap();
            let metadata = socket.receive_json().unwrap().unwrap();
            assert_eq!(metadata["headers"]["x-models-etag"].as_str(), previous.etag().as_deref());
            let response = socket.receive_json().unwrap().unwrap();
            assert_eq!(response["status"], 503, "{response}");
            assert_eq!(response["error"]["code"], "aero_runtime_unavailable", "{response}");
        }).await.unwrap();
        process.stop().await.unwrap();
        drop(broken);
    });
}

#[test]
fn stale_api3_catalog_does_not_block_an_available_api2_aero_callback() {
    use crate::tests::module_process_contract::registry::{
        install_api2_aero_fixture, stage_api3_aero_fixture,
    };
    run_with(
        2,
        false,
        budget(),
        |root, _| {
            install_api2_aero_fixture(root.path());
            None
        },
        async |server, root, _, auth, _| {
            let restore_aero = stage_api3_aero_fixture(server);
            let (mut command, _) = super::fixture_with_sideband("data").await;
            command
                .env(CATALOG_CALLS, root.join("catalog-calls"))
                .env(super::AERO_CATALOG_MODEL, "aero/fixture");
            let process = publish(server, root, 1, command).await;
            let state = server.state.clone();
            let previous = tokio::task::spawn_blocking(move || {
                crate::services::catalog::refresh_backend_routes(&state).unwrap()
            })
            .await
            .unwrap();
            assert_eq!(
                previous.routes.resolve("aero/fixture"),
                Some("aero/fixture")
            );
            restore_aero();
            let broken = std::thread::scope(|thread| {
                thread.spawn(|| {
                use crate::tests::native_api_contract::images::team_hooks::install_contract;
                install_contract(
                    server, root, "catalog-fixture", 1,
                    json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
                    json!({(emp_modules::manifest::HookPhase::ProjectCatalog.method()):{"status":"invalid"}}),
                    |_| Ok(Value::Null),
                )
            }).join().unwrap()
            });
            let wire = json_request(
                server.local_addr().port(),
                RESPONSES,
                &[auth],
                br#"{"model":"aero/fixture","input":"fixture","stream":true}"#,
            );
            let reply = assert_wire(server.local_addr(), &wire, false, 400).await;
            assert_eq!(json_body(&reply)["error"]["code"], "aero_session_required");
            assert!(std::sync::Arc::ptr_eq(
                &previous,
                &server.state.catalog.backend_routes().unwrap()
            ));
            process.stop().await.unwrap();
            drop(broken);
        },
    );
}

#[test]
fn draining_aero_cannot_publish_a_catalog_without_its_routes() {
    run(2, async |server, root, _, auth, _| {
        let (mut command, _) = super::fixture_with_sideband("data").await;
        command
            .env(CATALOG_CALLS, root.join("catalog-calls"))
            .env(super::AERO_CATALOG_MODEL, "aero/fixture");
        let process = publish(server, root, 1, command).await;
        let state = server.state.clone();
        let (path, _) = tokio::task::spawn_blocking(move || {
            crate::services::catalog::refresh_catalog(&state).unwrap()
        })
        .await
        .unwrap();
        let before = std::fs::read(&path).unwrap();
        let state = &server.state;
        let routes = state.catalog.backend_routes().unwrap();
        let registry = &state.backend.modules.registry;
        let claim = registry.claim("aero").unwrap();
        let drain = claim.pause().unwrap();
        assert!(!routes.is_current(state));
        assert!(crate::services::catalog::refresh_catalog(state).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let address = server.local_addr();
        let wire = json_request(
            address.port(),
            RESPONSES,
            &[auth],
            br#"{"model":"aero/fixture","input":"fixture","stream":true}"#,
        );
        let reply = assert_wire(address, &wire, false, 503).await;
        assert_eq!(
            json_body(&reply)["error"]["code"],
            "aero_runtime_unavailable"
        );
        let wire = request(
            address.port(),
            "GET",
            "/v1/models?client_version=0.168.0",
            &[auth],
            b"",
        );
        let reply = assert_wire(address, &wire, false, 200).await;
        let etag = str::from_utf8(fields(&reply, "ETag")[0])
            .unwrap()
            .to_owned();
        settled(server).await;
        let session = server.session_token();
        tokio::task::spawn_blocking(move || {
            let mut socket = emp_test_support::websocket::ClientWebSocket::connect(
                &format!("ws://{address}{RESPONSES}"),
                &std::collections::BTreeMap::from([
                    ("x-emp-session".into(), session),
                    ("originator".into(), "codex".into()),
                ]),
                budget(),
            )
            .unwrap();
            socket
                .send_json(
                    &json!({"type":"response.create","model":"aero/fixture","input":"fixture"}),
                )
                .unwrap();
            let metadata = socket.receive_json().unwrap().unwrap();
            let response = socket.receive_json().unwrap().unwrap();
            assert_eq!(
                (
                    metadata["headers"]["x-models-etag"].as_str(),
                    response["status"].as_u64(),
                    response["error"]["code"].as_str(),
                ),
                (
                    Some(etag.as_str()),
                    Some(503),
                    Some("aero_runtime_unavailable")
                ),
                "{metadata} {response}",
            );
        })
        .await
        .unwrap();
        let generation = registry.catalog_generation();
        drop(drain);
        assert_ne!(registry.catalog_generation(), generation);
        let state = server.state.clone();
        tokio::task::spawn_blocking(move || {
            assert!(
                crate::services::catalog::refresh_backend_routes(&state)
                    .unwrap()
                    .is_current(&state)
            );
        })
        .await
        .unwrap();
        process.stop().await.unwrap();
    });
}

#[test]
fn an_api2_team_drain_keeps_the_published_aero_route_callable() {
    team_drain_keeps_aero_callable(false);
}

#[test]
fn an_api2_team_drain_after_the_last_catalog_hook_keeps_aero_callable() {
    team_drain_keeps_aero_callable(true);
}

fn team_drain_keeps_aero_callable(drain_after_hooks: bool) {
    use crate::tests::module_process_contract::registry::{
        seed_api2_team_report, start_api2_team_report,
    };
    run_with(
        2,
        false,
        budget(),
        |root, config| {
            let base = config["codex_base_url"].as_str().unwrap();
            seed_api2_team_report(root.path(), &format!("{base}/report"));
            None
        },
        async |server, root, upstream, auth, _| {
            let state = &server.state;
            let scope = start_api2_team_report(server).await;
            let (process, side, calls) = start_inference(server, root, true).await;
            let mut report = accept_sideband(upstream).await;
            let head = read_head(&mut report).await.unwrap();
            assert!(head.starts_with(b"POST /v1/report HTTP/1.1"), "{head:?}");
            let registry = &state.backend.modules.registry;
            let claim = registry.claim("team").unwrap();
            let (built, wait_for_build) = oneshot::channel();
            let (resume, paused) = std::sync::mpsc::channel();
            let mut drain = None;
            if drain_after_hooks {
                registry.invalidate_catalog();
                let built = std::sync::Mutex::new(Some(built));
                let paused = std::sync::Mutex::new(paused);
                *registry.probes.publish_probe.lock().unwrap() =
                    Some(std::sync::Arc::new(move |id, entering| {
                        if id == "catalog"
                            && entering
                            && let Some(built) = built.lock().unwrap().take()
                        {
                            built.send(()).unwrap();
                            paused.lock().unwrap().recv_timeout(budget()).unwrap();
                        }
                    }));
            } else {
                drain = claim.pause();
            }
            let wire = json_request(
                server.local_addr().port(),
                RESPONSES,
                &[auth],
                br#"{"model":"fixture/inference","input":"fixture","stream":true}"#,
            );
            let mut client = send(server, &wire).await;
            if drain_after_hooks {
                timeout(budget(), wait_for_build).await.unwrap().unwrap();
                drain = claim.pause();
                resume.send(()).unwrap();
                *registry.probes.publish_probe.lock().unwrap() = None;
            }
            let drain = drain.unwrap();
            assert_eq!(drain.wait(std::time::Instant::now()), Err("module_busy"));
            assert_status(&read_head(&mut client).await.unwrap(), 200);
            let mut backend = accept_sideband(&side).await;
            let head = read_head(&mut backend).await.unwrap();
            assert_eq!(fields(&head, OPERATION_HEADER).len(), 1);
            backend.write_all(PARENT_COMPLETE).await.unwrap();
            assert_eq!(
                std::fs::read(calls).unwrap(),
                if drain_after_hooks {
                    &b"pp"[..]
                } else {
                    &b"p"[..]
                }
            );
            let completed = oneshot::channel();
            *state.lifecycle.test_hooks.team_background.lock().unwrap() = Some(completed.0);
            let receipt = br#"{"inserted":1,"budget":{"day":1,"used":2,"limit":10}}"#;
            report
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        receipt.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            report.write_all(receipt).await.unwrap();
            assert!(timeout(budget(), completed.1).await.unwrap().unwrap());
            assert!(
                state
                    .backend
                    .usage
                    .ledger
                    .team_events(&scope)
                    .unwrap()
                    .is_empty()
            );
            drain.wait(std::time::Instant::now()).unwrap();
            drop(drain);
            process.stop().await.unwrap();
        },
    );
}

#[test]
fn a_catalog_snapshot_is_current_only_for_its_published_configuration() {
    run(2, async |server, root, _, _, _| {
        let (process, _, count) = start_inference(server, root, true).await;
        let state = &server.state;
        let routes = state.catalog.backend_routes().unwrap();
        let configuration = &state.backend.configuration;
        let original = configuration.snapshot().unwrap();
        {
            let mut config = configuration.test_config().lock().unwrap();
            *config = original.clone();
        }
        assert_eq!(configuration.snapshot().unwrap(), original);
        assert!(!routes.is_current(state));
        let state = state.clone();
        tokio::task::spawn_blocking(move || {
            let _ = crate::services::catalog::refresh_backend_routes(&state);
            assert!(state.catalog.backend_routes().unwrap().is_current(&state));
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(count).unwrap(), b"pp");
        process.stop().await.unwrap();
    });
}

#[test]
fn ordinary_inference_does_not_request_a_module_catalog_projection() {
    run(2, async |server, root, upstream, auth, _| {
        let (process, _, count) = start_inference(server, root, true).await;
        let wire = json_request(server.local_addr().port(), RESPONSES, &[auth], STREAM);
        let mut client = send(server, &wire).await;
        let mut provider = upstream_stream(upstream).await;
        provider.write_all(LAST).await.unwrap();
        assert_status(&read_head(&mut client).await.unwrap(), 200);
        let mut body = Vec::new();
        client.read_to_end(&mut body).await.unwrap();
        assert!(
            String::from_utf8(body)
                .unwrap()
                .contains("response.completed")
        );
        assert_eq!(std::fs::read(&count).unwrap(), b"p");
        process.stop().await.unwrap();
    });
}

#[test]
fn disconnect_cancels_the_inference_without_waiting_for_the_module() {
    run(1, async |server, root, upstream, auth, _| {
        let (process, listener) = start(server, root, 1).await;
        for target in [
            "/callback?before-disconnect",
            "/callback?sse-disconnect",
            "/callback?buffered-disconnect",
        ] {
            let (client, mut side, credentials) = parent(server, &listener, target, auth).await;
            side.write_all(b"c").await.unwrap();
            let mut socket = if target.ends_with("buffered-disconnect") {
                upstream_request(upstream, COMPACT).await.0
            } else {
                upstream_stream(upstream).await
            };
            assert_eq!(side.read_u8().await.unwrap(), b'a');
            drop(client);
            assert_eq!(side.read_u8().await.unwrap(), b'x');
            assert_closed(&mut socket).await;
            credentials.reject(&credentials.headers(), 403).await;
            settled(server).await;
            side.write_all(b"r").await.unwrap();
        }
        process.stop().await.unwrap();
    });
}

#[test]
fn admitted_callback_can_finish_after_the_parent_completes() {
    run(1, async |server, root, upstream, auth, _| {
        let (process, listener) = start(server, root, 1).await;
        let (client, mut side, credentials) = parent(server, &listener, "/callback", auth).await;
        let (at_finish, resume, revoked) = pause_finish(server);
        let mut callback = credentials.send(RESPONSES, STREAM).await;
        let mut socket = upstream_stream(upstream).await;
        assert_status(&read_head(&mut callback).await.unwrap(), 200);
        side.write_all(b"f").await.unwrap();
        at_finish.await.unwrap();
        let (observed, contended) = oneshot::channel();
        let control = &server.state.lifecycle;
        *control.test_hooks.callback_lock_contended.lock().unwrap() = Some(observed);
        let mut contender = credentials.send(RESPONSES, STREAM).await;
        assert!(
            contended.await.unwrap(),
            "callback must reach the locked operation table"
        );
        resume.send(()).unwrap();
        revoked.await.unwrap();
        drop(client);
        let mut rejection = Vec::new();
        contender.read_to_end(&mut rejection).await.unwrap();
        assert_status(&rejection, 403);
        assert_eq!(server.state.lifecycle.admission.active_requests(), 1);
        assert!(server.state.lifecycle.admission.has_business_work());
        assert_eq!(server.state.lifecycle.updates().active_for_test(), 1);
        assert_health_refused(server).await;
        socket.write_all(LAST).await.unwrap();
        let mut body = Vec::new();
        callback.read_to_end(&mut body).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("response.completed"));
        settled(server).await;
        process.stop().await.unwrap();
    });
}

#[test]
fn the_last_parent_revokes_its_reference_before_business_reaches_zero() {
    run(1, async |server, root, _, auth, _| {
        let (process, listener) = start(server, root, 1).await;
        let (mut client, mut side, credentials) =
            parent(server, &listener, "/callback", auth).await;
        let admission = &server.state.lifecycle.admission;
        let (observe, events) = oneshot::channel();
        *server
            .state
            .lifecycle
            .test_hooks
            .module_operation_events
            .lock()
            .unwrap() = Some((admission.clone(), observe));
        side.write_u8(b'f').await.unwrap();
        assert_status(&read_head(&mut client).await.unwrap(), 200);
        assert_eq!(
            events.await.unwrap(),
            [
                (OperationFinish::Revoking, Some(1)),
                (OperationFinish::Revoked, Some(1)),
                (OperationFinish::Released, Some(0)),
            ],
        );
        admission.wait_for_business_idle().await;
        credentials.reject(&credentials.headers(), 403).await;
        drop(client);
        settled(server).await;
        process.stop().await.unwrap();
    });
}

#[test]
fn private_callbacks_reject_claude_cli_before_backend_validation() {
    run(1, async |server, root, _, auth, _| {
        let (process, listener) = start(server, root, 1).await;
        let (mut client, mut side, credentials) =
            parent(server, &listener, "/callback", auth).await;
        let body = br#"{"model":"local-claude/sonnet","input":[{"type":"message","role":"user","content":[{"type":"input_audio","input_audio":{"data":"AA==","format":"wav"}}]}]}"#;
        for path in [RESPONSES, COMPACT] {
            let reply = assert_wire(
                credentials.address,
                &json_request(
                    credentials.address.port(),
                    path,
                    &credentials.headers(),
                    body,
                ),
                false,
                403,
            )
            .await;
            assert_eq!(
                json_body(&reply)["error"]["code"],
                "callback_backend_unsupported"
            );
        }
        side.write_u8(b'f').await.unwrap();
        assert_status(&read_head(&mut client).await.unwrap(), 200);
        drop(client);
        settled(server).await;
        let address = server.local_addr();
        let session = format!("X-EMP-Session: {}", server.session_token());
        for path in [RESPONSES, COMPACT] {
            let reply = assert_wire(
                address,
                &json_request(address.port(), path, &[auth, &session], body),
                false,
                400,
            )
            .await;
            assert_eq!(
                json_body(&reply)["error"]["code"],
                "unsupported_input_modality"
            );
            settled(server).await;
        }
        process.stop().await.unwrap();
    });
}

#[test]
fn cancelled_native_callback_finishes_refresh_without_retrying() {
    use std::os::unix::fs::PermissionsExt as _;

    let refresh = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    refresh.set_nonblocking(true).unwrap();
    let refresh_port = refresh.local_addr().unwrap().port();
    run_with(
        1,
        false,
        budget(),
        |directory, config| {
            let root = crate::tests::credential_root(directory);
            config["accounts"] = json!([{
                "id":"subscription","name":"Subscription","prefix":"subscription",
                "enabled":true,"hidden_models":[],"credential_source":"emp_login"
            }]);
            let auth_file =
                emp_state::account_auth_path(config, "subscription", &root.join("config.json"))
                    .unwrap();
            config["accounts"][0]["auth_file"] = json!(auth_file);
            std::fs::create_dir_all(auth_file.parent().unwrap()).unwrap();
            let vault =
                emp_state::VaultStore::from_sources(None, &root.join("state/master.key")).unwrap();
            vault
                .write_encrypted_json(
                    &auth_file,
                    &json!({
                        "tokens":{"access_token":"original-secret","account_id":"selected-owner"}
                    }),
                )
                .unwrap();
            let codex = root.join("fake-codex");
            std::fs::write(
                &codex,
                r#"#!/usr/bin/env python3
import json, os, pathlib, socket, sys
path = pathlib.Path(os.environ['CODEX_HOME']) / 'auth.json'
for line in sys.stdin:
    request = json.loads(line)
    method = request['method']
    if method == 'initialize':
        result = {}
    elif method == 'initialized':
        continue
    elif method == 'account/read':
        with socket.create_connection(('127.0.0.1', REFRESH_PORT)) as gate:
            assert gate.recv(1) == b'r'
        auth = json.loads(path.read_text())
        auth['tokens']['access_token'] = 'rotated-secret'
        path.write_text(json.dumps(auth))
        result = {'account': {'email':'user@example.com','planType':'pro'}}
    elif method == 'account/rateLimits/read':
        result = {'rateLimits': {'limitId':'codex','primary':{'usedPercent':7}}}
    else:
        raise AssertionError(method)
    print(json.dumps({'id': request['id'], 'result': result}), flush=True)
"#
                .replace("REFRESH_PORT", &refresh_port.to_string()),
            )
            .unwrap();
            std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
            Some(codex)
        },
        async move |server, root, upstream, auth, _| {
            let refresh = TcpListener::from_std(refresh).unwrap();
            let (process, listener) = start(server, root, 1).await;
            let (client, mut side, credentials) =
                parent(server, &listener, "/callback", auth).await;
            let mut callback = credentials
                .send(
                    RESPONSES,
                    br#"{"model":"subscription/upstream","input":"fixture","stream":false}"#,
                )
                .await;
            let mut unexpected = Vec::new();
            let (mut socket, headers) = tokio::select! {
                request = upstream_request(upstream, RESPONSES) => request,
                reply = callback.read_to_end(&mut unexpected) => {
                    panic!("callback ended before the first model request: {reply:?} {}", String::from_utf8_lossy(&unexpected));
                }
            };
            assert_eq!(
                fields(&headers, "authorization"),
                [b"Bearer original-secret"]
            );
            socket
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            drop(socket);
            let (mut gate, _) = tokio::select! {
                result = refresh.accept() => result.unwrap(),
                reply = callback.read_to_end(&mut unexpected) => {
                    panic!("callback ended before the account refresh: {reply:?} {}", String::from_utf8_lossy(&unexpected));
                }
            };
            side.write_u8(b'd').await.unwrap();
            drop(client);
            assert_eq!(side.read_u8().await.unwrap(), b'x');
            credentials.reject(&credentials.headers(), 403).await;
            gate.write_u8(b'r').await.unwrap();

            assert_closed(&mut callback).await;
            settled(server).await;
            assert!(
                upstream.accept().now_or_never().is_none(),
                "unexpected second upstream connection"
            );
            let session = format!("X-EMP-Session: {}", server.session_token());
            let address = server.local_addr();
            let reply = assert_wire(
                address,
                &request(
                    address.port(),
                    "GET",
                    "/api/calls?model=subscription%2Fupstream",
                    &[&session],
                    b"",
                ),
                false,
                200,
            )
            .await;
            let report = json_body(&reply);
            let [call] = report["records"].as_array().unwrap().as_slice() else {
                panic!("expected one native call: {report}");
            };
            assert_eq!(call["error_class"], "client_disconnect", "{call}");
            assert_eq!(call["attempts"], 1, "{call}");
            let config = server.state.backend.configuration.read().unwrap();
            let auth_file = Path::new(config["accounts"][0]["auth_file"].as_str().unwrap());
            let saved = server
                .state
                .backend
                .configuration
                .vault
                .read_encrypted_json(auth_file)
                .unwrap();
            assert_eq!(saved["tokens"]["access_token"], "rotated-secret");
            process.stop().await.unwrap();
        },
    );
}

#[test]
fn callbacks_validate_both_credentials_and_their_route_scope() {
    run(2, async |server, root, upstream, auth, _| {
        let (process, listener) = start(server, root, 1).await;
        let (get, get_side) = start_sse(server, &listener, "/sse?no-operation").await;
        finish_sse(get, get_side).await;
        settled(server).await;
        let (mut client, mut side, credentials) =
            parent(server, &listener, "/callback", auth).await;
        for (headers, status) in [
            (vec![], 401),
            (
                vec!["Authorization: Bearer invalid", &credentials.operation],
                401,
            ),
            (vec![&credentials.bearer], 403),
            (vec![&credentials.bearer, "X-EMP-Operation: unknown"], 403),
        ] {
            credentials.reject(&headers, status).await;
        }
        for (method, path) in [
            ("GET", "/"),
            ("GET", "/healthz"),
            ("POST", "/api/config"),
            ("POST", "/api/module-runtime/data/callback"),
            ("POST", "/v1/images/generations"),
            ("POST", "/v1/audio/transcriptions"),
            ("POST", "/v1/realtime/calls"),
            ("OPTIONS", RESPONSES),
        ] {
            assert_wire(
                credentials.address,
                &request(
                    credentials.address.port(),
                    method,
                    path,
                    &credentials.headers(),
                    b"",
                ),
                false,
                404,
            )
            .await;
        }
        let address = server.local_addr();
        assert_wire(
            address,
            &json_request(address.port(), RESPONSES, &credentials.headers(), STREAM),
            false,
            401,
        )
        .await;
        let mut recursive = credentials
            .send(RESPONSES, br#"{"model":"aero/fixture","input":"fixture"}"#)
            .await;
        let mut reply = Vec::new();
        recursive.read_to_end(&mut reply).await.unwrap();
        assert_status(&reply, 403);
        assert_eq!(json_body(&reply)["error"]["code"], "aero_recursive_route");

        let mut compact = credentials.send(COMPACT, COMPACT_BODY).await;
        let (mut socket, head) = upstream_request(upstream, COMPACT).await;
        assert_eq!(
            fields(&head, "authorization"),
            [b"Bearer callback-account-token"]
        );
        respond_compact(&mut socket, COMPACT_RESULT).await;
        let mut reply = Vec::new();
        compact.read_to_end(&mut reply).await.unwrap();
        assert_status(&reply, 200);
        assert_eq!(json_body(&reply)["type"], "compaction");
        side.write_all(b"f").await.unwrap();
        assert_status(&read_head(&mut client).await.unwrap(), 200);
        process.stop().await.unwrap();
    });
}

#[test]
fn callbacks_forward_only_the_parents_forwardable_authorization() {
    check_forwardable_authorization(false);
}

#[test]
fn callbacks_keep_original_device_keys_private_with_a_damaged_gateway_store() {
    check_forwardable_authorization(true);
}

fn check_forwardable_authorization(isolated_gateway: bool) {
    let body = br#"{"model":"forward/model","input":"fixture","stream":false}"#;
    run_with(
        2,
        isolated_gateway,
        budget(),
        |_, config| {
            let base = config["codex_base_url"].clone();
            config["providers"].as_array_mut().unwrap().push(json!({
                "id":"forward","base_url":base,"protocol":"responses","auth_mode":"forward"
            }));
            config["models"].as_array_mut().unwrap().push(json!({
                "id":"forward/model","provider":"forward","upstream_id":"forwarded","enabled":true
            }));
            None
        },
        async move |server, root, upstream, device, device_id| {
            let (process, listener) = start(server, root, 1).await;
            let state = &server.state;
            let local_key = format!("Authorization: Bearer {}", state.backend.gateway_key);
            let respaced = |header: &str| {
                header.replacen("Authorization: Bearer ", "Authorization: bEaReR  \t", 1)
            };
            let cases = [
                ("/callback", device.to_owned(), device_id, None),
                ("/management-callback", device.to_owned(), "local", None),
                ("/management-callback", respaced(device), "local", None),
                ("/management-callback", local_key.clone(), "local", None),
                ("/management-callback", respaced(&local_key), "local", None),
                (
                    "/management-callback",
                    "Authorization: Bearer ordinary-parent".to_owned(),
                    "local",
                    Some("Bearer ordinary-parent"),
                ),
            ];
            let cases = if isolated_gateway {
                &cases[1..]
            } else {
                &cases[..]
            };
            for (target, auth, caller, expected) in cases {
                let (target, auth, caller, expected) = (*target, auth.as_str(), *caller, *expected);
                let (mut client, mut side, credentials) =
                    parent(server, &listener, target, auth).await;
                let wire = json_request(
                    credentials.address.port(),
                    RESPONSES,
                    &credentials.headers(),
                    body,
                );
                let request =
                    crate::http::request::parse_request(str::from_utf8(&wire).unwrap()).unwrap();
                let (_cutoff, cutoff) = tokio::sync::watch::channel(());
                let identity = state
                    .backend
                    .modules
                    .registry
                    .callbacks
                    .get()
                    .unwrap()
                    .admit(request, cutoff, &state.lifecycle.test_hooks)
                    .unwrap()
                    .identity;

                let mut callback = credentials.send(RESPONSES, body).await;
                let mut reply = Vec::new();
                if let Some(authorization) = expected {
                    let (mut socket, head) = tokio::select! {
                        arrived = upstream_request(upstream, RESPONSES) => arrived,
                        result = callback.read_to_end(&mut reply) => panic!(
                            "expected forwarded request, got {result:?}: {}", String::from_utf8_lossy(&reply)
                        ),
                    };
                    assert_eq!(fields(&head, "authorization"), [authorization.as_bytes()]);
                    respond_compact(&mut socket, br#"{"id":"resp-forwarded","object":"response","status":"completed","output":[]}"#).await;
                    callback.read_to_end(&mut reply).await.unwrap();
                    assert_status(&reply, 200);
                } else {
                    tokio::select! {
                        result = callback.read_to_end(&mut reply) => { result.unwrap(); },
                        _ = upstream.accept() => panic!("parent credential reached upstream"),
                    }
                    assert_status(&reply, 401);
                    assert!(
                        json_body(&reply)["error"]["message"]
                            .as_str()
                            .unwrap()
                            .contains("forward provider requires an incoming Authorization header")
                    );
                    assert!(upstream.accept().now_or_never().is_none());
                }
                assert_eq!(identity.caller.id, caller);
                assert_eq!(identity.authorization.as_deref(), expected);
                side.write_u8(b'f').await.unwrap();
                assert_status(&read_head(&mut client).await.unwrap(), 200);
                settled(server).await;
            }
            process.stop().await.unwrap();
        },
    );
}

#[test]
fn generation_exit_revokes_only_its_own_callbacks_and_inflight_work() {
    run(2, async |server, root, upstream, auth, _| {
        let (old, old_listener) = start(server, root, 1).await;
        let (mut old_parent, mut old_side, old_key) =
            parent(server, &old_listener, "/callback", auth).await;
        let mut old_callback = old_key.send(RESPONSES, STREAM).await;
        let mut old_upstream = upstream_stream(upstream).await;
        assert_status(&read_head(&mut old_callback).await.unwrap(), 200);

        server.state.backend.modules.registry.revoke("data", 1);
        let (new, new_listener) = start(server, root, 2).await;
        let (mut new_parent, mut new_side, new_key) =
            parent(server, &new_listener, "/callback?sse", auth).await;
        old_key
            .reject(&[&old_key.bearer, &new_key.operation], 403)
            .await;
        new_key
            .reject(&[&new_key.bearer, &old_key.operation], 403)
            .await;
        let (at_finish, resume, revoked) = pause_finish(server);
        old_side.write_all(b"f").await.unwrap();
        assert_status(&read_head(&mut old_parent).await.unwrap(), 200);
        at_finish.await.unwrap();
        resume.send(()).unwrap();
        revoked.await.unwrap();
        old_key.reject(&old_key.headers(), 403).await;
        old.stop().await.unwrap();
        server.state.backend.modules.registry.revoke("data", 1);
        assert_closed(&mut old_upstream).await;
        old_key.reject(&old_key.headers(), 401).await;
        new_key
            .reject(&[&old_key.bearer, &new_key.operation], 401)
            .await;
        new_key
            .reject(&[&new_key.bearer, &old_key.operation], 403)
            .await;
        complete_stream(&mut new_side, upstream, &mut new_parent).await;
        settled(server).await;
        new.stop().await.unwrap();
    });
}

#[test]
fn draining_refuses_new_parents_and_serves_admitted_callbacks() {
    run(2, async |server, root, upstream, auth, _| {
        let (process, listener) = start(server, root, 1).await;
        let (mut client, mut side, _) = parent(server, &listener, "/callback?sse", auth).await;
        let (mut extra, mut extra_side, _) = parent(server, &listener, "/callback", auth).await;
        extra_side.write_all(b"f").await.unwrap();
        let mut reply = Vec::new();
        extra.read_to_end(&mut reply).await.unwrap();
        assert_status(&reply, 200);
        let admission = server.state.lifecycle.admission.clone();
        tokio::task::spawn_blocking(move || {
            let _idle = admission
                .quiesce(1, budget())
                .expect("extra parent slot released");
            assert_eq!(admission.active_requests(), 1);
        })
        .await
        .unwrap();
        server.state.request_shutdown();
        let new_parent = public_request(server, "POST", "/callback", &[auth], b"");
        assert_public_refused(server, &new_parent).await;
        complete_stream(&mut side, upstream, &mut client).await;
        settled(server).await;
        process.stop().await.unwrap();
    });
}

#[test]
fn module_response_echo_hides_core_reserved_headers() {
    run(1, async |server, root, _, auth, _| {
        let (process, listener) = start(server, root, 1).await;
        let wire = public_request(
            server,
            "POST",
            "/callback?echo",
            &[auth, "X-Fixture-Echo: present"],
            b"",
        );
        let mut client = send(server, &wire).await;
        let mut side = BufReader::new(accept_sideband(&listener).await);
        let forwarded = read_head(&mut side).await.unwrap();
        assert_eq!(fields(&forwarded, OPERATION_HEADER).len(), 1);
        assert_eq!(fields(&forwarded, "x-emp-request-id").len(), 1);
        let reply = read_head(&mut client).await.unwrap();
        assert_status(&reply, 200);
        assert_eq!(fields(&reply, "x-fixture-echo"), [b"present".as_slice()]);
        for line in reply.split(|&byte| byte == b'\n').skip(1) {
            if let Some(colon) = line.iter().position(|&byte| byte == b':') {
                let name = line[..colon].to_ascii_lowercase();
                assert!(!name.starts_with(b"x-emp-") && !name.starts_with(b"x-aero-"));
            }
        }
        process.stop().await.unwrap();
    });
}

#[test]
fn half_closed_module_callback_receives_and_accounts_for_buffered_response() {
    run(2, async |server, root, upstream, auth, _| {
        let (process, listener) = start(server, root, 1).await;
        let (mut client, mut side, _) = parent(server, &listener, "/callback", auth).await;
        side.write_u8(b'h').await.unwrap();
        assert_eq!(side.read_u8().await.unwrap(), b'a');
        let (mut socket, _) = upstream_request(upstream, COMPACT).await;
        respond_compact(&mut socket, COMPACT_RESULT).await;
        assert_eq!(side.read_u8().await.unwrap(), b'z');
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).await.unwrap();
        assert_status(&reply, 200);
        settled(server).await;

        let session = format!("X-EMP-Session: {}", server.session_token());
        let address = server.local_addr();
        let report = request(
            address.port(),
            "GET",
            "/api/calls?model=native%2Falias",
            &[&session],
            b"",
        );
        let calls = json_body(&assert_wire(address, &report, false, 200).await);
        let [call] = calls["records"].as_array().unwrap().as_slice() else {
            panic!("expected one compact call: {calls}");
        };
        assert_eq!(call["state"], "completed", "{call}");
        assert_eq!(call["error_class"], "none", "{call}");
        process.stop().await.unwrap();
    });
}

#[test]
fn draining_preserves_the_last_buffered_callback_body() {
    run(1, async |server, root, upstream, auth, _| {
        let (process, listener) = start(server, root, 1).await;
        let (mut client, mut side, _) = parent(server, &listener, "/callback", auth).await;
        let hooks = &server.state.lifecycle.test_hooks;
        let (writing, resume_write) = hooks.pause_response_write(COMPACT, b"encrypted_content");
        let (stopped, listener_stopped) = oneshot::channel();
        *hooks.callback_listener_stopped.lock().unwrap() = Some(stopped);
        side.write_u8(b'l').await.unwrap();
        let (mut socket, _) = upstream_request(upstream, COMPACT).await;
        let (at_finish, resume, revoked) = pause_finish(server);
        side.write_u8(b'f').await.unwrap();
        assert_status(&read_head(&mut client).await.unwrap(), 200);
        at_finish.await.unwrap();
        resume.send(()).unwrap();
        revoked.await.unwrap();
        server.state.request_shutdown();
        respond_compact(&mut socket, &large_compact_result()).await;

        writing.await.unwrap();
        listener_stopped.await.unwrap();
        assert!(!server.state.lifecycle.admission.has_business_work());
        side.write_u8(b'r').await.unwrap();
        resume_write
            .send(())
            .expect("admitted callback still has a live writer");
        assert_eq!(side.read_u8().await.unwrap(), b'z');
        settled(server).await;
        process.stop().await.unwrap();
    });
}
