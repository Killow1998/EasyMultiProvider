#![cfg(target_os = "linux")]

#[allow(dead_code, reason = "Update tests only use the shared HTTP fixture")]
mod support;

use emp_state::VaultStore;
use emp_test_support::{Deadline, TestBudget, accept_blocking, test_timeout};
use emp_updater::manager::NETWORK_RETRY_BACKOFF;
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::thread;
use std::time::Duration;

static EMP_STARTUP_FIXTURE: Mutex<()> = Mutex::new(());

/// The fake release is always one patch ahead of the version under test.
fn candidate_version() -> String {
    let current = env!("CARGO_PKG_VERSION");
    let (prefix, patch) = current.rsplit_once('.').expect("three-part version");
    format!(
        "{prefix}.{}",
        patch.parse::<u64>().expect("numeric patch") + 1
    )
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn response_body(response: &[u8]) -> &[u8] {
    let separator = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    &response[separator + 4..]
}

fn request(
    port: u16,
    method: &str,
    path: &str,
    session: Option<&str>,
    body: Option<&[u8]>,
) -> Vec<u8> {
    try_request(port, method, path, session, body).expect("connect to EMP")
}

fn try_request(
    port: u16,
    method: &str,
    path: &str,
    session: Option<&str>,
    body: Option<&[u8]>,
) -> std::io::Result<Vec<u8>> {
    try_request_before(
        port,
        method,
        path,
        session,
        body,
        &Deadline::after(test_timeout(Duration::from_secs(10))),
    )
}

fn try_request_before(
    port: u16,
    method: &str,
    path: &str,
    session: Option<&str>,
    body: Option<&[u8]>,
    deadline: &Deadline,
) -> std::io::Result<Vec<u8>> {
    let stream = deadline.connect(([127, 0, 0, 1], port).into())?;
    let mut stream = deadline.io(stream);
    let payload = body.unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
    )?;
    if let Some(session) = session {
        write!(stream, "X-EMP-Session: {session}\r\n")?;
    }
    if body.is_some() {
        write!(
            stream,
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        )?;
    }
    stream.write_all(b"Connection: close\r\n\r\n")?;
    stream.write_all(payload)?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    deadline.accept(response, path)
}

fn update_accepted(
    port: u16,
    session: &str,
    path: &str,
    completion_budget: TestBudget,
) -> Deadline {
    let response = support::http::http_before(
        port,
        "POST",
        path,
        &[
            ("X-EMP-Session", session),
            ("Content-Type", "application/json"),
        ],
        b"{}",
        &Deadline::after(test_timeout(Duration::from_secs(10))),
    );
    let deadline = Deadline::after(completion_budget);
    assert_eq!(response.status, 202, "{path}: {}", response.text());
    deadline
}

#[test]
fn accepted_update_does_not_wait_for_the_connection_to_close() {
    for framing in [
        b"Content-Length: 2\r\n\r\n{}".as_slice(),
        b"Transfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (received, finish) = mpsc::channel();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut stream = Deadline::after(test_timeout(Duration::from_secs(10))).io(stream);
            support::http::read_message(&mut stream, false).expect("read update request");
            stream.write_all(b"HTTP/1.1 202 Accepted\r\n").unwrap();
            stream.write_all(framing).unwrap();
            finish.recv().unwrap();
        });
        let deadline = update_accepted(
            port,
            "fixture",
            "/api/updates/check",
            test_timeout(Duration::from_secs(10)),
        );
        assert!(!deadline.is_expired());
        received.send(()).unwrap();
        server.join().unwrap();
    }
}

