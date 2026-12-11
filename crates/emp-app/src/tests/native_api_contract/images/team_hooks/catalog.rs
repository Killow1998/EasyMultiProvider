use super::*;
use crate::tests::catalog_api_contract::parsed_body;

const MODEL: &str = "provider/demo";
const ALIAS: &str = "Friendly/demo";
const CONTRIBUTED: &str = "team/contributed";
const SHARED_MODEL: &str = "shared/demo";
const FAMILY: &str = "aero/fixture";

fn configure(config: &mut Value) {
    config["providers"] = json!([
        {"id":"provider","name":"Friendly","base_url":"https://example.test/v1","protocol":"responses","api_key":"fixture"},
        {"id":SHARED,"name":"Workspace","base_url":"https://example.test/v1","protocol":"responses","api_key":"fixture"}
    ]);
    config["models"] = json!([
        {"id":MODEL,"provider":"provider","upstream_id":"demo"},
        {"id":SHARED_MODEL,"provider":SHARED,"upstream_id":"demo"}
    ]);
}

fn catalog_contract(
    server: &ServerHandle,
    root: &Path,
    behavior: Value,
    hook: impl Fn(Value) -> Result<Value, emp_modules::peer::ResponseError> + Send + Sync + 'static,
) -> ModuleProcess {
    install_contract(
        server,
        root,
        "team",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
        json!({(HookPhase::ProjectCatalog.method()):behavior}),
        hook,
    )
}

fn addition(id: &str, owner: &str) -> Value {
    json!({"id":id,"owner":owner,"model":{"display_name":"Contribution","family_id":FAMILY,
        "visibility":"list","input_modalities":["text","audio"]}})
}

fn client(server: &ServerHandle, version: &str) -> (Value, String) {
    let wire = request(
        server,
        &format!("/v1/models?client_version={version}"),
        &[&session_header(server)],
    );
    assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
    let etag = wire
        .split_once("\r\n\r\n")
        .unwrap()
        .0
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(name, value)| {
            name.eq_ignore_ascii_case("etag")
                .then(|| value.trim().to_owned())
        })
        .unwrap();
    (parsed_body(&wire), etag)
}

fn contains(models: &Value, key: &str, id: &str) -> bool {
    models
        .as_array()
        .unwrap()
        .iter()
        .any(|model| model[key] == id)
}

fn rejected_projection(hide: Value, add: Value) {
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, config| {
            configure(config);
            seed_profile(
                root,
                json!([]),
                json!({(SHARED):{"workspace":WORKSPACE,"share":SHARE,"version":1,
                "available":true,"expires_at":253402300799i64}}),
            );
        },
    );
    let projection = claim(json!({"hide":hide,"add":add}));
    let active = Arc::new(AtomicBool::new(false));
    let enabled = active.clone();
    let module = catalog_contract(&server, root.path(), json!("host_reply"), move |_| {
        Ok(if enabled.load(Ordering::Acquire) {
            projection.clone()
        } else {
            claim(json!({"hide":[],"add":[]}))
        })
    });
    let before = client(&server, "0.168.0");
    assert!(contains(&before.0["models"], "slug", SHARED_MODEL));
    active.store(true, Ordering::Release);
    assert_eq!(client(&server, "0.168.0"), before);
    let management = parsed_body(&request(
        &server,
        "/api/config",
        &[&session_header(&server)],
    ));
    assert!(contains(&management["catalog_models"], "id", MODEL));
    assert!(!contains(&management["catalog_models"], "id", CONTRIBUTED));
    server.shutdown().unwrap();
    drop(module);
}

#[test]
fn project_catalog_rejects_the_whole_delta_on_stable_id_conflict() {
    rejected_projection(
        json!([SHARED_MODEL]),
        json!([
            addition(CONTRIBUTED, "team"),
            addition(SHARED_MODEL, "team")
        ]),
    );
}

#[test]
fn project_catalog_rejects_the_whole_delta_on_final_alias_conflict() {
    rejected_projection(
        json!([]),
        json!([addition(CONTRIBUTED, "team"), addition(ALIAS, "team")]),
    );
}

#[test]
fn project_catalog_rejects_foreign_hides_and_additions() {
    rejected_projection(json!([MODEL]), json!([addition(CONTRIBUTED, "team")]));
    rejected_projection(json!([]), json!([addition(CONTRIBUTED, "other")]));
}

#[cfg(unix)]
#[test]
fn project_catalog_drives_management_publication_and_etag_preserving_aero_sources() {
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, config| {
            configure(config);
            seed_profile(
                root,
                json!([]),
                json!({(SHARED):{"workspace":WORKSPACE,"share":SHARE,"version":1,
            "available":false,"expires_at":253402300799i64}}),
            );
            install_aero_fixture(root);
            std::fs::write(
                root.join("codex/models.json"),
                json!({"models":[{"slug":"gpt-6.1-sol"},{"slug":"legacy-role","visibility":"hide"}]}).to_string(),
            ).unwrap();
            config["aero_profiles"] = json!([{"id":FAMILY,"name":"workflow",
            "planner":{"model":MODEL},"executor":{"model":"legacy-role"}}]);
        },
    );
    let session = session_header(&server);
    let before = client(&server, "0.168.0");
    assert!(!contains(&before.0["models"], "slug", "shared/demo"));
    assert!(contains(&before.0["models"], "slug", "aero/workflow"));
    let before_management = parsed_body(&request(&server, "/api/config", &[&session]));
    assert!(!contains(
        &before_management["catalog_models"],
        "id",
        "aero/workflow"
    ));
    let module = catalog_contract(&server, root.path(), json!("catalog_state"), |request| {
        let entries = request["params"]["input"]["entries"].as_array().unwrap();
        assert!(
            entries
                .contains(&json!({"id":SHARED_MODEL,"source":{"provider":SHARED},"owner":"team"}))
        );
        assert!(
            entries.contains(&json!({"id":MODEL,"source":{"provider":"provider"},"owner":null}))
        );
        assert!(entries.contains(&json!({"id":FAMILY,"source":"aero","owner":null})));
        Ok(claim(
            json!({"hide":[SHARED_MODEL],"add":[addition(CONTRIBUTED, "team")]}),
        ))
    });
    let management = parsed_body(&request(&server, "/api/config", &[&session]));
    let saved = post(
        &server,
        "/api/config",
        &serde_json::to_vec(&management).unwrap(),
        &[&session],
    );
    assert!(saved.starts_with("HTTP/1.1 200"), "{saved}");
    let saved = parsed_body(&saved);
    for public in [&management, &saved] {
        assert!(
            contains(&public["catalog_models"], "id", CONTRIBUTED),
            "{public}"
        );
        assert!(!contains(&public["catalog_models"], "id", SHARED_MODEL));
        let family = public["catalog_families"]
            .as_array()
            .unwrap()
            .iter()
            .find(|family| family["id"] == FAMILY)
            .unwrap();
        assert_eq!(
            family["routes"][0]["sources"],
            json!([MODEL, "legacy-role"])
        );
        assert!(contains(&family["routes"], "id", CONTRIBUTED), "{family}");
    }
    let (catalog, etag) = client(&server, "0.168.0");
    assert!(contains(&catalog["models"], "slug", ALIAS));
    assert!(contains(&catalog["models"], "slug", CONTRIBUTED));
    assert!(!contains(&catalog["models"], "slug", SHARED_MODEL));
    assert_ne!(etag, before.1);
    assert_eq!(etag, emp_state::catalog_etag(&catalog).unwrap());
    let (older, same_etag) = client(&server, "0.167.0");
    assert_ne!(older, catalog);
    assert_eq!(same_etag, etag);
    let (path, _) = crate::services::catalog::refresh_catalog(&server.state).unwrap();
    let published: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(published, older);
    server.shutdown().unwrap();
    drop(module);
}

#[test]
fn project_catalog_errors_leave_the_unprojected_catalog_available() {
    for (behavior, reason) in [
        (claim(json!(["bad reply"])), "InvalidReply"),
        (json!("disconnect"), "Exited"),
        (json!("block"), "Timeout"),
    ] {
        let (root, server) =
            image_server_with("http://127.0.0.1:1", "missing-test-codex", |_, config| {
                configure(config)
            });
        let before = client(&server, "0.168.0");
        let module = catalog_contract(&server, root.path(), behavior, |_| Ok(Value::Null));
        assert_eq!(client(&server, "0.168.0"), before);
        let events =
            crate::tests::internal_events_contract::flushed_journal(root.path(), &server.state);
        assert!(
            events
                .iter()
                .any(|event| event["event"] == "module_hook_failed"
                    && event["fields"]["phase"] == HookPhase::ProjectCatalog.method()
                    && event["fields"]["reason"] == reason),
            "{events:?}"
        );
        server.shutdown().unwrap();
        drop(module);
    }
}

fn shared_catalog_server(available: bool, base_url: &str) -> (TempDir, ServerHandle) {
    image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, config| {
            configure(config);
            config["providers"][0]["base_url"] = json!(base_url);
            seed_profile(
                root,
                json!([]),
                json!({
                    (SHARED):{"workspace":WORKSPACE,"share":SHARE,"version":1,
                        "available":available,"expires_at":253402300799i64}
                }),
            );
        },
    )
}

