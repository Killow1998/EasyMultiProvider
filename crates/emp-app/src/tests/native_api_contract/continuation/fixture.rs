//! Large-context continuation through both real credential-selection paths.
use super::super::*;
use emp_test_support::websocket::ClientWebSocket;
use emp_test_support::websocket::WebSocketPoll;
use emp_test_support::{Deadline, TestBudget, test_timeout};
use sha2::{Digest, Sha256};
use std::sync::Mutex;

pub(super) const INLINE_ID_ERRORS: [&str; 2] = [
    "Supplied input item IDs require persisted-item lookup that is not supported by rustponsesapi.",
    "This request does not support user-supplied input item IDs.",
];

#[derive(Default, Debug)]
pub(super) struct Traffic {
    pub(super) ws_connections: usize,
    pub(super) http_requests: usize,
    pub(super) warmups: usize,
    pub(super) rejected_large: usize,
    pub(super) application_bytes: usize,
    pub(super) http_encoded_bytes: Vec<usize>,
    pub(super) socket_read_bytes: usize,
    pub(super) generated_hashes: Vec<String>,
    pub(super) inline_rejections: usize,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Fault {
    StatefulCpa,
    BusyCpa,
    StatelessCpa,
    HttpOnlyCpa,
    None,
    DisconnectIncremental,
    DisconnectIncrementalAfterControl,
    DisconnectIncrementalAfterResponse,
    RejectRewrittenCodeMode,
    DisconnectFull,
    DisconnectFullOnce,
    ResetConnection,
    ExpireIncremental,
    IdleClose,
    IdlePing { after_notices: bool },
    RejectIncremental,
    RejectInlineIds(&'static str),
    RejectAllInputs(&'static str),
    RejectAfterCreated(&'static str),
}

pub(in crate::tests::native_api_contract) struct Upstream {
    pub(in crate::tests::native_api_contract) address: SocketAddr,
    pub(super) traffic: Arc<Mutex<Traffic>>,
    pub(super) idle_pong: mpsc::Receiver<bool>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

struct CountedSocket<'a> {
    stream: &'a mut TcpStream,
    traffic: &'a Mutex<Traffic>,
}

impl Read for CountedSocket<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.stream.set_nonblocking(true)?;
        let count = self.stream.read(buffer);
        self.stream.set_nonblocking(false)?;
        if let Ok(count) = count {
            self.traffic.lock().unwrap().socket_read_bytes += count;
        }
        count
    }
}

impl Write for CountedSocket<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

pub(super) fn append_input(hash: &mut Sha256, body: &Value) {
    for item in body["input"].as_array().unwrap() {
        let bytes = serde_json::to_vec(item).unwrap();
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
}

impl Upstream {
    pub(in crate::tests::native_api_contract) fn start(limit: usize) -> Self {
        Self::with_fault(limit, Fault::None)
    }

    pub(super) fn with_fault(limit: usize, fault: Fault) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let traffic = Arc::new(Mutex::new(Traffic::default()));
        let observed = Arc::clone(&traffic);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let fault_used = Arc::new(AtomicBool::new(false));
        let (pong_observed, idle_pong) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stopping.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        #[expect(
                            clippy::disallowed_methods,
                            reason = "假上游以固定间隔重试非阻塞 accept，避免空转"
                        )]
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                };
                let traffic = Arc::clone(&observed);
                let stop = Arc::clone(&stopping);
                let fault_used = Arc::clone(&fault_used);
                let pong_observed = pong_observed.clone();
                workers.push(thread::spawn(move || {
                    // Exercise macOS's inherited mode on Linux before blocking fixture reads.
                    stream.set_nonblocking(true).unwrap();
                    stream.set_nonblocking(false).unwrap();
                    let raw = read_request_head(&mut stream).unwrap();
                    let request = parse_request(&raw.head).unwrap();
                    if matches!(fault, Fault::BusyCpa | Fault::StatefulCpa | Fault::StatelessCpa | Fault::HttpOnlyCpa) {
                        assert_eq!(request.header("Authorization"), Some("Bearer synthetic-cpa-key"));
                        assert_eq!(request.header("chatgpt-account-id"), None);
                        assert_eq!(request.header("x-emp-session"), None);
                        if fault == Fault::HttpOnlyCpa && request.header("Upgrade").is_some() {
                            write!(stream,"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                            return;
                        }
                    } else {
                        assert_eq!(request.header("Authorization"), Some("Bearer fixture-access"));
                        assert_eq!(request.header("chatgpt-account-id"), Some("fixture-owner"));
                    }
                    if request.header("Upgrade").is_none() {
                        let size: usize = request.header("Content-Length").unwrap().parse().unwrap();
                        let encoding = request.header("Content-Encoding").unwrap_or("").to_owned();
                        let mut input = Deadline::after(large_context_turn()).io(&stream);
                        let mut bytes = raw.body_prefix;
                        while bytes.len() < size {
                            let mut buffer = [0; 65536];
                            let count = input.read(&mut buffer).unwrap();
                            assert_ne!(count, 0);
                            bytes.extend_from_slice(&buffer[..count]);
                        }
                        let bytes = decode_content(bytes, &encoding, 64 * 1024 * 1024, None).unwrap();
                        let body: Value = serde_json::from_slice(&bytes).unwrap();
                        let mut hash = Sha256::new();
                        append_input(&mut hash, &body);
                        let mut stats = traffic.lock().unwrap();
                        stats.http_requests += 1;
                        stats.http_encoded_bytes.push(size);
                        stats.socket_read_bytes += raw.head.len() + size;
                        stats.application_bytes += bytes.len();
                        stats.generated_hashes.push(format!("{:x}", hash.finalize()));
                        if fault == Fault::BusyCpa {
                            let detail = "server overloaded";
                            write!(stream,"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 335\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{detail}",detail.len()).unwrap();
                            return;
                        }
                        let output = if matches!(fault, Fault::HttpOnlyCpa | Fault::DisconnectFull | Fault::DisconnectFullOnce | Fault::DisconnectIncremental | Fault::RejectIncremental) {
                            json!([{"id":format!("msg_http_{}",stats.http_requests),"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK","annotations":[]}]}])
                        } else {
                            json!([])
                        };
                        let result = json!({"id":format!("resp_http_{}",stats.http_requests),"object":"response","status":"completed","model":"gpt-fixture","output":output,"end_turn":true});
                        let result = serde_json::to_vec(&result).unwrap();
                        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",result.len()).unwrap();
                        stream.write_all(&result).unwrap();
                        return;
                    }
                    let accept = websocket_accept(request.header("Sec-WebSocket-Key").unwrap()).unwrap();
                    write!(stream,"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").unwrap();
                    stream.flush().unwrap();
                    let connection = {
                        let mut stats = traffic.lock().unwrap();
                        stats.ws_connections += 1;
                        stats.socket_read_bytes += raw.head.len() + raw.body_prefix.len();
                        stats.ws_connections
                    };
                    if fault == Fault::ResetConnection && connection == 1 {
                        stream.shutdown(std::net::Shutdown::Both).unwrap();
                        return;
                    }
                    let mut idle_peer = matches!(fault, Fault::IdlePing { .. })
                        .then(|| stream.try_clone().unwrap());
                    let mut socket = CountedSocket { stream: &mut stream, traffic: &traffic };
                    let mut ws = WebSocketConnection::new_with_prefix(&mut socket, &raw.body_prefix).unwrap();
                    if limit > emp_transport::MAX_PROXY_REQUEST_BYTES {
                        ws.set_max_message_bytes(limit).unwrap();
                    }
                    let mut hash = Sha256::new();
                    let mut last_id = String::new();
                    let mut tag = String::new();
                    let mut sequence = 0;
                    let mut context_bytes = 0;
                    while !stop.load(Ordering::Acquire) {
                        let text = match ws.poll_text() {
                            Ok(WebSocketPoll::Text(text)) => text,
                            Ok(WebSocketPoll::Pending) => {
                                #[expect(
                                    clippy::disallowed_methods,
                                    reason = "非阻塞 WebSocket 暂无帧时按既有间隔轮询，避免空转"
                                )]
                                thread::sleep(Duration::from_millis(1));
                                continue;
                            }
                            Ok(WebSocketPoll::Ping(payload)) => {
                                ws.send_pong(&payload).unwrap();
                                continue;
                            }
                            _ => break,
                        };
                        traffic.lock().unwrap().application_bytes += text.len();
                        if text.len() > limit {
                            traffic.lock().unwrap().rejected_large += 1;
                            ws.close(1009, "fixture message limit");
                            break;
                        }
                        let body: Value = serde_json::from_str(&text).unwrap();
                        if fault == Fault::BusyCpa && body["model"] == "second" {
                            ws.send_json(&json!({"type":"error","status":429,
                                "headers":{"retry-after":"60"},
                                "error":{"code":"rate_limit_exceeded","message":"busy"}
                            })).unwrap();
                            continue;
                        }
                        let warmup = body["generate"] == false;
                        if !body["previous_response_id"].is_string() {
                            context_bytes = 0;
                        }
                        context_bytes += text.len();
                        let rejection = match fault {
                            Fault::RejectAllInputs(message) => Some(message),
                            Fault::RejectInlineIds(message) | Fault::RejectAfterCreated(message)
                                if body["input"].as_array().unwrap().iter().any(|item| {
                                    matches!(item["type"].as_str(), Some("message" | "additional_tools"))
                                        && item.get("id").is_some()
                                        && (item["content"].is_array() || item["tools"].is_array())
                                }) => Some(message),
                            _ => None,
                        };
                        if !warmup && let Some(message) = rejection
                        {
                            traffic.lock().unwrap().inline_rejections += 1;
                            if matches!(fault, Fault::RejectAfterCreated(_)) {
                                ws.send_json(&json!({"type":"response.created","response":{"id":"resp_started","status":"in_progress"}})).unwrap();
                            }
                            ws.send_json(&json!({"type":"error","status":400,"error":{
                                "code":"unsupported_parameter","param":"input",
                                "message":message
                            }})).unwrap();
                            continue;
                        }
                        let fault_applies = match fault {
                            Fault::BusyCpa | Fault::DisconnectFull | Fault::DisconnectFullOnce => !warmup && context_bytes > 512 * 1024,
                            Fault::DisconnectIncremental | Fault::DisconnectIncrementalAfterControl | Fault::DisconnectIncrementalAfterResponse | Fault::RejectIncremental | Fault::ExpireIncremental | Fault::StatelessCpa => body["previous_response_id"].is_string(),
                            Fault::RejectRewrittenCodeMode => body["input"].as_array().unwrap().iter().any(|item| {
                                item["type"] == "additional_tools" && item["tools"].as_array().is_some_and(|tools| {
                                    tools.iter().any(|tool| tool["name"] == "emp_collaboration")
                                })
                            }),
                            Fault::None | Fault::StatefulCpa | Fault::HttpOnlyCpa | Fault::IdlePing { .. } | Fault::IdleClose | Fault::ResetConnection | Fault::RejectInlineIds(_) | Fault::RejectAllInputs(_) | Fault::RejectAfterCreated(_) => false,
                        };
                        if fault_applies && (fault == Fault::DisconnectFull || !fault_used.swap(true, Ordering::AcqRel)) {
                            match fault {
                                Fault::BusyCpa | Fault::DisconnectFull | Fault::DisconnectFullOnce => { ws.close(1011, "synthetic upstream transport failure"); break; }
                                Fault::ExpireIncremental => {
                                    ws.send_json(&json!({"type":"error","status":400,"error":{"code":"websocket_connection_limit_reached","message":"Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue."}})).unwrap();
                                    continue;
                                }
                                Fault::DisconnectIncremental => { ws.close(1011, "synthetic disconnect"); break; }
                                Fault::DisconnectIncrementalAfterControl => {
                                    ws.send_json(&json!({"type":"codex.rate_limits","rate_limits":null})).unwrap();
                                    ws.send_json(&json!({"type":"keepalive"})).unwrap();
                                    ws.close(1000, "");
                                    break;
                                }
                                Fault::DisconnectIncrementalAfterResponse => {
                                    ws.send_json(&json!({"type":"response.created","response":{"id":"fixture-response","status":"in_progress"}})).unwrap();
                                    ws.close(1012, "synthetic private close reason");
                                    break;
                                }
                                Fault::RejectRewrittenCodeMode => {
                                    ws.send_json(&json!({"type":"error","status":400,"error":{
                                        "code":"unsupported_parameter","param":"input[0].type"
                                    }})).unwrap();
                                    continue;
                                }
                                Fault::StatelessCpa => {
                                    ws.send_json(&json!({"type":"error","status":400,"error":{
                                        "code":"unsupported_parameter","param":"previous_response_id"
                                    }})).unwrap();
                                    continue;
                                }
                                Fault::RejectIncremental => {
                                    ws.send_json(&json!({"type":"error","status":400,"error":{"code":"previous_response_not_found","message":"synthetic state loss"}})).unwrap();
                                    last_id.clear();
                                    continue;
                                }
                                _ => unreachable!(),
                            }
                        }
                        if let Some(previous) = body["previous_response_id"].as_str() {
                            assert_eq!(previous, last_id, "connection-local parent must match");
                        } else {
                            hash = Sha256::new();
                        }
                        append_input(&mut hash, &body);
                        {
                            let mut stats = traffic.lock().unwrap();
                            if warmup {
                                stats.warmups += 1;
                            } else {
                                stats.generated_hashes.push(format!("{:x}", hash.clone().finalize()));
                            }
                        }
                        sequence += 1;
                        last_id = format!("resp_{connection}_{sequence}");
                        ws.send_json(&json!({"type":"response.created","response":{"id":last_id,"status":"in_progress"}})).unwrap();
                        let mut output = Vec::new();
                        if fault == Fault::StatefulCpa {
                            assert!(body.get("client_metadata").is_none());
                            if sequence == 1 {
                                tag = body["input"][0]["content"].as_str().unwrap().to_owned();
                                output.push(json!({"type":"function_call","call_id":"call_fixture","name":"read","arguments":"{}","status":"completed"}));
                            } else {
                                assert!(body["previous_response_id"].is_string());
                                let input = body["input"].as_array().unwrap();
                                assert_eq!(input.len(), if sequence == 4 { 2 } else { 1 });
                                if sequence == 2 {
                                    assert_eq!(body["model"],"second");
                                    assert_eq!(body["input"][0]["call_id"],"call_fixture");
                                    assert_eq!(body["input"][0]["output"],"result");
                                } else {
                                    assert_eq!(body["model"],"first");
                                }
                                if sequence == 4 {
                                    assert_eq!(input[0]["call_id"], "last_tool");
                                    assert_eq!(input[0]["output"], "latest result");
                                    assert_eq!(input[1]["content"][0]["text"], crate::services::compaction::COMPACTION_PROMPT);
                                    ws.send_json(&json!({"type":"response.output_text.delta","delta":"summary"})).unwrap();
                                    ws.send_json(&json!({"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"summary"}]}})).unwrap();
                                } else {
                                    output.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":tag}]}));
                                    if sequence == 3 {
                                        output.push(json!({"type":"function_call","call_id":"last_tool","name":"read","arguments":"{}","status":"completed"}));
                                    }
                                }
                            }
                        }
                        if !warmup && matches!(fault, Fault::IdlePing { .. } | Fault::RejectInlineIds(_) | Fault::DisconnectFullOnce | Fault::DisconnectIncremental | Fault::RejectIncremental | Fault::StatelessCpa | Fault::BusyCpa) {
                            let item = json!({"id":format!("msg_{connection}_{sequence}"),"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK","annotations":[]}]});
                            ws.send_json(&json!({"type":"response.output_item.added","output_index":0,"item":item})).unwrap();
                            ws.send_json(&json!({"type":"response.output_text.delta","item_id":item["id"],"output_index":0,"content_index":0,"delta":"OK"})).unwrap();
                            ws.send_json(&json!({"type":"response.output_item.done","output_index":0,"item":item})).unwrap();
                            output.push(item);
                        }
                        ws.send_json(&json!({"type":"response.completed","response":{"id":last_id,"object":"response","status":"completed","model":"gpt-fixture","output":output,"end_turn":!warmup,"usage":{"input_tokens":41,"output_tokens":if warmup {0}else{1},"total_tokens":if warmup {41}else{42}}}})).unwrap();
                        if fault == Fault::IdleClose && warmup {
                            ws.close(1012, "fixture restarting");
                            break;
                        }
                        if !warmup && let Some(mut peer) = idle_peer.take() {
                            if fault == (Fault::IdlePing { after_notices: true }) {
                                for used_percent in [12, 25] {
                                    ws.send_json(&json!({"type":"codex.rate_limits","rate_limits":{
                                        "primary":{"used_percent":used_percent}
                                    }})).unwrap();
                                }
                            }
                            let deadline = Deadline::after(test_timeout(Duration::from_secs(2)));
                            let mut peer = deadline.io(&mut peer);
                            peer.write_all(b"\x89\x04idle").unwrap();
                            let mut frame = [0u8; 10];
                            let pong = peer.read_exact(&mut frame).is_ok()
                                && frame[..2] == [0x8a, 0x84]
                                && b"idle".iter().enumerate()
                                    .all(|(i, byte)| frame[6 + i] ^ frame[2 + i] == *byte);
                            if pong {
                                traffic.lock().unwrap().socket_read_bytes += frame.len();
                            }
                            if !pong {
                                ws.close(1011, "fixture idle ping timed out");
                            }
                            let _ = pong_observed.send(pong);
                            if !pong {
                                break;
                            }
                        }
                    }
                }));
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });
        Self {
            address,
            traffic,
            idle_pong,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = emp_test_support::drop_check(
            self.worker.take().ok_or("missing worker"),
            "join upstream",
        ) {
            emp_test_support::join_check(worker, "join upstream");
        }
    }
}