/// Exchange the one-use bootstrap token for a management session header.
fn bootstrap_session(port: u16, bootstrap: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to EMP");
    write!(
        stream,
        "POST /api/session HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         X-EMP-Bootstrap: {bootstrap}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    Deadline::after(test_timeout(Duration::from_secs(10)))
        .io(stream)
        .read_to_end(&mut response)
        .unwrap();
    assert_eq!(status(&response), 200, "bootstrap session response");
    let body: serde_json::Value =
        serde_json::from_slice(response_body(&response)).expect("session JSON");
    body["session"].as_str().expect("session token").to_owned()
}

fn create_package(root: &Path) -> Vec<u8> {
    create_package_mode(root, false)
}

fn create_failing_package(root: &Path) -> Vec<u8> {
    create_package_mode(root, true)
}

fn create_package_mode(root: &Path, fail_startup: bool) -> Vec<u8> {
    let stage = root.join("stage");
    let app = stage.join("EMP");
    std::fs::create_dir_all(&app).unwrap();
    let candidate = app.join("EMP");
    let script = if fail_startup {
        r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'EMP {VERSION}\n'; exit 0; fi
exit 17
"#
    } else {
        r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then printf 'EMP {VERSION}\n'; exit 0; fi
printf '%s' "$$" > "$EMP_UPDATE_TEST_PID"
if [ -n "${EMP_UPDATE_READY:-}" ]; then
  job="${EMP_UPDATE_READY%/ready.json}"
  nonce=$(sed -n 's/.*"nonce":"\([^"]*\)".*/\1/p' "$job/plan.json")
  printf '{"version":"{VERSION}","nonce":"%s"}\n' "$nonce" > "$EMP_UPDATE_READY"
fi
exec sleep 90
"#
    };
    std::fs::write(
        &candidate,
        script.replace("{VERSION}", &candidate_version()),
    )
    .unwrap();
    std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
    let archive = root.join("candidate.tar.gz");
    let status = Command::new("tar")
        .args(["-czf"])
        .arg(&archive)
        .args(["-C"])
        .arg(&stage)
        .arg("EMP")
        .status()
        .expect("run tar");
    assert!(status.success());
    std::fs::read(archive).unwrap()
}

fn create_symlink_package(root: &Path) -> Vec<u8> {
    use std::os::unix::fs::symlink;

    let stage = root.join("malicious-stage");
    let app = stage.join("EMP");
    std::fs::create_dir_all(&app).unwrap();
    symlink("/bin/sh", app.join("EMP")).unwrap();
    let archive = root.join("candidate.tar.gz");
    let status = Command::new("tar")
        .args(["-czf"])
        .arg(&archive)
        .args(["-C"])
        .arg(&stage)
        .arg("EMP")
        .status()
        .expect("run tar for symlink fixture");
    assert!(status.success());
    std::fs::read(archive).unwrap()
}

fn release_server(package: Vec<u8>) -> (String, FakeReleaseServer) {
    let digest = format!("{:x}", Sha256::digest(&package));
    release_server_with_mode(package, digest, FakeReleaseMode::Valid)
}

struct FakeReleaseServer {
    ready: mpsc::Sender<()>,
    worker: thread::JoinHandle<()>,
    core_requests: Arc<std::sync::atomic::AtomicUsize>,
    module_requests: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeReleaseServer {
    fn start(&self) {
        self.ready.send(()).expect("start serving the fake release");
    }

    fn join(self) -> thread::Result<()> {
        self.worker.join()
    }
}

#[derive(Clone, Copy, Debug)]
enum FakeReleaseMode {
    Valid,
    InvalidJson,
    ReleaseError,
    TruncatedResponse,
    PackageError,
    TemporaryPackageError,
    MissingModule,
    IncompatibleModule,
    IncompatibleManifest,
    IncompatibleManifestWithFallback,
    PreparedModule,
    TemporaryPreparationErrors,
    ShortManifest,
    PreparationError(PreparationRequest),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreparationRequest {
    Tag,
    Manifest,
}

impl FakeReleaseMode {
    fn preparation_failures(self, request: PreparationRequest) -> usize {
        match self {
            Self::TemporaryPreparationErrors => 1,
            Self::PreparationError(failed) if request == failed => NETWORK_RETRY_BACKOFF.len() + 1,
            _ => 0,
        }
    }

    fn with_retry_backoff(self, budget: TestBudget) -> TestBudget {
        match self {
            Self::ReleaseError
            | Self::TruncatedResponse
            | Self::PackageError
            | Self::PreparationError(_) => {
                budget.with_product_wait(NETWORK_RETRY_BACKOFF.iter().sum())
            }
            Self::TemporaryPackageError => budget
                .with_product_wait(NETWORK_RETRY_BACKOFF[0])
                .with_product_wait(NETWORK_RETRY_BACKOFF[1]),
            Self::ShortManifest => budget.with_product_wait(NETWORK_RETRY_BACKOFF[0]),
            Self::TemporaryPreparationErrors => {
                budget.with_product_wait([NETWORK_RETRY_BACKOFF[0]; 4].iter().sum())
            }
            Self::Valid
            | Self::InvalidJson
            | Self::MissingModule
            | Self::IncompatibleModule
            | Self::IncompatibleManifest
            | Self::IncompatibleManifestWithFallback
            | Self::PreparedModule => budget,
        }
    }

    fn completion_budget(self) -> TestBudget {
        let margin = match self {
            Self::Valid | Self::InvalidJson => 10,
            _ => 3,
        };
        self.with_retry_backoff(test_timeout(Duration::from_secs(margin)))
    }
}

/// An API3 Decision package that re-enters this test binary as the module process.
fn prepared_worker() -> Vec<u8> {
    let executable = std::env::current_exe().unwrap();
    let executable = shlex::try_quote(executable.to_str().unwrap()).unwrap();
    format!(
        "#!/bin/sh\nEMP_TEST_CONFIRM_MODULE=decision exec {executable} --exact startup_commit::candidate_process --nocapture 3>&1 1>&2\n"
    )
    .into_bytes()
}

fn release_server_with_mode(
    package: Vec<u8>,
    digest: String,
    mode: FakeReleaseMode,
) -> (String, FakeReleaseServer) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let name = if cfg!(target_arch = "aarch64") {
        "EMP-linux-arm64.tar.gz"
    } else {
        "EMP-linux-x86_64.tar.gz"
    };
    let version = candidate_version();
    let asset_url = format!("{base}/releases/download/v{version}/{name}");
    let manifest_name = emp_updater::release::MODULE_COMPAT;
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let module = emp_updater::release::api3_asset("decision", os, arch);
    let module_worker = if matches!(
        mode,
        FakeReleaseMode::PreparedModule
            | FakeReleaseMode::IncompatibleManifestWithFallback
            | FakeReleaseMode::TemporaryPreparationErrors
            | FakeReleaseMode::ShortManifest
    ) {
        prepared_worker()
    } else {
        b"#!/bin/sh\nprintf 'invalid handshake\\n'\n".to_vec()
    };
    let publishes_module = matches!(
        mode,
        FakeReleaseMode::IncompatibleModule
            | FakeReleaseMode::IncompatibleManifestWithFallback
            | FakeReleaseMode::PreparedModule
            | FakeReleaseMode::TemporaryPreparationErrors
            | FakeReleaseMode::ShortManifest
    );
    let capabilities: std::collections::BTreeMap<_, _> =
        emp_modules::handshake::required_capabilities("decision")
            .iter()
            .copied()
            .collect();
    let records: Vec<_> = publishes_module
        .then(|| {
            serde_json::json!({
                "id":"decision", "module_version":emp_mod_decision_api3::VERSION,
                "host_api":{"major":3,"min_minor":0}, "capabilities":capabilities,
                "os":os, "arch":arch, "name":module, "size":module_worker.len(),
                "sha256":format!("{:x}", Sha256::digest(&module_worker)),
            })
        })
        .into_iter()
        .collect();
    let tag = format!("v{version}");
    let module_tag = format!("emp-mod-decision-api3-v{}", emp_mod_decision_api3::VERSION);
    let manifest = serde_json::json!({
        "schema":1, "release_tag":tag, "assets":[],
        "core_host_apis":[{"major":3,"minor":0}]
    })
    .to_string();
    let module_manifest = serde_json::json!({
        "schema":1, "release_tag":module_tag, "assets":records
    })
    .to_string();
    let fixture_asset = |tag: &str, name: &str, bytes: &[u8]| {
        serde_json::json!({
            "name":name, "digest":format!("sha256:{:x}", Sha256::digest(bytes)), "size":bytes.len(),
            "browser_download_url":format!("{base}/releases/download/{tag}/{name}"),
        })
    };
    let metadata = serde_json::json!({
        "tag_name":tag, "draft":false, "prerelease":false,
        "assets":[
            {"name":name,"digest":format!("sha256:{digest}"),"size":package.len(),"browser_download_url":asset_url},
            fixture_asset(&tag, manifest_name, manifest.as_bytes()),
        ]
    });
    let rejected_tag = "emp-mod-decision-api3-v99.0.0";
    let rejected_manifest = serde_json::json!({
        "schema":1, "release_tag":rejected_tag,
        "assets":[{
            "id":"decision", "module_version":"99.0.0",
            "host_api":{"major":3,"min_minor":42}, "capabilities":capabilities,
            "os":os, "arch":arch, "name":module, "size":module_worker.len(),
            "sha256":format!("{:x}", Sha256::digest(&module_worker)),
        }]
    })
    .to_string();
    let mut releases = vec![metadata.clone()];
    if matches!(
        mode,
        FakeReleaseMode::IncompatibleManifest | FakeReleaseMode::IncompatibleManifestWithFallback
    ) {
        releases.push(serde_json::json!({
            "tag_name":rejected_tag, "draft":false, "prerelease":false,
            "assets":[
                fixture_asset(rejected_tag, manifest_name, rejected_manifest.as_bytes()),
                fixture_asset(rejected_tag, &module, &module_worker),
            ]
        }));
    }
    if publishes_module {
        releases.push(serde_json::json!({
            "tag_name":module_tag, "draft":false, "prerelease":false,
            "assets":[
                fixture_asset(&module_tag, manifest_name, module_manifest.as_bytes()),
                fixture_asset(&module_tag, &module, &module_worker),
            ]
        }));
    }
    let list = serde_json::to_string(&releases).unwrap();
    let metadata = metadata.to_string().into_bytes();
    let api_redirect = format!("{base}/api/latest");
    let artifact_redirect = format!("{base}/assets/{name}");
    let (ready, started) = mpsc::channel();
    let core_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_core = Arc::clone(&core_requests);
    let module_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_module = Arc::clone(&module_requests);
    let worker = thread::spawn(move || {
        if started.recv().is_err() {
            return;
        }
        let margin = match mode {
            FakeReleaseMode::ReleaseError | FakeReleaseMode::PackageError => 13,
            FakeReleaseMode::TemporaryPackageError => 19,
            _ => 20,
        };
        let fixture_budget = mode.with_retry_backoff(test_timeout(Duration::from_secs(margin)));
        let deadline = Deadline::after(fixture_budget);
        let mut handled = 0;
        let expected_requests = match mode {
            FakeReleaseMode::InvalidJson => 2,
            FakeReleaseMode::ReleaseError | FakeReleaseMode::TruncatedResponse => 8,
            FakeReleaseMode::Valid => 6,
            FakeReleaseMode::PackageError => 12,
            FakeReleaseMode::TemporaryPackageError => 10,
            FakeReleaseMode::MissingModule => 5,
            FakeReleaseMode::IncompatibleModule => 7,
            FakeReleaseMode::IncompatibleManifest => 6,
            FakeReleaseMode::IncompatibleManifestWithFallback => 8,
            FakeReleaseMode::PreparedModule => 9,
            FakeReleaseMode::TemporaryPreparationErrors => 13,
            FakeReleaseMode::ShortManifest => 10,
            FakeReleaseMode::PreparationError(PreparationRequest::Tag) => {
                NETWORK_RETRY_BACKOFF.len() + 3
            }
            FakeReleaseMode::PreparationError(PreparationRequest::Manifest) => {
                NETWORK_RETRY_BACKOFF.len() + 4
            }
        };
        let checks_history = !matches!(
            mode,
            FakeReleaseMode::InvalidJson
                | FakeReleaseMode::ReleaseError
                | FakeReleaseMode::TruncatedResponse
        );
        let expected_requests = expected_requests + usize::from(checks_history);
        let mut tags = 0;
        let mut manifests = 0;
        let mut module_lists = 0;
        let mut module_manifests = 0;
        while handled < expected_requests && !deadline.is_expired() {
            let (stream, _) = match accept_blocking(&listener) {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "假上游以固定间隔重试非阻塞 accept，避免空转"
                    )]
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(error) => panic!("fake release accept failed: {error}"),
            };
            let mut stream = deadline.io(stream);
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            loop {
                let count = stream.read(&mut buffer).unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let line = std::str::from_utf8(&request)
                .unwrap()
                .lines()
                .next()
                .unwrap();
            let path = line.split_whitespace().nth(1).unwrap();
            if matches!(
                mode,
                FakeReleaseMode::InvalidJson
                    | FakeReleaseMode::ReleaseError
                    | FakeReleaseMode::TruncatedResponse
            ) {
                eprintln!("{mode:?}: release request {} {path}", handled + 1);
            }
            let unavailable = |stream: &mut dyn Write| {
                stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            };
            if path == "/releases/latest" {
                write!(stream, "HTTP/1.1 302 Found\r\nLocation: {api_redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            } else if path == "/api/latest" || path == format!("/releases/tags/v{version}") {
                if path != "/api/latest" {
                    tags += 1;
                }
                match mode {
                    FakeReleaseMode::InvalidJson => {
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{bad json").unwrap();
                    }
                    FakeReleaseMode::ReleaseError => unavailable(&mut stream),
                    FakeReleaseMode::TruncatedResponse => {
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{").unwrap();
                    }
                    _ if (1..=mode.preparation_failures(PreparationRequest::Tag))
                        .contains(&tags) =>
                    {
                        unavailable(&mut stream)
                    }
                    _ => {
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", metadata.len()).unwrap();
                        stream.write_all(&metadata).unwrap();
                    }
                }
            } else if path == format!("/releases/download/v{version}/{manifest_name}") {
                manifests += 1;
                if manifests <= mode.preparation_failures(PreparationRequest::Manifest) {
                    unavailable(&mut stream);
                } else if matches!(mode, FakeReleaseMode::ShortManifest) && manifests == 1 {
                    let short = &manifest[..manifest.len() / 2];
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{short}", short.len()).unwrap();
                } else {
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{manifest}", manifest.len()).unwrap();
                }
            } else if path.starts_with("/releases?per_page=") {
                module_lists += 1;
                if matches!(mode, FakeReleaseMode::TemporaryPreparationErrors) && module_lists == 2
                {
                    unavailable(&mut stream);
                } else {
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{list}", list.len()).unwrap();
                }
            } else if path == format!("/releases/download/{rejected_tag}/{manifest_name}") {
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rejected_manifest}", rejected_manifest.len()).unwrap();
            } else if path == format!("/releases/download/{module_tag}/{manifest_name}") {
                module_manifests += 1;
                if matches!(mode, FakeReleaseMode::TemporaryPreparationErrors)
                    && module_manifests == 1
                {
                    unavailable(&mut stream);
                } else {
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{module_manifest}", module_manifest.len()).unwrap();
                }
            } else if path == format!("/releases/download/{module_tag}/{module}") {
                observed_module.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", module_worker.len()).unwrap();
                stream.write_all(&module_worker).unwrap();
            } else if path == format!("/releases/download/v{version}/{name}") {
                observed_core.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                write!(stream, "HTTP/1.1 302 Found\r\nLocation: {artifact_redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            } else if path == format!("/assets/{name}") {
                let interrupted = matches!(mode, FakeReleaseMode::TemporaryPackageError);
                let attempt = observed_core.load(std::sync::atomic::Ordering::Relaxed);
                let split = package.len() / 2;
                if matches!(mode, FakeReleaseMode::PackageError) || (interrupted && attempt == 1) {
                    unavailable(&mut stream);
                } else if interrupted && attempt == 3 {
                    let range = format!("range: bytes={split}-");
                    assert!(
                        std::str::from_utf8(&request)
                            .unwrap()
                            .lines()
                            .any(|line| line.eq_ignore_ascii_case(&range))
                    );
                    write!(stream, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {split}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        package.len() - 1, package.len(), package.len() - split).unwrap();
                    stream.write_all(&package[split..]).unwrap();
                } else {
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", package.len()).unwrap();
                    stream.write_all(&package[..split]).unwrap();
                    stream.flush().unwrap();
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "分段发送更新包并固定延迟，模拟慢下载期间的并发请求"
                    )]
                    thread::sleep(Duration::from_millis(800));
                    if !interrupted {
                        stream.write_all(&package[split..]).unwrap();
                    }
                }
            } else {
                write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
            handled += 1;
        }
        assert_eq!(
            handled, expected_requests,
            "release API, redirect and artifact requests"
        );
        listener.set_nonblocking(true).unwrap();
        let extra_deadline = Deadline::after(test_timeout(Duration::from_millis(300)));
        while !extra_deadline.is_expired() {
            match listener.accept() {
                Ok(_) => panic!("duplicate release or package request observed"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "假上游以固定间隔重试非阻塞 accept，避免空转"
                    )]
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("fake release server failed: {error}"),
            }
        }
    });
    (
        base,
        FakeReleaseServer {
            ready,
            worker,
            core_requests,
            module_requests,
        },
    )
}

fn start_emp(
    config: &Path,
    executable: &Path,
    repository: &str,
    api: &str,
    pid_file: &Path,
    fail_worker_ready: bool,
) -> (
    u16,
    String,
    ChildGuard,
    BufReader<std::process::ChildStdout>,
) {
    // Do not let parallel process fixtures probe the developer's Codex/nvm
    // installations through runtime discovery.
    let fixture_home = config.parent().unwrap().join("fixture-home");
    let dpkg = fixture_home.join("dpkg");
    std::fs::create_dir_all(dpkg.join("info")).unwrap();
    std::fs::write(dpkg.join("status"), []).unwrap();
    let fixture_bin = fixture_home.join("bin");
    std::fs::create_dir_all(&fixture_bin).unwrap();
    for utility in ["sed", "sleep"] {
        let executable = [Path::new("/usr/bin"), Path::new("/bin")]
            .into_iter()
            .map(|directory| directory.join(utility))
            .find(|path| path.is_file())
            .unwrap_or_else(|| panic!("system {utility} executable is required"));
        std::os::unix::fs::symlink(executable, fixture_bin.join(utility)).unwrap();
    }
    let mut command = Command::new(executable);
    command
        .args([
            "serve",
            "--config",
            &config.to_string_lossy(),
            "--host",
            "127.0.0.1",
            "--port",
            "0",
        ])
        .env("EMP_UPDATE_TEST_REPOSITORY_URL", repository)
        .env("EMP_UPDATE_TEST_API_URL", api)
        .env("EMP_UPDATE_TEST_PID", pid_file)
        .env("DPKG_ADMINDIR", &dpkg)
        .env("HOME", &fixture_home)
        .env("CODEX_HOME", fixture_home.join(".codex"))
        .env("XDG_CONFIG_HOME", fixture_home.join(".config"))
        .env("XDG_DATA_HOME", fixture_home.join(".local/share"))
        .env("XDG_CACHE_HOME", fixture_home.join(".cache"))
        .env_remove("EASY_MULTI_PROVIDER_CONFIG")
        .env_remove("EASY_MULTI_PROVIDER_MASTER_KEY_FILE")
        .env_remove("EASY_MULTI_PROVIDER_MASTER_KEY")
        .env_remove("EMP_OFFICIAL_MODELS_PATH")
        .env_remove("EMP_UPDATE_READY")
        .env_remove("EMP_UPDATE_RESULT")
        .env_remove("NVM_DIR")
        .env_remove("USERPROFILE")
        .env("PATH", &fixture_bin)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if fail_worker_ready {
        command.env("EMP_UPDATE_TEST_WORKER_FAIL_READY", "1");
    } else {
        command.env_remove("EMP_UPDATE_TEST_WORKER_FAIL_READY");
    }
    let mut process = command.spawn().unwrap_or_else(|error| {
        panic!(
            "start EMP process for test {} at {}: {error}",
            std::thread::current().name().unwrap_or("unnamed"),
            executable.display()
        )
    });
    let mut stdout = BufReader::new(process.stdout.take().unwrap());
    let child = ChildGuard(process);
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let port = line
        .trim_end()
        .strip_prefix("EMP listening on http://127.0.0.1:")
        .and_then(|port| port.parse().ok())
        .unwrap_or_else(|| panic!("unexpected EMP readiness line: {line:?}"));
    assert!(port >= 4300, "fixture management port {port}");
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let expected_config = std::fs::canonicalize(config).unwrap();
    assert_eq!(
        line.trim_end(),
        format!("Configuration file: {}", expected_config.display()),
        "unexpected configuration startup line"
    );
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert!(
        matches!(
            line.trim_end(),
            "Network proxy: environment" | "Network proxy: system" | "Network proxy: direct"
        ),
        "unexpected network startup line: {line:?}"
    );
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let url = line
        .trim_end()
        .strip_prefix("Open in browser: ")
        .unwrap_or_else(|| panic!("unexpected browser startup line: {line:?}"));
    let token = url
        .split_once("bootstrap=")
        .unwrap_or_else(|| panic!("browser URL has no bootstrap token: {url:?}"))
        .1
        .to_owned();
    (port, token, child, stdout)
}

fn body_json(response: &[u8]) -> serde_json::Value {
    serde_json::from_slice(response_body(response)).expect("JSON HTTP response")
}

fn status(response: &[u8]) -> u16 {
    std::str::from_utf8(response)
        .expect("HTTP response is UTF-8")
        .split_whitespace()
        .nth(1)
        .expect("HTTP status")
        .parse()
        .expect("numeric HTTP status")
}

fn wait_for_state(
    port: u16,
    session: &str,
    expected: &str,
    deadline: &Deadline,
) -> serde_json::Value {
    loop {
        let response =
            try_request_before(port, "GET", "/api/updates", Some(session), None, deadline)
                .unwrap_or_else(|error| panic!("waiting for update {expected}: {error}"));
        assert_eq!(status(&response), 200, "update snapshot request");
        let snapshot = body_json(&response);
        if snapshot["state"] == expected {
            return deadline
                .accept(snapshot, format_args!("update {expected}"))
                .expect("update result arrived after deadline");
        }
        assert_ne!(snapshot["state"], "error", "update failed: {snapshot}");
        assert!(
            !deadline.is_expired(),
            "timed out waiting for {expected}: {snapshot}"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "管理接口没有状态推送，此 helper 按固定间隔轮询更新状态"
        )]
        thread::sleep(deadline.remaining().min(Duration::from_millis(25)));
    }
}

fn wait_for_error(
    port: u16,
    session: &str,
    expected: &str,
    deadline: &Deadline,
) -> serde_json::Value {
    loop {
        let response =
            try_request_before(port, "GET", "/api/updates", Some(session), None, deadline)
                .unwrap_or_else(|error| panic!("waiting for update {expected}: {error}"));
        assert_eq!(status(&response), 200, "update snapshot request");
        let snapshot = body_json(&response);
        if snapshot["state"] == "error" {
            assert_eq!(snapshot["error"], expected, "update error snapshot");
            return deadline
                .accept(snapshot, format_args!("update {expected}"))
                .expect("update result arrived after deadline");
        }
        assert!(
            !deadline.is_expired(),
            "timed out waiting for error {expected}: {snapshot}"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "管理接口没有状态推送，此 helper 按固定间隔轮询更新错误"
        )]
        thread::sleep(deadline.remaining().min(Duration::from_millis(10)));
    }
}