#[test]
fn confirmed_team_hide_overlays_the_published_catalog() {
    let (root, server) = shared_catalog_server(true, "http://127.0.0.1:1");
    let hiding = Arc::new(AtomicBool::new(false));
    let hide = hiding.clone();
    let team = catalog_contract(&server, root.path(), json!("host_reply"), move |_| {
        let hidden = hide.load(Ordering::Acquire).then_some(SHARED_MODEL);
        Ok(claim(
            json!({"hide":hidden.into_iter().collect::<Vec<_>>(),"add":[]}),
        ))
    });
    let invalid = hiding.clone();
    let broken = install_contract(
        &server,
        root.path(),
        "catalog-fixture",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
        json!({(HookPhase::ProjectCatalog.method()):"host_reply"}),
        move |_| {
            Ok(if invalid.load(Ordering::Acquire) {
                json!({"status":"invalid"})
            } else {
                json!({"status":"declined"})
            })
        },
    );

    published_catalog(&server);
    let (before, old_etag) = client(&server, "0.168.0");
    assert!(contains(&before["models"], "slug", SHARED_MODEL));
    let path = format!("/v1/models/{SHARED_MODEL}");
    let auth = session_header(&server);
    assert!(request(&server, &path, &[&auth]).starts_with("HTTP/1.1 200"));

    hiding.store(true, Ordering::Release);
    let (after, etag) = client(&server, "0.168.0");
    assert!(!contains(&after["models"], "slug", SHARED_MODEL), "{after}");
    assert!(!contains(
        &plain_catalog(&server)["data"],
        "id",
        SHARED_MODEL
    ));
    assert!(request(&server, &path, &[&auth]).starts_with("HTTP/1.1 404"));
    assert_ne!(old_etag, etag);
    assert_eq!(emp_state::catalog_etag(&after).unwrap(), etag);
    assert_eq!(
        crate::services::catalog::response_catalog_etag(&server.state),
        Some(etag)
    );
    server.shutdown().unwrap();
    drop((team, broken));
}

