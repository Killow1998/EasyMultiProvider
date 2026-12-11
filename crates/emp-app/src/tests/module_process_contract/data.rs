use super::{
    SIDEBAND, accept_sideband, budget, fixture_with_sideband, read_control_message,
    read_control_request, registry::with_registry_server, sideband, write_response,
};
use crate::{
    http::request::request_body_timeout,
    lifecycle::ServerHandle,
    modules::process::ModuleProcess,
    server::http::tests::json_body,
    server::{
        http::tests::{assert_status, assert_wire, read_chunk_data, request},
        raw_tcp::head as read_head,
    },
    tests::{flushed_journal, wait_for},
};
use emp_modules::{
    handshake::{INITIALIZE, Initialize, Initialized, ROUTE_ID_HEADER},
    manifest::{HookPhase, ModuleManifest},
    peer::Handlers,
};
use emp_test_support::{Deadline, http::ChunkDecoder, test_timeout};
use socket2::SockRef;
use std::{
    fs::File,
    future::pending,
    io::{self, Write as _},
    net::{Ipv4Addr, Shutdown},
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::Notify,
    task::JoinSet,
    time::timeout,
};

mod callbacks;

const PREFIX: &str = "/api/module-runtime/data";
const LEADER_EXIT_GATE: &str = "EMP_TEST_API3_DATA_LEADER_EXIT_GATE";
const CATALOG_CALLS: &str = "EMP_TEST_API3_DATA_CATALOG_CALLS";
const CATALOG_RACE_MODEL: &str = "EMP_TEST_API3_DATA_CATALOG_RACE_MODEL";
const AERO_CATALOG_MODEL: &str = "EMP_TEST_API3_DATA_AERO_CATALOG_MODEL";
const MANIFEST: &str = r#"{
    "id":"data","module_version":"1.0.0","host_api":{"major":3,"min_minor":0},
    "contributions":[
        {"type":"http_route","id":"echo","method":"PUT","path":"/items/%61","auth":"management"},
        {"type":"http_route","id":"wait","method":"GET","path":"/wait","auth":"management"},
        {"type":"http_route","id":"upload","method":"POST","path":"/upload","auth":"management"},
        {"type":"http_route","id":"sse","method":"GET","path":"/sse","auth":"management"},
        {"type":"http_route","id":"callback","method":"POST","path":"/callback","auth":"proxy"},
        {"type":"http_route","id":"management-callback","method":"POST","path":"/management-callback","auth":"management"},
        {"type":"http_route","id":"probe","method":"GET","path":"/probe","auth":"management"},
        {"type":"http_route","id":"drop","method":"GET","path":"/drop","auth":"management"},
        {"type":"http_route","id":"redirect","method":"GET","path":"/redirect","auth":"management"},
        {"type":"http_route","id":"framing","method":"GET","path":"/framing","auth":"management"},
        {"type":"http_route","id":"truncated","method":"GET","path":"/truncated","auth":"management"}
    ]
}"#;
const FIRST_EVENT: &[u8] = b"8\r\ndata:a\n\n\r\n";
const LAST_EVENT: &[u8] = b"8\r\ndata:z\n\n\r\n0\r\nX-Final: hidden\r\n\r\n";
const LARGE_CHUNK: usize = 64 * 1024;
const SLOW_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn child(mut output: File) {
    if let Ok(address) = std::env::var(LEADER_EXIT_GATE) {
        use std::io::Read as _;

        #[expect(
            clippy::zombie_processes,
            reason = "组长先于持有控制和数据连接的工作进程退出，由 Core 终止整组"
        )]
        let _worker = super::fixture("data")
            .env_remove(LEADER_EXIT_GATE)
            .stdin(Stdio::inherit())
            .stdout(output)
            .spawn()
            .unwrap();
        let deadline = Deadline::after(test_timeout(Duration::from_secs(20)));
        let mut gate = deadline.io(deadline.connect(address.parse().unwrap()).unwrap());
        let mut exit = [0];
        gate.read_exact(&mut exit).unwrap();
        assert_eq!(exit, [b'x']);
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let listener = TcpSocket::new_v4().unwrap();
            listener.set_recv_buffer_size(8 * 1024).unwrap();
            listener.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
            let listener = listener.listen(16).unwrap();
            let data_port = listener.local_addr().unwrap().port().try_into().unwrap();
            let mut input = io::BufReader::new(io::stdin());
            let initialize = read_control_request(&mut input, INITIALIZE);
            let params: Initialize = serde_json::from_value(initialize["params"].clone()).unwrap();
            let authorization: Arc<str> = format!("Bearer {}", params.module_bearer).into();
            let params = Arc::new(params);
            let mut manifest: serde_json::Value = serde_json::from_str(MANIFEST).unwrap();
            let catalog_calls = std::env::var_os(CATALOG_CALLS);
            let race_model = std::env::var(CATALOG_RACE_MODEL).ok();
            let model = race_model.clone().or_else(|| std::env::var(AERO_CATALOG_MODEL).ok());
            let owner = if model.is_some() { "aero" } else { "data" };
            manifest["id"] = owner.into();
            if catalog_calls.is_some() {
                use serde_json::json;
                if std::env::var_os(AERO_CATALOG_MODEL).is_some() {
                    manifest["contributions"].as_array_mut().unwrap().push(
                        json!({"type":"settings_section","section":"aero_profiles"}),
                    );
                }
                manifest["contributions"].as_array_mut().unwrap().extend([
                    json!({"type":"catalog"}),
                    json!({"type":"hook","phase":"project_catalog"}),
                    json!({"type":"inference_backend","id":"fixture","responses":"/inference","compact":"/inference"}),
                ]);
            }
            let initialized = Initialized {
                manifest: ModuleManifest::from_json(manifest.to_string().as_bytes()).unwrap(),
                data_port: Some(data_port),
            };
            write_response(
                &mut output,
                &initialize["id"],
                &initialized.with_capabilities(if owner == "aero" {
                    &[("lifecycle", 1), ("aero_catalog", 1), ("aero_history", 1)]
                } else {
                    &[("lifecycle", 1)]
                }).to_string(),
            );
            let close_control = Arc::new(Notify::new());
            let mut output = Some(output);
            if let Some(path) = catalog_calls {
                use serde_json::json;
                use std::io::Read as _;

                let mut output = output.take().unwrap();
                tokio::task::spawn_blocking(move || {
                    let mut calls = std::fs::File::create(path).unwrap();
                    let mut held = race_model.as_ref().map(|_| {
                        let request = read_control_request(&mut input, HookPhase::ProjectCatalog.method());
                        calls.write_all(b"p").unwrap();
                        (request, sideband())
                    });
                    let mut projection = json!({"status":"claimed","value":{
                        "hide":[],"add":[{"id":model.as_deref().unwrap_or("fixture/inference"),
                        "owner":owner,"model":{"display_name":"Fixture backend"},"family_id":"fixture",
                        "source_ids":["demo/model"],"backend_route_id":"fixture"}]}});
                    loop {
                        let request = read_control_message(&mut input);
                        if request["method"] == "$/cancelRequest"
                            && let Some((cancelled, mut gate)) = held.take()
                        {
                            assert_eq!(request["params"]["id"], cancelled["id"]);
                            let mut release = [0];
                            gate.read_exact(&mut release).unwrap();
                            assert_eq!(release, [b'r']);
                            continue;
                        }
                        assert_eq!(request["method"], HookPhase::ProjectCatalog.method());
                        calls.write_all(b"p").unwrap();
                        if owner == "aero" && race_model.is_none() {
                            let profile = &request["params"]["input"]["own_settings"][0];
                            projection["value"]["add"][0]["source_ids"] =
                                json!([profile["planner"]["model"], profile["executor"]["model"]]);
                        }
                        write_response(&mut output, &request["id"], &projection.to_string());
                        if let Some((request, mut gate)) = held.take() {
                            let mut release = [0];
                            gate.read_exact(&mut release).unwrap();
                            assert_eq!(release, [b'r']);
                            write_response(&mut output, &request["id"],
                                r#"{"status":"claimed","value":{"hide":[],"add":[]}}"#);
                        }
                    }
                });
            }
            let mut requests = JoinSet::new();
            loop {
                tokio::select! {
                    _ = close_control.notified(), if output.is_some() => drop(output.take()),
                    client = listener.accept() => {
                        requests.spawn(serve(
                            client.unwrap().0,
                            authorization.clone(),
                            close_control.clone(),
                            params.clone(),
                        ));
                    }
                    Some(result) = requests.join_next() => result.unwrap(),
                }
            }
        });
}