fn assert_update_accepted_wire(response: &[u8]) {
    let body = response_body(response);
    let head = format!(
        concat!(
            "HTTP/1.1 202 Accepted\r\n",
            "Content-Type: application/json\r\n",
            "Content-Length: {}\r\n",
            "Cache-Control: no-store\r\n",
            "X-Frame-Options: DENY\r\n",
            "Content-Security-Policy: frame-ancestors 'none'\r\n",
            "X-Content-Type-Options: nosniff\r\n",
            "Connection: close\r\n\r\n"
        ),
        body.len()
    );
    assert_eq!(&response[..response.len() - body.len()], head.as_bytes());
    assert_eq!(
        body_json(response)["current_version"],
        env!("CARGO_PKG_VERSION")
    );
}

fn check_for_available(emp: &RunningEmp) {
    let check = request(
        emp.port,
        "POST",
        "/api/updates/check",
        Some(&emp.session),
        Some(b"{}"),
    );
    assert_update_accepted_wire(&check);
    let available = wait_for_state(
        emp.port,
        &emp.session,
        "available",
        &Deadline::after(test_timeout(Duration::from_secs(10))),
    );
    assert_eq!(available["latest_version"], candidate_version());
}

fn stop_emp(emp: &mut RunningEmp) {
    if emp.process.0.try_wait().unwrap().is_none() {
        let quit = request(
            emp.port,
            "POST",
            "/api/quit",
            Some(&emp.session),
            Some(b"{}"),
        );
        assert_eq!(status(&quit), 200, "idle EMP quits cleanly");
        let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
        while emp.process.0.try_wait().unwrap().is_none() {
            assert!(!deadline.is_expired(), "EMP did not stop after quit");
            #[expect(
                clippy::disallowed_methods,
                reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
            )]
            thread::sleep(Duration::from_millis(10));
        }
        deadline.accept((), "EMP process exit").unwrap();
    }
}

