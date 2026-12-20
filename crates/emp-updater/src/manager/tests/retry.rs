//! Real HTTP failures exercise the same retry path as the packaged updater.
use super::*;
use crate::{UpdateError, download::download_package, release::Asset};
use emp_test_support::{Deadline, TestBudget, accept_blocking, test_timeout};
use sha2::{Digest, Sha256};

pub(super) const REQUEST_MARGIN: Duration = Duration::from_secs(12);

pub(super) fn serve_responses(
    listener: TcpListener,
    responses: impl IntoIterator<Item = (TestBudget, Vec<u8>)>,
) -> usize {
    serve_checked(listener, responses, |_, _| {})
}

pub(super) fn serve_checked(
    listener: TcpListener,
    responses: impl IntoIterator<Item = (TestBudget, Vec<u8>)>,
    check: impl Fn(usize, &str),
) -> usize {
    listener.set_nonblocking(true).unwrap();
    let mut requests = 0;
    for (request_budget, response) in responses {
        let deadline = Deadline::after(request_budget);
        let stream = loop {
            match accept_blocking(&listener) {
                Ok((stream, _)) => {
                    break deadline.accept(stream, "updater request arrived").unwrap();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(!deadline.is_expired(), "missing updater request");
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "假上游以固定间隔重试非阻塞 accept，避免空转"
                    )]
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("fake release server: {error}"),
            }
        };
        let mut stream = deadline
            .capped(test_timeout(Duration::from_secs(3)))
            .io(stream);
        let mut request = Vec::new();
        let mut buffer = [0_u8; 512];
        while !request.windows(4).any(|chunk| chunk == b"\r\n\r\n") {
            let count = stream.read(&mut buffer).unwrap();
            assert_ne!(count, 0);
            request.extend_from_slice(&buffer[..count]);
        }
        check(
            requests,
            &String::from_utf8(request).unwrap().to_ascii_lowercase(),
        );
        stream.write_all(&response).unwrap();
        requests += 1;
    }
    requests
}

fn fixture<const N: usize>(
    responses: [(TestBudget, Vec<u8>); N],
) -> (UpdateManager, Asset, thread::JoinHandle<usize>) {
    fixture_with_ranges(responses, [None; N])
}

fn fixture_with_ranges<const N: usize>(
    responses: [(TestBudget, Vec<u8>); N],
    ranges: [Option<&'static str>; N],
) -> (UpdateManager, Asset, thread::JoinHandle<usize>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        serve_checked(listener, responses, |n, request| {
            let range = request
                .lines()
                .find_map(|line| line.strip_prefix("range: "));
            assert_eq!(range, ranges[n]);
        })
    });
    let manager = UpdateManager::with_endpoints(
        std::env::current_exe().unwrap(),
        Vec::new(),
        env!("CARGO_PKG_VERSION"),
        UpdateEndpoints::for_source(&base, format!("{base}/latest")),
        || panic!("network tests must not hand off or exit EMP"),
    )
    .unwrap();
    let asset = Asset {
        version: "9.0.0".into(),
        name: "fixture".into(),
        url: format!("{base}/package"),
        size: 8,
        digest: format!("{:x}", Sha256::digest(b"complete")),
    };
    (manager, asset, server)
}

