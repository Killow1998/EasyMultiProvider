use crate::support::{
    Upstream, Workspace, io_timeout,
    modules::{BuiltModule, ModuleEmp},
};
use emp_modules::{
    handshake::{INITIALIZE, Initialize, Initialized},
    manifest::HOST_API_V3,
    peer::{Handlers, Peer, Side},
};
use emp_test_support::{Deadline, OwnedChild};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, BufReader, PipeReader, PipeWriter, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(unix)]
use emp_modules::peer::CallError;
mod gaps;
#[cfg(unix)]
mod handoff;

fn package() -> PathBuf {
    let path = super::package_path(true);
    let digest = Sha256::digest(fs::read(&path).unwrap());
    super::assert_package_digest(true, &format!("{digest:x}"));
    path
}

pub(super) fn aero_install(workspace: &Workspace, v3: bool) -> Value {
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let artifact = super::packaged_module(v3).stage(&directory);
    if v3 {
        json!({"enabled":true,"versions":{},"by_host_api":{"3":{"artifact":artifact}}})
    } else {
        json!({"enabled":true,"versions":{},"artifact":artifact})
    }
}

pub(super) fn start_aero(workspace: &Workspace, v3: bool, aggregate: bool) -> ModuleEmp {
    let directory = workspace.root.join("state/modules");
    let mut modules = json!({"aero":aero_install(workspace, v3)});
    if aggregate {
        let artifact = BuiltModule::current("aggregate").stage(&directory);
        modules["aggregate"] = json!({"enabled":true,"versions":{},"artifact":artifact});
    }
    start_with_modules(workspace, &modules)
}

pub(super) fn save_modules(workspace: &Workspace, modules: &Value) {
    fs::write(
        workspace.root.join("state/modules/modules.json"),
        modules.to_string(),
    )
    .unwrap();
}

fn start_with_modules(workspace: &Workspace, modules: &Value) -> ModuleEmp {
    save_modules(workspace, modules);
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    ModuleEmp::spawn(workspace, command)
}

fn pair(id: &str, name: &str, planner: &str) -> Value {
    json!({"id":id,"name":name,
        "planner":{"model":planner},"executor":{"model":"responses/model"}})
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_can_save_its_first_pair() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let path = "/api/config";
    let emp = start_aero(&workspace, true, false);
    let mut public = super::report(&emp, path);
    let original = public["aero_profiles"].clone();
    public["aero_profiles"] = Value::Null;
    let invalid = emp.post(path, &public);
    assert_eq!(invalid.status, 400, "{}", invalid.text());
    public["aero_profiles"] = json!([pair("aero/first", "First", "test/model")]);
    let saved = emp.post(path, &public);
    assert_eq!(saved.status, 200, "{}", saved.text());
    assert_eq!(original, json!([]));
    assert_eq!(
        super::report(&emp, path)["aero_profiles"][0]["name"],
        "First"
    );
    emp.stop();
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_uses_first_legacy_owner_and_keeps_unrelated_pairs() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["aero_profiles"] = json!([
        pair("aero/first", "A%", "test/model"),
        pair("aero/second", "A%25", "missing/model"),
        pair("aero/independent", "Independent", "test/model"),
    ]);
    workspace.write_config(config);
    let emp = start_aero(&workspace, true, false);
    let catalog = super::catalog(&emp);
    assert!(
        catalog
            .iter()
            .any(|model| model["slug"] == "aero/Independent")
    );
    let first_owner = emp.get("/v1/models/aero/A%2525");
    assert_eq!(first_owner.status, 200, "{}", first_owner.text());
    let second = emp.get("/v1/models/aero/A%252525");
    assert_eq!(second.status, 404, "{}", second.text());

    let mut public = super::report(&emp, "/api/config");
    public["aero_profiles"][2]["name"] = json!("Renamed");
    let saved = emp.post("/api/config", &public);
    assert_eq!(saved.status, 200, "{}", saved.text());
    public = saved.json();
    public["aero_profiles"]
        .as_array_mut()
        .unwrap()
        .push(pair("aero/new", "A%2525", "test/model"));
    let rejected = emp.post("/api/config", &public);
    assert_eq!(rejected.status, 400, "{}", rejected.text());
    assert_eq!(rejected.json()["error"]["message"], "aero.duplicate_name");
    emp.stop();
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_rejects_a_raw_name_hidden_by_a_legacy_encoded_ambiguity() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    let mut first = pair("aero/first", "A%", "test/model");
    first["route_names"] = json!(["aero/A%2525"]);
    config["aero_profiles"] = json!([first, pair("aero/second", "A%25", "test/model")]);
    workspace.write_config(config);
    let emp = start_aero(&workspace, true, false);
    let before = fs::read(&workspace.config_path).unwrap();
    let mut public = super::report(&emp, "/api/config");
    public["aero_profiles"][0]["name"] = json!("A%25");
    public["aero_profiles"][1]["name"] = json!("B");
    let rejected = emp.post("/api/config", &public);
    assert_eq!(rejected.status, 400, "{}", rejected.text());
    assert_eq!(rejected.json()["error"]["message"], "aero.duplicate_name");
    assert_eq!(fs::read(&workspace.config_path).unwrap(), before);
    emp.stop();
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_pairs_inherit_large_templates_without_sending_them_to_aero() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let template = "a".repeat(4 * 1024 * 1024);
    fs::write(
        workspace.root.join("native.json"),
        json!({"models":[
            {"slug":"native-template","base_instructions":template},
            {"slug":["not", "a", "slug"]}
        ]})
        .to_string(),
    )
    .unwrap();
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["aero_profiles"] = json!(
        (0..5)
            .map(|i| pair(
                &format!("aero/large-{i}"),
                &format!("Large-{i}"),
                "test/model",
            ))
            .collect::<Vec<_>>()
    );
    workspace.write_config(config);
    let emp = start_aero(&workspace, true, false);
    let plain = super::report(&emp, "/v1/models");
    assert!(
        plain["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "aero/Large-4")
    );
    let published = emp.post("/api/catalog/refresh", &json!({}));
    assert_eq!(published.status, 200, "{}", published.text());
    let path = emp_state::generated_catalog_path(Some(&workspace.codex_home));
    let catalog: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let model = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == "aero/Large-4")
        .unwrap();
    assert!(
        model["base_instructions"] == template,
        "planner template was lost"
    );
    emp.stop();
}