struct RunningEmp {
    port: u16,
    session: String,
    process: ChildGuard,
    executable: std::path::PathBuf,
    original_executable: Vec<u8>,
    config: std::path::PathBuf,
    original_config: Vec<u8>,
    account_auth: std::path::PathBuf,
    original_account_auth: Vec<u8>,
    _stdout: BufReader<std::process::ChildStdout>,
}

fn start_authenticated_emp(root: &Path, repository: &str, fail_worker_ready: bool) -> RunningEmp {
    start_authenticated_emp_with_api(
        root,
        repository,
        &format!("{repository}/releases/latest"),
        fail_worker_ready,
    )
}

fn start_authenticated_emp_with_api(
    root: &Path,
    repository: &str,
    api: &str,
    fail_worker_ready: bool,
) -> RunningEmp {
    let _startup = EMP_STARTUP_FIXTURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let installation = root.join("install");
    std::fs::create_dir(&installation).unwrap();
    let executable = installation.join("EMP");
    let original_executable = std::fs::read(env!("CARGO_BIN_EXE_EMP")).unwrap();
    let copy = Command::new("cp")
        .args(["-p", env!("CARGO_BIN_EXE_EMP")])
        .arg(&executable)
        .status()
        .expect("copy EMP installation");
    assert!(copy.success(), "copy EMP installation: {copy}");
    let config = root.join("config.json");
    let account_store = root.join("state/accounts");
    let account_auth = account_store.join("update-fixture/auth.json.enc");
    let original_config = serde_json::to_vec(&serde_json::json!({
        "native_catalog_path":"/synthetic/codex/models_cache.json",
        "providers":[],
        "preserved":"through update",
        "account_store_path":account_store,
        "accounts":[{
            "id":"update-fixture",
            "name":"Update fixture",
            "prefix":"fixture",
            "auth_file":account_auth,
            // What EMP's startup quota sample records for this token, so the
            // sample leaves the config bytes as written.
            "credential_status":"invalid",
        }],
    }))
    .unwrap();
    std::fs::write(&config, &original_config).unwrap();
    let vault = VaultStore::from_sources(None, &root.join("state/master.key")).unwrap();
    vault
        .write_encrypted_json(
            &account_auth,
            &serde_json::json!({"tokens":{"access_token":"update-fixture-token"}}),
        )
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    emp_state::usage::pricing::PriceCatalog::new(root.join("state/api_prices.json"), now)
        .save_litellm_snapshot(
            &serde_json::json!({"update-fixture":{"input_cost_per_token":0,"output_cost_per_token":0}}),
            now,
            None,
        )
        .unwrap();
    let original_account_auth = std::fs::read(&account_auth).unwrap();
    let pid_file = root.join("candidate.pid");
    let (port, bootstrap, process, stdout) = start_emp(
        &config,
        &executable,
        repository,
        api,
        &pid_file,
        fail_worker_ready,
    );
    let session = bootstrap_session(port, &bootstrap);
    RunningEmp {
        port,
        session,
        process,
        executable,
        original_executable,
        config,
        original_config,
        account_auth,
        original_account_auth,
        _stdout: stdout,
    }
}