fn published_catalog(server: &ServerHandle) -> Value {
    let (path, _) = crate::services::catalog::refresh_catalog(&server.state).unwrap();
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn plain_catalog(server: &ServerHandle) -> Value {
    let wire = request(server, "/v1/models", &[&session_header(server)]);
    assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
    parsed_body(&wire)
}

#[test]
fn failed_team_catalog_projection_keeps_revoked_models_hidden() {
    assert_failed_team_catalog_projection(false);
}

#[test]
fn failed_team_catalog_projection_honors_core_denial_over_projected_permission() {
    assert_failed_team_catalog_projection(true);
}

fn assert_failed_team_catalog_projection(project_available: bool) {
    let (root, server) = shared_catalog_server(false, "https://example.test/v1");
    let mut contributions = vec![
        json!({"type":"catalog"}),
        json!({"type":"hook","phase":"project_catalog"}),
    ];
    if project_available {
        let mut config = server
            .state
            .backend
            .configuration
            .test_config()
            .lock()
            .unwrap();
        config["accounts"][1]["id"] = json!(SHARED);
        config["accounts"][1]["workspace_shared"] = json!(true);
        contributions.push(json!({"type":"hook","phase":"project_accounts"}));
    }
    let published = published_catalog(&server);
    let team = install_contract(
        &server,
        root.path(),
        "team",
        1,
        json!(contributions),
        json!({
            (HookPhase::ProjectAccounts.method()): project(json!({})),
            (HookPhase::ProjectCatalog.method()): "host_reply",
        }),
        |request| {
            if request["method"] == HookPhase::ProjectCatalog.method() {
                assert!(contains(
                    &request["params"]["input"]["entries"],
                    "id",
                    SHARED_MODEL
                ));
            }
            Ok(claim(json!(["invalid delta"])))
        },
    );
    if project_available {
        let config = server.state.backend.configuration.snapshot().unwrap();
        let projected = crate::modules::legacy_policy(&server.state)
            .account_projection(&config)
            .unwrap();
        assert_eq!(
            projected.effective["_emp_team_permissions"][SHARED]["available"],
            true
        );
    }
    let plain = plain_catalog(&server);
    let public = parsed_body(&request(
        &server,
        "/api/config",
        &[&session_header(&server)],
    ));
    assert!(crate::services::catalog::refresh_catalog(&server.state).is_err());
    let path = crate::services::catalog::generated_catalog_path(&server.state);
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap(),
        published
    );
    for (models, key, ordinary) in [
        (&plain["data"], "id", ALIAS),
        (&public["catalog_models"], "id", MODEL),
        (&published["models"], "slug", ALIAS),
    ] {
        assert!(contains(models, key, ordinary), "{models}");
        assert!(!contains(models, key, SHARED_MODEL), "{models}");
    }
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn catalog_projection_collects_empty_and_rejected_modules_before_team() {
    let (root, server) = shared_catalog_server(true, "https://example.test/v1");
    let team = catalog_contract(&server, root.path(), json!("host_reply"), |_| {
        Ok(claim(
            json!({"hide":[SHARED_MODEL],"add":[addition(CONTRIBUTED, "team")]}),
        ))
    });
    let conflict = Arc::new(AtomicBool::new(false));
    let enabled = Arc::clone(&conflict);
    let alpha = install_contract(
        &server,
        root.path(),
        "alpha",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
        json!({(HookPhase::ProjectCatalog.method()):"host_reply"}),
        move |_| {
            let additions = if enabled.load(Ordering::Acquire) {
                vec![addition("alpha/valid", "alpha"), addition(MODEL, "alpha")]
            } else {
                Vec::new()
            };
            Ok(claim(json!({"hide":[],"add":additions})))
        },
    );
    for rejected in [false, true] {
        conflict.store(rejected, Ordering::Release);
        let catalog = client(&server, "0.168.0").0;
        let models = &catalog["models"];
        assert!(!contains(models, "slug", SHARED_MODEL), "{models}");
        assert!(contains(models, "slug", CONTRIBUTED), "{models}");
        assert!(!contains(models, "slug", "alpha/valid"), "{models}");
        assert!(contains(models, "slug", ALIAS), "{models}");
    }
    server.shutdown().unwrap();
    drop((alpha, team));
}

#[test]
fn selection_rebuilds_after_a_newer_catalog_publication() {
    model_selection_with_publication_conflicts(1);
}

#[test]
fn selection_returns_conflict_after_three_newer_catalog_publications() {
    model_selection_with_publication_conflicts(3);
}

fn model_selection_with_publication_conflicts(conflicts: usize) {
    let upstream = OneShotUpstream::serve(1, |stream| {
        let body = br#"{"data":[{"id":"new"}]}"#;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
        stream.write_all(body).unwrap();
    });
    let (root, server) = shared_catalog_server(true, &upstream.base_url());
    let revoked = Arc::new(AtomicBool::new(false));
    let revoked_for_hook = Arc::clone(&revoked);
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let builds_for_hook = Arc::clone(&builds);
    let (entered, waiting) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = std::sync::Mutex::new(released);
    let team = catalog_contract(&server, root.path(), json!("host_reply"), move |request| {
        let hide = if revoked_for_hook.load(Ordering::Acquire) {
            vec![SHARED_MODEL]
        } else {
            Vec::new()
        };
        if request["method"] == HookPhase::ProjectCatalog.method()
            && contains(&request["params"]["input"]["entries"], "id", "provider/new")
            && builds_for_hook.fetch_add(1, Ordering::AcqRel) < conflicts
        {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
                .unwrap();
        }
        Ok(claim(json!({"hide":hide,"add":[]})))
    });
    assert!(contains(
        &published_catalog(&server)["models"],
        "slug",
        SHARED_MODEL
    ));
    let mut response = open_post_stream(
        &server,
        "/api/providers/discover",
        br#"{"provider":"provider","selected":["new"]}"#,
        &[&session_header(&server)],
    );
    assert_eq!(upstream.observed().0, "/v1/models");
    for _ in 0..conflicts {
        waiting
            .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
            .unwrap();
        revoked.store(true, Ordering::Release);
        assert!(!contains(
            &published_catalog(&server)["models"],
            "slug",
            SHARED_MODEL
        ));
        release.send(()).unwrap();
    }
    let wire = complete_response(&mut response);
    if conflicts == 3 {
        assert!(wire.starts_with("HTTP/1.1 409"), "{wire}");
        assert_eq!(builds.load(Ordering::Acquire), 3);
        assert!(!contains(
            &published_catalog(&server)["models"],
            "slug",
            "Friendly/new"
        ));
        let config = server.state.backend.configuration.snapshot().unwrap();
        assert!(!contains(&config["models"], "id", "provider/new"));
    } else {
        assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
        let saved: Value = serde_json::from_slice(
            &std::fs::read(parsed_body(&wire)["catalog_path"].as_str().unwrap()).unwrap(),
        )
        .unwrap();
        assert!(
            contains(&saved["models"], "slug", "Friendly/new"),
            "{saved}"
        );
        assert!(!contains(&saved["models"], "slug", SHARED_MODEL), "{saved}");
        assert_eq!(builds.load(Ordering::Acquire), 2);
    }
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn malformed_native_catalog_models_are_preserved_without_reaching_the_hook() {
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, _| {
            std::fs::write(root.join("codex/models.json"), json!({"models":[
            {"slug":"gpt-6.1-sol"}, {"display_name":"Missing slug"}, {"slug":17,"display_name":"Numeric slug"}
        ]}).to_string()).unwrap();
        },
    );
    let team = catalog_contract(&server, root.path(), json!("host_reply"), |request| {
        if request["method"] != HookPhase::ProjectCatalog.method() {
            return Ok(Value::Null);
        }
        let entries = &request["params"]["input"]["entries"];
        assert!(contains(entries, "id", "gpt-6.1-sol"), "{entries}");
        assert!(
            entries
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["id"].as_str().is_some_and(|id| !id.is_empty())),
            "{entries}"
        );
        Ok(claim(json!({"hide":[],"add":[]})))
    });
    let wire = request(&server, "/api/config", &[&session_header(&server)]);
    assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
    assert!(contains(
        &parsed_body(&wire)["catalog_models"],
        "id",
        "gpt-6.1-sol"
    ));
    let plain = plain_catalog(&server);
    assert!(contains(&plain["data"], "id", "gpt-6.1-sol"));
    assert!(
        plain["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|model| model["id"].is_string())
    );
    for catalog in [client(&server, "0.168.0").0, published_catalog(&server)] {
        let models = catalog["models"].as_array().unwrap();
        assert!(contains(&catalog["models"], "slug", "gpt-6.1-sol"));
        assert!(
            models.iter().any(|model| model["display_name"]
                .as_str()
                .is_some_and(|name| name.ends_with("Missing slug"))
                && model.get("slug").is_none()),
            "{models:?}"
        );
        assert!(
            models.iter().any(|model| model["display_name"]
                .as_str()
                .is_some_and(|name| name.ends_with("Numeric slug"))
                && model["slug"] == 17),
            "{models:?}"
        );
    }
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn catalog_projection_cannot_claim_a_services_historical_alias() {
    let (root, server) =
        image_server_with("http://127.0.0.1:1", "missing-test-codex", |_, config| {
            configure(config);
            config["providers"][0]["name"] = json!("Old");
        });
    let session = session_header(&server);
    let mut public = parsed_body(&request(&server, "/api/config", &[&session]));
    public["providers"][0]["name"] = json!("New");
    let wire = post(
        &server,
        "/api/config",
        &serde_json::to_vec(&public).unwrap(),
        &[&session],
    );
    assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
    let team = catalog_contract(&server, root.path(), json!("host_reply"), |_| {
        Ok(claim(
            json!({"hide":[],"add":[addition(CONTRIBUTED, "team"),addition("Old/demo", "team")]}),
        ))
    });
    let models = plain_catalog(&server);
    assert!(contains(&models["data"], "id", "New/demo"), "{models}");
    for rejected in ["Old/demo", CONTRIBUTED] {
        assert!(!contains(&models["data"], "id", rejected), "{models}");
    }
    let wire = request(&server, "/v1/models/Old%2Fdemo", &[&session]);
    assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn catalog_projection_cannot_claim_an_aero_workflows_historical_alias() {
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |_, config| {
            configure(config);
            config["aero_profiles"] = json!([{"id":FAMILY,"name":"current",
                "route_names":["aero/previous"], "planner":{"model":MODEL},"executor":{"model":MODEL}}]);
        },
    );
    let before = plain_catalog(&server);
    let team = catalog_contract(&server, root.path(), json!("host_reply"), |_| {
        Ok(claim(
            json!({"hide":[],"add":[addition(CONTRIBUTED, "team"),addition("aero/previous", "team")]}),
        ))
    });
    assert_eq!(plain_catalog(&server), before);
    server.shutdown().unwrap();
    drop(team);
}

#[cfg(unix)]
#[test]
fn executable_and_ordinary_projections_cannot_claim_an_api2_aero_history_name() {
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, config| {
            configure(config);
            install_aero_fixture(root);
            config["aero_profiles"] = json!([{"id":FAMILY,"name":"current",
                "route_names":["aero/previous"], "planner":{"model":MODEL},"executor":{"model":MODEL}}]);
        },
    );
    let claimed = Arc::new(std::sync::Mutex::new(("aero/previous", false, false)));
    let requested = claimed.clone();
    let team = catalog_contract(&server, root.path(), json!("host_reply"), move |_| {
        let (id, executable, alias) = *requested.lock().unwrap();
        let mut entry = addition(if alias { "team/aliased" } else { id }, "team");
        if alias {
            entry["aliases"] = json!([id]);
        }
        if executable {
            entry["family_id"] = json!("team/fixture");
            entry["backend_route_id"] = json!("team/route");
            entry["source_ids"] = json!([MODEL]);
        }
        Ok(claim(
            json!({"hide":[],"add":[addition(CONTRIBUTED, "team"),entry]}),
        ))
    });
    for id in ["aero/previous", FAMILY] {
        for executable in [false, true] {
            *claimed.lock().unwrap() = (id, executable, false);
            let models = plain_catalog(&server);
            assert_eq!(
                contains(&models["data"], "id", CONTRIBUTED),
                executable,
                "{id}: {models}"
            );
            assert!(contains(&models["data"], "id", "aero/current"), "{models}");
            assert!(!contains(&models["data"], "id", id), "{id}: {models}");
        }
    }
    for executable in [false, true] {
        *claimed.lock().unwrap() = (FAMILY, executable, true);
        let config = server.state.backend.configuration.snapshot().unwrap();
        let (catalog, routes) =
            crate::services::catalog::server_catalog_with_routes(&server.state, &config);
        assert_eq!(
            contains(&catalog["models"], "slug", "team/aliased"),
            executable
        );
        assert_eq!(
            contains(&catalog["models"], "slug", CONTRIBUTED),
            executable
        );
        assert_eq!(routes.resolve(FAMILY), Some(FAMILY));
    }
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn executable_projection_publishes_one_model_per_raw_id() {
    let (root, server) =
        image_server_with("http://127.0.0.1:1", "missing-test-codex", |_, config| {
            configure(config);
        });
    let team = catalog_contract(&server, root.path(), json!("host_reply"), |_| {
        let route = |alias: &str| {
            let mut entry = addition("team/route-model", "team");
            entry["family_id"] = json!("team/fixture");
            entry["backend_route_id"] = json!("team/route");
            entry["source_ids"] = json!([MODEL]);
            entry["aliases"] = json!([alias]);
            entry
        };
        Ok(claim(
            json!({"hide":[],"add":[route("team/first"),route("team/second")]}),
        ))
    });
    let models = plain_catalog(&server);
    let published = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|model| model["id"] == "team/route-model")
        .count();
    assert_eq!(published, 1, "{models}");
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn unsupported_catalog_addition_is_absent_from_all_views_and_etag() {
    let (root, server) =
        image_server_with("http://127.0.0.1:1", "missing-test-codex", |_, config| {
            configure(config)
        });
    let before = client(&server, "0.168.0");
    let older = client(&server, "0.167.0");
    let team = catalog_contract(&server, root.path(), json!("host_reply"), |_| {
        let mut unsupported = addition(CONTRIBUTED, "team");
        unsupported["model"]["supported_in_api"] = json!(false);
        Ok(claim(json!({"hide":[],"add":[unsupported]})))
    });
    let session = session_header(&server);
    let public = parsed_body(&request(&server, "/api/config", &[&session]));
    let wire = post(
        &server,
        "/api/config",
        &serde_json::to_vec(&public).unwrap(),
        &[&session],
    );
    assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
    for view in [public, parsed_body(&wire)] {
        assert!(
            !contains(&view["catalog_models"], "id", CONTRIBUTED),
            "{view}"
        );
    }
    assert!(!contains(
        &plain_catalog(&server)["data"],
        "id",
        CONTRIBUTED
    ));
    assert_eq!(client(&server, "0.168.0"), before);
    assert_eq!(client(&server, "0.167.0"), older);
    assert_eq!(published_catalog(&server), older.0);
    server.shutdown().unwrap();
    drop(team);
}

#[test]
fn hidden_executable_catalog_entries_keep_every_reserved_name() {
    reserved_aero_names(false);
}

#[test]
fn an_ordinary_model_only_takes_its_own_name_from_an_aero_pair() {
    reserved_aero_names(true);
}

fn reserved_aero_names(ordinary_current: bool) {
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, config| {
            configure(config);
            config["aero_profiles"] = json!([{"id":FAMILY,"name":"Current",
                "route_names":["aero/旧名"],"planner":{"model":SHARED_MODEL},
                "executor":{"model":MODEL}}]);
            if ordinary_current {
                config["models"].as_array_mut().unwrap().push(json!({
                    "id":"aero/Current","provider":"provider","upstream_id":"ordinary",
                }));
            }
            seed_profile(
                root,
                json!([]),
                json!({(SHARED):{
                    "workspace":WORKSPACE,"share":SHARE,"version":1,
                    "available":false,"expires_at":253402300799i64,
                }}),
            );
        },
    );
    let names = ["aero/Current", "aero/旧名", "aero/%E6%97%A7%E5%90%8D"];
    let aero = install_contract(
        &server,
        root.path(),
        "aero",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"},
            {"type":"settings_section","section":"aero_profiles"}]),
        json!({(HookPhase::ProjectCatalog.method()):"host_reply"}),
        move |request| {
            if request["method"] != HookPhase::ProjectCatalog.method() {
                return Ok(Value::Null);
            }
            let input = &request["params"]["input"];
            assert_eq!(input["own_settings"][0]["id"], FAMILY);
            assert!(input.get("accounts").is_none());
            let planner = if ordinary_current {
                MODEL
            } else {
                SHARED_MODEL
            };
            Ok(claim(json!({"hide":[],"add":[{
                "id":names[0],"owner":"aero","model":{"display_name":"Pair","context_window":64000},
                "family_id":FAMILY,"aliases":[names[1],names[2]],"source_ids":[planner,MODEL],
                "backend_route_id":FAMILY,
            }]})))
        },
    );
    let claim_name = Arc::new(std::sync::Mutex::new(None::<&str>));
    let requested = claim_name.clone();
    let team = catalog_contract(&server, root.path(), json!("host_reply"), move |request| {
        let input = &request["params"]["input"];
        assert!(input.get("own_settings").is_none());
        let add = requested.lock().unwrap().map_or_else(Vec::new, |name| {
            vec![addition(CONTRIBUTED, "team"), addition(name, "team")]
        });
        Ok(claim(json!({"hide":[SHARED_MODEL],"add":add})))
    });
    let visible = plain_catalog(&server);
    assert_eq!(contains(&visible["data"], "id", names[0]), ordinary_current,);
    assert!(!contains(&visible["data"], "id", SHARED_MODEL));
    let history = request(
        &server,
        "/v1/models/aero/%E6%97%A7%E5%90%8D",
        &[&session_header(&server)],
    );
    assert!(history.starts_with("HTTP/1.1 404"), "{history}");
    for name in names {
        *claim_name.lock().unwrap() = Some(name);
        let collision = plain_catalog(&server);
        let matches = collision["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|model| model["id"] == emp_state::config::client_model_id(name).as_ref())
            .count();
        assert_eq!(
            matches,
            usize::from(ordinary_current && name == names[0]),
            "{name}: {collision}"
        );
        assert!(
            !contains(&collision["data"], "id", CONTRIBUTED),
            "{collision}"
        );
    }
    *claim_name.lock().unwrap() = Some("team/free");
    assert!(contains(&plain_catalog(&server)["data"], "id", CONTRIBUTED));
    server.shutdown().unwrap();
    drop(team);
    drop(aero);
}