fn fields<'a>(head: &'a [u8], name: &str) -> Vec<&'a [u8]> {
    head.split(|&byte| byte == b'\n')
        .skip(1)
        .filter_map(|line| {
            let colon = line.iter().position(|&byte| byte == b':')?;
            line[..colon]
                .eq_ignore_ascii_case(name.as_bytes())
                .then(|| line[colon + 1..].trim_ascii())
        })
        .collect()
}

async fn serve(
    socket: TcpStream,
    authorization: Arc<str>,
    close_control: Arc<Notify>,
    params: Arc<Initialize>,
) {
    let mut socket = BufReader::new(socket);
    let head = read_head(&mut socket).await.unwrap();
    if fields(&head, "authorization") != [authorization.as_bytes()] {
        socket
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        return;
    }
    let target = head.split(|&byte| byte == b' ').nth(1).unwrap();
    let path = target.split(|&byte| byte == b'?').next().unwrap();
    match path {
        b"/probe" => {
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            return;
        }
        b"/drop" => return,
        b"/redirect" => {
            socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: https://example.invalid/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            return;
        }
        b"/framing" => {
            let response: &[u8] = match target {
                b"/framing?te-cl" => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 2\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                b"/framing?te-chain" => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                b"/framing?conflicting-cl" => b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 5\r\n\r\nhello",
                _ => panic!("unexpected framing fixture"),
            };
            socket.write_all(response).await.unwrap();
            return;
        }
        _ => {}
    }

    let mut side = TcpStream::connect(std::env::var(SIDEBAND).unwrap())
        .await
        .unwrap();
    side.write_all(&head).await.unwrap();
    match path {
        b"/callback" | b"/management-callback" | b"/inference" => {
            let mut target = target;
            if path == b"/inference" {
                let [length]: [_; 1] = fields(&head, "content-length").try_into().unwrap();
                let mut body = vec![0; std::str::from_utf8(length).unwrap().parse().unwrap()];
                socket.read_exact(&mut body).await.unwrap();
                if serde_json::from_slice::<serde_json::Value>(&body).unwrap()["body"]["stream"]
                    == false
                {
                    target = b"/inference?buffered";
                }
            }
            callbacks::child(socket, side, target, &head, &params).await;
            return;
        }
        b"/items/%61" => {
            let mut bytes = [0; 6];
            socket.read_exact(&mut bytes[..2]).await.unwrap();
            side.write_all(&bytes[..2]).await.unwrap();
            socket.read_exact(&mut bytes[2..]).await.unwrap();
            socket.write_all(
                b"HTTP/1.1 201 Created\r\nContent-Length: 6\r\nContent-Type: application/octet-stream\r\n\
                  Content-Encoding: fixture-encoding\r\n\
                  X-Reply: first\r\nX-Reply: \x80\r\nConnection: close, X-Internal\r\nConnection: X-Another\r\n\
                  X-Internal: hidden\r\nX-Another: hidden\r\nProxy-Authenticate: hidden\r\n\
                  Set-Cookie: module=1\r\nAccess-Control-Allow-Origin: *\r\n\
                  Content-Security-Policy: frame-ancestors *\r\nX-Frame-Options: ALLOWALL\r\nX-Content-Type-Options: off\r\n\r\n",
            ).await.unwrap();
            socket.write_all(&bytes).await.unwrap();
            return;
        }
        b"/sse" => {
            socket.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nTrailer: X-Final\r\n\r\n").await.unwrap();
            socket.write_all(FIRST_EVENT).await.unwrap();
        }
        b"/truncated" => {
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nshort",
                )
                .await
                .unwrap();
        }
        b"/upload" => {
            let mut first = [0];
            socket.read_exact(&mut first).await.unwrap();
            side.write_all(&first).await.unwrap();
            if target == b"/upload?blocked" {
                pending::<()>().await;
            }
        }
        b"/wait" => {}
        _ => panic!("undeclared private request"),
    }

    tokio::select! {
        eof = socket.read_u8() => {
            assert_eq!(eof.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            side.write_all(b"x").await.unwrap();
        }
        gate = side.read_u8(), if matches!(path, b"/sse" | b"/truncated") => {
            let gate = gate.unwrap();
            if target == b"/sse?old" {
                assert_eq!(gate, b'c');
                close_control.notify_one();
                pending::<()>().await;
            }
            assert_eq!(gate, b'r');
            if path == b"/sse" {
                if target == b"/sse?slow" {
                    let mut chunk = format!("{LARGE_CHUNK:x}\r\n").into_bytes();
                    chunk.resize(chunk.len() + LARGE_CHUNK, b'x');
                    chunk.extend_from_slice(b"\r\n");
                    for index in 0..SLOW_RESPONSE_BYTES / LARGE_CHUNK {
                        socket.write_all(&chunk).await.unwrap();
                        if index == 0 {
                            side.write_all(b"w").await.unwrap();
                        }
                    }
                    side.write_all(b"d").await.unwrap();
                }
                socket.write_all(LAST_EVENT).await.unwrap();
            }
        }
    }
}