#[test]
fn fake_release_http_install_replaces_running_process_and_preserves_config() {
    let temp = emp_test_support::fixture_dir().unwrap();
    let package = create_package(temp.path());
    let digest = format!("{:x}", Sha256::digest(&package));
    let (repository, release_server) =
        release_server_with_mode(package, digest, FakeReleaseMode::TemporaryPackageError);
    let mut emp = start_authenticated_emp(temp.path(), &repository, false);

    let idle = request(emp.port, "GET", "/api/updates", Some(&emp.session), None);
    assert_eq!(status(&idle), 200);
    assert_eq!(body_json(&idle)["state"], "idle");

    release_server.start();
    check_for_available(&emp);

    let install_gate = Arc::new(Barrier::new(3));
    let mut installs = Vec::new();
    for _ in 0..2 {
        let gate = Arc::clone(&install_gate);
        let session = emp.session.clone();
        let port = emp.port;
        installs.push(thread::spawn(move || {
            gate.wait();
            request(
                port,
                "POST",
                "/api/updates/install",
                Some(&session),
                Some(b"{}"),
            )
        }));
    }
    install_gate.wait();
    for install in installs {
        assert_update_accepted_wire(&install.join().unwrap());
    }

    let gate_budget = FakeReleaseMode::TemporaryPackageError
        .with_retry_backoff(test_timeout(Duration::from_secs(9)));
    let gate_deadline = Deadline::after(gate_budget);
    let mut observed_closed_gate = false;
    let mut delete_during_update = None;
    let mut config_during_update = None;
    let mut auth_during_update = None;
    let mut observed_retry = false;
    while !gate_deadline.is_expired() && emp.process.0.try_wait().unwrap().is_none() {
        let snapshot = body_json(
            &try_request_before(
                emp.port,
                "GET",
                "/api/updates",
                Some(&emp.session),
                None,
                &gate_deadline,
            )
            .expect("request while observing update gate"),
        );
        if snapshot["state"] == "downloading" && snapshot["retry_count"] == 1 {
            assert_eq!(snapshot["retry_limit"], 3);
            observed_retry = true;
        }
        if matches!(snapshot["state"].as_str(), Some("waiting" | "installing")) {
            let quit = try_request_before(
                emp.port,
                "POST",
                "/api/quit",
                Some(&emp.session),
                Some(b"{}"),
                &gate_deadline,
            )
            .expect("request while observing update gate");
            match status(&quit) {
                503 => {
                    observed_closed_gate = true;
                    let update_request = try_request_before(
                        emp.port,
                        "POST",
                        "/api/updates/check",
                        Some(&emp.session),
                        Some(b"{}"),
                        &gate_deadline,
                    )
                    .expect("request while observing update gate");
                    assert_eq!(
                        status(&update_request),
                        202,
                        "updater endpoints remain available while ordinary mutations drain"
                    );
                    assert!(matches!(
                        body_json(&update_request)["state"].as_str(),
                        Some("waiting" | "installing")
                    ));
                    delete_during_update = Some(
                        try_request_before(
                            emp.port,
                            "DELETE",
                            "/api/accounts/update-fixture",
                            Some(&emp.session),
                            None,
                            &gate_deadline,
                        )
                        .expect("request while observing update gate"),
                    );
                    config_during_update = Some(std::fs::read(&emp.config).unwrap());
                    auth_during_update = Some(std::fs::read(&emp.account_auth).unwrap());
                    gate_deadline.accept((), "closed update gate").unwrap();
                    break;
                }
                409 => {}
                code => panic!("quit during update returned unexpected status {code}"),
            }
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "按既有间隔采样更新重试和管理请求排空状态"
        )]
        thread::sleep(gate_deadline.remaining().min(Duration::from_millis(2)));
    }
    assert!(
        observed_closed_gate,
        "waiting update drains ordinary POST requests"
    );
    assert!(
        observed_retry,
        "the management API exposes the automatic retry"
    );
    let health = request(emp.port, "GET", "/healthz", None, None);
    assert_eq!(
        status(&health),
        200,
        "health remains available during update"
    );

    let deadline = Deadline::after(test_timeout(Duration::from_secs(20)));
    loop {
        if emp.process.0.try_wait().unwrap().is_some() {
            deadline.accept((), "old EMP exit").unwrap();
            break;
        }
        assert!(
            !deadline.is_expired(),
            "old EMP process did not shut down after handoff"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
        )]
        thread::sleep(Duration::from_millis(25));
    }
    let candidate_pid = loop {
        if let Ok(pid) = std::fs::read_to_string(temp.path().join("candidate.pid"))
            && let Ok(pid) = pid.trim().parse::<u32>()
        {
            break deadline.accept(pid, "candidate startup").unwrap();
        }
        assert!(!deadline.is_expired(), "candidate did not start");
        #[expect(
            clippy::disallowed_methods,
            reason = "候选进程通过 PID 文件报告启动，以固定间隔轮询"
        )]
        thread::sleep(Duration::from_millis(25));
    };
    let success_deadline = Deadline::after(test_timeout(Duration::from_secs(20)));
    let job = loop {
        let installation = emp.executable.parent().expect("installation directory");
        let success = std::fs::read_dir(installation)
            .expect("read installation jobs")
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".emp-update-")
                    && entry.path().join("success").is_file()
            });
        if let Some(success) = success {
            success_deadline.accept((), "candidate readiness").unwrap();
            break success.path();
        }
        assert!(
            !success_deadline.is_expired(),
            "update worker did not accept candidate readiness before timeout"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "更新成功通过文件标记报告，以固定间隔轮询"
        )]
        thread::sleep(Duration::from_millis(20));
    };
    let plan: serde_json::Value =
        serde_json::from_slice(&std::fs::read(job.join("plan.json")).unwrap()).unwrap();
    assert_eq!(plan["modules_prepared"], true);
    assert_eq!(
        plan["module_preparation"],
        serde_json::json!({"required":[],"pending_restore":[]})
    );
    assert!(
        Command::new("kill")
            .args(["-TERM", &candidate_pid.to_string()])
            .status()
            .expect("terminate candidate process")
            .success()
    );
    let candidate_exit_deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    while Path::new(&format!("/proc/{candidate_pid}")).exists() {
        assert!(
            !candidate_exit_deadline.is_expired(),
            "candidate process remained alive"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "候选进程退出通过 procfs 观察，以固定间隔轮询"
        )]
        thread::sleep(Duration::from_millis(25));
    }
    candidate_exit_deadline
        .accept((), "candidate exit")
        .unwrap();
    release_server
        .join()
        .expect("fake release server completed");
    let delete = delete_during_update.expect("DELETE was attempted with the gate closed");
    assert_eq!(
        status(&delete),
        503,
        "account DELETE is rejected while installation drains requests"
    );
    assert_eq!(
        config_during_update.expect("capture config during drain"),
        emp.original_config,
        "a rejected DELETE leaves configuration bytes unchanged"
    );
    assert_eq!(
        auth_during_update.expect("capture encrypted auth during drain"),
        emp.original_account_auth,
        "a rejected DELETE leaves encrypted credentials unchanged"
    );
    assert_eq!(std::fs::read(&emp.config).unwrap(), emp.original_config);
    assert_eq!(
        std::fs::read(&emp.account_auth).unwrap(),
        emp.original_account_auth
    );
    let installed_hash = format!(
        "{:x}",
        Sha256::digest(std::fs::read(&emp.executable).unwrap())
    );
    let candidate_hash = format!(
        "{:x}",
        Sha256::digest(std::fs::read(temp.path().join("stage/EMP/EMP")).unwrap())
    );
    assert_eq!(
        installed_hash, candidate_hash,
        "installed executable digest differs from candidate"
    );
    // The successful handoff cleans staging, but timings must remain in the
    // ordinary journal so a slow update can be diagnosed after restart.
    let mut events = Vec::new();
    for entry in std::fs::read_dir(temp.path().join("state/logs")).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            for line in std::fs::read_to_string(path).unwrap().lines() {
                events.push(serde_json::from_str::<serde_json::Value>(line).unwrap());
            }
        }
    }
    assert!(events.iter().any(|event| event["event"] == "update_retry"));
    let downloads: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "update_download")
        .map(|event| &event["fields"])
        .collect();
    assert_eq!(downloads.len(), 2);
    let bytes: u64 = downloads
        .iter()
        .map(|fields| fields["received_bytes"].as_u64().unwrap())
        .sum();
    assert_eq!(
        bytes,
        std::fs::metadata(temp.path().join("candidate.tar.gz"))
            .unwrap()
            .len()
    );
    assert!(
        downloads
            .iter()
            .any(|fields| fields["offset_bytes"] == bytes / 2)
    );
    assert!(
        downloads
            .iter()
            .all(|fields| fields["duration_ms"].is_number() && fields["expected_bytes"] == bytes)
    );
    for stage in [
        "download_package",
        "verify_checksum",
        "verify_version",
        "drain_requests",
        "wait_worker",
    ] {
        assert!(
            events
                .iter()
                .any(|event| event["event"] == "update_stage_finished"
                    && event["fields"]["stage"] == stage),
            "missing timing for {stage}"
        );
    }
}

