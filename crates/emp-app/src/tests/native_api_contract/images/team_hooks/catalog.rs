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