async fn start(
    server: &ServerHandle,
    root: &Path,
    generation: u64,
) -> (ModuleProcess, TcpListener) {
    let (command, side) = fixture_with_sideband("data").await;
    (publish(server, root, generation, command).await, side)
}

async fn publish(
    server: &ServerHandle,
    root: &Path,
    generation: u64,
    command: Command,
) -> ModuleProcess {
    let (process, manifest) = ModuleProcess::start(
        command,
        root,
        Handlers::default(),
        budget(),
        server.state.backend.modules.registry.callbacks.get(),
    )
    .await
    .unwrap();
    server
        .state
        .backend
        .modules
        .registry
        .publish_for_test(
            manifest,
            generation,
            &process,
            server.local_addr().port(),
            server.state.backend.gateway_key.len(),
        )
        .unwrap();
    process
}

fn public_request(
    server: &ServerHandle,
    method: &str,
    target: &str,
    headers: &[&str],
    body: &[u8],
) -> Vec<u8> {
    let session = format!("X-EMP-Session: {}", server.session_token());
    let mut headers = headers.to_vec();
    headers.push(&session);
    request(
        server.local_addr().port(),
        method,
        &format!("{PREFIX}{target}"),
        &headers,
        body,
    )
}

async fn send(server: &ServerHandle, wire: &[u8]) -> BufReader<TcpStream> {
    let mut socket = TcpStream::connect(server.local_addr()).await.unwrap();
    socket.write_all(wire).await.unwrap();
    BufReader::new(socket)
}

