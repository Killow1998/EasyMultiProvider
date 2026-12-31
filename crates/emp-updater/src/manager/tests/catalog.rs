//! Cache persistence and HTTP validators through the real updater client.
use super::*;
use crate::release::MAX_RELEASE_BYTES;
use emp_test_support::{Deadline, accept_blocking, test_timeout};

fn release(base: &str, notes: &str) -> String {
    let name = crate::release::current_asset_name().unwrap();
    serde_json::json!({
        "tag_name":"v9.0.0", "draft":false, "prerelease":false, "body":notes,
        "assets":[{"name":name,"digest":format!("sha256:{}","a".repeat(64)),"size":8,
            "browser_download_url":format!("{base}/releases/download/v9.0.0/{name}")}]
    })
    .to_string()
}

fn manager(root: &std::path::Path, base: &str, version: &str) -> UpdateManager {
    source_manager(root, base, version, "latest")
}

fn source_manager(root: &std::path::Path, base: &str, version: &str, api: &str) -> UpdateManager {
    UpdateManager::with_endpoints(
        std::env::current_exe().unwrap(),
        vec![
            "--config".into(),
            root.join("config.json").to_string_lossy().into_owned(),
        ],
        version,
        UpdateEndpoints::for_source(base, format!("{base}/{api}")),
        || panic!("release cache checks must not install or exit"),
    )
    .unwrap()
}

#[test]
fn cached_release_survives_restart_revalidation_edits_and_failed_checks() {
    let root = emp_test_support::fixture_dir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut oversized_cache: serde_json::Value =
        serde_json::from_str(&release(&base, &"n".repeat(60000))).unwrap();
    oversized_cache["unused_metadata"] = serde_json::json!("x".repeat(MAX_RELEASE_BYTES - 120000));
    let oversized_cache = serde_json::json!([oversized_cache]).to_string();
    assert!(oversized_cache.len() < MAX_RELEASE_BYTES);
    let responses = vec![
        (200, "\"first\"", release(&base, "Original notes"), None),
        (304, "\"first\"", String::new(), Some("\"first\"")),
        (
            200,
            "W/\"edited\"",
            release(&base, "Edited same-version notes"),
            Some("\"first\""),
        ),
        (403, "", String::new(), Some("W/\"edited\"")),
        (200, "\"malformed\"", "{broken".into(), Some("W/\"edited\"")),
        (200, "\"invalid\"", "{}".into(), Some("W/\"edited\"")),
        (200, "\"large\"", oversized_cache, Some("W/\"edited\"")),
        (404, "", String::new(), Some("\"large\"")),
    ];
    let server = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Deadline::after(test_timeout(Duration::from_secs(12)));
        for (status, etag, body, expected) in responses {
            let stream = loop {
                match accept_blocking(&listener) {
                    Ok((stream, _)) => {
                        break deadline.accept(stream, "release check arrived").unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(!deadline.is_expired(), "missing release check");
                        #[expect(
                            clippy::disallowed_methods,
                            reason = "假上游以固定间隔重试非阻塞 accept，避免空转"
                        )]
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture: {error}"),
                }
            };
            let mut stream = deadline
                .capped(test_timeout(Duration::from_secs(3)))
                .io(stream);
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let count = stream.read(&mut buffer).unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&buffer[..count]);
            }
            let request = String::from_utf8(request).unwrap();
            let validator = request.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("if-none-match")
                    .then(|| value.trim())
            });
            assert_eq!(validator, expected);
            write!(stream, "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nETag: {etag}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    manager(root.path(), &base, "0.13.7").check().unwrap();
    let cache_path = root.path().join("state/update-release.json");
    let original_cache = std::fs::read(&cache_path).unwrap();
    let restarted = manager(root.path(), &base, "0.13.7");
    assert_eq!(restarted.snapshot().release_notes, "Original notes");
    assert_eq!(restarted.snapshot().state, "idle");
    assert!(
        restarted.start("install").is_err(),
        "disk cache alone cannot authorize an install"
    );
    restarted.check().unwrap();
    assert_eq!(restarted.snapshot().state, "available");
    assert_eq!(std::fs::read(&cache_path).unwrap(), original_cache);
    restarted.check().unwrap();
    assert_eq!(
        restarted.snapshot().release_notes,
        "Edited same-version notes"
    );
    let edited_cache = std::fs::read(&cache_path).unwrap();
    for expected in ["check_failed", "update_failed", "invalid_release"] {
        assert_eq!(restarted.check().unwrap_err(), crate::UpdateError(expected));
        assert_eq!(
            restarted.snapshot().release_notes,
            "Edited same-version notes"
        );
        assert_eq!(std::fs::read(&cache_path).unwrap(), edited_cache);
    }
    restarted.check().unwrap();
    assert_eq!(restarted.snapshot().release_notes.len(), 60000);
    assert_eq!(
        std::fs::read(&cache_path).unwrap(),
        edited_cache,
        "oversized cache must keep the last durable metadata"
    );
    let upgraded = manager(root.path(), &base, "9.0.0");
    assert_eq!(upgraded.snapshot().current_version, "9.0.0");
    assert_eq!(
        upgraded.snapshot().release_notes,
        "Edited same-version notes"
    );
    assert!(
        manager(root.path(), "http://127.0.0.1:1", "0.13.7")
            .snapshot()
            .release_notes
            .is_empty()
    );
    restarted.check().unwrap();
    assert_eq!(restarted.snapshot().state, "no_release");
    assert!(restarted.snapshot().release_notes.is_empty());
    assert!(!cache_path.exists());
    server.join().unwrap();
    std::fs::write(&cache_path, b"{broken").unwrap();
    assert!(
        manager(root.path(), &base, "0.13.7")
            .snapshot()
            .release_notes
            .is_empty()
    );
}