#[test]
fn release_transport_json_and_http_failures_have_python_error_codes() {
    for (name, mode, expected) in [
        (
            "invalid-json",
            Some(FakeReleaseMode::InvalidJson),
            "update_failed",
        ),
        (
            "release-http",
            Some(FakeReleaseMode::ReleaseError),
            "check_failed",
        ),
        ("connection-refused", None, "update_failed"),
        (
            "truncated-response",
            Some(FakeReleaseMode::TruncatedResponse),
            "update_failed",
        ),
    ] {
        let root = emp_test_support::fixture_dir().unwrap();
        let (repository, server, _refused_socket) = if let Some(mode) = mode {
            let (base, server) = release_server_with_mode(b"unused".to_vec(), "0".repeat(64), mode);
            (base, Some(server), None)
        } else {
            use socket2::{Domain, Protocol, Socket, Type};
            let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
            socket
                .bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
                .unwrap();
            let address = socket.local_addr().unwrap().as_socket().unwrap();
            eprintln!("{name}: bound without listening at {address}");
            (format!("http://{address}"), None, Some(socket))
        };
        eprintln!("{name}: starting proxy");
        let mut emp = start_authenticated_emp(root.path(), &repository, false);
        let pid = emp.process.0.id();
        eprintln!("{name}: proxy {pid} listening on {}", emp.port);
        if let Some(server) = &server {
            server.start();
        }
        let deadline = update_accepted(
            emp.port,
            &emp.session,
            "/api/updates/check",
            mode.unwrap_or(FakeReleaseMode::TruncatedResponse)
                .completion_budget(),
        );
        let receipt = root.path().join("state/update-last-error.json");
        let failure = support::modules::eventually(
            &deadline,
            &format!("{name}: release failure diagnostic"),
            || {
                assert!(
                    emp.process.0.try_wait().unwrap().is_none(),
                    "{name}: proxy {pid} exited during release check"
                );
                std::fs::read(&receipt).ok()
            },
        );
        let tasks = format!("/proc/{pid}/task");
        support::modules::eventually(&deadline, &format!("{name}: publish failure state"), || {
            let updating = std::fs::read_dir(&tasks).unwrap().flatten().any(|task| {
                std::fs::read_to_string(task.path().join("comm"))
                    .is_ok_and(|name| name.trim_end() == "emp-update")
            });
            (!updating).then_some(())
        });
        let response = try_request_before(
            emp.port,
            "GET",
            "/api/updates",
            Some(&emp.session),
            None,
            &deadline,
        )
        .unwrap_or_else(|error| panic!("{name}: final HTTP snapshot: {error}"));
        assert_eq!(status(&response), 200, "{name}: final HTTP snapshot");
        let snapshot = body_json(&response);
        assert_eq!(snapshot["state"], "error", "{name}: {snapshot}");
        assert_eq!(snapshot["error"], expected, "{name}: {snapshot}");
        eprintln!(
            "{name}: failure diagnostic {}",
            String::from_utf8_lossy(&failure)
        );
        if let Some(server) = server {
            server
                .join()
                .unwrap_or_else(|_| panic!("{name}: release fixture requests"));
        }
        stop_emp(&mut emp);
    }
}

#[test]
fn package_http_and_checksum_failures_preserve_the_running_installation() {
    for (name, mode, digest, expected) in [
        (
            "package-http",
            FakeReleaseMode::PackageError,
            format!("{:x}", Sha256::digest(b"unused")),
            "update_failed",
        ),
        (
            "checksum",
            FakeReleaseMode::Valid,
            "0".repeat(64),
            "checksum_mismatch",
        ),
    ] {
        let root = emp_test_support::fixture_dir().unwrap();
        let case = root.path().join(name);
        std::fs::create_dir(&case).unwrap();
        let package = if matches!(mode, FakeReleaseMode::PackageError) {
            b"unused".to_vec()
        } else {
            create_package(&case)
        };
        let (repository, server) = release_server_with_mode(package, digest, mode);
        let mut emp = start_authenticated_emp(&case, &repository, false);
        server.start();
        check_for_available(&emp);
        let deadline = update_accepted(
            emp.port,
            &emp.session,
            "/api/updates/install",
            mode.completion_budget(),
        );
        wait_for_error(emp.port, &emp.session, expected, &deadline);
        server.join().expect("fake package error server completed");
        assert_eq!(
            std::fs::read(&emp.executable).unwrap(),
            emp.original_executable
        );
        assert_eq!(std::fs::read(&emp.config).unwrap(), emp.original_config);
        stop_emp(&mut emp);
    }
}