#[test]
fn data_channel_preserves_body_and_header_bytes_across_the_trust_boundary() {
    with_registry_server(async |server, root| {
        let (process, side) = start(server, root, 1).await;
        timeout(budget(), async {
            let target = "/items/%61?q=%2B+&q=%26";
            for (headers, status) in [
                (vec!["Transfer-Encoding: chunked"], 400),
                (vec!["Content-Length: 2", "Content-Length: 2"], 400),
                (vec!["Content-Length: 5242881"], 413),
            ] {
                let wire = public_request(server, "PUT", target, &headers, b"");
                assert_wire(server.local_addr(), &wire, false, status).await;
            }
            let origin = format!("Origin: http://localhost:{}", server.local_addr().port());
            let external_request_id = "0123456789abcdef";
            let wire = public_request(
                server,
                "PUT",
                target,
                &[
                    "Content-Length: 6",
                    "X-Duplicate: one",
                    "X-Duplicate: café",
                    "Authorization: Bearer public",
                    "Cookie: client=1",
                    &origin,
                    "Connection: X-Upload-Hop",
                    "Connection: close, X-Extra-Hop",
                    "X-Upload-Hop: hidden",
                    "X-Extra-Hop: hidden",
                    "Proxy-Authorization: hidden",
                    "TE: trailers",
                    "Trailer: X-Client-Trailer",
                    "X-EMP-Route-ID: forged",
                    "X-EMP-Peer-IP: 192.0.2.1",
                    "X-EMP-Caller-ID: forged",
                    &format!("X-EMP-Request-ID: {external_request_id}"),
                    "X-Forwarded-For: 192.0.2.2",
                    "Forwarded: for=192.0.2.3",
                    "X-Aero-Caller-Key: forged",
                    "X-Aero-Caller-Id: forged",
                ],
                b"\0\xff",
            );
            let mut client = send(server, &wire).await;
            let mut side = BufReader::new(accept_sideband(&side).await);
            let head = read_head(&mut side).await.unwrap();
            assert!(head.starts_with(b"PUT /items/%61?q=%2B+&q=%26 HTTP/1.1\r\n"));
            let endpoint = process.data_endpoint.as_ref().unwrap();
            let private_host = format!("127.0.0.1:{}", endpoint.port);
            assert_eq!(fields(&head, "host"), [private_host.as_bytes()]);
            assert!(fields(&head, "authorization") == [endpoint.authorization.as_bytes()]);
            assert_eq!(fields(&head, ROUTE_ID_HEADER), [b"echo".as_slice()]);
            assert_eq!(
                fields(&head, "x-duplicate"),
                [b"one".as_slice(), "café".as_bytes()]
            );
            for name in [
                "x-emp-session",
                "cookie",
                "origin",
                "x-upload-hop",
                "x-extra-hop",
                "te",
                "trailer",
                "proxy-authorization",
                "x-emp-peer-ip",
                "x-emp-caller-id",
                "x-forwarded-for",
                "forwarded",
                "x-aero-caller-key",
                "x-aero-caller-id",
            ] {
                assert!(fields(&head, name).is_empty(), "{name}");
            }
            let request_ids = fields(&head, "x-emp-request-id");
            assert_eq!(request_ids.len(), 1);
            assert_eq!(request_ids[0].len(), 16);
            assert!(request_ids[0].iter().all(u8::is_ascii_hexdigit));
            assert_ne!(request_ids[0], external_request_id.as_bytes());
            let module_request_id = request_ids[0];
            assert_eq!(fields(&head, "connection"), [b"close".as_slice()]);
            let mut received = [0; 2];
            side.read_exact(&mut received).await.unwrap();
            assert_eq!(&received, b"\0\xff");
            client.write_all(b"\r\n\x80\x01").await.unwrap();
            let head = read_head(&mut client).await.unwrap();
            assert_status(&head, 201);
            assert_eq!(
                fields(&head, "content-encoding"),
                [b"fixture-encoding".as_slice()]
            );
            assert_eq!(
                fields(&head, "x-reply"),
                [b"first".as_slice(), b"\x80".as_slice()]
            );
            assert_eq!(
                fields(&head, "content-security-policy"),
                [b"frame-ancestors 'none'".as_slice()]
            );
            assert_eq!(fields(&head, "x-frame-options"), [b"DENY".as_slice()]);
            assert_eq!(
                fields(&head, "x-content-type-options"),
                [b"nosniff".as_slice()]
            );
            for name in [
                "x-internal",
                "x-another",
                "proxy-authenticate",
                "set-cookie",
                "access-control-allow-origin",
            ] {
                assert!(fields(&head, name).is_empty(), "{name}");
            }
            let mut reply = Vec::new();
            client.read_to_end(&mut reply).await.unwrap();
            assert_eq!(reply, b"\0\xff\r\n\x80\x01");
            wait_for(
                &Deadline::after(test_timeout(Duration::from_secs(5))),
                || {
                    let journal = flushed_journal(root, &server.state);
                    let Some(observation) = journal.iter().find(|entry| {
                        entry["event"] == "http_request_completed"
                            && entry["fields"]["method"] == "PUT"
                            && entry["fields"]["status"] == 201
                    }) else {
                        return false;
                    };
                    assert_eq!(
                        module_request_id,
                        observation["fields"]["request_id"]
                            .as_str()
                            .unwrap()
                            .as_bytes()
                    );
                    true
                },
            );
        })
        .await
        .unwrap();
        process.stop().await.unwrap();
    });
}

