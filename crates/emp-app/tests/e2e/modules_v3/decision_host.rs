use super::{
    Emp, Observation, PROVIDER_KEY, Response, Upstream, Value, Workspace, change, deadline, http,
    install, json, public_key, save, sideband, start, status, v2, v3,
};
use emp_modules::{
    handshake::OPERATION_HEADER,
    host::{ACCOUNTS_SNAPSHOT_PATH, UPSTREAM_CALL_PATH},
};
use emp_test_support::Deadline;
use std::{
    io::Write as _,
    net::{TcpListener, TcpStream},
};

const DECISIONS: &str = "/v1/decisions";
const MODELS: &str = "/api/decisions/models";
const CONNECTION: &str = "/api/decisions/connection";

#[test]
fn s6b_rejects_public_routes_outside_the_modules_allowlist() {
    rejected_manifest("decision-path");
}

#[test]
fn s6b_rejects_a_public_route_with_the_wrong_auth_category() {
    rejected_manifest("decision-auth");
}

fn rejected_manifest(mode: &str) {
    let workspace = Workspace::new();
    let artifact = v3(&workspace, "decision", mode);
    save(
        &workspace,
        &json!({"decision":install(None,Some(&artifact))}),
    );
    let side = sideband();
    let emp = start(&workspace, &side, None, None);
    let mut attempted = Observation::next(&side, &deadline());
    let decision = status(&emp, "decision");
    assert_eq!(decision["active"], false, "{decision}");
    assert_eq!(decision["error"], "incompatible_module", "{decision}");
    assert_eq!(attempted.read(&deadline()), None);
}

#[test]
fn s6b_dispatches_the_same_url_using_the_pinned_protocol() {
    let upstream = Upstream::start();
    let fixture = DecisionFixture::new(&upstream);
    let emp = &fixture.emp;
    for (path, route) in [
        (DECISIONS, "decisions"),
        ("/v1/systemone", "systemone"),
        (MODELS, "models"),
    ] {
        let reply = if path == MODELS {
            assert_ne!(emp.codex("POST", path, Some(&json!({}))).status, 200);
            emp.post(path, &json!({}))
        } else {
            http(
                emp.port,
                "POST",
                path,
                &[
                    ("Authorization", &public_key(&fixture.workspace)),
                    ("Content-Type", "application/json"),
                ],
                b"{}",
            )
        };
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(reply.json(), json!({"route":route,"target":path,"body":{}}));
    }
    assert_eq!(emp.get(CONNECTION).status, 200);
    change(emp, "decision", "disable", 200);
    let disabled = emp.codex("POST", DECISIONS, Some(&json!({})));
    assert_eq!(disabled.status, 404, "{}", disabled.text());
    assert_eq!(disabled.json()["error"]["code"], "module_disabled");
    assert_eq!(emp.get(CONNECTION).status, 404);

    let workspace = Workspace::new();
    let legacy = v2(&workspace, "decision", false);
    save(&workspace, &json!({"decision":install(Some(&legacy),None)}));
    let emp = start(&workspace, &sideband(), None, None);
    let response = emp.codex("POST", DECISIONS, Some(&json!({})));
    assert_eq!(response.status, 400, "{}", response.text());
    assert_eq!(
        response.json()["error"]["message"],
        "Choose a decision service in Settings or send X-EMP-Provider"
    );
}

struct DecisionFixture {
    emp: Emp,
    workspace: Workspace,
    side: TcpListener,
    initialize: Value,
    _ready: Observation,
    target: String,
}

impl DecisionFixture {
    fn new(upstream: &Upstream) -> Self {
        let workspace = Workspace::new();
        let base = upstream.base_url();
        workspace.write_config(json!({"auto_enable_on_start":false,
            "providers":[{"id":"decision-fixture","base_url":base,"protocol":"responses",
                "auth_mode":"api_key","api_key":PROVIDER_KEY,
                "decision_api":{"protocol":"openrouter","model":"decision-model"}}]}));
        let legacy = v2(&workspace, "decision", false);
        let artifact = v3(&workspace, "decision", "decision");
        save(
            &workspace,
            &json!({"decision":install(Some(&legacy),Some(&artifact))}),
        );
        let side = sideband();
        let emp = start(&workspace, &side, None, None);
        let ready = Observation::next(&side, &deadline());
        let target = url::Url::parse(&format!("{base}/"))
            .unwrap()
            .join("../alpha/decisions")
            .unwrap()
            .to_string();
        Self {
            emp,
            workspace,
            side,
            initialize: ready.value["initialize"].clone(),
            _ready: ready,
            target,
        }
    }

    fn operation(&self) -> Operation<'_> {
        let wait = deadline();
        let port = self.emp.port;
        let socket = wait.connect(([127, 0, 0, 1], port).into()).unwrap();
        let key = public_key(&self.workspace);
        write!(wait.io(&socket), "POST {DECISIONS}?hold HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: {key}\r\nthread-id: s6b-parent\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").unwrap();
        let observed = Observation::next(&self.side, &wait);
        assert_eq!(observed.value["target"], format!("{DECISIONS}?hold"));
        assert!(!observed.value["operation"].as_str().unwrap().is_empty());
        Operation {
            fixture: self,
            socket,
            observed,
            wait,
        }
    }
}

struct Operation<'a> {
    fixture: &'a DecisionFixture,
    socket: TcpStream,
    observed: Observation,
    wait: Deadline,
}