#[test]
fn not_modified_without_cached_metadata_is_rejected() {
    let root = emp_test_support::fixture_dir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        retry::serve_responses(
            listener,
            [(
                test_timeout(retry::REQUEST_MARGIN),
                b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_vec(),
            )],
        )
    });
    let manager = manager(root.path(), &base, "0.13.7");
    assert_eq!(
        manager.check().unwrap_err(),
        crate::UpdateError("invalid_release")
    );
    assert!(manager.snapshot().release_notes.is_empty());
    assert_eq!(server.join().unwrap(), 1);
}

#[test]
fn stable_history_spans_pages_survives_304_and_tracks_the_installed_version() {
    use serde_json::{Value, json};
    let root = emp_test_support::fixture_dir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut first = (0..97)
        .map(|patch| {
            json!({"tag_name":format!("v0.14.{patch}"),
        "draft":false,"prerelease":false,"body":format!("Fix {patch}")})
        })
        .collect::<Vec<_>>();
    first.push(serde_json::from_str::<Value>(&release(&base, "Latest notes")).unwrap());
    first.push(json!({"tag_name":"v99.0.0","draft":true,"prerelease":false}));
    first.push(json!({"tag_name":"v98.0.0-beta1","draft":false,"prerelease":true}));
    let next = json!([
        {"tag_name":"v0.13.8","draft":false,"prerelease":false,"body":"Intermediate fix"},
        {"tag_name":"v0.13.7","draft":false,"prerelease":false,"body":"Installed notes"}
    ]);
    let response = |body: Value| {
        let body = body.to_string();
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"history\"\r\nConnection: close\r\n\r\n{body}",body.len()).into_bytes()
    };
    let request_budget = test_timeout(retry::REQUEST_MARGIN);
    let replies = [
        (request_budget, response(json!(first))),
        (
            request_budget,
            b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ),
        (
            request_budget,
            b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_vec(),
        ),
        (
            request_budget,
            response(json!(vec![
                json!({"tag_name":"v0.14.0-beta1","draft":false,"prerelease":true});
                100
            ])),
        ),
        (request_budget, response(next)),
        (
            request_budget,
            b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_vec(),
        ),
        (
            request_budget,
            b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_vec(),
        ),
        (
            request_budget,
            b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_vec(),
        ),
    ];
    let server = thread::spawn(move || retry::serve_responses(listener, replies));
    let open = |version: &str| source_manager(root.path(), &base, version, "releases?per_page=100");
    let updater = open("0.13.7");
    updater.check().unwrap();
    let snapshot = updater.snapshot();
    assert_eq!(snapshot.latest_version.as_deref(), Some("9.0.0"));
    assert_eq!(snapshot.release_history.len(), 98);
    assert!(!snapshot.release_history_complete);
    assert_eq!(
        snapshot.state, "available",
        "missing older notes cannot block installation"
    );
    let restarted = open("0.13.7");
    assert_eq!(
        restarted.snapshot().release_history,
        snapshot.release_history
    );
    restarted.check().unwrap();
    let complete = restarted.snapshot();
    assert_eq!(complete.release_history.len(), 99);
    assert_eq!(
        complete.release_history.last().unwrap()["version"],
        "v0.13.8"
    );
    assert!(complete.release_history_complete);
    let cache = std::fs::read(root.path().join("state/update-release.json")).unwrap();
    restarted.check().unwrap();
    assert_eq!(
        std::fs::read(root.path().join("state/update-release.json")).unwrap(),
        cache
    );
    assert_eq!(open("0.14.96").snapshot().release_history.len(), 1);
    assert_eq!(open("9.0.0").snapshot().release_notes, "Latest notes");
    assert_eq!(server.join().unwrap(), 8);
}