#[cfg(unix)]
#[test]
fn team_catalog_rebuilds_aggregate_and_aero_sources() {
    let legacy = (0..=2)
        .flat_map(|revoked| projected_routes_case(false, revoked..=revoked))
        .collect::<Vec<_>>();
    let current = projected_routes_case(true, 0..=2);
    assert!(current.windows(2).all(|pair| pair[0] != pair[1]));
    assert_eq!(current, legacy);
}

#[cfg(unix)]
fn projected_routes_case(api3: bool, stages: std::ops::RangeInclusive<usize>) -> Vec<String> {
    use emp_modules::aggregate_plan::PLAN;
    const SECOND: &str = "team-2234567890abcdef1234567890abcdef";
    const SECOND_MODEL: &str = "second/demo";
    const AGGREGATE: &str = "auto/demo";
    const AERO: &str = "aero/projected";
    const AGGREGATE_PAIR: &str = "aero/aggregate";
    let shared = [SHARED_MODEL, SECOND_MODEL];
    let revoked = *stages.start();
    let revocations = Arc::new(std::sync::atomic::AtomicUsize::new(revoked));
    let hook_revocations = revocations.clone();
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, config| {
            configure(config);
            let providers = config["providers"].as_array_mut().unwrap();
            providers.push(
                json!({"id":SECOND,"name":"Second","base_url":"https://example.test/v1",
            "protocol":"responses","api_key":"second-fixture"}),
            );
            let models = config["models"].as_array_mut().unwrap();
            models[1]["context_window"] = json!(32000);
            models.push(
                json!({"id":SECOND_MODEL,"provider":SECOND,"upstream_id":"demo",
            "context_window":96000}),
            );
            config["model_groups"] = json!([{"id":AGGREGATE,"name":"Combined","policy":"priority",
            "sources":shared}]);
            config["aero_profiles"] = json!([
                {"id":FAMILY,"name":"projected","planner":{"model":SHARED_MODEL},"executor":{"model":SECOND_MODEL}},
                {"id":"aero/aggregate-id","name":"aggregate","planner":{"model":AGGREGATE},"executor":{"model":MODEL}},
            ]);
            config["models"][0]["context_window"] = json!(128000);
            seed_profile(
                root,
                json!([]),
                json!({
                    (SHARED):{"workspace":WORKSPACE,"share":SHARE,"version":1,
                        "available":api3 || revoked == 0,"expires_at":253402300799i64},
                    (SECOND):{"workspace":WORKSPACE,"share":"2234567890abcdef1234567890abcdef","version":1,
                        "available":api3 || revoked < 2,"expires_at":253402300799i64},
                }),
            );
            if !api3 {
                install_team_catalog_fixture(root);
            }
        },
    );
    let team = api3.then(|| install_contract(
        &server, root.path(), "team", 1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"},
            {"type":"hook","phase":"check_access"},{"type":"hook","phase":"project_accounts"}]),
        json!({(HookPhase::ProjectCatalog.method()):"host_reply",
            (HookPhase::CheckAccess.method()):"host_reply",
            (HookPhase::ProjectAccounts.method()):claim(json!({"credentials":{},"permissions":{}}))}),
        move |request| {
            let revoked = hook_revocations.load(Ordering::Acquire);
            if request["method"] == HookPhase::ProjectCatalog.method() {
                return Ok(claim(json!({"hide":shared[..revoked],"add":[]})));
            }
            let source = request["params"]["input"]["selected_account"].as_str();
            Ok(if [SHARED, SECOND][..revoked].iter().any(|id| Some(*id) == source) {
                deny()
            } else {
                allow()
            })
        },
    ));
    let (candidates_seen, candidates) = mpsc::channel();
    let aggregate = install_contract(
        &server,
        root.path(),
        "aggregate",
        1,
        json!([{"type":"aggregate_plan"}]),
        json!({(PLAN):"host_reply"}),
        move |request| {
            if request["method"] != PLAN {
                return Ok(Value::Null);
            }
            let candidates = request["params"]["candidates"].as_array().unwrap();
            if candidates
                .first()
                .is_none_or(|first| first["id"] != "probe/model")
            {
                candidates_seen.send(candidates.clone()).unwrap();
            }
            Ok(if let Some(first) = candidates.first() {
                json!({"Ok":{"candidate_ids":[first["id"]],"rotate":false}})
            } else {
                json!({"Err":"fixture_empty_candidates"})
            })
        },
    );
    let aero = install_contract(
        &server,
        root.path(),
        "aero",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"},
            {"type":"settings_section","section":"aero_profiles"}]),
        json!({(HookPhase::ProjectCatalog.method()):"host_reply"}),
        move |request| {
            if request["method"] != HookPhase::ProjectCatalog.method() {
                return Ok(Value::Null);
            }
            let input = &request["params"]["input"];
            let sources = input["sources"].as_array().unwrap();
            let additions = input["own_settings"].as_array().unwrap().iter().map(|profile| {
                let roles = [&profile["planner"]["model"], &profile["executor"]["model"]];
                let window = roles.map(|id| sources.iter().find(|model| model["id"] == *id)
                    .and_then(|model| model["context_window"].as_u64()));
                let window = window[0].zip(window[1]).map(|(planner, executor)| planner.min(executor));
                json!({
                    "id":format!("aero/{}",profile["name"].as_str().unwrap()),
                    "owner":"aero","family_id":profile["id"],"source_ids":roles,
                    "backend_route_id":profile["id"],
                    "model":window.map(|window| json!({"visibility":"list","context_window":window})),
                    "management":window.map(|window| json!({"display_name":"Aero fixture","context_window":window})),
                })
            }).collect::<Vec<_>>();
            Ok(claim(json!({"hide":[],"add":additions})))
        },
    );

    let session = session_header(&server);
    let catalog = |catalog: &Value, id: &str, key: &str, field: &str| {
        catalog[field]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model[key] == id)
            .cloned()
            .unwrap_or_default()
    };
    let mut etags = Vec::new();
    for revoked in stages {
        if let Some(previous) = server.state.catalog.backend_routes() {
            revocations.store(revoked, Ordering::Release);
            crate::services::catalog::request_publication(&server.state);
            assert!(!previous.is_current(&server.state));
        }
        let published = published_catalog(&server);
        let routes = server.state.catalog.backend_routes().unwrap();
        assert!(routes.is_current(&server.state));
        assert_eq!(routes.routes.resolve(AERO), (revoked == 0).then_some(AERO));
        assert_eq!(contains(&published["models"], "slug", AERO), revoked == 0);
        let (rich, etag) = client(&server, "0.168.0");
        let plain = plain_catalog(&server);
        let public = parsed_body(&request(&server, "/api/config", &[&session]));
        let aggregate_model = catalog(&rich, AGGREGATE, "slug", "models");
        assert_eq!(
            aggregate_model["context_window"],
            match revoked {
                0 => json!(32000),
                1 => json!(96000),
                _ => Value::Null,
            },
            "API3 Team: {api3}, revoked: {revoked}"
        );
        assert_eq!(
            catalog(&rich, AGGREGATE_PAIR, "slug", "models")["context_window"],
            aggregate_model["context_window"],
        );
        let aggregate_view = catalog(&public, AGGREGATE, "id", "catalog_models");
        assert_eq!(aggregate_view.is_null(), revoked == 2, "{public}");
        if revoked < 2 {
            assert_eq!(
                aggregate_view["context_window"].as_u64().unwrap(),
                if revoked == 0 { 30400 } else { 91200 }
            );
        }
        assert_eq!(contains(&plain["data"], "id", AGGREGATE), revoked < 2);
        assert_eq!(contains(&plain["data"], "id", AERO), revoked == 0);
        let family = catalog(&public, FAMILY, "id", "catalog_families");
        assert_eq!(
            family["routes"][0]["sources"],
            if revoked == 0 {
                json!(shared)
            } else {
                Value::Null
            }
        );
        let detail = request(&server, &format!("/v1/models/{AERO}"), &[&session]);
        assert!(
            detail.starts_with(if revoked == 0 {
                "HTTP/1.1 200"
            } else {
                "HTTP/1.1 404"
            }),
            "{detail}"
        );
        let config = server.state.backend.configuration.snapshot().unwrap();
        let body = json!({"model":AGGREGATE,"input":"fixture"});
        let headers =
            std::collections::BTreeMap::from([("session-id".into(), "projected-aggregate".into())]);
        let mut context = crate::modules::AccessContext::default();
        context.incoming = Some(&headers);
        let route = crate::modules::legacy_policy(&server.state)
            .select_source(&config, body.as_object().unwrap(), context, None, None)
            .unwrap();
        let planned = candidates
            .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
            .unwrap();
        assert_eq!(
            planned
                .iter()
                .map(|item| item["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            shared[revoked..],
            "API3 Team: {api3}"
        );
        if revoked < 2 {
            assert_eq!(route.unwrap().provider_id, [SHARED, SECOND][revoked]);
        } else {
            assert!(matches!(
                route,
                Err(
                    crate::services::request_preparation::RequestPreparationError::Route(
                        emp_domain::RouteResolutionError::ProviderUnavailable(_)
                    )
                )
            ));
        }
        assert_eq!(etag, emp_state::catalog_etag(&rich).unwrap());
        etags.push(etag);
    }
    server.shutdown().unwrap();
    drop((team, aggregate, aero));
    etags
}

const REVIEW_PAIR: &str = "aero/review";
const REVIEW_HISTORY: &str = "aero/old-review";

fn review_pair(config: &mut Value, planner: &str) {
    config["aero_profiles"] = json!([{
        "id":FAMILY, "name":"review", "route_names":[REVIEW_HISTORY],
        "planner":{"model":planner}, "executor":{"model":MODEL}
    }]);
}

fn review_aero(server: &ServerHandle, root: &Path) -> ModuleProcess {
    install_contract(
        server,
        root,
        "aero",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"},
            {"type":"settings_section","section":"aero_profiles"}]),
        json!({(HookPhase::ProjectCatalog.method()):"host_reply"}),
        |request| {
            if request["method"] != HookPhase::ProjectCatalog.method() {
                return Ok(Value::Null);
            }
            let input = &request["params"]["input"];
            let profile = &input["own_settings"][0];
            let roles = [&profile["planner"]["model"], &profile["executor"]["model"]];
            let available = roles
                .iter()
                .all(|id| contains(&input["sources"], "id", id.as_str().unwrap()));
            Ok(claim(json!({"hide":[],"add":[{
                "id":REVIEW_PAIR, "owner":"aero", "family_id":FAMILY,
                "aliases":[REVIEW_HISTORY], "source_ids":roles, "backend_route_id":FAMILY,
                "model":available.then(|| json!({"visibility":"list","display_name":"Review pair"}))
            }]})))
        },
    )
}