impl Operation<'_> {
    fn callback(&self, method: &str, path: &str, body: &str) -> Response {
        let initialize = &self.fixture.initialize;
        let bearer = format!("Bearer {}", initialize["core_bearer"].as_str().unwrap());
        http(
            initialize["callback_port"]
                .as_u64()
                .unwrap()
                .try_into()
                .unwrap(),
            method,
            path,
            &[
                ("Authorization", &bearer),
                (
                    OPERATION_HEADER,
                    self.observed.value["operation"].as_str().unwrap(),
                ),
                ("Content-Type", "application/json"),
            ],
            body.as_bytes(),
        )
    }

    fn snapshot(&self) -> Response {
        let reply = self.callback("GET", ACCOUNTS_SNAPSHOT_PATH, "");
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply
    }

    fn call(&self, account: &Value) -> Value {
        json!({"account":account,"method":"POST","target":self.fixture.target,
            "headers":{"TypeSafe-Danger-Zone-Images":"yes"},"body":{"model":"decision-model"}})
    }

    fn upstream(&self, body: &Value) -> Response {
        self.callback("POST", UPSTREAM_CALL_PATH, &body.to_string())
    }

    fn finish(mut self) {
        self.observed.send(b'f', &self.wait);
        let reply = Response::read_before(self.socket, &self.wait).unwrap();
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(reply.json()["route"], "decisions");
    }
}

#[test]
fn s6b_serializes_only_the_account_facts() {
    let upstream = Upstream::start();
    let fixture = DecisionFixture::new(&upstream);
    let operation = fixture.operation();
    let snapshot = operation.snapshot();
    assert!(!snapshot.text().contains(PROVIDER_KEY));
    let account = &snapshot.json()["accounts"][0];
    assert_eq!(
        account,
        &json!({"id":"decision-fixture","reference":account["reference"],
        "enabled":true,"base_url":upstream.base_url(),"auth_mode":"api_key",
        "execution_backend":null,"decision_api":{"protocol":"openrouter","model":"decision-model"}})
    );
    assert!(
        account["reference"]
            .as_str()
            .is_some_and(|reference| !reference.is_empty())
    );
    assert_eq!(operation.snapshot().body, snapshot.body);
    operation.finish();
}

#[test]
fn s6b_rejects_another_operations_reference_for_the_same_account() {
    let upstream = Upstream::start();
    let fixture = DecisionFixture::new(&upstream);
    let first = fixture.operation();
    let reference = first.snapshot().json()["accounts"][0]["reference"].clone();
    let second = fixture.operation();
    second.snapshot();
    let reply = second.upstream(&second.call(&reference));
    assert_eq!(reply.status, 403, "{}", reply.text());
    upstream.assert_idle();
    second.finish();
    first.finish();
}

#[test]
fn s6b_rejects_a_target_on_a_different_origin() {
    let upstream = Upstream::start();
    let other = Upstream::start();
    let fixture = DecisionFixture::new(&upstream);
    let operation = fixture.operation();
    let snapshot = operation.snapshot().json();
    let mut call = operation.call(&snapshot["accounts"][0]["reference"]);
    call["target"] = json!(other.base_url().replace("/v1", "/alpha/decisions"));
    let reply = operation.upstream(&call);
    assert_eq!(reply.status, 403, "{}", reply.text());
    upstream.assert_idle();
    other.assert_idle();
    operation.finish();
}

#[test]
fn s6b_rejects_a_modules_authorization_header() {
    let upstream = Upstream::start();
    let fixture = DecisionFixture::new(&upstream);
    let operation = fixture.operation();
    let snapshot = operation.snapshot().json();
    let mut call = operation.call(&snapshot["accounts"][0]["reference"]);
    call["headers"]["authorization"] = json!(public_key(&fixture.workspace));
    let reply = operation.upstream(&call);
    assert_eq!(reply.status, 403, "{}", reply.text());
    upstream.assert_idle();
    operation.finish();
}

#[test]
fn s6b_executes_and_records_one_upstream_call_with_the_selected_credentials() {
    let upstream = Upstream::start();
    let fixture = DecisionFixture::new(&upstream);
    let body = br#"{"usage":{"prompt_tokens":7,"completion_tokens":3}}"#;
    upstream.configure_with_headers(
        429,
        "application/problem+json",
        body.as_slice(),
        &[("Retry-After", "12")],
    );
    let operation = fixture.operation();
    let snapshot = operation.snapshot().json();
    let reply = operation.upstream(&operation.call(&snapshot["accounts"][0]["reference"]));
    assert_eq!(reply.status, 429, "{}", reply.text());
    assert_eq!(reply.headers["content-type"], "application/problem+json");
    assert_eq!(reply.headers["retry-after"], "12");
    assert_eq!(reply.body, body);
    let forwarded = upstream.next_forwarded();
    assert_eq!(forwarded.method, "POST");
    assert_eq!(forwarded.path, "/alpha/decisions");
    assert_eq!(
        forwarded.headers["authorization"],
        format!("Bearer {PROVIDER_KEY}")
    );
    assert_eq!(forwarded.headers["typesafe-danger-zone-images"], "yes");
    assert_eq!(forwarded.body.unwrap()["model"], "decision-model");
    upstream.assert_idle();
    operation.finish();

    let calls = fixture.emp.get("/api/calls?start=0&end=4102444800").json();
    let records = calls["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{calls}");
    let call = &records[0];
    assert_eq!(call["provider_id"], "decision-fixture", "{call}");
    assert_eq!(call["model_id"], "decision-model", "{call}");
    assert_eq!(call["parent_thread_id"], "s6b-parent", "{call}");
    assert_eq!(call["status"], 429, "{call}");
}