async fn start_sse(
    server: &ServerHandle,
    side: &TcpListener,
    target: &str,
) -> (BufReader<TcpStream>, BufReader<TcpStream>) {
    let mut client = send(server, &public_request(server, "GET", target, &[], b"")).await;
    let mut side = BufReader::new(accept_sideband(side).await);
    let request = read_head(&mut side).await.unwrap();
    assert!(request.starts_with(format!("GET {target} HTTP/1.1\r\n").as_bytes()));
    assert!(fields(&request, emp_modules::handshake::OPERATION_HEADER).is_empty());
    let reply = read_head(&mut client).await.unwrap();
    assert_status(&reply, 200);
    assert_eq!(
        fields(&reply, "content-type"),
        [b"text/event-stream".as_slice()]
    );
    assert!(fields(&reply, "trailer").is_empty());
    assert_stream_bytes(&mut client, b"data:a\n\n").await;
    (client, side)
}

async fn assert_stream_bytes(client: &mut BufReader<TcpStream>, expected: &[u8]) {
    let mut decoder = ChunkDecoder::default();
    let mut received = Vec::new();
    while received.len() < expected.len() {
        while !decoder.at_chunk_ending() {
            read_chunk_data(client, &mut decoder, &mut received)
                .await
                .unwrap();
            assert!(!decoder.is_finished(), "expected a non-empty HTTP chunk");
        }
        let mut ending = [0; 2];
        client.read_exact(&mut ending).await.unwrap();
        decoder.decode(&mut ending.as_slice()).unwrap();
    }
    assert_eq!(received, expected);
}

