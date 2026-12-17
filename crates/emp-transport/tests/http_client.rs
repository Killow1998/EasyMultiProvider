use emp_test_support::{Deadline, test_timeout};
use emp_transport::{
    HttpClient, HttpClientConfig, HttpClientPolicy, HttpMethod, HttpTransportErrorKind,
    ProxyPolicy, TimeoutPolicy,
};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, date_time_ymd,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedRequest {
    connection: u64,
    client_port: u16,
    method: String,
    target: String,
    authorization: Option<String>,
    google_api_key: Option<String>,
    proxy_authorization: Option<String>,
    accept_encoding: Option<String>,
    oracle_lane: Option<String>,
}

struct TestServer {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    release_streams: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind test server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let address = listener.local_addr().expect("test server address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let release_streams = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let next_connection = Arc::new(AtomicU64::new(1));
        let accept_thread = {
            let requests = Arc::clone(&requests);
            let release_streams = Arc::clone(&release_streams);
            let shutdown = Arc::clone(&shutdown);
            thread::spawn(move || {
                while !shutdown.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            stream
                                .set_nonblocking(true)
                                .expect("nonblocking accepted HTTP stream");
                            stream
                                .set_nonblocking(false)
                                .expect("blocking accepted HTTP stream");
                            let connection = next_connection.fetch_add(1, Ordering::Relaxed);
                            let requests = Arc::clone(&requests);
                            let release_streams = Arc::clone(&release_streams);
                            let shutdown = Arc::clone(&shutdown);
                            thread::spawn(move || {
                                serve_connection(
                                    stream,
                                    peer,
                                    connection,
                                    requests,
                                    release_streams,
                                    shutdown,
                                );
                            });
                        }
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            #[expect(
                                clippy::disallowed_methods,
                                reason = "假上游以固定间隔重试非阻塞 accept，避免空转"
                            )]
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            address,
            requests,
            release_streams,
            shutdown,
            accept_thread: Some(accept_thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}:{}{path}", self.address.ip(), self.address.port())
    }

    fn proxy_url(&self, userinfo: &str) -> String {
        format!(
            "http://{userinfo}@{}:{}",
            self.address.ip(),
            self.address.port()
        )
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn release_streams(&self) {
        self.release_streams.store(true, Ordering::Release);
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.release_streams();
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.accept_thread.take() {
            emp_test_support::join_check(thread, "join test server");
        }
    }
}

struct TlsTestServer {
    address: SocketAddr,
    certificate_der: Vec<u8>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<thread::JoinHandle<()>>,
}

impl TlsTestServer {
    fn start() -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        // Windows and macOS platform verifiers reject a self-signed leaf even
        // when it is supplied as an extra root. Use a real test CA and a
        // separately signed server leaf so every platform exercises the same
        // trust-chain and hostname checks.
        let mut ca_params = CertificateParams::new(Vec::<String>::new())
            .expect("empty CA subject alternative names");
        ca_params.not_before = date_time_ymd(2025, 1, 1);
        ca_params.not_after = date_time_ymd(2030, 1, 1);
        ca_params.distinguished_name = DistinguishedName::new();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "EMP test root");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
        ];
        let ca_key = KeyPair::generate().expect("generate TLS CA key");
        let ca_certificate = ca_params.self_signed(&ca_key).expect("generate TLS CA");
        let issuer = Issuer::new(ca_params, ca_key);

        let mut leaf_params =
            CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("loopback TLS subject alternative names");
        leaf_params.not_before = date_time_ymd(2025, 1, 1);
        leaf_params.not_after = date_time_ymd(2030, 1, 1);
        leaf_params.distinguished_name = DistinguishedName::new();
        leaf_params
            .distinguished_name
            .push(DnType::CommonName, "localhost");
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        leaf_params.use_authority_key_identifier_extension = true;
        let leaf_key = KeyPair::generate().expect("generate TLS leaf key");
        let leaf_certificate = leaf_params
            .signed_by(&leaf_key, &issuer)
            .expect("sign TLS leaf");

        let certificate_der = ca_certificate.der().to_vec();
        let private_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
        let server_config = Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                // Send the complete generated chain so every verifier receives
                // identical issuer material from this synthetic fixture.
                .with_single_cert(
                    vec![leaf_certificate.der().clone(), ca_certificate.der().clone()],
                    private_key,
                )
                .expect("TLS server configuration"),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind TLS server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking TLS listener");
        let address = listener.local_addr().expect("TLS server address");
        let shutdown = Arc::new(AtomicBool::new(false));
        let accept_thread = {
            let shutdown = Arc::clone(&shutdown);
            thread::spawn(move || {
                while !shutdown.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            // Exercise the accepted-socket mode seen on macOS
                            // and Windows even when Linux defaults to blocking.
                            stream
                                .set_nonblocking(true)
                                .expect("nonblocking accepted TLS stream");
                            let config = Arc::clone(&server_config);
                            thread::spawn(move || serve_tls_connection(stream, config));
                        }
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            #[expect(
                                clippy::disallowed_methods,
                                reason = "假上游以固定间隔重试非阻塞 accept，避免空转"
                            )]
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            address,
            certificate_der,
            shutdown,
            accept_thread: Some(accept_thread),
        }
    }

    fn url(&self, host: &str) -> String {
        format!("https://{host}:{}/", self.address.port())
    }
}