pub(in crate::tests::native_api_contract) fn server(
    upstream: &Upstream,
    imported: bool,
) -> (TempDir, ServerHandle, String) {
    server_at(upstream.address, imported)
}

pub(super) fn server_at(address: SocketAddr, imported: bool) -> (TempDir, ServerHandle, String) {
    let directory = emp_test_support::fixture_dir().unwrap();
    let root = crate::tests::credential_root(&directory);
    let config_path = root.join("config.json");
    let native = root.join("codex/auth.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    let auth = json!({"tokens":{"access_token":"fixture-access","account_id":"fixture-owner"}});
    std::fs::write(&native, serde_json::to_vec(&auth).unwrap()).unwrap();
    let catalog = root.join("native-catalog.json");
    std::fs::write(&catalog, serde_json::to_vec(&json!({"models":[{"slug":"gpt-fixture","display_name":"Fixture","visibility":"list"}]})).unwrap()).unwrap();
    let mut config = json!({"codex_base_url":format!("http://{address}/v1"),"providers":[],"models":[],"accounts":[],"native_catalog_path":catalog});
    let auth_path = if imported {
        config["accounts"] =
            json!([{"id":"fixture","name":"Fixture","prefix":"fixture","enabled":true}]);
        let path = emp_state::account_auth_path(&config, "fixture", &config_path).unwrap();
        config["accounts"][0]["auth_file"] = json!(path);
        Some(path)
    } else {
        None
    };
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let server =
        ServerHandle::start_for_test(IpAddr::V4(Ipv4Addr::LOCALHOST), &config_path, native)
            .unwrap();
    if let Some(path) = auth_path {
        server
            .state
            .backend
            .configuration
            .vault
            .write_encrypted_json(&path, &auth)
            .unwrap();
    }
    (
        directory,
        server,
        if imported {
            "fixture/gpt-fixture"
        } else {
            "gpt-fixture"
        }
        .into(),
    )
}

pub(super) fn connect(server: &ServerHandle, thread_id: &str) -> ClientWebSocket {
    ClientWebSocket::connect(
        &format!("ws://{}/v1/responses", server.local_addr()),
        &BTreeMap::from([
            ("originator".into(), "codex_cli_rs".into()),
            ("X-EMP-Session".into(), server.session_token()),
            ("thread-id".into(), thread_id.into()),
            (
                "session-id".into(),
                "22222222-2222-4222-8222-222222222222".into(),
            ),
            (
                "OpenAI-Beta".into(),
                "responses_websockets=2026-02-06".into(),
            ),
        ]),
        Duration::from_secs(5),
    )
    .unwrap()
}

pub(super) fn large_context_turn() -> TestBudget {
    test_timeout(Duration::from_secs(30))
}

pub(super) fn turn(client: &mut ClientWebSocket, body: &Value) -> Value {
    turn_observing(client, body, |_| {})
}

pub(super) fn turn_observing(
    client: &mut ClientWebSocket,
    body: &Value,
    mut observe: impl FnMut(&Value),
) -> Value {
    let started = Instant::now();
    let deadline = Deadline::starting_at(started, large_context_turn());
    client.send_json_before(body, &deadline).unwrap();
    loop {
        assert!(!deadline.is_expired(), "fixture turn did not terminate");
        let event: Value = match client
            .poll_receive_text_with_timeout(deadline.remaining())
            .unwrap()
        {
            WebSocketPoll::Text(text) => serde_json::from_str(&text).unwrap(),
            WebSocketPoll::Pending => continue,
            other => panic!("unexpected fixture frame: {other:?}"),
        };
        observe(&event);
        if matches!(
            event["type"].as_str(),
            Some("response.completed" | "response.failed" | "response.incomplete" | "error")
        ) {
            if started.elapsed() > Duration::from_secs(10) {
                eprintln!(
                    "large-context fixture turn completed after {:?}",
                    started.elapsed()
                );
            }
            return deadline.accept(event, "fixture turn completion").unwrap();
        }
    }
}

pub(super) fn initial_input() -> Vec<Value> {
    // Valid tiny PNGs plus text: deterministic 14 MiB context, no private data.
    let image = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aO1sAAAAASUVORK5CYII=";
    let mut input = Vec::new();
    for index in 0..28 {
        input.push(json!({"role":"user","content":[{"type":"input_text","text":format!("synthetic-{index}:{}","x".repeat(512*1024))},{"type":"input_image","image_url":image}]}));
        if index == 14 {
            input.push(json!({"type":"function_call","call_id":"fixture-call","name":"read_fixture","arguments":"{}"}));
            input.push(json!({"type":"function_call_output","call_id":"fixture-call","output":"synthetic result"}));
        }
    }
    input
}
