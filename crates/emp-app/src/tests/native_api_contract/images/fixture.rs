use super::*;

pub(super) struct ImageUpstream {
    pub(super) address: SocketAddr,
    pub(super) observed: mpsc::Receiver<ObservedNativeRequest>,
    observation: Observation<bool>,
    stop: Arc<AtomicBool>,
}

impl ImageUpstream {
    pub(super) fn start(status: u16) -> Self {
        Self::with_websocket(status, true)
    }

    pub(super) fn with_websocket(status: u16, websocket: bool) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, observed) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let observation = Observation::spawn(move |probe| {
            while !stopped.load(Ordering::Acquire) {
                let (mut socket, _) = match listener.accept() {
                    Ok(socket) => socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        #[expect(
                            clippy::disallowed_methods,
                            reason = "假上游以固定间隔重试非阻塞 accept，避免空转"
                        )]
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                // Exercise inherited nonblocking mode before the fixture's blocking reads.
                socket.set_nonblocking(true).unwrap();
                socket.set_nonblocking(false).unwrap();
                let raw = read_request_head(&mut socket).unwrap();
                let head = parse_request(&raw.head).unwrap();
                if head
                    .header("upgrade")
                    .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
                {
                    if !websocket {
                        socket.write_all(b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                        continue;
                    }
                    let headers = head
                        .headers
                        .lines()
                        .skip(1)
                        .filter_map(|line| line.split_once(':'))
                        .map(|(name, value)| {
                            (name.trim().to_ascii_lowercase(), value.trim().to_owned())
                        })
                        .collect::<BTreeMap<_, _>>();
                    let accept = websocket_accept(&headers["sec-websocket-key"]).unwrap();
                    write!(socket,"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").unwrap();
                    socket.flush().unwrap();
                    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
                    let mut input = deadline.io(&socket);
                    let mut websocket = WebSocketConnection::new(&mut input);
                    while let Ok(Some(text)) =
                        receive_upstream_websocket_text(&mut websocket, &deadline)
                    {
                        let body = serde_json::from_str(&text).unwrap();
                        sender
                            .send(ObservedNativeRequest {
                                path: head.target.to_owned(),
                                headers: headers.clone(),
                                body,
                            })
                            .unwrap();
                        websocket.send_json(&json!({"type":"response.created","response":{"id":"response_fixture","status":"in_progress"}})).unwrap();
                        websocket.send_json(&json!({"type":"response.completed","response":{"id":"response_fixture","object":"response","status":"completed","model":"upstream","output":[]}})).unwrap();
                    }
                    continue;
                }
                let request = finish_native_request(&socket, raw);
                let image = request.path.contains("/images/");
                let streaming = request.body["stream"] == true;
                sender.send(request).unwrap();
                if image && status == 499 {
                    probe.observe(|deadline| {
                        deadline
                            .io(&socket)
                            .read(&mut [0])
                            .is_ok_and(|count| count == 0)
                    });
                    continue;
                }
                let status = if image { status } else { 200 };
                let body = if !image {
                    let value = json!({"id":"response_fixture", "object":"response", "status":"completed", "model":"upstream", "output":[]});
                    if streaming {
                        format!(
                            "data: {}\n\n",
                            json!({"type":"response.completed", "response":value})
                        )
                    } else {
                        value.to_string()
                    }
                } else if status == 200 {
                    json!({"created":1,"data":[{"b64_json":"ZmFrZQ==", "generation_id":"generation_fixture"}],
                        "usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6},"future":{"opaque":true}}).to_string()
                } else {
                    json!({"error":{"type":"usage_limit_reached", "message":"synthetic image limit", "resets_at":2100000000}}).to_string()
                };
                let content_type = if streaming && !image {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                write!(socket,"HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nx-codex-imagegen-request-id: image-request-fixture\r\nx-codex-active-limit: image_gen\r\nx-image-gen-primary-used-percent: 100\r\nRetry-After: 17\r\nSet-Cookie: must-not-forward\r\nConnection: close\r\n\r\n{body}",status_text(status),body.len()).unwrap();
            }
        });
        Self {
            address,
            observed,
            observation,
            stop,
        }
    }

    pub(super) fn base_url(&self) -> String {
        format!("http://{}/backend-api/codex", self.address)
    }
    pub(super) fn next(&self) -> ObservedNativeRequest {
        self.observed.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    pub(super) fn observe_cancellation(
        &self,
        deadline: Deadline,
    ) -> emp_test_support::ObservationResult<bool> {
        self.observation
            .begin(deadline, "image upstream cancellation")
    }
}

impl Drop for ImageUpstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

pub(super) fn image_server(base_url: &str) -> (TempDir, ServerHandle) {
    image_server_with(base_url, "missing-test-codex", |_, _| {})
}

pub(super) fn image_server_with(
    base_url: &str,
    binary: &str,
    configure: impl FnOnce(&Path, &mut Value),
) -> (TempDir, ServerHandle) {
    image_server_with_client(base_url, binary, None, configure)
}

pub(super) fn image_server_with_client(
    base_url: &str,
    binary: &str,
    client: Option<emp_transport::HttpClient>,
    configure: impl FnOnce(&Path, &mut Value),
) -> (TempDir, ServerHandle) {
    let directory = emp_test_support::fixture_dir().unwrap();
    let root = crate::tests::credential_root(&directory);
    let config_path = root.join("config.json");
    let home = root.join("codex");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("auth.json"),
        serde_json::to_vec(&json!({"tokens":{
        "access_token":"native-fixture", "account_id":"native-owner"}}))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        home.join("models.json"),
        serde_json::to_vec(&json!({"models":[{"slug":"gpt-6.1-sol"}]})).unwrap(),
    )
    .unwrap();
    let mut config = json!({"codex_base_url":base_url, "native_catalog_path":home.join("models.json"),
        "providers":[],"models":[],"accounts":[
        {"id":"selected","name":"Selected","prefix":"selected","enabled":true},
        {"id":"other","name":"Other","prefix":"other","enabled":true}]});
    configure(&root, &mut config);
    for index in 0..config["accounts"].as_array().unwrap().len() {
        let id = config["accounts"][index]["id"].as_str().unwrap();
        let path = emp_state::account_auth_path(&config, id, &config_path).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        config["accounts"][index]["auth_file"] = json!(path);
    }
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let host = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let auth = home.join("auth.json");
    let server = match client {
        Some(client) => ServerHandle::start_with_config_options_and_http_client(
            host,
            0,
            &config_path,
            binary,
            auth,
            client,
        ),
        None => ServerHandle::start_with_config_options(host, 0, &config_path, binary, auth),
    }
    .unwrap();
    for account in config["accounts"].as_array().unwrap() {
        let id = account["id"].as_str().unwrap();
        server.state.backend.configuration.vault.write_encrypted_json(Path::new(account["auth_file"].as_str().unwrap()),
            &json!({"tokens":{"access_token":format!("{id}-fixture"),"account_id":format!("{id}-owner")}})).unwrap();
    }
    (directory, server)
}

pub(super) fn select_turn(server: &ServerHandle, model: &str, turn: &str, websocket: bool) {
    select_turn_with_tier(server, model, turn, websocket, None);
}

pub(super) fn select_turn_with_tier(
    server: &ServerHandle,
    model: &str,
    turn: &str,
    websocket: bool,
    tier: Option<&str>,
) {
    let mut body = json!({"model":model,"input":[], "client_metadata":{
        "x-codex-turn-metadata":json!({"turn_id":turn}).to_string()}});
    if let Some(tier) = tier {
        body["service_tier"] = json!(tier);
    }
    if !websocket {
        let response = post(
            server,
            "/v1/responses",
            &serde_json::to_vec(&body).unwrap(),
            &[&session_header(server)],
        );
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        return;
    }
    let mut socket = image_socket(server);
    body["type"] = json!("response.create");
    send_masked_websocket_text(&mut socket, &body);
    loop {
        let event = receive_websocket_json(&mut socket);
        assert_ne!(event["type"], "error", "{event}");
        if event["type"] == "response.completed" {
            break;
        }
    }
}

pub(super) fn image_socket(server: &ServerHandle) -> emp_test_support::DeadlineIo<TcpStream> {
    let mut socket = Deadline::after(test_timeout(Duration::from_secs(5)))
        .io(TcpStream::connect(server.local_addr()).unwrap());
    write!(socket,"GET /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{}\r\n\r\n",server.local_addr().port(),session_header(server)).unwrap();
    let mut handshake = Vec::new();
    while !handshake.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        handshake.push(byte[0]);
    }
    assert!(handshake.starts_with(b"HTTP/1.1 101"));
    socket
}