#[cfg(unix)]
#[test]
fn projection_timeout_keeps_the_published_catalog_until_the_worker_retries() {
    use crate::services::catalog;
    let (root, server) =
        image_server_with("http://127.0.0.1:1", "missing-test-codex", |_, config| {
            configure(config);
            review_pair(config, MODEL);
        });
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let current = Arc::clone(&mode);
    let (entered, blocked) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = std::sync::Mutex::new(Some(resume));
    let margin = test_timeout(Duration::from_secs(5));
    let product_wait = HookPhase::ProjectCatalog.local_budget();
    let budget = margin.duration() + product_wait + product_wait;
    let team = catalog_contract(&server, root.path(), json!("host_reply"), move |event| {
        if event["method"] != HookPhase::ProjectCatalog.method() {
            return Ok(Value::Null);
        }
        let mode = current.load(Ordering::Acquire);
        if mode == 1 {
            let resume = resume.lock().unwrap().take();
            if let Some(resume) = resume {
                entered.send(()).unwrap();
                resume.recv_timeout(budget).unwrap();
            } else {
                return Ok(json!({"status":"invalid"}));
            }
        }
        let add = if mode == 0 {
            vec![addition(CONTRIBUTED, "team")]
        } else {
            Vec::new()
        };
        Ok(claim(json!({"hide":[],"add":add})))
    });
    let aero = review_aero(&server, root.path());
    let state = server.state.clone();
    let (path, _) = catalog::refresh_catalog(&state).unwrap();
    let before = std::fs::read(&path).unwrap();
    let before_view: Value = serde_json::from_slice(&before).unwrap();
    assert!(contains(&before_view["models"], "slug", REVIEW_PAIR));
    assert!(contains(&before_view["models"], "slug", CONTRIBUTED));
    let previous = state.catalog.backend_routes().unwrap();

    mode.store(1, Ordering::Release);
    let attempt = Observation::spawn({
        let state = state.clone();
        move |probe| {
            probe.observe(|_| catalog::refresh_catalog(&state));
        }
    });
    let done = attempt.begin(
        Deadline::starting_at(std::time::Instant::now() + product_wait, margin),
        "incomplete projection",
    );
    blocked.recv_timeout(budget).unwrap();
    assert!(done.wait().unwrap().is_err());
    let events = crate::tests::internal_events_contract::flushed_journal(root.path(), &state);
    assert!(
        events.iter().any(|event| {
            event["event"] == "module_hook_failed"
                && event["fields"]["module_id"] == "team"
                && event["fields"]["phase"] == HookPhase::ProjectCatalog.method()
                && event["fields"]["reason"] == "Timeout"
        }),
        "{events:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(Arc::ptr_eq(
        &previous,
        &state.catalog.backend_routes().unwrap()
    ));
    assert_eq!(previous.routes.resolve(REVIEW_HISTORY), Some(REVIEW_PAIR));
    let view = plain_catalog(&server);
    assert!(contains(&view["data"], "id", REVIEW_PAIR), "{view}");
    mode.store(2, Ordering::Release);
    release.send(()).unwrap();

    catalog::request_refresh(&state, false);
    let worker_state = state.clone();
    let worker = Observation::spawn(move |probe| {
        let request = probe.next_request().unwrap();
        *worker_state
            .lifecycle
            .test_hooks
            .before_catalog_wait
            .lock()
            .unwrap() = Some(Box::new(move || request.complete(())));
        catalog::run_refresh_worker(&worker_state);
    });
    let idle = worker.begin(
        Deadline::after(test_timeout(Duration::from_secs(10))),
        "catalog worker retry",
    );
    let result = idle.wait();
    state.request_shutdown();
    catalog::stop_refresh_worker(&state);
    drop(worker);
    result.unwrap();
    let after: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(!contains(&after["models"], "slug", CONTRIBUTED));
    assert!(contains(&after["models"], "slug", REVIEW_PAIR));
    assert!(!Arc::ptr_eq(
        &previous,
        &state.catalog.backend_routes().unwrap()
    ));
    server.shutdown().unwrap();
    drop((team, aero));
}