fn page(body: &str, more: bool) -> Vec<u8> {
    page_with_etag(body, more, "\"latest\"")
}

fn page_with_etag(body: &str, more: bool, etag: &str) -> Vec<u8> {
    let link = if more {
        "Link: <https://example.invalid/unused>; rel=\"next\"\r\n"
    } else {
        ""
    };
    format!("HTTP/1.1 200 OK\r\n{link}Content-Length: {}\r\nETag: {etag}\r\nConnection: close\r\n\r\n{body}",body.len()).into_bytes()
}

#[test]
fn a_complete_history_revalidates_and_persists_intermediate_edits_independently() {
    let root = emp_test_support::fixture_dir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let latest = release(&base, "Version three").replace("9.0.0", "3.0.0");
    let first = format!("[{latest}]");
    let second = |notes: &str| {
        serde_json::json!([
            {"tag_name":"v2.0.0","draft":false,"prerelease":false,"body":notes},
            {"tag_name":"v1.0.0","draft":false,"prerelease":false,"body":"Installed"}
        ])
        .to_string()
    };
    let unchanged = b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n";
    let unavailable = b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let replies = [
        ("/releases/latest", None, page(&latest, false)),
        (
            "/releases?per_page=32",
            None,
            page_with_etag(&first, true, "\"first\""),
        ),
        (
            "/releases?per_page=32&page=2",
            None,
            page_with_etag(&second("Old version two"), true, "\"second\""),
        ),
        ("/releases/latest", Some("\"latest\""), unchanged.to_vec()),
        (
            "/releases?per_page=32",
            Some("\"first\""),
            unchanged.to_vec(),
        ),
        (
            "/releases?per_page=32&page=2",
            Some("\"second\""),
            page_with_etag(&second("New version two"), true, "\"edited\""),
        ),
        ("/releases/latest", Some("\"latest\""), unchanged.to_vec()),
        (
            "/releases?per_page=32",
            Some("\"first\""),
            unchanged.to_vec(),
        ),
        (
            "/releases?per_page=32&page=2",
            Some("\"edited\""),
            unavailable.to_vec(),
        ),
        ("/releases/latest", Some("\"latest\""), unchanged.to_vec()),
    ];
    let requests = replies.each_ref().map(|(path, etag, _)| (*path, *etag));
    let server = thread::spawn(move || {
        retry::serve_checked(
            listener,
            replies.map(|(_, _, response)| (test_timeout(retry::REQUEST_MARGIN), response)),
            |n, request| {
                let (path, etag) = requests[n];
                assert!(request.starts_with(&format!("get {path} ")), "{request}");
                assert_eq!(
                    request
                        .lines()
                        .find_map(|line| line.strip_prefix("if-none-match: ")),
                    etag
                );
            },
        )
    });
    let open = |version| source_manager(root.path(), &base, version, "releases/latest");
    let updater = open("1.0.0");
    updater.check().unwrap();
    assert!(updater.snapshot().release_history_complete);
    assert_eq!(
        updater.snapshot().release_history[1]["body"],
        "Old version two"
    );
    updater.check().unwrap();
    let updated = updater.snapshot();
    assert_eq!(
        updated.release_history,
        serde_json::json!([
            {"version":"v3.0.0","body":"Version three"},
            {"version":"v2.0.0","body":"New version two"}
        ])
        .as_array()
        .unwrap()
        .as_slice()
    );
    assert!(updated.release_history_complete);
    let restarted = open("1.0.0");
    assert_eq!(
        restarted.snapshot().release_history,
        updated.release_history
    );
    let path = root.path().join("state/update-release.json");
    let good = std::fs::read(&path).unwrap();
    restarted.check().unwrap();
    assert_eq!(
        restarted.snapshot().release_history,
        updated.release_history
    );
    assert!(restarted.snapshot().release_history_complete);
    assert_eq!(std::fs::read(path).unwrap(), good);
    let current = open("3.0.0");
    current.check().unwrap();
    assert_eq!(current.snapshot().state, "current");
    assert_eq!(server.join().unwrap(), requests.len());
}