async fn finish_sse(mut client: BufReader<TcpStream>, mut side: BufReader<TcpStream>) {
    side.write_all(b"r").await.unwrap();
    assert_stream_bytes(&mut client, b"data:z\n\n").await;
    let mut tail = Vec::new();
    client.read_to_end(&mut tail).await.unwrap();
    assert_eq!(tail, b"0\r\n\r\n");
}

#[test]
fn data_get_holds_its_generation_through_stream_end_or_disconnect() {
    with_registry_server(async |server, root| {
        let (process, side) = start(server, root, 1).await;
        let active = server.state.backend.modules.registry.get("data").unwrap();
        for disconnect in [false, true] {
            let (client, mut held) = start_sse(server, &side, "/sse").await;
            let drain = active.admission.pause(None);
            assert_eq!(drain.wait(Instant::now()), Err("module_busy"));
            drop(drain);
            if disconnect {
                drop(client);
                timeout(budget(), held.read_u8()).await.unwrap().unwrap();
            } else {
                finish_sse(client, held).await;
            }
            let active = active.clone();
            tokio::task::spawn_blocking(move || {
                active
                    .admission
                    .pause(None)
                    .wait(Instant::now() + budget())
                    .unwrap();
            })
            .await
            .unwrap();
        }
        process.stop().await.unwrap();
    });
}

#[test]
fn a_backpressured_response_does_not_block_another_stream() {
    with_registry_server(async |server, root| {
        let (process, side) = start(server, root, 1).await;
        timeout(budget(), async {
            let (mut slow, mut hold) = start_sse(server, &side, "/sse?slow").await;
            hold.write_all(b"r").await.unwrap();
            assert_eq!(hold.read_u8().await.unwrap(), b'w');
            assert!(
                timeout(
                    test_timeout(Duration::from_secs(1)).duration(),
                    hold.read_u8()
                )
                .await
                .is_err(),
                "a paused public reader must backpressure the module producer"
            );
            let (fast, release) = start_sse(server, &side, "/sse?fast").await;
            finish_sse(fast, release).await;
            let mut decoder = ChunkDecoder::default();
            let mut payload = Vec::new();
            while !decoder.is_finished() {
                read_chunk_data(&mut slow, &mut decoder, &mut payload)
                    .await
                    .expect("slow response must include a complete HTTP terminal chunk");
            }
            let padding = payload.iter().take_while(|&&byte| byte == b'x').count();
            assert_eq!(padding, SLOW_RESPONSE_BYTES);
            assert_eq!(&payload[padding..], b"data:z\n\n");
            assert_eq!(slow.read(&mut [0]).await.unwrap(), 0);
            assert_eq!(hold.read_u8().await.unwrap(), b'd');
        })
        .await
        .unwrap();
        process.stop().await.unwrap();
    });
}