#[cfg(unix)]
#[test]
fn aggregate_catalog_reread_uses_the_captured_team_and_parent_deadline() {
    use emp_modules::aggregate_plan::PLAN;
    let group = "auto/fixture";
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, config| {
            configure(config);
            install_team_catalog_fixture(root);
            config["model_groups"] = json!([{"id":group,"name":"Fixture","policy":"priority","sources":[MODEL,"gpt-6.1-sol"]}]);
        },
    );
    let aggregate = install_contract(
        &server,
        root.path(),
        "aggregate",
        1,
        json!([{"type":"aggregate_plan"}]),
        json!({(PLAN):"host_reply"}),
        |request| {
            Ok(json!({"Ok":{
                "candidate_ids":[request["params"]["candidates"][0]["id"]],"rotate":false
            }}))
        },
    );
    let (projecting, projections) = mpsc::channel();
    let catalog = install_contract(
        &server,
        root.path(),
        "catalog-fixture",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
        json!({(HookPhase::ProjectCatalog.method()):"block"}),
        move |request| {
            if request["method"] == HookPhase::ProjectCatalog.method() {
                projecting
                    .send(request["params"]["operation_id"].clone())
                    .unwrap();
            }
            Ok(Value::Null)
        },
    );
    let state = &server.state;
    let policy = crate::modules::legacy_policy(state);
    assert!(policy.team_active());
    let hooks = policy.call_hooks(Some("captured-aggregate-catalog"), None);
    let retired = stage_api3_team_fixture(&server);
    let (new_call, calls) = mpsc::channel();
    let team = install_hooks(
        &server,
        root.path(),
        "team",
        json!("block"),
        allow(),
        move |request| {
            new_call.send(request).unwrap();
            Ok(Value::Null)
        },
    );
    retired.finish();
    let config = state.backend.configuration.snapshot().unwrap();
    let body = json!({"model":group,"input":"fixture"});
    let headers = BTreeMap::from([("session-id".into(), "captured-aggregate-catalog".into())]);
    let deadline = std::time::Instant::now() + HookPhase::ProjectAccounts.local_budget() / 5;
    let route = policy
        .select_source(
            &config,
            body.as_object().unwrap(),
            crate::modules::AccessContext::new(&headers, None)
                .with_hooks(&hooks)
                .with_deadline(Some(deadline)),
            None,
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(route.provider_id, "provider");
    let finished = std::time::Instant::now();
    let late_by = finished.saturating_duration_since(deadline);
    assert!(
        late_by.as_millis() < SCHEDULING_MARGIN_MS,
        "{late_by:?} past the parent deadline"
    );
    assert_eq!(
        projections
            .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
            .unwrap(),
        "captured-aggregate-catalog"
    );
    assert!(calls.try_recv().is_err());
    catalog
        .connection()
        .call(
            "module.release",
            Value::Null,
            test_timeout(Duration::from_secs(5)).duration(),
        )
        .unwrap();
    server.shutdown().unwrap();
    drop((aggregate, catalog, team));
}

#[cfg(unix)]
#[test]
fn api2_team_login_returns_the_committed_session_during_a_catalog_timeout() {
    use std::io::Write as _;
    let identity = json!({"workspace":{"id":WORKSPACE,"name":"Fixture"},
        "member":{"id":MEMBER,"role":"team_admin","sync":true,"publish":true}});
    let reply = {
        let mut reply = identity.clone();
        reply["token"] = json!("fixture-session");
        reply.to_string()
    };
    let upstream = OneShotUpstream::serve(1, move |stream| {
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
    });
    let base = upstream.base_url().trim_end_matches("/v1").to_owned();
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, _| {
            install_team_login_fixture(
                root,
                &format!(
                    r#"while read -r line; do
case "$line" in
    *'"action":"endpoint"'*) printf '%s\n' '{{"value":{{"url":"{base}/login","method":"post"}}}}' ;;
    *'"action":"identity"'*) printf '%s\n' '{{"value":{{"migration_allowed":true,"sync_allowed":true}}}}' ;;
    *) printf '%s\n' '{{"value":[]}}' ;;
esac
done"#
                ),
            );
        },
    );
    crate::modules::legacy_policy(&server.state).isolate_team_for_test();
    let contributor = install_contract(
        &server,
        root.path(),
        "catalog-fixture",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
        json!({(HookPhase::ProjectCatalog.method()):"block"}),
        |_| Ok(Value::Null),
    );
    let path = crate::services::catalog::generated_catalog_path(&server.state);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, br#"{"unpublished":true}"#).unwrap();
    let body = json!({"base":base,"name":"Fixture","password":"fixture-password"}).to_string();
    let wire = post(
        &server,
        "/api/team/login",
        body.as_bytes(),
        &[&session_header(&server)],
    );
    assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
    assert_eq!(parsed_body(&wire)["identity"], identity);
    let profile = crate::modules::legacy_policy(&server.state)
        .reopen_team_status_for_test(
            root.path().join("state/team-profile.json"),
            &server.state.backend.configuration.snapshot().unwrap(),
        )
        .unwrap();
    assert_eq!(profile["joined"], true);
    assert_eq!(std::fs::read(path).unwrap(), br#"{"unpublished":true}"#);
    server.shutdown().unwrap();
    drop(contributor);
}

#[test]
fn subscription_refresh_returns_saved_models_while_publication_retries() {
    use crate::services::catalog;
    use std::io::Write as _;
    let mut body = Some(br#"{"models":[{"slug":"fixture-refreshed","display_name":"Fixture"}]}"#);
    let upstream = OneShotUpstream::serve(2, move |stream| {
        if let Some(body) = body.take() {
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            stream.write_all(body).unwrap();
        }
    });
    let executable_dir = emp_test_support::fixture_dir().unwrap();
    let executable = executable_dir.path().join("fake-codex");
    emp_test_support::write_executable(&executable, "#!/bin/sh\nprintf 'codex-cli 0.150.0\\n'\n");
    let (root, server) = image_server_with(
        &upstream.base_url(),
        executable.to_str().unwrap(),
        |root, config| {
            std::fs::remove_file(root.join("codex/auth.json")).unwrap();
            config["accounts"].as_array_mut().unwrap().truncate(1);
        },
    );
    let path = catalog::generated_catalog_path(&server.state);
    let before = published_catalog(&server);
    let (entered, blocked) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = std::sync::Mutex::new(Some(resume));
    let budget = test_timeout(Duration::from_secs(5));
    let product_wait = HookPhase::ProjectCatalog.local_budget();
    let contributor = install_contract(
        &server,
        root.path(),
        "catalog-fixture",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
        json!({(HookPhase::ProjectCatalog.method()):"host_reply"}),
        move |event| {
            if event["method"] == HookPhase::ProjectCatalog.method()
                && let Some(resume) = resume.lock().unwrap().take()
            {
                entered.send(()).unwrap();
                let deadline =
                    Deadline::starting_at(std::time::Instant::now() + product_wait, budget);
                resume.recv_timeout(deadline.remaining()).unwrap();
            }
            Ok(json!({"status":"declined"}))
        },
    );
    let address = server.local_addr();
    let wire = crate::server::http::tests::json_request(
        address.port(),
        "/api/accounts/selected/models/refresh",
        &[&session_header(&server)],
        b"{}",
    );
    let deadline = Deadline::starting_at(std::time::Instant::now() + product_wait, budget);
    let mut socket = deadline.io(deadline.connect(address).unwrap());
    socket.write_all(&wire).unwrap();
    blocked.recv_timeout(budget.duration()).unwrap();
    let reply = crate::tests::complete_response_from(&mut socket, &deadline);
    release.send(()).unwrap();
    assert!(
        reply.starts_with("HTTP/1.1 200") && reply.contains("fixture-refreshed"),
        "{reply}"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap(),
        before
    );
    let (_, headers, _) = upstream.observed();
    assert_eq!(headers["authorization"], "Bearer selected-fixture");
    let events =
        crate::tests::internal_events_contract::flushed_journal(root.path(), &server.state);
    assert!(
        events.iter().any(|event| {
            event["event"] == "operation_finished"
                && event["fields"]["operation"] == "subscription_catalog_refresh"
                && event["fields"]["checks"]["account_catalog_persisted"] == true
                && event["fields"]["checks"]["catalog_published"] == false
        }),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| {
            event["event"] == "module_hook_failed"
                && event["fields"]["module_id"] == "catalog-fixture"
                && event["fields"]["reason"] == "Timeout"
        }),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| {
            event["event"] == "catalog_publication" && event["fields"]["success"] == false
        }),
        "the attempted publication keeps its own journal event: {events:?}"
    );

    let state = server.state.clone();
    let worker_state = state.clone();
    let worker = Observation::spawn(move |probe| {
        let request = probe.next_request().unwrap();
        *worker_state
            .lifecycle
            .test_hooks
            .before_catalog_wait
            .lock()
            .unwrap() = Some(Box::new(move || request.complete(())));
        catalog::run_refresh_worker(&worker_state);
    });
    let idle = worker.begin(
        Deadline::after(test_timeout(Duration::from_secs(5))),
        "subscription publication",
    );
    let result = idle.wait();
    state.request_shutdown();
    catalog::stop_refresh_worker(&state);
    drop(worker);
    result.unwrap();
    assert!(
        std::fs::read_to_string(path)
            .unwrap()
            .contains("Selected/fixture-refreshed")
    );
    assert!(
        upstream.observed.try_recv().is_err(),
        "the worker fetched a fresh account again"
    );
    server.shutdown().unwrap();
    drop(contributor);
}