impl Drop for TlsTestServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.accept_thread.take() {
            emp_test_support::join_check(thread, "join TLS server");
        }
    }
}

fn serve_tls_connection(stream: TcpStream, config: Arc<ServerConfig>) {
    // The listener is nonblocking, and accepted sockets can inherit that mode.
    // The TLS fixture uses blocking reads and writes on its own worker thread.
    stream
        .set_nonblocking(false)
        .expect("blocking accepted TLS stream");
    let connection = ServerConnection::new(config).expect("TLS server connection");
    let mut stream = BufReader::new(StreamOwned::new(connection, stream));
    let mut request_line = String::new();
    match stream.read_line(&mut request_line) {
        Ok(0) => return,
        Err(error) => {
            eprintln!("TLS fixture could not read request: {error:?}");
            return;
        }
        Ok(_) => {}
    }
    let mut content_length = 0;
    loop {
        let mut header = String::new();
        match stream.read_line(&mut header) {
            Ok(0) | Err(_) => return,
            Ok(_) if header == "\r\n" => break,
            Ok(_) => {
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse::<usize>().unwrap_or(0);
                }
            }
        }
    }
    let mut body = vec![0_u8; content_length];
    if stream.read_exact(&mut body).is_err() {
        return;
    }
    let stream = stream.get_mut();
    if stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
        .is_err()
    {
        return;
    }
    stream.conn.send_close_notify();
    let _ = stream.flush();
}