#[test]
fn malicious_symlink_package_is_rejected_before_replacement() {
    let temp = emp_test_support::fixture_dir().unwrap();
    let package = create_symlink_package(temp.path());
    let (repository, server) = release_server(package);
    let mut emp = start_authenticated_emp(temp.path(), &repository, false);
    server.start();
    check_for_available(&emp);
    let deadline = update_accepted(
        emp.port,
        &emp.session,
        "/api/updates/install",
        test_timeout(Duration::from_secs(10)),
    );
    wait_for_error(emp.port, &emp.session, "invalid_package", &deadline);
    assert_eq!(
        std::fs::read(&emp.executable).unwrap(),
        emp.original_executable
    );
    stop_emp(&mut emp);
    server.join().expect("fake malicious release completed");
}

#[test]
fn required_module_missing_makes_no_core_package_request() {
    assert_required_module_failure(FakeReleaseMode::MissingModule, "decision: package_missing");
}

#[test]
fn required_module_incompatible_makes_no_core_package_request() {
    assert_required_module_failure(
        FakeReleaseMode::IncompatibleModule,
        "decision: incompatible_module",
    );
}

#[test]
fn incompatible_independent_manifest_is_not_reported_as_a_missing_package() {
    assert_required_module_failure(
        FakeReleaseMode::IncompatibleManifest,
        "decision: incompatible_module",
    );
}

#[test]
fn incompatible_independent_manifest_does_not_block_an_older_compatible_manifest() {
    assert_required_module_failure(
        FakeReleaseMode::IncompatibleManifestWithFallback,
        "gateway: package_missing",
    );
}

#[test]
fn core_preflight_retries_tag_and_manifest_before_downloading_the_package() {
    assert_preflight_recovers(FakeReleaseMode::TemporaryPreparationErrors);
}

#[test]
fn core_preflight_retries_a_short_manifest_before_downloading_the_package() {
    assert_preflight_recovers(FakeReleaseMode::ShortManifest);
}