#[test]
fn startup_recovers_the_integration_lease_when_catalog_projection_times_out() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use emp_codex::configuration::{IMAGE_MCP_FIELD, REALTIME_SIDEBAND_FIELD};
    let (root, server) =
        image_server_with(
            "http://127.0.0.1:1",
            "missing-test-codex",
            |root, config| {
                configure(config);
                let claims = json!({"https://api.openai.com/auth":{"chatgpt_plan_type":"free"}});
                let token = format!(
                    "fixture.{}.fixture",
                    URL_SAFE_NO_PAD.encode(claims.to_string())
                );
                std::fs::write(root.join("codex/auth.json"), json!({"tokens":{
                "access_token":"native-fixture","account_id":"native-fixture","id_token":token
            }}).to_string()).unwrap();
            },
        );
    let state = &server.state;
    let manager = &state.backend.integration.manager;
    let path = crate::services::catalog::generated_catalog_path(state);
    let port = server.local_addr().port();
    let previous = format!("http://127.0.0.1:{port}/v1");
    let desired = format!("http://localhost:{port}/v1");
    assert!(
        manager
            .enable_with_options(&previous, path.to_str(), true, Some(&previous), None)
            .unwrap()
            .ok()
    );
    let (entered, observing) = mpsc::channel();
    let contributor = catalog_contract(&server, root.path(), json!("block"), move |event| {
        if event["method"] == HookPhase::ProjectCatalog.method() {
            entered.send(()).unwrap();
        }
        Ok(Value::Null)
    });
    crate::services::startup::reconcile_with_base_url(state, &desired).unwrap();
    observing
        .recv_timeout(test_timeout(Duration::from_secs(5)).duration())
        .unwrap();
    let status = manager.status().unwrap();
    assert_eq!(
        status.fields["openai_base_url"].value.as_deref(),
        Some(desired.as_str())
    );
    assert_eq!(
        status.fields[REALTIME_SIDEBAND_FIELD].value.as_deref(),
        Some(desired.as_str())
    );
    assert!(!status.fields["model_catalog_json"].present);
    assert!(status.fields[IMAGE_MCP_FIELD].present);
    let events = crate::tests::internal_events_contract::flushed_journal(root.path(), state);
    assert!(
        events
            .iter()
            .any(|event| event["event"] == "module_hook_failed"
                && event["fields"]["reason"] == "Timeout"),
        "{events:?}"
    );
    server.shutdown().unwrap();
    drop(contributor);
}

#[test]
fn aggregate_uses_the_catalog_from_the_captured_generation() {
    let group = "auto/fixture";
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |_, config| {
            configure(config);
            config["model_groups"] = json!([{"id":group,"name":"Fixture","policy":"priority","sources":[MODEL,"gpt-6.1-sol"]}]);
        },
    );
    let request_id = "aggregate-catalog-reuse";
    let (projected, calls) = mpsc::channel();
    let team = catalog_contract(&server, root.path(), json!("host_reply"), move |request| {
        if request["params"]["operation_id"] == request_id {
            projected.send(()).unwrap();
        }
        Ok(claim(json!({"hide":[],"add":[]})))
    });
    let aggregate = install_contract(
        &server,
        root.path(),
        "aggregate",
        1,
        json!([{"type":"aggregate_plan"}]),
        json!({(emp_modules::aggregate_plan::PLAN):"host_reply"}),
        |request| {
            Ok(
                json!({"Ok":{"candidate_ids":[request["params"]["candidates"][0]["id"]],"rotate":false}}),
            )
        },
    );
    let state = &server.state;
    published_catalog(&server);
    let index = state.catalog.backend_routes().unwrap();
    assert!(index.is_current(state));
    assert!(contains(&index.catalog["models"], "slug", group));
    let headers = BTreeMap::from([
        ("session-id".into(), "same-generation".into()),
        ("X-EMP-Request-ID".into(), request_id.into()),
    ]);
    let prepared = crate::services::request_preparation::prepare_request(
        state,
        json!({"model":group,"input":[]}),
        crate::services::request_preparation::RequestOperation::Responses,
        crate::modules::AccessContext::new(&headers, None),
    )
    .unwrap();
    assert_eq!(prepared.route.model.value()["_emp_aggregate_source"], MODEL);
    assert!(calls.try_recv().is_err());
    server.shutdown().unwrap();
    drop((team, aggregate));
}

#[test]
fn provider_projection_keeps_duplicate_login_native_model() {
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, config| {
            configure(config);
            config["models"][1]["id"] = json!("local/demo");
            config["accounts"][0]["prefix"] = json!("local");
            std::fs::write(
                root.join("codex/models.json"),
                br#"{"models":[{"slug":"demo"}]}"#,
            )
            .unwrap();
            review_pair(config, "demo");
            seed_profile(
                root,
                json!([]),
                json!({
                    (SHARED):{"workspace":WORKSPACE,"share":SHARE,"version":1,
                        "available":true,"expires_at":253402300799i64},
                }),
            );
        },
    );
    let config = server.state.backend.configuration.snapshot().unwrap();
    let auth = std::fs::read(&server.state.backend.codex.auth_path).unwrap();
    server
        .state
        .backend
        .configuration
        .vault
        .write_encrypted_json(
            Path::new(config["accounts"][0]["auth_file"].as_str().unwrap()),
            &serde_json::from_slice(&auth).unwrap(),
        )
        .unwrap();
    let revoked = Arc::new(AtomicBool::new(false));
    let hook_revoked = revoked.clone();
    let team = catalog_contract(&server, root.path(), json!("host_reply"), move |_| {
        let hide = hook_revoked
            .load(Ordering::Acquire)
            .then_some("local/demo")
            .into_iter()
            .collect::<Vec<_>>();
        Ok(claim(json!({"hide":hide,"add":[]})))
    });
    let aero = review_aero(&server, root.path());
    let raw_catalog = || crate::services::catalog::server_catalog(&server.state, &config);
    let before = raw_catalog();
    assert!(
        contains(&before["models"], "slug", "local/demo"),
        "{before}"
    );
    assert!(contains(&before["models"], "slug", REVIEW_PAIR), "{before}");
    revoked.store(true, Ordering::Release);
    let after = raw_catalog();
    assert!(!contains(&after["models"], "slug", "local/demo"), "{after}");
    let models = plain_catalog(&server);
    assert!(contains(&models["data"], "id", "demo"), "{models}");
    assert!(contains(&models["data"], "id", REVIEW_PAIR), "{models}");
    let public = parsed_body(&request(
        &server,
        "/api/config",
        &[&session_header(&server)],
    ));
    assert!(
        contains(&public["catalog_models"], "id", "demo"),
        "{public}"
    );
    server.shutdown().unwrap();
    drop((team, aero));
}

#[cfg(unix)]
const EXPIRY_GROUP: &str = "auto/review";
#[cfg(unix)]
const EXPIRY: i64 = 4_102_444_800;

#[test]
fn catalog_deadline_includes_the_share_bound_to_a_personal_account() {
    let (_root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, config| {
            config["accounts"] = json!([
                {"id":"kept","name":"Kept","prefix":"kept","workspace_shared":true},
                {"id":SHARED,"name":"Later","prefix":"later","workspace_shared":true},
            ]);
            seed_profile(
                root,
                json!([]),
                json!({
                    "team-2234567890abcdef1234567890abcdef":{
                        "workspace":WORKSPACE,"share":"2234567890abcdef1234567890abcdef",
                        "version":1,"available":true,"expires_at":4_102_444_800_i64,"local_account":"kept"},
                    (SHARED):{"workspace":WORKSPACE,"share":SHARE,"version":1,
                        "available":true,"expires_at":4_102_444_900_i64},
                }),
            );
        },
    );
    let config = server.state.backend.configuration.snapshot().unwrap();
    let (_, catalog) = crate::modules::legacy_policy(&server.state).execution_catalog(
        &config,
        4_102_444_700.0,
        None,
        None,
    );
    assert_eq!(catalog.expires_at, Some(4_102_444_800));
    server.shutdown().unwrap();
}

/// Shared grant expiring at `EXPIRY`; with `arm` set, the next Team
/// projection answers from the pre-expiry clock and then crosses `EXPIRY`.
#[cfg(unix)]
/// `arm` moves the catalog clock to the grant expiry during the next Team
/// projection and then runs `armed` there.
fn expiry_server(
    arm: Arc<AtomicBool>,
    armed: fn(&crate::app::ServerState),
) -> (TempDir, ServerHandle, impl Sized) {
    const AGGREGATE: &str = EXPIRY_GROUP;
    const INACTIVE: &str = "team-2234567890abcdef1234567890abcdef";
    const INACTIVE_MODEL: &str = "inactive/demo";
    let (root, server) = image_server_with(
        "http://127.0.0.1:1",
        "missing-test-codex",
        |root, config| {
            configure(config);
            config["providers"].as_array_mut().unwrap().push(json!({
                "id":INACTIVE,"name":"Inactive","base_url":"https://example.test/v1",
                "protocol":"responses","api_key":"fixture",
            }));
            config["models"].as_array_mut().unwrap().push(json!({
                "id":INACTIVE_MODEL,"provider":INACTIVE,"upstream_id":"demo",
            }));
            config["model_groups"] = json!([{
                "id":AGGREGATE,"name":"Combined","policy":"priority","sources":[SHARED_MODEL,INACTIVE_MODEL],
            }]);
            review_pair(config, AGGREGATE);
            seed_profile(
                root,
                json!([]),
                json!({
                    (SHARED):{"workspace":WORKSPACE,"share":SHARE,"version":1,
                        "available":true,"expires_at":EXPIRY},
                    (INACTIVE):{"workspace":WORKSPACE,"share":"2234567890abcdef1234567890abcdef",
                        "version":1,"available":false,"expires_at":EXPIRY},
                }),
            );
        },
    );
    let state = server.state.clone();
    let hook_state = state.clone();
    let team = catalog_contract(&server, root.path(), json!("host_reply"), move |_| {
        let expired = hook_state.lifecycle.test_hooks.catalog_now() >= EXPIRY as f64;
        let hide = if expired {
            &[INACTIVE_MODEL, SHARED_MODEL][..]
        } else {
            &[INACTIVE_MODEL][..]
        };
        if arm.swap(false, Ordering::AcqRel) {
            *hook_state
                .lifecycle
                .test_hooks
                .catalog_clock
                .lock()
                .unwrap() = Some(EXPIRY as f64);
            armed(&hook_state);
        }
        Ok(claim(json!({"hide":hide,"add":[]})))
    });
    let aggregate = install_contract(
        &server,
        root.path(),
        "aggregate",
        1,
        json!([{"type":"aggregate_plan"}]),
        json!({(emp_modules::aggregate_plan::PLAN):"host_reply"}),
        |request| {
            Ok(json!({"Ok":{
                "candidate_ids":[request["params"]["candidates"][0]["id"]],"rotate":false,
            }}))
        },
    );
    let aero = review_aero(&server, root.path());
    (root, server, (team, aggregate, aero))
}