#[test]
fn interrupted_download_resumes_through_redirects_and_verifies_all_bytes() {
    let budget = test_timeout(REQUEST_MARGIN);
    let (manager, asset, server) = fixture_with_ranges([
        (budget, b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\ncom".to_vec()),
        (budget.with_product_wait(NETWORK_RETRY_BACKOFF[0]), b"HTTP/1.1 302 Found\r\nLocation: /cdn\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()),
        (budget, b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-7/8\r\nConnection: close\r\n\r\npl".to_vec()),
        (budget.with_product_wait(NETWORK_RETRY_BACKOFF[1]), b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-7/8\r\nContent-Length: 3\r\nConnection: close\r\n\r\nete".to_vec()),
    ], [None, Some("bytes=3-"), Some("bytes=3-"), Some("bytes=5-")]);
    let root = emp_test_support::fixture_dir().unwrap();
    let destination = root.path().join("package");
    let mut progress = Vec::new();
    download_package(&manager, &asset, &destination, |value| {
        progress.push(value.received_bytes);
    })
    .unwrap();
    assert_eq!(server.join().unwrap(), 4);
    assert!(progress.is_sorted());
    assert_eq!(std::fs::read(destination).unwrap(), b"complete");
}

#[test]
fn ignored_range_replaces_the_incomplete_file_and_digest() {
    let request_budget = test_timeout(REQUEST_MARGIN);
    for first in [
        b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\npart".to_vec(),
        b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\npart".to_vec(),
    ] {
        let (manager, asset, server) = fixture_with_ranges(
            [
                (request_budget, first),
                (
                    request_budget.with_product_wait(NETWORK_RETRY_BACKOFF[0]),
                    b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\ncomplete"
                        .to_vec(),
                ),
            ],
            [None, Some("bytes=4-")],
        );
        let root = emp_test_support::fixture_dir().unwrap();
        let destination = root.path().join("package");
        let mut progress = Vec::new();
        download_package(&manager, &asset, &destination, |value| {
            progress.push((value.received_bytes, value.resumed_bytes));
        })
        .unwrap();
        assert_eq!(server.join().unwrap(), 2);
        assert!(progress.contains(&(0, 0)));
        assert!(progress.iter().all(|value| value.1 == 0));
        assert_eq!(std::fs::read(destination).unwrap(), b"complete");
        assert_eq!(manager.snapshot().retry_count, 1);
    }
}

#[test]
fn invalid_range_responses_restart_without_appending_untrusted_bytes() {
    let budget = test_timeout(REQUEST_MARGIN);
    for refused in [
        "416 Range Not Satisfiable\r\nContent-Range: bytes */8",
        "206 Partial Content\r\nContent-Range: bytes 2-7/8",
        "206 Partial Content\r\nContent-Range: bytes 3-7/9",
        "206 Partial Content",
    ] {
        let (manager, asset, server) = fixture_with_ranges(
            [
                (
                    budget,
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ncom".to_vec(),
                ),
                (
                    budget.with_product_wait(NETWORK_RETRY_BACKOFF[0]),
                    format!("HTTP/1.1 {refused}\r\nConnection: close\r\n\r\nwrong").into_bytes(),
                ),
                (
                    budget.with_product_wait(NETWORK_RETRY_BACKOFF[1]),
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ncomplete".to_vec(),
                ),
            ],
            [None, Some("bytes=3-"), None],
        );
        let root = emp_test_support::fixture_dir().unwrap();
        let destination = root.path().join("package");
        download_package(&manager, &asset, &destination, |_| {}).unwrap();
        assert_eq!(server.join().unwrap(), 3);
        assert_eq!(std::fs::read(destination).unwrap(), b"complete");
    }
}

#[test]
fn permanent_download_failures_do_not_retry() {
    for (response, expected) in [
        (
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "update_failed",
        ),
        (
            b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\ncorrupt!".to_vec(),
            "checksum_mismatch",
        ),
    ] {
        let (manager, asset, server) = fixture([(test_timeout(REQUEST_MARGIN), response)]);
        let root = emp_test_support::fixture_dir().unwrap();
        assert_eq!(
            download_package(&manager, &asset, &root.path().join("package"), |_| {}).unwrap_err(),
            UpdateError(expected)
        );
        assert_eq!(server.join().unwrap(), 1);
        assert_eq!(manager.snapshot().retry_count, 0);
    }
}

#[test]
fn release_check_recovers_from_a_temporary_service_failure() {
    let request_budget = test_timeout(REQUEST_MARGIN);
    let (manager, _, server) = fixture([
        (
            request_budget,
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        ),
        (
            request_budget.with_product_wait(NETWORK_RETRY_BACKOFF[0]),
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ),
    ]);
    manager.check().unwrap();
    assert_eq!(server.join().unwrap(), 2);
    assert_eq!(manager.snapshot().state, "no_release");
    assert_eq!(manager.snapshot().retry_count, 1);
}