#[test]
fn latest_only_cache_fetches_intermediate_notes_after_a_downgrade_and_304() {
    let root = emp_test_support::fixture_dir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let budget = test_timeout(retry::REQUEST_MARGIN);
    let unchanged = b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_vec();
    let history =
        r#"[{"tag_name":"v8.0.0","draft":false,"prerelease":false,"body":"Intermediate notes"}]"#;
    let replies = [
        (budget, page(&release(&base, "Newest"), false)),
        (budget, unchanged.clone()),
        (budget, page(history, false)),
        (budget, unchanged.clone()),
        (budget, unchanged),
    ];
    let server = thread::spawn(move || {
        retry::serve_checked(listener, replies, |n, request| {
            let path = if n == 2 || n == 4 {
                "/releases?per_page=32"
            } else {
                "/releases/latest"
            };
            assert!(request.starts_with(&format!("get {path} ")), "{request}");
            if n == 1 || n == 3 || n == 4 {
                assert!(request.contains("if-none-match: \"latest\""));
            }
        })
    });
    let open = |version| source_manager(root.path(), &base, version, "releases/latest");
    let current = open("9.0.0");
    current.check().unwrap();
    assert_eq!(current.snapshot().state, "current");

    let path = root.path().join("state/update-release.json");
    let mut cache: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    cache.as_object_mut().unwrap().remove("history_exhausted");
    cache["history_has_more"] = false.into();
    std::fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();

    let downgraded = open("7.0.0");
    assert!(!downgraded.snapshot().release_history_complete);
    downgraded.check().unwrap();
    let reopened = open("7.0.0");
    reopened.check().unwrap();
    for updater in [downgraded, reopened] {
        let snapshot = updater.snapshot();
        assert_eq!(snapshot.release_history[1]["version"], "v8.0.0");
        assert_eq!(snapshot.release_history[1]["body"], "Intermediate notes");
        assert!(snapshot.release_history_complete);
    }
    assert_eq!(server.join().unwrap(), 5);
}