#[test]
fn client_disconnect_closes_the_private_upload_and_both_response_phases() {
    with_registry_server(async |server, root| {
        let (process, side) = start(server, root, 1).await;
        timeout(budget(), async {
            for (method, target, headers, body) in [
                ("GET", "/wait", [].as_slice(), b"".as_slice()),
                (
                    "POST",
                    "/upload",
                    ["Content-Length: 2"].as_slice(),
                    b"u".as_slice(),
                ),
            ] {
                let client = send(
                    server,
                    &public_request(server, method, target, headers, body),
                )
                .await;
                let mut event = BufReader::new(accept_sideband(&side).await);
                read_head(&mut event).await.unwrap();
                if !body.is_empty() {
                    assert_eq!(event.read_u8().await.unwrap(), b'u');
                }
                drop(client);
                assert_eq!(event.read_u8().await.unwrap(), b'x');
            }
            let (client, mut event) = start_sse(server, &side, "/sse?disconnect").await;
            drop(client);
            assert_eq!(event.read_u8().await.unwrap(), b'x');
        })
        .await
        .unwrap();
        process.stop().await.unwrap();
    });
}

#[test]
fn losing_control_cancels_only_the_old_generations_requests() {
    with_registry_server(async |server, root| {
        let (old, old_side) = start(server, root, 1).await;
        let new = timeout(budget(), async {
            let (mut old_response, mut old_event) = start_sse(server, &old_side, "/sse?old").await;
            let old_endpoint = old.data_endpoint.as_ref().unwrap();
            let old_port = old_endpoint.port.get();
            let old_address = (Ipv4Addr::LOCALHOST, old_port).into();
            let old_key = old_endpoint.authorization.to_str().unwrap();
            let bearer = format!("Authorization: {old_key}");
            let probe = request(old_port, "GET", "/probe", &[&bearer], b"");
            assert_wire(old_address, &probe, false, 200).await;
            let mut old_waiting =
                send(server, &public_request(server, "GET", "/wait", &[], b"")).await;
            let mut old_waiting_event = BufReader::new(accept_sideband(&old_side).await);
            read_head(&mut old_waiting_event).await.unwrap();

            server.state.backend.modules.registry.revoke("data", 1);
            let (new, new_side) = start(server, root, 2).await;
            let (new_response, new_event) = start_sse(server, &new_side, "/sse?new").await;

            old_event.write_all(b"c").await.unwrap();
            let mut tail = Vec::new();
            old_response.read_to_end(&mut tail).await.unwrap();
            assert!(tail.is_empty());
            assert_status(&read_head(&mut old_waiting).await.unwrap(), 503);
            let mut replay_reply = Vec::new();
            let replay_result = async {
                let mut socket = TcpStream::connect(old_address).await?;
                socket.write_all(&probe).await?;
                socket.read_to_end(&mut replay_reply).await
            }
            .await;
            if let Err(error) = replay_result {
                assert!(
                    matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::BrokenPipe
                    ),
                    "{error}"
                );
            }
            assert!(
                replay_reply.is_empty() || replay_reply.starts_with(b"HTTP/1.1 401 "),
                "the old listener accepted the revoked bearer: {replay_reply:?}"
            );
            assert_eq!(old_event.read(&mut [0]).await.unwrap(), 0);
            let wire = public_request(server, "GET", "/probe", &[], b"");

            let endpoint = new.data_endpoint.as_ref().unwrap();
            let address = (Ipv4Addr::LOCALHOST, endpoint.port.get()).into();
            let replay = request(endpoint.port.get(), "GET", "/probe", &[&bearer], b"");
            assert_wire(address, &replay, false, 401).await;
            finish_sse(new_response, new_event).await;
            assert_wire(server.local_addr(), &wire, false, 200).await;
            new
        })
        .await
        .unwrap();
        old.stop().await.unwrap();
        new.stop().await.unwrap();
        let wire = public_request(server, "GET", "/probe", &[], b"");
        assert_wire(server.local_addr(), &wire, false, 503).await;
    });
}

#[test]
fn leader_exit_invalidates_requests_still_using_the_worker() {
    with_registry_server(async |server, root| {
        let gate = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let (mut command, side) = fixture_with_sideband("data").await;
        command.env(LEADER_EXIT_GATE, gate.local_addr().unwrap().to_string());
        let process = publish(server, root, 1, command).await;
        timeout(budget(), async {
            let mut client = send(server, &public_request(server, "GET", "/wait", &[], b"")).await;
            let mut worker = BufReader::new(accept_sideband(&side).await);
            assert!(
                read_head(&mut worker)
                    .await
                    .unwrap()
                    .starts_with(b"GET /wait ")
            );
            let mut leader = accept_sideband(&gate).await;
            leader.write_all(b"x").await.unwrap();
            assert_status(&read_head(&mut client).await.unwrap(), 503);
            assert_eq!(worker.read(&mut [0]).await.unwrap(), 0);
            assert!(process.stop().await.unwrap().success());
        })
        .await
        .unwrap();
    });
}