#[test]
#[ignore = "needs packaged Aero and Aggregate; run cargo xtask module-e2e"]
fn packaged_aero_management_agrees_after_aggregate_is_disabled() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["model_groups"] = json!([{"id":"auto/pair","name":"Aggregate role",
        "sources":["test/model","responses/model"]}]);
    let mut views = Vec::new();
    for v3 in [false, true] {
        workspace.write_config(config.clone());
        let emp = start_aero(&workspace, v3, true);
        let mut public = super::report(&emp, "/api/config");
        public["aero_profiles"] = json!([pair("aero/agg", "Aggregate", "auto/pair")]);
        let saved = emp.post("/api/config", &public);
        assert_eq!(saved.status, 200, "{}", saved.text());
        assert_eq!(emp.get("/v1/models/aero/Aggregate").status, 200);
        emp.change("aggregate", "disable");
        assert_eq!(emp.get("/v1/models/aero/Aggregate").status, 404);
        let mut public = super::report(&emp, "/api/config");
        assert_eq!(
            public.as_object_mut().unwrap().remove("port"),
            Some(json!(emp.port))
        );
        for key in ["catalog_models", "catalog_families"] {
            assert!(
                public[key].as_array().unwrap().iter().any(|entry| {
                    entry["id"]
                        == if key == "catalog_models" {
                            "aero/Aggregate"
                        } else {
                            "aero/agg"
                        }
                }),
                "{key}: {}",
                public[key]
            );
        }
        for key in ["instance", "revision"] {
            public.as_object_mut().unwrap().remove(key);
        }
        views.push(public);
        emp.stop();
    }
    assert_eq!(
        views[0], views[1],
        "configuration content survives the restart"
    );
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_cold_start_and_disable() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["aero_profiles"] = json!([{"id":"aero/cold","name":"Cold",
        "planner":{"model":"responses/model","effort":"high"},"executor":{"model":"responses/model"}}]);
    workspace.write_config(config);
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let mut api2 = super::packaged_module(false);
    let (old, starts) = api2.stage_with_start_log(&directory);
    let api3 = super::packaged_module(true);
    let current = api3.stage(&directory);
    fs::write(
        directory.join("modules.json"),
        json!({"aero":{"enabled":true,"versions":{},"artifact":old,
            "by_host_api":{"3":{"artifact":current}}}})
        .to_string(),
    )
    .unwrap();
    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    let emp = ModuleEmp::spawn(&workspace, command);
    let workers = emp.active_processes(&api3);
    assert!(!workspace.root.join("aero/sessions.sqlite3").exists());
    assert!(!workspace.root.join("aero/events.jsonl").exists());
    assert!(!directory.join("api3/aero/sessions.sqlite3").exists());
    assert_eq!(fs::read(&starts).unwrap(), b"", "API2 worker started");
    let models = super::catalog(&emp);
    assert!(
        models
            .iter()
            .any(|model| model["slug"] == "responses/model")
    );
    assert!(models.iter().any(|model| model["slug"] == "aero/Cold"));

    emp.assert_not_running(&api2);
    upstream.reply_response_script(&[super::response(
        "resp_cold",
        super::message("msg_cold", "Retain this answer"),
        2,
        3,
    )]);
    let reply = post_inference(
        &emp,
        "/v1/responses",
        "cold",
        &json!({"model":"aero/Cold","input":"Retain this conversation"}),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    upstream.next_forwarded();
    let retained = ["sessions.sqlite3", "events.jsonl"].map(|name| {
        let path = workspace.root.join("aero").join(name);
        let contents = fs::read(&path).unwrap();
        assert!(!contents.is_empty(), "{}", path.display());
        (path, contents)
    });

    emp.change("aero", "disable");
    assert_eq!(emp.status("aero")["active"], false);
    emp.assert_not_running(&api3);
    for pid in workers {
        emp.assert_gone(pid);
    }
    for (path, contents) in &retained {
        assert_eq!(&fs::read(path).unwrap(), contents, "disable: {path:?}");
    }
    emp.change("aero", "uninstall");
    for (path, contents) in &retained {
        assert_eq!(&fs::read(path).unwrap(), contents, "uninstall: {path:?}");
    }
    assert_eq!(fs::read(&starts).unwrap(), b"", "API2 worker started");
    emp.stop();
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_settings_and_catalog_agree_with_api2() {
    let upstream = Upstream::start();
    let start = |v3| {
        let workspace = Workspace::with_routes(&upstream);
        let mut config: Value =
            serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
        config["models"][0]["context_window"] = json!(64000);
        config["models"][0]["input_modalities"] = json!(["text"]);
        config["models"][2]["input_modalities"] = json!(["text", "image"]);
        config["models"].as_array_mut().unwrap().push(json!({
            "id":"aero/early","provider":"test","upstream_id":"upstream-model",
            "context_window":256000,"enabled":true,
        }));
        config["aero_profiles"] = json!([{"id":"aero/pair","name":"配对 %",
            "route_names":["aero/早先"],
            "planner":{"model":"responses/model","effort":"low"},"executor":{"model":"test/model"}}]);
        workspace.write_config(config);
        let emp = start_aero(&workspace, v3, false);
        (workspace, emp)
    };
    let (old_home, old) = start(false);
    let (new_home, new) = start(true);

    let catalog_views = |workspace: &Path, emp: &ModuleEmp| {
        let rich = emp.get("/v1/models?client_version=0.169.0");
        assert_eq!(rich.status, 200, "{}", rich.text());
        let plain = super::report(emp, "/v1/models");
        let public = super::report(emp, "/api/config");
        let published = emp.post("/api/catalog/refresh", &json!({}));
        assert_eq!(published.status, 200, "{}", published.text());
        let catalog_path = emp_state::generated_catalog_path(Some(workspace));
        (
            rich.json(),
            rich.header("etag").unwrap().to_owned(),
            plain,
            public["catalog_models"].clone(),
            public["catalog_families"].clone(),
            serde_json::from_slice::<Value>(&fs::read(catalog_path).unwrap()).unwrap(),
        )
    };
    assert_eq!(
        catalog_views(&old_home.codex_home, &old),
        catalog_views(&new_home.codex_home, &new)
    );
    let current = "aero/配对 %";
    let encoded = emp_state::config::client_model_id(current);
    let detail = |emp: &ModuleEmp, name| {
        let path = emp_state::config::client_model_id(name).replace(' ', "%20");
        emp.get(&format!("/v1/models/{path}"))
    };
    let legacy_detail = detail(&old, current);
    let current_detail = detail(&new, current);
    assert_eq!(current_detail.status, 200, "{}", current_detail.text());
    assert_eq!(current_detail.json()["id"], current);
    assert_eq!(
        legacy_detail.status,
        current_detail.status,
        "{}",
        legacy_detail.text()
    );
    assert_eq!(legacy_detail.text(), current_detail.text());
    for name in [encoded.as_ref(), "aero/早先"] {
        let old = detail(&old, name);
        let new = detail(&new, name);
        assert_eq!(old.status, 404, "{name}: {}", old.text());
        assert_eq!(new.status, 200, "{name}: {}", new.text());
        assert_eq!(new.json()["id"], name);
    }

    let classic_status = old.status("aero");
    let classic_panel = &classic_status["ui"]["panel"];
    assert_eq!(classic_panel["format"], "api2");
    let classic = old.get(classic_panel["url"].as_str().unwrap());
    assert_eq!(classic.status, 200, "{}", classic.text());
    assert_eq!(
        classic.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    let classic_source = classic.text();
    for text in [
        include_str!("../../../../../modules/aero/web/aero-settings.js"),
        include_str!("../../../../../modules/aero/web/copy-aero.js"),
        "window.createAeroSettings=createAeroSettings;",
    ] {
        assert!(
            classic_source.contains(&text.replace("\r\n", "\n")),
            "{text}"
        );
    }
    let stylesheet: String = serde_json::from_str(
        classic_source
            .lines()
            .find_map(|line| line.strip_prefix("style.textContent="))
            .and_then(|line| line.strip_suffix(';'))
            .unwrap(),
    )
    .unwrap();
    let (before, after) = include_str!("../../../../../modules/aero/web/aero.css")
        .split_once("/assets/aero.svg")
        .unwrap();
    assert!(stylesheet.starts_with(&format!("{before}data:image/svg+xml,%3Csvg")));
    assert!(stylesheet.ends_with(&after.replace("\r\n", "\n")));

    let status = new.status("aero");
    let panel = &status["ui"]["panel"];
    assert_eq!(panel["format"], "esm", "{status}");
    assert_eq!(panel["settings"], true, "{status}");
    assert_eq!(status["ui"]["toolbar"]["slot"], "model-routes", "{status}");
    assert_eq!(status["ui"]["model_editor"], true, "{status}");
    let digest = status["active_revision"].as_str().unwrap();
    let revision = panel["revision"].as_str().unwrap();
    let url = panel["url"].as_str().unwrap();
    assert_eq!(
        url,
        format!("/assets/module-aero.js?digest={digest}&panel=settings&revision={revision}")
    );
    let esm = new.get(url);
    assert_eq!(esm.status, 200, "{}", esm.text());
    assert_eq!(
        esm.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(esm.header("cache-control"), Some("no-store"));
    let version = status["active_version"].as_str().unwrap();
    let source = if supports_direct(version) {
        include_str!("../../../../emp-mod-aero-api3/web/panel.js")
    } else {
        include_str!("../../../../../modules/aero/web-api3/panel.js")
    };
    assert_eq!(esm.text(), source.replace("\r\n", "\n"));
    let foreign = crate::support::http::http(
        new.port,
        "GET",
        url,
        &[("Origin", "http://localhost:1")],
        b"",
    );
    assert_eq!(foreign.status, 404);
    for path in [
        "/assets/module-aero.js".into(),
        format!("/assets/module-aero.js?revision={digest}"),
        url.replace(&format!("revision={revision}"), "revision=old"),
    ] {
        let panel = new.get(&path);
        assert_eq!(panel.status, 404, "{path}: {}", panel.text());
    }

    let path = "/api/config";
    let mut public = super::report(&new, path);
    let mut legacy = super::report(&old, path);
    let mut renamed = public["aero_profiles"].clone();
    renamed[0]["name"] = json!("  更名  ");
    renamed[0]["route_names"] = json!(["aero/supplied"]);
    legacy["aero_profiles"] = renamed.clone();
    let legacy_saved = old.post(path, &legacy);
    assert_eq!(legacy_saved.status, 200, "{}", legacy_saved.text());
    public["aero_profiles"] = renamed;
    let saved = new.post(path, &public);
    assert_eq!(saved.status, 200, "{}", saved.text());
    let second = saved.json();
    assert_eq!(second["aero_profiles"][0]["name"], "更名");
    assert_eq!(
        second["aero_profiles"][0]["route_names"],
        json!(["aero/早先", current])
    );
    let on_disk = |home: &Workspace| {
        let config = fs::read_to_string(&home.config_path).unwrap();
        let (_, section) = config.split_once("\n  \"aero_profiles\": ").unwrap();
        section.split("\n  \"").next().unwrap().to_owned()
    };
    assert_eq!(on_disk(&old_home), on_disk(&new_home));
    assert_eq!(
        catalog_views(&old_home.codex_home, &old),
        catalog_views(&new_home.codex_home, &new)
    );
    let old_name = new.get(&format!("/v1/models/{}", encoded.replace(' ', "%20")));
    assert_eq!(old_name.status, 200, "{}", old_name.text());

    let before = fs::read(&new_home.config_path).unwrap();
    public = second;
    let profiles = public["aero_profiles"].clone();
    public["aero_profiles"][0]["executor"]["model"] = json!("aero/early");
    let rejected = new.post(path, &public);
    assert_eq!(rejected.status, 400, "{}", rejected.text());
    assert_eq!(rejected.json()["error"]["message"], "aero.choose_models");
    public["aero_profiles"][0]["executor"]["model"] = json!("missing/role");
    let unavailable = new.post(path, &public);
    assert_eq!(unavailable.status, 400, "{}", unavailable.text());
    assert_eq!(unavailable.json()["error"]["message"], "aero.choose_models");
    public["aero_profiles"] = json!([profiles[0], profiles[0]]);
    let duplicate = new.post("/api/config", &public);
    assert_eq!(duplicate.status, 400, "{}", duplicate.text());
    assert_eq!(duplicate.json()["error"]["message"], "aero.duplicate_name");
    assert_eq!(fs::read(&new_home.config_path).unwrap(), before);

    public["aero_profiles"] = profiles;
    public["aero_profiles"][0]["name"] = json!("兼容入口");
    public["catalog_show_context"] = json!(false);
    let full = new.post("/api/config", &public);
    assert_eq!(full.status, 200, "{}", full.text());
    assert_eq!(full.json()["catalog_show_context"], false);
    assert_eq!(
        super::report(&new, path)["aero_profiles"][0]["name"],
        "兼容入口"
    );
    old.stop();
    new.stop();
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_unusable_aero_state_leaves_core_routes_available() {
    let workspace = unusable_state_leaves_core_routes_available(|workspace| {
        fs::write(workspace.root.join("aero"), b"not a directory").unwrap();
        let directory = workspace.root.join("state/modules");
        fs::create_dir_all(&directory).unwrap();
        directory
    });
    assert_eq!(
        fs::read(workspace.root.join("aero")).unwrap(),
        b"not a directory"
    );
}

#[cfg(unix)]
#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_symlinked_module_root_leaves_core_routes_available() {
    unusable_state_leaves_core_routes_available(|workspace| {
        let elsewhere = workspace.root.join("modules-elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::create_dir_all(workspace.root.join("state")).unwrap();
        let directory = workspace.root.join("state/modules");
        std::os::unix::fs::symlink(&elsewhere, &directory).unwrap();
        directory
    });
}

/// An unusable Aero state location makes Aero unavailable without stopping Core's cold start.
fn unusable_state_leaves_core_routes_available(
    prepare: impl FnOnce(&Workspace) -> PathBuf,
) -> Workspace {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let directory = prepare(&workspace);
    let api3 = super::packaged_module(true);
    let artifact = api3.stage(&directory);
    fs::write(
        directory.join("modules.json"),
        json!({"aero":{"enabled":true,"versions":{},"by_host_api":{"3":{"artifact":artifact}}}})
            .to_string(),
    )
    .unwrap();

    let mut command = workspace.command();
    command.args(workspace.serve_arguments());
    let emp = ModuleEmp::spawn(&workspace, command);
    let status = emp.status("aero");
    assert_eq!(status["active"], false);
    assert_eq!(status["error"], "module_directory_unavailable");
    assert!(
        super::catalog(&emp)
            .iter()
            .any(|model| model["slug"] == "responses/model")
    );
    emp.assert_not_running(&api3);
    emp.stop();
    workspace
}

fn launch(mut command: Command) -> (OwnedChild, BufReader<PipeReader>, PipeWriter) {
    let (input, writer) = io::pipe().unwrap();
    let (reader, output) = io::pipe().unwrap();
    command.stdin(input).stdout(output).stderr(Stdio::piped());
    let child = OwnedChild::spawn(command).unwrap();
    (child, BufReader::new(reader), writer)
}

fn initialize(peer: &Peer, state_dir: &Path, deadline: &Deadline) -> SocketAddr {
    let params = serde_json::to_value(Initialize {
        host_api: HOST_API_V3,
        state_dir: state_dir.to_owned(),
        callback_port: None,
        module_bearer: "aero-fixture-inbound".into(),
        core_bearer: "aero-fixture-core".into(),
    })
    .unwrap();
    let result = peer
        .handle()
        .call(INITIALIZE, params, deadline.remaining())
        .unwrap();
    let initialized: Initialized = serde_json::from_value(result).unwrap();
    assert_eq!(initialized.manifest.id, "aero");
    assert_eq!(initialized.manifest.module_version, super::version(true));
    assert!(initialized.manifest.contributions.contains(
        &emp_modules::manifest::Contribution::SettingsSection {
            section: emp_modules::manifest::SettingsSection::AeroProfiles
        }
    ));
    ([127, 0, 0, 1], initialized.data_port.unwrap().get()).into()
}

fn files(directory: &Path) -> Vec<(PathBuf, std::time::SystemTime)> {
    let mut snapshot = fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                PathBuf::from(entry.file_name()),
                entry.metadata().unwrap().modified().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    snapshot.sort_unstable();
    snapshot
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_candidate_is_read_only_and_exits_on_eof() {
    let workspace = Workspace::new();
    let directory = workspace.root.join("aero");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("events.jsonl"), b"existing log\n").unwrap();
    fs::write(directory.join("sessions.sqlite3"), b"").unwrap();
    workspace.write_config(json!({}));
    let before = files(&directory);
    #[cfg(target_os = "linux")]
    let watch = {
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
        let watch = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
        let writes = WatchFlags::MODIFY
            | WatchFlags::CREATE
            | WatchFlags::MOVED_FROM
            | WatchFlags::MOVED_TO
            | WatchFlags::DELETE;
        inotify::add_watch(&watch, &directory, writes).unwrap();
        inotify::add_watch(&watch, &workspace.root, writes).unwrap();
        inotify::add_watch(&watch, directory.join("sessions.sqlite3"), WatchFlags::OPEN).unwrap();
        watch
    };
    let (mut child, reader, writer) = launch(Command::new(package()));
    let peer = Peer::connect(Side::Host, reader, writer, Handlers::default()).unwrap();
    let deadline = Deadline::after(io_timeout());
    let address = initialize(&peer, &directory, &deadline);
    assert_eq!(files(&directory), before, "candidate touched Aero state");
    drop(
        deadline
            .connect(address)
            .expect("candidate bound data port"),
    );
    peer.handle().close_output();
    let output = child
        .wait_until(deadline)
        .expect("Aero exit after Core closes stdin");
    assert!(output.status.success(), "{output:?}");
    peer.wait().unwrap();
    #[cfg(target_os = "linux")]
    {
        use rustix::{fs::inotify, io::Errno};
        let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
        let mut events = inotify::Reader::new(watch, &mut buffer);
        match events.next() {
            Err(Errno::AGAIN) => {}
            event => panic!("candidate touched files before activation: {event:?}"),
        }
    }
    assert_eq!(files(&directory), before, "candidate touched Aero state");
    let error = Deadline::after(io_timeout())
        .connect(address)
        .expect_err("retired data port still open");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
}

fn rejects_frame(frame: &[u8], eof: bool, errors: &[&str]) {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let workspace = Workspace::new();
    let (mut child, reader, mut writer) = launch(Command::new(package()));
    let frames = Arc::new(AtomicUsize::new(0));
    let observed = frames.clone();
    let peer = Peer::connect_observing_frames(
        Side::Host,
        reader,
        writer.try_clone().unwrap(),
        Handlers::default(),
        move |_, _| {
            observed.fetch_add(1, Ordering::Relaxed);
        },
    )
    .unwrap();
    let deadline = Deadline::after(io_timeout());
    initialize(&peer, &workspace.root.join("aero"), &deadline);
    let before = frames.load(Ordering::Relaxed);
    peer.handle().close_output();
    writer.write_all(frame).unwrap();
    let writer = (!eof).then_some(writer);
    let output = child
        .wait_until(deadline)
        .expect("Aero exit after invalid frame");
    assert!(!output.status.success(), "accepted invalid frame {frame:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        errors.iter().any(|error| stderr.contains(error)),
        "{output:?}"
    );
    drop(writer);
    peer.wait().unwrap();
    assert_eq!(
        frames.load(Ordering::Relaxed),
        before,
        "stdout after malformed frame"
    );
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_rejects_truncated_body() {
    rejects_frame(
        b"Content-Length: 10\r\n\r\n{",
        true,
        &["truncated frame", "cannot read peer frame"],
    );
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_rejects_oversized_frame_before_reading_body() {
    rejects_frame(
        b"Content-Length: 16777216\r\n\r\n",
        false,
        &["invalid frame length"],
    );
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_rejects_duplicate_json_keys() {
    rejects_message(
        r#"{"jsonrpc":"2.0","id":"h:1","id":"h:2","method":"test"}"#,
        &["duplicate JSON key", "cannot read peer frame"],
    );
}

#[test]
#[ignore = "needs packaged Aero; run cargo xtask module-e2e"]
fn packaged_api3_preserves_fixed_diagnostics_for_invalid_request_ids() {
    rejects_message(
        r#"{"jsonrpc":"2.0","id":"invalid","method":"test"}"#,
        &["invalid request ID"],
    );
}

fn rejects_message(body: &str, errors: &[&str]) {
    let frame = format!("Content-Length: {}\r\n\r\n{body}", body.len());
    rejects_frame(frame.as_bytes(), false, errors);
}

fn inference_fixture(upstream: &Upstream) -> Workspace {
    let workspace = Workspace::with_routes(upstream);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    let mut pair = pair("aero/inference", "Inference", "responses/model");
    pair["route_names"] = json!(["aero/Retained"]);
    config["aero_profiles"] = json!([pair]);
    workspace.write_config(config);
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("aero-legacy-pairs.json"), "[]").unwrap();
    workspace
}

pub(super) fn post_inference(
    emp: &ModuleEmp,
    path: &str,
    session: &str,
    body: &Value,
) -> crate::support::Response {
    let authorization = format!("Bearer {}", crate::support::NATIVE_TOKEN);
    let mut headers = vec![
        ("Authorization", authorization.as_str()),
        ("Content-Type", "application/json"),
    ];
    if !session.is_empty() {
        headers.push(("session-id", session));
    }
    crate::support::http(
        emp.port,
        "POST",
        path,
        &headers,
        body.to_string().as_bytes(),
    )
}

fn ws_event(socket: &mut crate::support::WebSocket, kind: &str, deadline: &Deadline) -> Value {
    loop {
        let event = socket
            .next_json(deadline)
            .unwrap()
            .expect("Aero WebSocket event");
        if event["type"] == kind {
            return event;
        }
        assert!(
            !matches!(
                event["type"].as_str(),
                Some("error" | "response.failed" | "response.completed" | "response.incomplete")
            ),
            "{event}"
        );
    }
}

fn supports_direct(version: &str) -> bool {
    emp_updater::release::module_version(version).unwrap() >= (0, 11, 0, false, 0)
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn packaged_api3_uses_one_model_only_for_equal_routes_and_efforts() {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["aero_profiles"] = json!([
        {"id":"aero/equal","name":"Equal","planner":{"model":"responses/model","effort":"high"},
            "executor":{"model":"responses/model","effort":"high"}},
        {"id":"aero/distinct","name":"Distinct","planner":{"model":"responses/model","effort":"high"},
            "executor":{"model":"responses/model","effort":"low"}}
    ]);
    workspace.write_config(config);
    let emp = start_aero(&workspace, true, false);
    let status = emp.status("aero");
    let version = status["active_version"]
        .as_str()
        .expect("loaded Aero version");
    for (model, session, websocket, equal) in [
        ("aero/Equal", "equal-http", false, true),
        ("aero/Equal", "equal-ws", true, true),
        ("aero/Distinct", "distinct-http", false, false),
    ] {
        let direct = equal && supports_direct(version);
        let mut replies = Vec::new();
        if !direct {
            replies.push(super::response("resp_plan", json!({"type":"function_call",
                "name":"exit_plan_mode","call_id":"call_plan","arguments":r#"{"plan":"private plan"}"#}), 2, 3));
            replies.push(super::response(
                "resp_exec",
                super::message("msg_exec", "executor report"),
                2,
                3,
            ));
        }
        replies.push(super::response(
            "resp_done",
            super::message("msg_done", "caller answer"),
            2,
            3,
        ));
        upstream.reply_response_script(&replies);
        let mut body = json!({"model":model,"input":"start","instructions":"client instructions"});
        let response = if websocket {
            let deadline = Deadline::after(io_timeout());
            let mut ws = crate::support::WebSocket::connect_with_thread(
                emp.port,
                &format!("thread-id: {session}\r\n"),
            );
            body["type"] = json!("response.create");
            ws.send_json(&body, &deadline);
            ws_event(&mut ws, "response.completed", &deadline)["response"].clone()
        } else {
            let reply = post_inference(&emp, "/v1/responses", session, &body);
            assert_eq!(reply.status, 200, "{}", reply.text());
            reply.json()
        };
        assert_eq!(response["model"], model);
        assert_eq!(
            response["usage"]["total_tokens"],
            if direct { 5 } else { 15 }
        );
        assert!(response["output"].to_string().contains("caller answer"));
        let first = upstream.next_forwarded().body.unwrap();
        assert_eq!(first["model"], "upstream-model");
        assert_eq!(first["reasoning"]["effort"], "high");
        if direct {
            assert_eq!(first["instructions"], "client instructions");
            assert!(!first.to_string().contains("exit_plan_mode"));
        } else {
            assert!(
                first["instructions"]
                    .to_string()
                    .contains("<aero_protocol>")
            );
            let executor = upstream.next_forwarded().body.unwrap();
            assert_eq!(
                executor["reasoning"]["effort"],
                if equal { "high" } else { "low" }
            );
            assert!(executor["input"].to_string().contains("private plan"));
            assert_eq!(
                upstream.next_forwarded().body.unwrap()["reasoning"]["effort"],
                "high"
            );
        }
        upstream.assert_idle();
    }
    emp.stop();
}

#[test]
#[ignore = "needs packaged API2 and API3 Aero"]
fn packaged_api3_continues_api2_session_and_preserves_wire_formats() {
    assert_old_database_continuation("项目续接", None);
}

#[test]
#[ignore = "needs packaged API2 and API3 Aero"]
fn packaged_api3_continues_api2_session_with_a_body_key() {
    assert_old_database_continuation("", Some(" 项目"));
}

fn assert_old_database_continuation(session: &str, body_key: Option<&str>) {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let model = "aero/Inference";
    let tools = json!([{"type":"function","name":"exec_command","parameters":{"type":"object"}}]);
    let with_session = |mut body: Value| {
        if let Some(key) = body_key {
            body["prompt_cache_key"] = json!(key);
        }
        body
    };
    let input = with_session(json!({"model":model,"input":"first turn in API2","tools":tools}));
    let mut first_completion = super::response(
        "resp_api2_first",
        super::message("msg_first", "Legacy state marker"),
        2,
        3,
    );
    first_completion["output"].as_array_mut().unwrap().push(json!({
        "type":"function_call","id":"fc_api2_read","name":"aero_read_file","call_id":"call_api2_read",
        "arguments":r#"{"path":"example.txt","offset":1,"limit":1}"#,"status":"completed",
    }));
    upstream.reply_response_script(&[first_completion]);
    let api2 = start_aero(&workspace, false, false);
    let first = post_inference(&api2, "/v1/responses", session, &input);
    assert_eq!(first.status, 200, "{}", first.text());
    assert_eq!(first.json()["model"], model);
    assert_eq!(first.json()["output"][1]["name"], "exec_command");
    assert_eq!(first.json()["output"][1]["call_id"], "call_api2_read");
    assert_eq!(
        first.json()["output"][0]["content"][0]["text"],
        "Legacy state marker"
    );
    assert_eq!(
        upstream.next_forwarded().body.unwrap()["model"],
        "upstream-model"
    );
    api2.stop();

    let api3 = start_aero(&workspace, true, false);
    let deadline = Deadline::after(io_timeout());
    let thread_header = match body_key {
        Some(_) => String::new(),
        None => format!("thread-id: {session}\r\n"),
    };
    let mut socket = crate::support::WebSocket::connect_with_thread(api3.port, &thread_header);
    socket.send_json(
        &json!({"type":"response.create", "model":model, "generate":false}),
        &deadline,
    );
    let warmup = ws_event(&mut socket, "response.completed", &deadline);
    assert_eq!(warmup["response"]["output"], json!([]));
    upstream.assert_idle();

    upstream.reply_response_script(&[super::response(
        "resp_api3_continued",
        super::message("msg_continued", "API3 continued"),
        5,
        7,
    )]);
    let continuation = with_session(json!({"type":"response.create","model":model,"tools":tools,
        "input":[{"type":"function_call_output","call_id":"call_api2_read","output":"Tool result from API3"},
            {"role":"user","content":"second turn in API3"}],
        "previous_response_id":first.json()["id"]}));
    let mut wrong_name = continuation.clone();
    wrong_name["model"] = json!("aero/Retained");
    socket.send_json(&wrong_name, &deadline);
    let error = ws_event(&mut socket, "error", &deadline);
    assert_eq!(error["status"], 400, "{error}");
    assert_eq!(
        error["error"]["code"], "previous_response_not_found",
        "{error}"
    );
    socket.send_json(&continuation, &deadline);
    let created = ws_event(&mut socket, "response.created", &deadline);
    let delta = ws_event(&mut socket, "response.output_text.delta", &deadline);
    assert_eq!(delta["delta"], "API3 continued");
    let completed = ws_event(&mut socket, "response.completed", &deadline);
    assert_eq!(completed["response"]["id"], created["response"]["id"]);
    assert_eq!(completed["response"]["model"], model);
    assert_eq!(completed["response"]["usage"]["total_tokens"], 12);
    let forwarded = upstream.next_forwarded().body.unwrap()["input"].clone();
    assert!(
        forwarded
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call_output"
                && item["call_id"] == "call_api2_read"
                && item["output"] == "Tool result from API3"),
        "{forwarded}"
    );
    let forwarded = forwarded.to_string();
    for marker in [
        "first turn in API2",
        "Legacy state marker",
        "second turn in API3",
    ] {
        assert!(forwarded.contains(marker), "{forwarded}");
    }
    socket.close(&deadline);

    upstream.reply_json(&super::response(
        "resp_api3_compact",
        super::message("msg_compact", "Compact checkpoint marker"),
        4,
        1,
    ));
    let compact = post_inference(
        &api3,
        "/v1/responses/compact",
        "",
        &json!({
            "model":"aero/Retained","prompt_cache_key":"独立新会话","input":[{"role":"user","content":"compact this conversation"}],
        }),
    );
    assert_eq!(compact.status, 200, "{}", compact.text());
    assert_eq!(compact.json()["model"], "aero/Retained");
    assert_eq!(compact.json()["output"][0]["type"], "compaction");
    assert!(
        upstream.next_forwarded().body.unwrap()["input"]
            .to_string()
            .contains("compact this conversation")
    );
    upstream.assert_idle();
    api3.stop();

    #[cfg(target_os = "linux")]
    let api2 = start_after_failed_candidate(&workspace);
    #[cfg(not(target_os = "linux"))]
    let api2 = start_aero(&workspace, false, false);

    upstream.reply_response_script(&[super::response(
        "resp_api2_rollback",
        super::message("msg_rollback", "API2 continued after rollback"),
        3,
        2,
    )]);
    let reply = post_inference(
        &api2,
        "/v1/responses",
        session,
        &with_session(json!({"model":model,"input":"third turn after rollback",
            "previous_response_id":completed["response"]["id"]})),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        reply.json()["output"][0]["content"][0]["text"],
        "API2 continued after rollback"
    );
    let forwarded = upstream.next_forwarded().body.unwrap();
    assert!(
        forwarded.get("previous_response_id").is_none(),
        "{forwarded}"
    );
    let input = forwarded["input"].to_string();
    for marker in [
        "first turn in API2",
        "Legacy state marker",
        "Tool result from API3",
        "second turn in API3",
        "API3 continued",
        "third turn after rollback",
    ] {
        assert!(input.contains(marker), "missing {marker:?}: {input}");
    }
    upstream.assert_idle();
    api2.stop();
}

#[cfg(target_os = "linux")]
fn start_after_failed_candidate(workspace: &Workspace) -> ModuleEmp {
    let directory = workspace.root.join("state/modules");
    let mut candidate = super::packaged_module(false);
    let (current, candidate_starts) = candidate.stage_with_start_log(&directory);
    let mut api2 = super::packaged_module(false);
    let (legacy, legacy_starts) = api2.stage_with_handoff_log(&directory, &candidate_starts);
    let emp = start_with_modules(
        workspace,
        &json!({"aero":{"enabled":true,"versions":{},"artifact":legacy,
            "by_host_api":{"3":{"artifact":current}}}}),
    );
    let candidate_pid = fs::read_to_string(candidate_starts)
        .unwrap()
        .trim()
        .parse()
        .expect("the API3 record must start its incompatible candidate exactly once");
    let live = fs::read_to_string(legacy_starts.with_extension("handoff"))
        .expect("API2 must capture the candidate process group at startup");
    assert!(
        live.is_empty(),
        "candidate processes alive at API2 entry: {live}"
    );
    emp.assert_gone(candidate_pid);
    emp.assert_not_running(&candidate);
    emp.active_processes(&api2);
    let legacy_pid = fs::read_to_string(legacy_starts)
        .unwrap()
        .trim()
        .parse::<u32>()
        .expect("API2 must start once, after the candidate exits");
    assert!(Path::new(&format!("/proc/{legacy_pid}")).exists());
    emp
}

#[test]
#[ignore = "needs packaged API2 and API3 Aero"]
fn packaged_aero_relays_the_last_frame_and_fails_an_upstream_disconnect() {
    use crate::support::{NATIVE_TOKEN, SseClient, WebSocket, http::send_request};

    let mut api2_failure = None;
    for api3 in [false, true] {
        let upstream = Upstream::start();
        let workspace = inference_fixture(&upstream);
        let emp = start_aero(&workspace, api3, false);
        for websocket in [false, true] {
            for complete in [true, false] {
                let item = super::message("msg_tail", "before the end");
                let frame = |event: Value| format!("data: {event}\n\n");
                let first =
                    frame(
                        json!({"type":"response.output_item.added","output_index":0,"item":item}),
                    ) + &frame(json!({"type":"response.output_text.delta","output_index":0,
                        "item_id":"msg_tail","content_index":0,"delta":"before the end"}));
                let tail = complete.then(|| {
                    frame(json!({"type":"response.completed",
                        "response":super::response("resp_tail", item, 2, 3)}))
                        + r#"data: {"type":"response.failed"}"#
                });
                let gate = upstream.gate_stream(first, tail);
                let deadline = Deadline::after(io_timeout());
                let session = format!("tail-{websocket}-{complete}");
                let mut request =
                    json!({"model":"aero/Inference","stream":true,"input":"Check the final frame"});
                let mut ws;
                let mut sse;
                let mut next_frame: Box<dyn FnMut() -> Option<Value>> = if websocket {
                    ws = WebSocket::connect_with_thread(
                        emp.port,
                        &format!("thread-id: {session}\r\n"),
                    );
                    request["type"] = json!("response.create");
                    ws.send_json(&request, &deadline);
                    Box::new(|| ws.next_json(&deadline).unwrap())
                } else {
                    let connection = send_request(
                        emp.port,
                        "POST",
                        "/v1/responses",
                        &[
                            ("Authorization", &format!("Bearer {NATIVE_TOKEN}")),
                            ("Content-Type", "application/json"),
                            ("session-id", &session),
                        ],
                        request.to_string().as_bytes(),
                        &deadline,
                    )
                    .unwrap();
                    sse = SseClient::read_head(connection, &deadline);
                    Box::new(|| sse.next_event(&deadline).unwrap())
                };
                let mut next = || {
                    std::iter::from_fn(&mut next_frame)
                        .find(|event| event["type"] != "codex.response.metadata")
                };
                assert_eq!(upstream.next_forwarded().path, "/v1/responses");
                let created = next().expect("Aero response.created");
                assert_eq!(created["type"], "response.created");
                loop {
                    let event = next().expect("increment before upstream terminal");
                    match event["type"].as_str().unwrap() {
                        "response.output_text.delta" => {
                            assert_eq!(event["delta"], "before the end");
                            break;
                        }
                        "response.output_item.added" | "response.content_part.added" => {}
                        kind => panic!("unexpected before the terminal is released: {kind}"),
                    }
                }
                gate.finish();
                let terminal = loop {
                    let event = next().expect("parent terminal");
                    if matches!(
                        event["type"].as_str().unwrap(),
                        "response.failed" | "response.completed" | "response.incomplete" | "error"
                    ) {
                        break event;
                    }
                };
                if complete {
                    assert_eq!(terminal["type"], "response.completed", "{terminal}");
                    assert_eq!(terminal["response"]["id"], created["response"]["id"]);
                    assert_eq!(terminal["response"]["usage"]["total_tokens"], 5);
                } else {
                    assert_eq!(terminal["type"], "response.failed", "{terminal}");
                    let response = &terminal["response"];
                    assert!(response["error"]["code"].is_string());
                    assert!(response["id"].is_string());
                    let failure = (response["error"]["code"].clone(), response["id"].clone());
                    if !api3 && !websocket {
                        api2_failure = Some(failure);
                    } else {
                        assert_eq!(Some(failure), api2_failure, "{terminal}");
                    }
                    assert_ne!(response["id"], created["response"]["id"]);
                }
                if !websocket {
                    assert_eq!(next(), None, "extra HTTP frame after terminal");
                }
            }
        }
        upstream.assert_idle();
        emp.stop();
    }
}

#[test]
#[ignore = "needs packaged API2 and API3 Aero"]
fn packaged_aero_uses_the_last_legacy_owner_for_execution() {
    let first = Upstream::start();
    let last = Upstream::start();
    let workspace = Workspace::with_routes(&last);
    let mut config: Value =
        serde_json::from_slice(&fs::read(&workspace.config_path).unwrap()).unwrap();
    config["providers"].as_array_mut().unwrap().push(json!({
        "id":"first","base_url":first.base_url(),"protocol":"responses","auth_mode":"api_key","api_key":"first-key"
    }));
    config["models"].as_array_mut().unwrap().push(json!({
        "id":"first/model","provider":"first","upstream_id":"first-role","enabled":true
    }));
    let mut pair_one = pair("aero/first", "A%", "first/model");
    pair_one["executor"]["model"] = json!("first/model");
    pair_one["planner"]["effort"] = json!("high");
    let mut pair_two = pair("aero/last", "A%25", "responses/model");
    pair_two["planner"]["effort"] = json!("high");
    config["aero_profiles"] = json!([pair_one, pair_two]);
    workspace.write_config(config);

    for v3 in [false, true] {
        first.reply_response_script(&[super::response(
            "resp_wrong",
            super::message("msg_wrong", "wrong owner"),
            1,
            1,
        )]);
        last.reply_response_script(&[super::response(
            "resp_right",
            super::message("msg_right", "last owner"),
            1,
            1,
        )]);
        let emp = start_aero(&workspace, v3, false);
        let reply = post_inference(
            &emp,
            "/v1/responses",
            if v3 { "v3-owner" } else { "v2-owner" },
            &json!({"model":"aero/A%25","input":"Find the selected upstream"}),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(
            reply.json()["output"][0]["content"][0]["text"],
            "last owner"
        );
        assert_eq!(
            last.next_forwarded().body.unwrap()["model"],
            "upstream-model"
        );
        first.assert_idle();
        emp.stop();
    }
}

#[test]
#[ignore = "needs packaged API2 and API3 Aero"]
fn packaged_aero_matches_public_missing_session_errors() {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let errors = [false, true].map(|v3| {
        let emp = start_aero(&workspace, v3, false);
        let errors = ["/v1/responses", "/v1/responses/compact"].map(|path| {
            let response = crate::support::http(
                emp.port,
                "POST",
                path,
                &[
                    (
                        "Authorization",
                        &format!("Bearer {}", crate::support::NATIVE_TOKEN),
                    ),
                    ("Content-Type", "application/json"),
                ],
                br#"{"model":"aero/Inference","input":"missing session"}"#,
            );
            assert_eq!(response.status, 400, "{}", response.text());
            response.json()
        });
        emp.stop();
        errors
    });
    assert_eq!(errors[0], errors[1]);
    upstream.assert_idle();
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn packaged_api3_rejects_history_that_exceeds_the_full_request_limit() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE};

    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let checkpoint = URL_SAFE.encode(vec![b'a'; 30 * 1024 * 1024]);
    let input = json!({
        "model":"aero/Inference","stream":true,
        "input":[{"type":"compaction","encrypted_content":format!("emp1:{checkpoint}")},
                 {"role":"user","content":"continue"}],
    });
    let emp = start_aero(&workspace, true, false);
    let reply = post_inference(&emp, "/v1/responses", "large-checkpoint", &input);
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"error":{
            "type":"aero_error","code":"aero_error","message":"request body must be 1..67108864 bytes"
        }})
    );
    upstream.assert_idle();
    emp.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn packaged_api3_materializes_original_history_and_reports_structured_failures() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE};

    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let emp = start_aero(&workspace, true, false);
    let checkpoint = URL_SAFE.encode("Owned checkpoint marker");
    let input = json!({
        "model":"aero/Inference",
        "input":[{"type":"compaction", "encrypted_content":format!("emp1:{checkpoint}")},
            {"role":"user","content":"current turn"}],
        "_aero_visible_input":[{"role":"user","content":"injected history marker"}],
    });
    upstream.reply_response_script(&[super::response(
        "resp_aero_history",
        super::message("msg_history", "History restored"),
        2,
        3,
    )]);
    let reply = post_inference(&emp, "/v1/responses", "history-success", &input);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        reply.json()["output"][0]["content"][0]["text"],
        "History restored"
    );
    let forwarded = upstream.next_forwarded().body.unwrap();
    let history = forwarded["input"].to_string();
    assert!(history.contains("Owned checkpoint marker"), "{history}");
    assert!(history.contains("current turn"), "{history}");
    assert!(!history.contains("injected history marker"), "{history}");

    let mut invalid = input;
    invalid["input"][0]["encrypted_content"] = json!("emp1:!");
    let expected = "portable_checkpoint_encoding_invalid";
    let reply = post_inference(&emp, "/v1/responses", "history-failure", &invalid);
    assert_eq!(reply.status, 409, "{}", reply.text());
    let error = reply.json();
    assert_eq!(error["error"]["code"], "history_reconstruction_failed");
    assert_eq!(error["error"]["reason"], expected);
    assert_eq!(error["error"]["origin"], "emp");
    let public = post_inference(&emp, "/context/materialize", "history-failure", &invalid);
    assert_eq!(public.status, 404, "{}", public.text());
    let deadline = Deadline::after(io_timeout());
    let mut socket = crate::support::WebSocket::connect(emp.port);
    invalid["type"] = json!("response.create");
    socket.send_json(&invalid, &deadline);
    let failure = ws_event(&mut socket, "response.failed", &deadline);
    assert_eq!(failure["response"]["error"]["code"], "invalid_prompt");
    assert_eq!(failure["response"]["error"]["reason"], expected);
    assert_eq!(failure["response"]["status"], "failed");
    upstream.assert_idle();
    socket.close(&deadline);
    emp.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn packaged_api3_cancels_unfinished_roles_and_does_not_commit_the_turn() {
    use crate::support::{NATIVE_TOKEN, SseClient, http::send_request};
    use std::net::Shutdown;

    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let emp = start_aero(&workspace, true, false);
    let model = "aero/Inference";
    let deadline = Deadline::after(io_timeout());
    for stream in [false, true] {
        let gate = upstream.gate_stream(": gated\n\n".into(), None);
        let input = json!({"model":model,"input":"Cancel this unfinished role", "stream":stream});
        let parent = send_request(
            emp.port,
            "POST",
            "/v1/responses",
            &[
                ("Authorization", &format!("Bearer {NATIVE_TOKEN}")),
                ("Content-Type", "application/json"),
                ("session-id", if stream { "mid-sse" } else { "before-head" }),
            ],
            input.to_string().as_bytes(),
            &deadline,
        )
        .unwrap();
        upstream.next_forwarded();
        let closed = gate.observe_close(deadline);
        if stream {
            let mut sse = SseClient::read_head(parent, &deadline);
            assert_eq!(
                sse.next_event(&deadline).unwrap().unwrap()["type"],
                "response.created"
            );
            sse.stop_at_chunk_boundary().unwrap();
            drop(sse);
        } else {
            parent.shutdown(Shutdown::Both).unwrap();
        }
        closed.wait().unwrap();
    }

    let gate = upstream.gate_stream(": gated\n\n".into(), None);
    let mut socket = crate::support::WebSocket::connect(emp.port);
    let request =
        json!({"type":"response.create","model":model,"input":"A WebSocket turn to cancel"});
    socket.send_json(&request, &deadline);
    let id = ws_event(&mut socket, "response.created", &deadline)["response"]["id"].clone();
    upstream.next_forwarded();
    let closed = gate.observe_close(deadline);
    socket.send_json(
        &json!({"type":"response.interrupt","response_id":id,"mode":"discard_partial_items"}),
        &deadline,
    );
    let cancelled = ws_event(&mut socket, "response.incomplete", &deadline);
    assert_eq!(cancelled["response"]["id"], id);
    assert_eq!(
        cancelled["response"]["incomplete_details"]["reason"],
        "interrupted"
    );
    closed.wait().unwrap();
    let mut resumed = request;
    resumed["previous_response_id"] = id;
    socket.send_json(&resumed, &deadline);
    let error = ws_event(&mut socket, "error", &deadline);
    assert_eq!(
        error["error"]["code"], "previous_response_not_found",
        "{error}"
    );
    upstream.assert_idle();
    socket.close(&deadline);
    emp.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero and Gateway"]
fn packaged_api3_isolates_callers_and_records_the_delegated_identity() {
    use crate::support::{PROVIDER_KEY, http, modules::eventually};

    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let aero = aero_install(&workspace, true);
    let artifact = BuiltModule::gateway_api3().stage(&workspace.root.join("state/modules"));
    let emp = start_with_modules(
        &workspace,
        &json!({
            "aero": aero, "gateway":{"enabled":true,"versions":{},"by_host_api":{"3":{"artifact":artifact}}},
        }),
    );
    let client = |name| {
        let reply = emp.post("/api/gateway/clients", &json!({"name":name}));
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    };
    let alice = client("Aero Alice");
    let bob = client("Aero Bob");
    let call = |device: &Value, body: &Value| {
        http(
            emp.port,
            "POST",
            "/v1/responses",
            &[
                (
                    "Authorization",
                    &format!("Bearer {}", device["api_key"].as_str().unwrap()),
                ),
                ("Content-Type", "application/json"),
                ("session-id", "same-name"),
                ("x-emp-caller-id", "forged-caller"),
                ("x-emp-operation", "forged-operation"),
            ],
            body.to_string().as_bytes(),
        )
    };
    let model = "aero/Inference";
    let mut receipts = Vec::new();
    let upstream_receipt = || {
        let call = upstream.next_forwarded();
        assert_eq!(
            call.headers["authorization"],
            format!("Bearer {PROVIDER_KEY}")
        );
        call.headers["x-emp-request-id"].clone()
    };
    upstream.reply_response_script(&[super::response(
        "resp_alice",
        super::message("msg_alice", "Alice-private answer"),
        2,
        3,
    )]);
    let first = call(
        &alice,
        &json!({"model":model,"input":"Alice-private prompt"}),
    );
    assert_eq!(first.status, 200, "{}", first.text());
    receipts.push((upstream_receipt(), &alice["id"]));
    let cross = call(
        &bob,
        &json!({"model":model,"input":"Bob tries Alice continuation",
        "previous_response_id":first.json()["id"]}),
    );
    assert_eq!(cross.status, 400, "{}", cross.text());
    assert_eq!(cross.json()["error"]["code"], "previous_response_not_found");
    upstream.assert_idle();

    upstream.reply_response_script(&[super::response(
        "resp_bob",
        super::message("msg_bob", "Bob-private answer"),
        5,
        7,
    )]);
    let second = call(&bob, &json!({"model":model,"input":"Bob-private prompt"}));
    assert_eq!(second.status, 200, "{}", second.text());
    assert_eq!(
        second.json()["output"][0]["content"][0]["text"],
        "Bob-private answer"
    );
    receipts.push((upstream_receipt(), &bob["id"]));

    let deadline = Deadline::after(io_timeout());
    let report = eventually(&deadline, "two Aero role receipts", || {
        let reply = emp.get_before("/api/calls?start=0&end=4102444800", &deadline);
        let value = reply.json();
        let records = value["records"].as_array().unwrap();
        (records.len() >= 2 && records.iter().all(|row| row["state"] == "completed"))
            .then_some(value)
    });
    let records = report["records"].as_array().unwrap();
    assert_eq!(records.len(), 2, "{report}");
    for (id, caller) in receipts {
        let record = records.iter().find(|row| row["request_id"] == id).unwrap();
        assert_eq!(&record["caller_id"], caller, "{record}");
        assert_eq!(record["provider_id"], "responses", "{record}");
        assert_eq!(record["client_kind"], "aero", "{record}");
    }
    upstream.assert_idle();
    emp.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero and Team"]
fn packaged_api3_rechecks_team_permissions_before_role_traffic() {
    use crate::support::team::{Protocol, Team, denied, team};

    let mut fixture = Team::start(Protocol::Api3);
    let shared = fixture.share();
    fixture.devices.pop().unwrap().stop();
    let workspace = &fixture.workspaces[1];
    let directory = workspace.root.join("state/modules");
    let mut modules: Value =
        serde_json::from_slice(&fs::read(directory.join("modules.json")).unwrap()).unwrap();
    modules["aero"] = aero_install(workspace, true);
    save_modules(workspace, &modules);
    fixture.devices.push(fixture.release.start_emp(workspace));
    let emp = &fixture.devices[1];
    let mut public = super::report(emp, "/api/config");
    public["aero_profiles"] = json!([{
        "id":"aero/team", "name":"Team fixture", "planner":{"model":shared},
        "executor":{"model":"personal/model"},
    }]);
    let saved = emp.post("/api/config", &public);
    assert_eq!(saved.status, 200, "{}", saved.text());

    fixture
        .subscription
        .reply_response_script(&[super::response(
            "resp_team_allowed",
            super::message("msg_team_allowed", "Team allowed"),
            2,
            3,
        )]);
    let input = json!({"model":"aero/Team fixture","input":"Use the shared model"});
    let allowed = post_inference(emp, "/v1/responses", "team-allowed", &input);
    assert_eq!(allowed.status, 200, "{}", allowed.text());
    assert_eq!(
        allowed.json()["output"][0]["content"][0]["text"],
        "Team allowed"
    );
    let forwarded = fixture.subscription.next_forwarded();
    assert_eq!(
        forwarded.body.unwrap()["model"],
        crate::support::team::SHARED_MODEL
    );
    assert_eq!(
        forwarded.headers["authorization"],
        format!("Bearer {}", fixture.token)
    );
    fixture.usage(&fixture.member, 1);

    team(
        &fixture.devices[0],
        "member_access",
        json!({
            "id":fixture.member,"role":"member","publish":false,"sync":false,"enabled":false,
        }),
        200,
    );
    let denied_reply = post_inference(emp, "/v1/responses", "team-revoked", &input);
    denied(denied_reply, 403, "workspace_permission_required");
    fixture.subscription.assert_idle();
    fixture.personal.assert_idle();
    fixture.stop();
}

#[test]
#[ignore = "needs packaged API3 Aero"]
fn packaged_api3_rejects_recursive_callbacks_and_unbound_capabilities() {
    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    crate::e2e::modules_v3::aero_callback_boundaries(&workspace, &aero_install(&workspace, true));
    upstream.assert_idle();
}

#[test]
#[ignore = "needs packaged API2 and API3 Aero; run cargo xtask module-e2e"]
fn m04_handoff_waits_for_an_old_stream_and_continues_its_history() {
    use crate::support::modules::{HeldResponse, ModuleRelease, eventually};

    let upstream = Upstream::start();
    let workspace = inference_fixture(&upstream);
    let old = super::packaged_module(false);
    let next = super::packaged_module(true);
    let release = ModuleRelease::start(std::slice::from_ref(&next));
    let background = release.hold_release_list();
    let directory = workspace.root.join("state/modules");
    fs::create_dir_all(&directory).unwrap();
    let record = old.stage(&directory);
    let installs = directory.join("modules.json");
    let before = json!({"aero":{"enabled":true,"versions":{},"artifact":record}}).to_string();
    fs::write(&installs, &before).unwrap();
    let emp = release.start_emp(&workspace);
    let _background = HeldResponse::await_migration(background);
    let old_workers = emp.active_processes(&old);
    let item = super::message("msg_old_generation", "Committed by the old generation");
    let first = json!({"type":"response.output_item.added","output_index":0,"item":item});
    let terminal = json!({"type":"response.completed",
        "response":super::response("resp_old_generation",item,2,3)});
    let gate = upstream.gate_stream(
        format!("data: {first}\n\n"),
        Some(format!("data: {terminal}\n\n")),
    );
    let previous = std::thread::scope(|scope| {
        let request = scope.spawn(|| {
            post_inference(
                &emp,
                "/v1/responses",
                "hot-handoff",
                &json!({
                    "model":"aero/Inference","input":"Retain my first turn","stream":true,
                }),
            )
        });
        assert_eq!(upstream.next_forwarded().path, "/v1/responses");
        let update =
            scope.spawn(|| emp.post("/api/modules", &json!({"id":"aero","action":"update"})));
        eventually(
            &Deadline::after(io_timeout()),
            "old Aero closes admission",
            || (emp.status("aero")["draining"] == true).then_some(()),
        );
        let busy = emp.post("/api/modules", &json!({"id":"aero","action":"update"}));
        assert_eq!(busy.status, 409);
        assert_eq!(busy.json()["error"]["code"], "module_busy");
        assert_eq!(fs::read(&installs).unwrap(), before.as_bytes());
        gate.finish();
        let stream = request.join().unwrap();
        assert_eq!(stream.status, 200, "{}", stream.text());
        let completed = stream
            .sse_events()
            .into_iter()
            .find(|event| event["type"] == "response.completed")
            .expect("old Aero completed the stream");
        let response = update.join().unwrap();
        assert_eq!(response.status, 200, "{}", response.text());
        completed["response"]["id"].clone()
    });
    emp.active_processes(&next);
    for pid in old_workers {
        emp.assert_gone(pid);
    }
    upstream.reply_response_script(&[super::response(
        "resp_new_generation",
        super::message("msg_new_generation", "Continued by the new generation"),
        2,
        3,
    )]);
    let reply = post_inference(
        &emp,
        "/v1/responses",
        "hot-handoff",
        &json!({
            "model":"aero/Inference","input":"Continue my first turn","stream":false,
            "previous_response_id":previous,
        }),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let forwarded = upstream.next_forwarded().body.unwrap()["input"].to_string();
    assert!(forwarded.contains("Retain my first turn"), "{forwarded}");
    assert!(
        forwarded.contains("Committed by the old generation"),
        "{forwarded}"
    );
    emp.stop();
}