#[cfg(unix)]
#[test]
fn expiry_during_an_incomplete_projection_keeps_catalog_and_routes_in_agreement() {
    let arm = Arc::new(AtomicBool::new(false));
    let (root, server, modules) = expiry_server(arm.clone(), |_| {});
    let state = &server.state;
    let (_, old_etag) = client(&server, "0.168.0");
    published_catalog(&server);
    let broken = install_contract(
        &server,
        root.path(),
        "catalog-fixture",
        1,
        json!([{"type":"catalog"},{"type":"hook","phase":"project_catalog"}]),
        json!({(HookPhase::ProjectCatalog.method()):{"status":"invalid"}}),
        |_| Ok(Value::Null),
    );
    let expire_on_projection = || {
        *state.lifecycle.test_hooks.catalog_clock.lock().unwrap() = Some((EXPIRY - 1) as f64);
        arm.store(true, Ordering::Release);
        state.backend.modules.registry.invalidate_catalog();
    };

    expire_on_projection();
    let (catalog, etag) = client(&server, "0.168.0");
    assert!(!arm.load(Ordering::Acquire));
    assert_ne!(old_etag, etag);
    for id in [SHARED_MODEL, EXPIRY_GROUP, REVIEW_PAIR] {
        assert!(!contains(&catalog["models"], "slug", id), "{catalog}");
    }
    let session = session_header(&server);
    let detail = request(&server, "/v1/models/gpt-6.1-sol", &[&session]);
    assert!(detail.starts_with("HTTP/1.1 200"), "{detail}");

    let turn =
        json!({"type":"response.create","model":REVIEW_HISTORY,"input":"fixture","stream":true});
    expire_on_projection();
    let reply = post(
        &server,
        "/v1/responses",
        turn.to_string().as_bytes(),
        &[&session],
    );
    assert!(!arm.load(Ordering::Acquire));
    assert!(reply.starts_with("HTTP/1.1 503"), "{reply}");
    let code = parsed_body(&reply)["error"]["code"].clone();
    assert_eq!(code, "aero_runtime_unavailable");

    let mut socket = emp_test_support::websocket::ClientWebSocket::connect(
        &format!("ws://{}/v1/responses", server.local_addr()),
        &BTreeMap::from([
            ("x-emp-session".into(), server.session_token()),
            ("originator".into(), "codex".into()),
        ]),
        test_timeout(Duration::from_secs(5)).duration(),
    )
    .unwrap();
    expire_on_projection();
    socket.send_json(&turn).unwrap();
    let metadata = socket.receive_json().unwrap().unwrap();
    let reply = socket.receive_json().unwrap().unwrap();
    assert!(!arm.load(Ordering::Acquire));
    assert_eq!(metadata["headers"]["x-models-etag"], etag, "{metadata}");
    assert_eq!(reply["status"], 503, "{reply}");
    assert_eq!(reply["error"]["code"], code, "{reply}");
    drop(socket);
    server.shutdown().unwrap();
    drop((modules, broken));
}

#[cfg(unix)]
#[test]
fn refresh_reprojects_when_a_grant_expires_during_projection() {
    use crate::services::catalog;
    let arm = Arc::new(AtomicBool::new(false));
    let (_root, server, modules) = expiry_server(Arc::clone(&arm), |_| {});
    arm.store(true, Ordering::Release);
    let (path, count) = catalog::refresh_catalog(&server.state).unwrap();
    assert!(!arm.load(Ordering::Acquire));
    let after: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(count, after["models"].as_array().unwrap().len());
    for id in [EXPIRY_GROUP, REVIEW_PAIR] {
        assert!(!contains(&after["models"], "slug", id), "{after}");
    }
    server.shutdown().unwrap();
    drop(modules);
}

/// A newer publication reached disk while this projection crossed the
/// expiry: the older refresh reports the landed catalog and does not
/// project again.
#[cfg(unix)]
#[test]
fn superseded_refresh_reports_the_landed_catalog_across_expiry() {
    use crate::services::catalog;
    let arm = Arc::new(AtomicBool::new(false));
    let (_root, server, modules) = expiry_server(Arc::clone(&arm), catalog::land_newer_catalog);
    let before = published_catalog(&server);
    assert!(
        contains(&before["models"], "slug", EXPIRY_GROUP),
        "{before}"
    );
    assert_ne!(before["models"].as_array().unwrap().len(), 1);
    arm.store(true, Ordering::Release);
    let (path, count) = catalog::refresh_catalog(&server.state).unwrap();
    assert!(!arm.load(Ordering::Acquire));
    let after = std::fs::read_to_string(path).unwrap();
    assert_eq!(
        after,
        catalog::NEWER_CATALOG,
        "the superseded refresh must not publish"
    );
    assert_eq!(
        count, 1,
        "the superseded refresh reports the landed catalog"
    );
    server.shutdown().unwrap();
    drop(modules);
}

#[cfg(unix)]
#[test]
fn shared_expiry_republishes_aggregate_and_aero_without_a_write() {
    use crate::services::catalog;
    const AGGREGATE: &str = EXPIRY_GROUP;
    let (_root, server, modules) = expiry_server(Arc::new(AtomicBool::new(false)), |_| {});
    let state = server.state.clone();
    let before = published_catalog(&server);
    let previous = state.catalog.backend_routes().unwrap();
    assert!(previous.is_current(&state));
    assert_eq!(previous.routes.resolve(REVIEW_HISTORY), Some(REVIEW_PAIR));
    for id in [AGGREGATE, REVIEW_PAIR] {
        assert!(contains(&before["models"], "slug", id), "{before}");
    }
    let (_, etag) = client(&server, "0.168.0");

    *state.lifecycle.test_hooks.catalog_clock.lock().unwrap() = Some(EXPIRY as f64);
    let (live, new_etag) = client(&server, "0.168.0");
    assert_ne!(new_etag, etag);
    for id in [AGGREGATE, REVIEW_PAIR] {
        assert!(!contains(&live["models"], "slug", id), "{live}");
    }
    let worker_state = state.clone();
    let worker = Observation::spawn(move |probe| {
        let request = probe.next_request().unwrap();
        *worker_state
            .lifecycle
            .test_hooks
            .before_catalog_wait
            .lock()
            .unwrap() = Some(Box::new(move || request.complete(())));
        catalog::run_refresh_worker(&worker_state);
    });
    let idle = worker.begin(
        Deadline::after(test_timeout(Duration::from_secs(5))),
        "expiry publication",
    );
    let result = idle.wait();
    state.request_shutdown();
    catalog::stop_refresh_worker(&state);
    drop(worker);
    result.unwrap();
    let path = catalog::generated_catalog_path(&state);
    let after: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(!previous.is_current(&state));
    let current = state.catalog.backend_routes().unwrap();
    assert!(current.is_current(&state));
    assert_eq!(current.routes.resolve(REVIEW_PAIR), None);
    assert_eq!(current.routes.resolve(REVIEW_HISTORY), None);
    for id in [AGGREGATE, REVIEW_PAIR] {
        assert!(!contains(&after["models"], "slug", id), "{after}");
    }
    server.shutdown().unwrap();
    drop(modules);
}

#[test]
fn catalog_etag_preserves_aero_before_ordinary_contributions() {
    let (root, server) =
        image_server_with("http://127.0.0.1:1", "missing-test-codex", |_, config| {
            configure(config);
            review_pair(config, MODEL);
        });
    let aero = review_aero(&server, root.path());
    let (mut expected, _) = client(&server, "0.168.0");
    let contribution = addition(CONTRIBUTED, "team");
    expected["models"].as_array_mut().unwrap().push(json!({
        "slug":CONTRIBUTED,"visibility":"list","display_name":"Contribution",
        "family_id":FAMILY,"input_modalities":["text","audio"],
        "auto_review_model_override":CONTRIBUTED,
    }));
    let team = catalog_contract(&server, root.path(), json!("host_reply"), move |_| {
        Ok(claim(json!({"hide":[],"add":[contribution]})))
    });
    let (catalog, etag) = client(&server, "0.168.0");
    let order = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|model| model["slug"].as_str())
        .filter(|id| [REVIEW_PAIR, CONTRIBUTED].contains(id))
        .collect::<Vec<_>>();
    assert_eq!(order, [REVIEW_PAIR, CONTRIBUTED]);
    assert_eq!(catalog, expected);
    assert_eq!(etag, emp_state::catalog_etag(&expected).unwrap());
    server.shutdown().unwrap();
    drop((team, aero));
}