fn assert_preflight_recovers(mode: FakeReleaseMode) {
    let root = emp_test_support::fixture_dir().unwrap();
    seed_missing_required_module(root.path());
    let package = create_package(root.path());
    let digest = format!("{:x}", Sha256::digest(&package));
    let (repository, server) = release_server_with_mode(package, digest, mode);
    let mut emp = start_authenticated_emp(root.path(), &repository, true);
    server.start();
    check_for_available(&emp);
    let deadline = update_accepted(
        emp.port,
        &emp.session,
        "/api/updates/install",
        mode.completion_budget(),
    );
    wait_for_error(emp.port, &emp.session, "worker_failed", &deadline);
    assert_eq!(
        server
            .core_requests
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    server.join().unwrap();
    stop_emp(&mut emp);
}

#[test]
fn core_preflight_reports_tag_http_failure_with_module_id() {
    assert_preparation_http_failure(PreparationRequest::Tag);
}

#[test]
fn core_preflight_reports_manifest_http_failure_with_module_id() {
    assert_preparation_http_failure(PreparationRequest::Manifest);
}

fn assert_preparation_http_failure(failed: PreparationRequest) {
    let root = emp_test_support::fixture_dir().unwrap();
    seed_missing_required_module(root.path());
    let package = create_package(root.path());
    let digest = format!("{:x}", Sha256::digest(&package));
    let mode = FakeReleaseMode::PreparationError(failed);
    let (repository, server) = release_server_with_mode(package, digest, mode);
    let mut emp = start_authenticated_emp(root.path(), &repository, false);
    server.start();
    check_for_available(&emp);
    let deadline = update_accepted(
        emp.port,
        &emp.session,
        "/api/updates/install",
        mode.completion_budget(),
    );
    let snapshot = wait_for_error(emp.port, &emp.session, "module_update_failed", &deadline);
    let failure = &snapshot["failure"];
    assert_eq!(failure["http_status"], 503);
    assert_eq!(failure["stage"], "check_release", "{failure}");
    assert_eq!(failure["reason"], "http_status", "{failure}");
    assert_eq!(failure["modules"], "decision", "{failure}");
    assert_eq!(failure["retry_count"], NETWORK_RETRY_BACKOFF.len());
    assert_eq!(
        server
            .core_requests
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    server.join().unwrap();
    stop_emp(&mut emp);
}

fn seed_missing_required_module(root: &Path) -> std::path::PathBuf {
    let directory = root.join("state/modules");
    std::fs::create_dir_all(&directory).unwrap();
    let record = directory.join("modules.json");
    std::fs::write(&record, br#"{"decision":{"enabled":true,"versions":{}}}"#).unwrap();
    record
}

fn assert_required_module_failure(mode: FakeReleaseMode, reason: &str) {
    let root = emp_test_support::fixture_dir().unwrap();
    let record = seed_missing_required_module(root.path());
    if matches!(mode, FakeReleaseMode::IncompatibleManifestWithFallback) {
        std::fs::write(
            &record,
            br#"{"decision":{"enabled":true,"versions":{}},"gateway":{"enabled":true,"versions":{}}}"#,
        )
        .unwrap();
    }
    let package = create_package(root.path());
    let digest = format!("{:x}", Sha256::digest(&package));
    let (repository, server) = release_server_with_mode(package, digest, mode);
    let mut emp = start_authenticated_emp(root.path(), &repository, false);
    let original = std::fs::read(&record).unwrap();
    server.start();
    check_for_available(&emp);
    let deadline = update_accepted(
        emp.port,
        &emp.session,
        "/api/updates/install",
        test_timeout(Duration::from_secs(10)),
    );
    let snapshot = wait_for_error(emp.port, &emp.session, "module_update_failed", &deadline);
    assert_eq!(snapshot["failure"]["reason"], reason);
    assert_eq!(
        server
            .core_requests
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(
        server
            .module_requests
            .load(std::sync::atomic::Ordering::Relaxed),
        usize::from(matches!(
            mode,
            FakeReleaseMode::IncompatibleModule | FakeReleaseMode::IncompatibleManifestWithFallback
        )),
    );
    assert_eq!(std::fs::read(record).unwrap(), original);
    stop_emp(&mut emp);
    server.join().unwrap();
}

#[test]
fn core_preflight_finishes_digest_review_before_worker_start() {
    let root = emp_test_support::fixture_dir().unwrap();
    let record = seed_missing_required_module(root.path());
    let package = create_package(root.path());
    let digest = format!("{:x}", Sha256::digest(&package));
    let (repository, server) =
        release_server_with_mode(package, digest, FakeReleaseMode::PreparedModule);
    let mut emp = start_authenticated_emp(root.path(), &repository, false);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let fixture = std::env::current_exe().unwrap();
    let fixture = fixture.to_str().unwrap().replace('\'', "'\\''");
    let worker = root.path().join("worker-fixture");
    emp_test_support::write_executable(
        &worker,
        &format!(
            "#!/bin/sh\nEMP_TEST_UPDATE_BARRIER='{}' EMP_TEST_UPDATE_PLAN=\"$2\" exec '{fixture}' --exact core_update_worker_barrier_fixture\n",
            listener.local_addr().unwrap()
        ),
    );
    std::fs::rename(worker, &emp.executable).unwrap();
    server.start();
    check_for_available(&emp);
    let deadline = update_accepted(
        emp.port,
        &emp.session,
        "/api/updates/install",
        test_timeout(Duration::from_secs(10)),
    );
    let stream = support::modules::eventually(&deadline, "worker startup connection", || {
        match accept_blocking(&listener) {
            Ok((stream, _)) => Some(stream),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
            Err(error) => panic!("accept worker startup: {error}"),
        }
    });
    let mut stream = deadline.io(stream);
    let mut started = [0];
    stream.read_exact(&mut started).unwrap();
    assert_eq!(started, *b"S");
    let rejected = request(
        emp.port,
        "POST",
        "/api/modules",
        Some(&emp.session),
        Some(br#"{"id":"decision","action":"disable"}"#),
    );
    assert_eq!(
        status(&rejected),
        503,
        "module change during worker handoff"
    );
    let digest = format!("{:x}", Sha256::digest(prepared_worker()));
    let artifact = record.with_file_name(format!("decision-{digest}"));
    std::fs::write(artifact, b"changed after worker start").unwrap();
    stream.write_all(b"R").unwrap();
    let outcome =
        support::modules::eventually(&deadline, "Core shutdown after worker readiness", || {
            if emp.process.0.try_wait().unwrap().is_some() {
                return Some(Ok(()));
            }
            let response = try_request_before(
                emp.port,
                "GET",
                "/api/updates",
                Some(&emp.session),
                None,
                &deadline,
            )
            .ok()?;
            let snapshot = body_json(&response);
            (snapshot["state"] == "error").then_some(Err(snapshot))
        });
    assert_eq!(
        outcome,
        Ok(()),
        "digest review ran after the worker started"
    );
    drop(stream);
    server.join().unwrap();
}

#[test]
fn core_update_worker_barrier_fixture() {
    let Ok(address) = std::env::var("EMP_TEST_UPDATE_BARRIER") else {
        return;
    };
    let plan = std::env::var_os("EMP_TEST_UPDATE_PLAN").unwrap();
    let deadline = Deadline::after(test_timeout(Duration::from_secs(10)));
    let mut stream = deadline.io(deadline.connect(address.parse().unwrap()).unwrap());
    stream.write_all(b"S").unwrap();
    let mut release = [0];
    stream.read_exact(&mut release).unwrap();
    assert_eq!(release, *b"R");
    std::fs::write(Path::new(&plan).with_file_name("worker-ready"), []).unwrap();
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);
}

#[test]
fn worker_ready_failure_reopens_gate_and_reports_error() {
    let temp = emp_test_support::fixture_dir().unwrap();
    let modules = temp.path().join("state/modules");
    std::fs::create_dir_all(&modules).unwrap();
    let record = modules.join("modules.json");
    let original = br#"{"decision":{"enabled":true,"versions":{}}}"#;
    std::fs::write(&record, original).unwrap();
    let package = create_package(temp.path());
    let package_digest = format!("{:x}", Sha256::digest(&package));
    let (repository, server) =
        release_server_with_mode(package, package_digest, FakeReleaseMode::PreparedModule);
    let mut emp = start_authenticated_emp(temp.path(), &repository, true);
    server.start();
    check_for_available(&emp);
    let deadline = update_accepted(
        emp.port,
        &emp.session,
        "/api/updates/install",
        test_timeout(Duration::from_secs(10)),
    );
    wait_for_error(emp.port, &emp.session, "worker_failed", &deadline);
    let digest = format!("{:x}", Sha256::digest(prepared_worker()));
    let candidate = modules.join(format!("decision-{digest}"));
    assert_eq!(std::fs::read(&record).unwrap(), original);
    assert_eq!(std::fs::read(&candidate).unwrap(), prepared_worker());
    for action in ["disable", "uninstall"] {
        let body = serde_json::json!({"id":"decision","action":action}).to_string();
        let result = request(
            emp.port,
            "POST",
            "/api/modules",
            Some(&emp.session),
            Some(body.as_bytes()),
        );
        assert_eq!(status(&result), 200, "{action}: {:?}", body_json(&result));
    }
    assert!(
        !candidate.exists(),
        "failed handoff released the downloaded candidate"
    );

    let delete = request(
        emp.port,
        "DELETE",
        "/api/accounts/update-fixture",
        Some(&emp.session),
        None,
    );
    assert_eq!(
        status(&delete),
        200,
        "DELETE resumes after worker failure: {}",
        String::from_utf8_lossy(&delete)
    );
    assert_eq!(body_json(&delete)["status"], "ok");
    assert!(!emp.account_auth.exists(), "successful DELETE removes auth");
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&emp.config).unwrap()).unwrap();
    assert_eq!(config["accounts"], serde_json::json!([]));
    let quit = request(
        emp.port,
        "POST",
        "/api/quit",
        Some(&emp.session),
        Some(b"{}"),
    );
    assert_eq!(
        status(&quit),
        200,
        "ordinary POST resumes after worker failure"
    );
    let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    while emp.process.0.try_wait().unwrap().is_none() {
        assert!(!deadline.is_expired(), "EMP did not stop after quit");
        #[expect(
            clippy::disallowed_methods,
            reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    deadline.accept((), "EMP process exit").unwrap();
    server.join().expect("fake release server completed");
}

#[test]
fn failed_candidate_rolls_back_and_restarts_old_emp_with_visible_error() {
    let temp = emp_test_support::fixture_dir().unwrap();
    let package = create_failing_package(temp.path());
    let (repository, server) = release_server(package);
    let mut emp = start_authenticated_emp(temp.path(), &repository, false);
    server.start();
    check_for_available(&emp);
    let install = request(
        emp.port,
        "POST",
        "/api/updates/install",
        Some(&emp.session),
        Some(b"{}"),
    );
    assert_eq!(status(&install), 202);
    let old_exit_deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    while emp.process.0.try_wait().unwrap().is_none() {
        assert!(!old_exit_deadline.is_expired(), "old EMP did not hand off");
        #[expect(
            clippy::disallowed_methods,
            reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
        )]
        thread::sleep(Duration::from_millis(10));
    }
    old_exit_deadline.accept((), "EMP process exit").unwrap();

    let restart_deadline = Deadline::after(test_timeout(Duration::from_secs(15)));
    loop {
        if let Ok(response) = try_request_before(
            emp.port,
            "GET",
            "/healthz",
            None,
            None,
            &restart_deadline.capped(test_timeout(Duration::from_secs(10))),
        ) && status(&response) == 200
        {
            restart_deadline
                .accept((), "rollback health check")
                .unwrap();
            break;
        }
        assert!(
            !restart_deadline.is_expired(),
            "old EMP did not return after rollback"
        );
        #[expect(clippy::disallowed_methods, reason = "回滚服务以固定间隔轮询健康状态")]
        thread::sleep(Duration::from_millis(20));
    }
    let rolled_back = request(emp.port, "GET", "/api/updates", Some(&emp.session), None);
    assert_eq!(status(&rolled_back), 200);
    assert_eq!(body_json(&rolled_back)["state"], "error");
    assert_eq!(body_json(&rolled_back)["error"], "install_rolled_back");
    assert_eq!(
        std::fs::read(&emp.executable).unwrap(),
        emp.original_executable
    );

    let quit = request(
        emp.port,
        "POST",
        "/api/quit",
        Some(&emp.session),
        Some(b"{}"),
    );
    assert_eq!(status(&quit), 200);
    let shutdown_deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
    loop {
        if let Err(error) =
            try_request_before(emp.port, "GET", "/healthz", None, None, &shutdown_deadline)
        {
            shutdown_deadline
                .accept((), format_args!("rolled-back EMP exit: {error}"))
                .unwrap();
            break;
        }
        assert!(
            !shutdown_deadline.is_expired(),
            "rolled-back EMP stayed alive"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "回滚后的退出以 HTTP 连接失败报告，以固定间隔轮询"
        )]
        thread::sleep(Duration::from_millis(20));
    }
    server.join().expect("fake rollback release completed");
}

#[path = "update_process/startup_commit.rs"]
mod startup_commit;