fn serve_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    connection: u64,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    release_streams: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) {
    loop {
        let Some((head, _body)) = read_request(&stream, &shutdown, || {}) else {
            return;
        };
        let text = String::from_utf8(head).expect("HTTP request is ASCII");
        let mut lines = text.split("\r\n");
        let mut request_line = lines.next().expect("request line").split_whitespace();
        let method = request_line.next().unwrap_or_default().to_owned();
        let target = request_line.next().unwrap_or_default().to_owned();
        let mut authorization = None;
        let mut google_api_key = None;
        let mut proxy_authorization = None;
        let mut accept_encoding = None;
        let mut oracle_lane = None;
        let mut redirect_to = None;
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            match name.trim().to_ascii_lowercase().as_str() {
                "authorization" => authorization = Some(value.trim().to_owned()),
                "x-goog-api-key" => google_api_key = Some(value.trim().to_owned()),
                "proxy-authorization" => proxy_authorization = Some(value.trim().to_owned()),
                "accept-encoding" => accept_encoding = Some(value.trim().to_owned()),
                "x-oracle-lane" => oracle_lane = Some(value.trim().to_owned()),
                "x-test-redirect-to" => redirect_to = Some(value.trim().to_owned()),
                _ => {}
            }
        }
        requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(RecordedRequest {
                connection,
                client_port: peer.port(),
                method,
                target: target.clone(),
                authorization,
                google_api_key,
                proxy_authorization,
                accept_encoding,
                oracle_lane,
            });

        if target.ends_with("/drop") {
            return;
        }
        if target.ends_with("/redirect") {
            if stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /unexpected\r\nContent-Length: 0\r\n\r\n",
                )
                .is_err()
            {
                return;
            }
            continue;
        }
        if target.ends_with("/redirect-to") {
            let location = redirect_to.as_deref().unwrap_or("/unexpected");
            if write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
            )
            .is_err()
            {
                return;
            }
            continue;
        }
        if target.ends_with("/status-307") {
            let body = b"retry elsewhere";
            if stream
                .write_all(
                    format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: /voice-temporarily-unavailable\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .and_then(|_| stream.write_all(body))
                .is_err()
            {
                return;
            }
            continue;
        }
        let stall_headers = target.ends_with("/stall-headers");
        if target.ends_with("/stream") || target.ends_with("/stall") || stall_headers {
            if !stall_headers
                && stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n")
                    .is_err()
            {
                return;
            }
            if target.ends_with("/stream") && stream.write_all(b"data: first\n\n").is_err() {
                return;
            }
            let _ = stream.flush();
            while !release_streams.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "流式响应替身按固定间隔检查释放和停止标志"
                )]
                thread::sleep(Duration::from_millis(2));
            }
            let _ = stream.write_all(&vec![b'x'; 100_000 - 13]);
            let _ = stream.flush();
            return;
        }
        if stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
            .is_err()
        {
            return;
        }
        let _ = stream.flush();
    }
}

const IDLE_POLL: Duration = Duration::from_millis(50);

fn read_request(
    stream: &TcpStream,
    shutdown: &AtomicBool,
    first_read: impl FnOnce(),
) -> Option<(Vec<u8>, Vec<u8>)> {
    let interval = test_timeout(IDLE_POLL);
    let mut buffer = [0_u8; 4096];
    let count = loop {
        match Deadline::after(interval).io(stream).read(&mut buffer) {
            Ok(0) => return None,
            Ok(count) => break count,
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                    && !shutdown.load(Ordering::Acquire) => {}
            Err(_) => return None,
        }
    };
    let mut stream = Deadline::after(test_timeout(Duration::from_secs(5))).io(stream);
    let mut received = buffer[..count].to_vec();
    first_read();
    let header_end = loop {
        if let Some(position) = received.windows(4).position(|part| part == b"\r\n\r\n") {
            break position + 4;
        }
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(count) => received.extend_from_slice(&buffer[..count]),
            Err(_) => return None,
        }
    };
    let content_length = String::from_utf8_lossy(&received[..header_end])
        .split("\r\n")
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while received.len() < header_end + content_length {
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(count) => received.extend_from_slice(&buffer[..count]),
            Err(_) => return None,
        }
    }
    let body = received[header_end..header_end + content_length].to_vec();
    received.truncate(header_end);
    Some((received, body))
}

#[tokio::test]
async fn request_header_can_straddle_the_idle_shutdown_poll() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client.set_nodelay(true).unwrap();
    let (stream, _) = listener.accept().unwrap();
    let (started, ready) = tokio::sync::oneshot::channel();
    let request = tokio::task::spawn_blocking(move || {
        read_request(&stream, &AtomicBool::new(false), || {
            started.send(tokio::time::Instant::now()).unwrap();
        })
    });

    client.write_all(b"POST /split HTTP/1.1\r\nCont").unwrap();
    let consumed = ready.await.unwrap();
    tokio::time::sleep_until(
        consumed + test_timeout(IDLE_POLL + Duration::from_millis(10)).duration(),
    )
    .await;
    client.write_all(b"ent-Length: 2\r\n\r\nOK").unwrap();
    let (head, body) = request.await.unwrap().expect("complete split HTTP request");
    assert_eq!(head, b"POST /split HTTP/1.1\r\nContent-Length: 2\r\n\r\n");
    assert_eq!(body, b"OK");
}

