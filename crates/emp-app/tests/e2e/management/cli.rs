use crate::support::{self, NATIVE_TOKEN, PROVIDER_KEY, Upstream, Workspace};
use emp_test_support::{Deadline, OwnedChild, test_timeout};
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};

fn deadline() -> Deadline {
    Deadline::after(test_timeout(Duration::from_secs(15)))
}

fn query(workspace: &Workspace, port: u16, args: &[&str], success: bool) -> Value {
    let mut command = workspace.command();
    command
        .args(args)
        .arg("--config")
        .arg(&workspace.config_path)
        .args(["--port", &port.to_string(), "--json"]);
    let output = OwnedChild::output(command, deadline()).expect("query EMP");
    let json: Value = serde_json::from_slice(&output.stdout).expect("single JSON result");
    assert_eq!(
        output.status.success(),
        success,
        "{args:?}: {}",
        json["error"]
    );
    let text = String::from_utf8(output.stdout).unwrap();
    for secret in [
        NATIVE_TOKEN,
        PROVIDER_KEY,
        "\"api_key\":",
        "auth_file",
        "bootstrap=",
        "gateway-key",
        "web-session.json",
    ] {
        assert!(
            !text.contains(secret),
            "unexpected private field in {args:?}"
        );
    }
    json
}

#[test]
fn cli_reads_one_running_core_without_rotating_the_browser_or_refreshing_quota() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let emp = workspace.start();
    let session = workspace.root.join("state/web-session.json");
    let original = std::fs::read(&session).unwrap();
    let get = |args: &[&str]| query(&workspace, emp.port, args, true);
    let status = get(&["status"]);
    assert_eq!(status["port"], emp.port);
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status["management"]["version"], 1);
    assert_eq!(status["skill"], "/skill/SKILL.md");
    let access = get(&["session"]);
    assert_eq!(access["origin"], format!("http://127.0.0.1:{}", emp.port));
    assert!(access["expires_in"].as_u64().unwrap() > 0);
    assert!(access["session"] == emp.session);
    let mut no_json = workspace.command();
    no_json
        .args(["session", "--port", &emp.port.to_string(), "--config"])
        .arg(&workspace.config_path);
    let output = OwnedChild::output(no_json, deadline()).unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&output.stderr).contains(&emp.session));
    let services = get(&["providers", "list"]);
    assert!(
        services["services"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "test" && s["status"] == "configured")
    );
    let models = get(&["models", "list"]);
    assert!(
        models["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "test/model" && m["available"] == true)
    );
    assert_eq!(get(&["accounts", "list"])["accounts"][0]["id"], "@native");
    assert_eq!(get(&["quota"])["quota"][0]["id"], "@native");
    assert!(
        get(&["modules", "list"])["modules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "gateway")
    );
    upstream.assert_no_forwarded();
    upstream.reply_json(
        &json!({"choices":[{"message":{"content":"Answer"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":25,"completion_tokens":4,"total_tokens":29}}),
    );
    assert_eq!(
        emp.responses(&json!({"model":"test/model","input":"Hi"}))
            .status,
        200
    );
    assert_eq!(upstream.next_forwarded().path, "/v1/chat/completions");
    let usage = get(&["usage"]);
    assert_eq!(usage["totals"]["requests"], 1);
    assert_eq!(usage["totals"]["input_tokens"], 25);
    assert_eq!(usage["totals"]["output_tokens"], 4);
    assert_eq!(std::fs::read(&session).unwrap(), original);
    assert_eq!(emp.get("/api/accounts").status, 200);
    std::fs::write(&session, b"{}").unwrap();
    assert_eq!(
        query(&workspace, emp.port, &["accounts", "list"], false)["error"]["code"],
        "session_required"
    );
    assert_eq!(std::fs::read(&session).unwrap(), b"{}");
    assert_eq!(emp.get("/api/accounts").status, 200);
}

#[test]
fn cli_rejects_a_healthy_wrong_listener_before_sending_the_session() {
    let listener = Upstream::start();
    listener.reply_json(&json!({"status":"ok"}));
    let port = url::Url::parse(&listener.base_url())
        .unwrap()
        .port()
        .unwrap();
    let workspace = Workspace::new();
    workspace.write_config(json!({"auto_enable_on_start":false}));
    let _emp = workspace.start();
    assert_eq!(
        query(&workspace, port, &["accounts", "list"], false)["error"]["code"],
        "instance_mismatch"
    );
    let check = listener.next_request();
    assert_eq!(check.path, "/healthz");
    assert!(check.headers.contains_key("x-emp-instance-challenge"));
    assert!(!check.headers.contains_key("x-emp-session"));
    listener.assert_no_request();
}

#[test]
fn shared_launch_reuses_the_verified_owner_without_enabling_codex_or_printing_a_sign_in_link() {
    let upstream = Upstream::start();
    let workspace = Workspace::with_routes(&upstream);
    let before = workspace.read_codex_config();
    let mut command = workspace.command();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let browser = workspace.root.join("browser");
        std::fs::write(
            &browser,
            "#!/bin/sh\nprintf '%s' \"$1\" > \"$HOME/opened\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&browser, std::fs::Permissions::from_mode(0o700)).unwrap();
        command.env("BROWSER", browser);
    }
    command
        .args(workspace.serve_arguments())
        .arg("--shared")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut core = OwnedChild::spawn(command).unwrap();
    let line = core.stdout_line(deadline()).unwrap().unwrap();
    let port: u16 = line
        .trim()
        .strip_prefix("EMP listening on http://127.0.0.1:")
        .unwrap()
        .parse()
        .unwrap();
    let mut second = workspace.command();
    second
        .args(["serve", "--shared", "--port", &port.to_string()])
        .arg("--config")
        .arg(&workspace.config_path);
    let duplicate = OwnedChild::output(second, deadline()).unwrap();
    assert!(duplicate.status.success());
    assert_eq!(workspace.read_codex_config(), before);
    let access = query(&workspace, port, &["session"], true);
    let original_session = access["session"].as_str().unwrap();
    assert_eq!(
        support::http(
            port,
            "GET",
            "/api/config",
            &[("X-EMP-Session", original_session)],
            b"",
        )
        .status,
        200
    );
    #[cfg(unix)]
    {
        let opened = workspace.root.join("home/opened");
        assert!(!opened.exists());
        let mut open = workspace.command();
        open.args([
            "serve",
            "--shared",
            "--port",
            &port.to_string(),
            "--open-browser",
            "--config",
        ])
        .arg(&workspace.config_path);
        let result = OwnedChild::output(open, deadline()).unwrap();
        assert!(result.status.success());
        assert!(!String::from_utf8_lossy(&result.stdout).contains("bootstrap="));
        assert!(!String::from_utf8_lossy(&result.stderr).contains("bootstrap="));
        let url = std::fs::read_to_string(opened).unwrap();
        let token = url
            .strip_prefix(&format!("http://127.0.0.1:{port}/?bootstrap="))
            .unwrap();
        let headers = [
            ("X-EMP-Bootstrap", token),
            ("Content-Type", "application/json"),
        ];
        assert_eq!(
            support::http(port, "POST", "/api/session", &headers, b"{}").status,
            200
        );
        assert!(query(&workspace, port, &["session"], true)["session"] != original_session);
    }
    let session = emp_state::web_session::load_web_session(
        &workspace.root.join("state/web-session.json"),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64(),
    )
    .unwrap()
    .unwrap();
    let headers = [
        ("X-EMP-Session", session.token()),
        ("Content-Type", "application/json"),
    ];
    assert_eq!(
        support::http(port, "POST", "/api/quit", &headers, b"{}").status,
        200
    );
    let output = core.wait_until(deadline()).unwrap();
    assert!(output.status.success());
    for bytes in [
        output.stdout,
        output.stderr,
        duplicate.stdout,
        duplicate.stderr,
    ] {
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("bootstrap=") && !text.contains(session.token()));
    }
    assert_eq!(workspace.read_codex_config(), before);
}

#[test]
fn agent_skill_is_available_offline_and_only_serves_the_bundled_files() {
    let workspace = Workspace::new();
    let mut command = workspace.command();
    command.args(["help", "skill"]);
    let output = OwnedChild::output(command, deadline()).expect("read skill offline");
    assert!(output.status.success());
    let offline = String::from_utf8(output.stdout).unwrap();
    assert!(offline.contains("name: emp-management"));
    let root = workspace.root.join("skills/emp-management");
    assert!(!root.exists());
    workspace.write_config(json!({"auto_enable_on_start":false}));
    let emp = workspace.start();
    let instance = emp.anonymous("GET", "/api/instance").json();
    assert_eq!(instance["skill"], "/skill/SKILL.md");
    let local = root.join("SKILL.md");
    let original = std::fs::read(&local).unwrap();
    assert_eq!(original, offline.as_bytes());
    std::fs::write(&local, "changed on disk").unwrap();
    assert_eq!(emp.anonymous("GET", "/skill/SKILL.md").body, original);
    let spec = emp
        .anonymous("GET", "/skill/references/openapi.json")
        .json();
    assert!(spec["paths"]["/api/instance"]["get"].is_object());
    std::fs::write(root.join("private.txt"), "not public").unwrap();
    assert_eq!(emp.anonymous("GET", "/skill/private.txt").status, 404);
    assert_eq!(emp.anonymous("GET", "/skill/../config.json").status, 404);
    drop(emp);
    let _restarted = workspace.start();
    assert_eq!(std::fs::read(local).unwrap(), original);
    assert_eq!(
        std::fs::read(root.join("private.txt")).unwrap(),
        b"not public"
    );
}