#[test]
fn a_reset_backpressured_upload_releases_its_admission_slot() {
    check_backpressured_upload_disconnect(UploadDisconnect::Reset);
}

#[test]
fn a_half_closed_backpressured_upload_releases_its_admission_slot() {
    check_backpressured_upload_disconnect(UploadDisconnect::Fin);
}

enum UploadDisconnect {
    Reset,
    Fin,
}

fn check_backpressured_upload_disconnect(disconnect: UploadDisconnect) {
    with_registry_server(async |server, root| {
        let (process, side) = start(server, root, 1).await;
        let length = 5 * 1024 * 1024;
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(16 * 1024).unwrap();
        let mut client = socket.connect(server.local_addr()).await.unwrap();
        let earliest_upload_expiry = Instant::now() + request_body_timeout(length);
        client
            .write_all(&public_request(
                server,
                "POST",
                "/upload?blocked",
                &[&format!("Content-Length: {length}")],
                b"u",
            ))
            .await
            .unwrap();
        let mut module = BufReader::new(accept_sideband(&side).await);
        timeout(budget(), async {
            read_head(&mut module).await.unwrap();
            assert_eq!(module.read_u8().await.unwrap(), b'u');
        })
        .await
        .unwrap();

        let data = vec![b'u'; length - 2];
        let mut sent = 0;
        assert!(
            timeout(test_timeout(Duration::from_secs(1)).duration(), async {
                while sent < data.len() {
                    sent += client.write(&data[sent..]).await.unwrap();
                }
            })
            .await
            .is_err(),
            "the upload must reach backpressure while the module pauses"
        );
        assert!(sent > 0);
        let admission = &server.state.lifecycle.admission;
        assert_eq!(admission.active_requests(), 1);
        match disconnect {
            UploadDisconnect::Reset => {
                client.set_zero_linger().unwrap();
                drop(client);
            }
            UploadDisconnect::Fin => SockRef::from(&client).shutdown(Shutdown::Write).unwrap(),
        }
        // wait <= remaining / 2 < remaining before the earliest upload expiry, at any scale.
        // A release observed at or after that expiry cannot pass, even if the waiter was delayed.
        let remaining = earliest_upload_expiry.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "the fixture exhausted the upload window"
        );
        let released = admission.quiesce(0, budget().min(remaining / 2)).is_some();
        assert!(
            released && Instant::now() < earliest_upload_expiry,
            "the disconnected upload still holds its admission slot"
        );
        process.stop().await.unwrap();
    });
}

#[test]
fn invalid_private_response_framing_is_rejected_before_public_success() {
    with_registry_server(async |server, root| {
        let (process, _side) = start(server, root, 1).await;
        for query in ["te-cl", "te-chain", "conflicting-cl"] {
            let wire = public_request(server, "GET", &format!("/framing?{query}"), &[], b"");
            let reply = assert_wire(server.local_addr(), &wire, false, 502).await;
            assert_eq!(
                json_body(&reply)["error"]["message"],
                "module data request failed"
            );
        }
        process.stop().await.unwrap();
    });
}

#[test]
fn data_channel_maps_failures_only_before_the_public_head() {
    with_registry_server(async |server, root| {
        let (process, side) = start(server, root, 1).await;
        timeout(budget(), async {
            for path in ["/drop", "/redirect"] {
                let wire = public_request(server, "GET", path, &[], b"");
                assert_wire(server.local_addr(), &wire, false, 502).await;
            }
            let wire = public_request(server, "GET", "/truncated", &[], b"");
            let mut client = send(server, &wire).await;
            let mut side = BufReader::new(accept_sideband(&side).await);
            read_head(&mut side).await.unwrap();
            let head = read_head(&mut client).await.unwrap();
            assert_status(&head, 200);
            assert_eq!(fields(&head, "content-length"), [b"10".as_slice()]);
            let mut body = [0; 5];
            client.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"short");
            side.write_all(b"r").await.unwrap();
            assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        })
        .await
        .unwrap();
        process.stop().await.unwrap();
    });
}