fn headers(authorization: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("Authorization".to_owned(), authorization.to_owned())])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_responses_reuse_connections_without_sharing_authorization() {
    for through_proxy in [false, true] {
        let server = TestServer::start();
        let proxy = if through_proxy {
            ProxyPolicy::explicit(Some(server.proxy_url("user%40test:pass%3Aword")))
        } else {
            ProxyPolicy::default()
        };
        let client = HttpClient::new(HttpClientPolicy::new(proxy, TimeoutPolicy::default()))
            .expect("HTTP client");
        let url = if through_proxy {
            "http://origin.test/resource".to_owned()
        } else {
            server.url("/complete")
        };
        let deadline = Deadline::after(test_timeout(Duration::from_secs(2)));
        let mut sent = 0usize;
        loop {
            let authorization = if sent.is_multiple_of(2) {
                "Bearer first"
            } else {
                "Bearer second"
            };
            tokio::time::timeout(deadline.remaining(), async {
                let response = client
                    .open(HttpMethod::Get, &url, headers(authorization), None, false)
                    .await
                    .expect("complete response");
                assert_eq!(response.status(), 200);
                assert_eq!(response.read_all().await.expect("complete body"), b"OK");
            })
            .await
            .expect("complete response before connection reuse deadline");
            sent += 1;
            let requests = server.requests();
            assert_eq!(requests.len(), sent, "a completed GET must not be replayed");
            let last = requests.last().unwrap();
            assert_eq!(last.authorization.as_deref(), Some(authorization));
            assert_eq!(
                last.proxy_authorization.as_deref(),
                through_proxy.then_some("Basic dXNlckB0ZXN0OnBhc3M6d29yZA==")
            );
            assert_eq!(
                last.accept_encoding.as_deref(),
                Some("gzip, br, zstd, deflate")
            );
            if requests.windows(2).any(|pair| {
                pair[0].connection == pair[1].connection
                    && pair[0].client_port == pair[1].client_port
            }) {
                deadline.accept((), "reusable HTTP connection").unwrap();
                break;
            }
            assert!(
                !deadline.is_expired(),
                "completed responses never returned a reusable connection (proxy={through_proxy})"
            );
            // Returning a fully read body to the pool is asynchronous. Observe
            // actual reuse rather than requiring the very next GET to reuse it.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redirects_and_dropped_posts_are_never_replayed() {
    let server = TestServer::start();
    let client = HttpClient::new(HttpClientPolicy::default()).expect("HTTP client");
    let dropped = client
        .open(
            HttpMethod::Post,
            &server.url("/drop"),
            BTreeMap::new(),
            Some(b"one request".to_vec()),
            false,
        )
        .await
        .expect_err("dropped request must fail");
    assert_eq!(dropped.kind(), HttpTransportErrorKind::Network);
    let redirect = client
        .open(
            HttpMethod::Get,
            &server.url("/redirect"),
            headers("Bearer private"),
            None,
            false,
        )
        .await
        .expect_err("redirect must fail");
    assert_eq!(redirect.kind(), HttpTransportErrorKind::RedirectDisabled);
    let requests = server.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.target.as_str())
            .collect::<Vec<_>>(),
        ["/drop", "/redirect"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn followed_redirects_stay_on_the_initial_origin() {
    let server = TestServer::start();
    let client = HttpClient::new(HttpClientPolicy::default()).expect("HTTP client");
    let response = client
        .open_following_redirects(
            HttpMethod::Get,
            &server.url("/redirect"),
            headers("Bearer same-origin"),
            None,
            false,
        )
        .await
        .expect("same-origin redirect");
    assert_eq!(response.status(), 200);
    assert_eq!(response.read_all().await.unwrap(), b"OK");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| { request.authorization.as_deref() == Some("Bearer same-origin") })
    );

    let server = TestServer::start();
    let mut config = HttpClientConfig::default();
    config
        .add_dns_override("other.test", server.address)
        .expect("cross-origin redirect DNS fixture");
    let client = HttpClient::with_config(HttpClientPolicy::default(), config)
        .expect("HTTP client with local DNS override");
    let location = format!("http://other.test:{}/destination", server.address.port());
    let headers = BTreeMap::from([
        ("x-goog-api-key".to_owned(), "private-gemini-key".to_owned()),
        ("x-test-redirect-to".to_owned(), location),
    ]);
    let response = client
        .open_following_redirects(
            HttpMethod::Get,
            &server.url("/redirect-to"),
            headers,
            None,
            false,
        )
        .await
        .expect("cross-origin redirect is returned without following");
    assert_eq!(response.status(), 302);
    response.read_all().await.expect("redirect body");
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "the second origin receives no request");
    assert_eq!(
        requests[0].google_api_key.as_deref(),
        Some("private-gemini-key")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_status_preserves_redirect_response_without_following() {
    let server = TestServer::start();
    let client = HttpClient::new(HttpClientPolicy::default()).expect("HTTP client");
    let response = client
        .open_status(
            HttpMethod::Post,
            &server.url("/status-307"),
            BTreeMap::new(),
            Some(b"offer".to_vec()),
            false,
        )
        .await
        .expect("307 is an upstream response, not a redirect instruction");
    assert_eq!(response.status(), 307);
    assert_eq!(
        response.header("location"),
        Some("/voice-temporarily-unavailable")
    );
    assert_eq!(response.header("content-type"), Some("text/plain"));
    assert_eq!(response.read_all().await.unwrap(), b"retry elsewhere");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, "/status-307");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_arrives_before_eof_and_cancellation_discards_the_connection() {
    let server = TestServer::start();
    let client = HttpClient::new(HttpClientPolicy::default()).expect("HTTP client");
    let mut response = client
        .open(
            HttpMethod::Get,
            &server.url("/stream"),
            BTreeMap::new(),
            None,
            true,
        )
        .await
        .expect("stream response");
    assert_eq!(
        response.next_chunk().await.expect("first stream chunk"),
        Some(b"data: first\n\n".to_vec())
    );
    drop(response);
    let complete = client
        .open(
            HttpMethod::Get,
            &server.url("/complete"),
            BTreeMap::new(),
            None,
            false,
        )
        .await
        .expect("request after cancellation");
    assert_eq!(complete.read_all().await.expect("complete body"), b"OK");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_ne!(requests[0].connection, requests[1].connection);
    server.release_streams();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_event_timeout_is_reported_as_a_read_timeout() {
    let server = TestServer::start();
    let timeout = TimeoutPolicy {
        connect: Duration::from_secs(1),
        first_event: Duration::from_millis(40),
        stream_idle: Duration::from_millis(40),
        non_stream_wall_clock: Duration::from_secs(1),
        cleanup: Duration::from_millis(20),
    };
    let client = HttpClient::new(HttpClientPolicy::new(ProxyPolicy::default(), timeout))
        .expect("HTTP client");
    let mut response = client
        .open(
            HttpMethod::Get,
            &server.url("/stall"),
            BTreeMap::new(),
            None,
            true,
        )
        .await
        .expect("stream headers");
    let error = response
        .next_chunk()
        .await
        .expect_err("first event must time out");
    assert_eq!(error.kind(), HttpTransportErrorKind::ReadTimeout);
    let error = client
        .open(
            HttpMethod::Get,
            &server.url("/stall-headers"),
            BTreeMap::new(),
            None,
            true,
        )
        .await
        .expect_err("headers must time out after connection");
    assert_eq!(error.kind(), HttpTransportErrorKind::ReadTimeout);
    assert!(error.may_have_dispatched());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_stream_body_limit_rejects_before_buffering_the_declared_body() {
    let server = TestServer::start();
    let client = HttpClient::new(HttpClientPolicy::default()).expect("HTTP client");
    let response = client
        .open(
            HttpMethod::Get,
            &server.url("/complete"),
            BTreeMap::new(),
            None,
            false,
        )
        .await
        .expect("complete response");
    let error = response
        .read_limited(1)
        .await
        .expect_err("declared body exceeds limit");
    assert_eq!(error.kind(), HttpTransportErrorKind::ResponseTooLarge);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tls_rejects_untrusted_and_wrong_host_but_accepts_a_trusted_name() {
    let server = TlsTestServer::start();
    let untrusted =
        HttpClient::with_config(HttpClientPolicy::default(), HttpClientConfig::default())
            .expect("untrusted client");
    let error = untrusted
        .open(
            HttpMethod::Get,
            &server.url("127.0.0.1"),
            BTreeMap::new(),
            None,
            false,
        )
        .await
        .expect_err("untrusted certificate must fail");
    assert_eq!(error.kind(), HttpTransportErrorKind::TlsFailure);

    let mut config = HttpClientConfig::default();
    config
        .add_root_certificate_der(&server.certificate_der)
        .expect("test root certificate");
    config
        .use_only_configured_root_certificates()
        .expect("hermetic test trust store");
    config
        .add_dns_override("wrong.test", server.address)
        .expect("wrong-host test DNS override");
    let trusted =
        HttpClient::with_config(HttpClientPolicy::default(), config).expect("trusted client");
    let response = trusted
        .open(
            HttpMethod::Get,
            &server.url("127.0.0.1"),
            BTreeMap::new(),
            None,
            false,
        )
        .await
        .expect("trusted TLS request");
    assert_eq!(response.status(), 200);
    assert_eq!(response.header("content-length"), Some("2"));
    response.finish().await;

    let wrong_host = trusted
        .open(
            HttpMethod::Get,
            &server.url("wrong.test"),
            BTreeMap::new(),
            None,
            false,
        )
        .await
        .expect_err("wrong TLS host must fail");
    assert_eq!(wrong_host.kind(), HttpTransportErrorKind::TlsFailure);
}

#[tokio::test]
async fn refused_proxy_is_distinguished_from_direct_connection_failure_without_secrets() {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    socket
        .bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())
        .unwrap();
    let address = socket.local_addr().unwrap().as_socket().unwrap();
    // Keep the port reserved without listening, so refusal is deterministic.
    let local = format!("http://{address}/private-path?key=secret");
    for (proxy_scheme, target, expected) in [
        (None, local.as_str(), HttpTransportErrorKind::Network),
        (
            Some("http"),
            local.as_str(),
            HttpTransportErrorKind::Network,
        ),
        (
            Some("http"),
            "http://fixture.invalid/private-path?key=secret",
            HttpTransportErrorKind::ProxyUnavailable,
        ),
        (
            Some("http"),
            "https://fixture.invalid/private-path?key=secret",
            HttpTransportErrorKind::ProxyUnavailable,
        ),
        (
            Some("socks5h"),
            "https://fixture.invalid/private-path?key=secret",
            HttpTransportErrorKind::ProxyUnavailable,
        ),
    ] {
        let policy = ProxyPolicy::explicit(
            proxy_scheme
                .map(|scheme| format!("{scheme}://private-user:private-password@{address}")),
        );
        let client =
            HttpClient::new(HttpClientPolicy::new(policy, TimeoutPolicy::default())).unwrap();
        let error = client
            .open(
                HttpMethod::Get,
                target,
                headers("Bearer private-token"),
                None,
                false,
            )
            .await
            .expect_err("closed listener");
        assert_eq!(error.kind(), expected);
        let displayed = format!("{error} {error:?}");
        for secret in [
            "private-user",
            "private-password",
            "private-path",
            "private-token",
            "secret",
            &address.to_string(),
        ] {
            assert!(
                !displayed.contains(secret),
                "diagnostics contain private request data"
            );
        }
    }
}