#[test]
fn history_failure_keeps_the_update_available_and_old_cache_is_not_a_downgrade() {
    let root = emp_test_support::fixture_dir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let latest = page(&release(&base, "Newest"), false);
    let budget = test_timeout(retry::REQUEST_MARGIN);
    let history_failure =
        b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
    let server = thread::spawn(move || {
        retry::serve_checked(
            listener,
            [
                (budget, latest.clone()),
                (budget, history_failure),
                (budget, latest),
            ],
            |n, request| {
                let path = if n == 1 {
                    "/releases?per_page=32"
                } else {
                    "/releases/latest"
                };
                assert!(request.starts_with(&format!("get {path} ")), "{request}");
            },
        )
    });
    let updater = source_manager(root.path(), &base, "8.0.0", "releases/latest");
    updater.check().unwrap();
    let snapshot = updater.snapshot();
    assert_eq!(snapshot.state, "available");
    assert_eq!(snapshot.release_notes, "Newest");
    assert!(!snapshot.release_history_complete);
    assert_eq!(
        updater.0.asset.lock().unwrap().as_ref().unwrap().version,
        "9.0.0"
    );
    let current = source_manager(root.path(), &base, "9.0.0", "releases/latest");
    current.check().unwrap();
    assert_eq!(current.snapshot().state, "current");
    assert_eq!(server.join().unwrap(), 3);
    let newer = source_manager(root.path(), &base, "10.0.0", "releases/latest");
    assert!(newer.snapshot().latest_version.is_none());
    assert!(newer.snapshot().release_notes.is_empty());
}

#[test]
fn an_oversized_later_page_splits_at_the_same_offset_and_preserves_intermediate_notes() {
    let root = emp_test_support::fixture_dir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let notes = |version: &str| {
        serde_json::json!([{"tag_name":version,"draft":false,"prerelease":false,"body":version}])
            .to_string()
    };
    let budget = test_timeout(retry::REQUEST_MARGIN);
    let replies = [
        (budget, page(&release(&base, "Newest"), false)),
        (budget, page(&notes("v8.0.0"), true)),
        (budget, page(&" ".repeat(MAX_RELEASE_BYTES + 1), true)),
        (budget, page(&notes("v7.0.0"), true)),
        (budget, page(&notes("v6.0.0"), false)),
    ];
    let server = thread::spawn(move || {
        retry::serve_checked(listener, replies, |n, request| {
            let expected = [
                "/releases/latest",
                "/releases?per_page=32",
                "/releases?per_page=32&page=2",
                "/releases?per_page=16&page=3",
                "/releases?per_page=16&page=4",
            ];
            assert!(
                request.starts_with(&format!("get {} ", expected[n])),
                "{request}"
            );
        })
    });
    let updater = source_manager(root.path(), &base, "6.0.0", "releases/latest");
    updater.check().unwrap();
    let result = updater.snapshot();
    assert_eq!(result.state, "available");
    assert!(result.release_history_complete);
    assert_eq!(
        result
            .release_history
            .iter()
            .map(|x| x["version"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["v9.0.0", "v8.0.0", "v7.0.0"]
    );
    assert_eq!(server.join().unwrap(), 5);
}

#[test]
fn github_module_discovery_and_core_preflight_use_siblings_of_latest() {
    let root = emp_test_support::fixture_dir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let budget = test_timeout(retry::REQUEST_MARGIN);
    let replies = [
        (
            budget,
            page(r#"[{"tag_name":"v9.0.0","assets":null}]"#, true),
        ),
        (budget, page("[]", false)),
        (budget, page(&release(&base, "No manifest"), false)),
    ];
    let server = thread::spawn(move || {
        retry::serve_checked(listener, replies, |n, request| {
            let path = [
                "/releases?per_page=32",
                "/releases?per_page=32&page=2",
                "/releases/tags/v9.0.0",
            ][n];
            assert!(request.starts_with(&format!("get {path} ")), "{request}");
        })
    });
    let updater = source_manager(root.path(), &base, "8.0.0", "releases/latest");
    let query = crate::release::ModuleQuery {
        id: "team",
        api3_version: Some("1.0.0".into()),
        legacy_version: None,
        repair_api3: false,
    };
    let offers = updater
        .official_module_releases::<serde_json::Value>(
            &[query],
            crate::release::ModuleDownload::Update(None),
            |_| true,
        )
        .unwrap();
    assert!(matches!(
        offers.as_slice(),
        [Err(crate::UpdateError("package_missing"))]
    ));
    assert!(matches!(
        updater.core_release("9.0.0"),
        Err(crate::UpdateError("package_missing"))
    ));
    assert_eq!(server.join().unwrap(), 3);
}
