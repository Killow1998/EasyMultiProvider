use emp_test_support::{Deadline, test_timeout};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::startup::emp_startup_budget;
use super::{NATIVE_TOKEN, ORIGINAL_CODEX_CONFIG, PROVIDER_KEY, Response, Upstream, http};

pub fn emp_command() -> Command {
    emp_command_for(Path::new(env!("CARGO_BIN_EXE_EMP")))
}

fn emp_command_for(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "EASY_MULTI_PROVIDER_CONFIG",
        "EASY_MULTI_PROVIDER_MASTER_KEY_FILE",
        "EASY_MULTI_PROVIDER_MASTER_KEY",
        "EMP_OFFICIAL_MODELS_PATH",
        "EMP_UPDATE_READY",
        "EMP_UPDATE_RESULT",
        "NVM_DIR",
        "BROWSER",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
    ] {
        command.env_remove(key);
    }
    // Any accidental real-network access fails fast against a closed port.
    command
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env("TZ", "UTC");
    command
}

/// A temporary user: CODEX_HOME with a synthetic login and user TOML, plus
/// an EMP configuration directory.
pub struct Workspace {
    _directory: TempDir,
    pub root: PathBuf,
    pub codex_home: PathBuf,
    pub config_path: PathBuf,
}

impl Workspace {
    pub fn new() -> Self {
        Self::new_in(emp_test_support::fixture_root().expect("resolve test fixture root"))
    }

    fn new_in(root: impl AsRef<Path>) -> Self {
        let directory = tempfile::Builder::new()
            .prefix("emp-j-")
            .tempdir_in(root)
            .expect("temporary root");
        let root = directory.path().canonicalize().expect("canonical root");
        let codex_home = root.join("codex");
        std::fs::create_dir_all(codex_home.join("sessions")).expect("CODEX_HOME");
        std::fs::create_dir_all(root.join("home")).expect("HOME");
        std::fs::write(
            codex_home.join("auth.json"),
            json!({"tokens": {"access_token": NATIVE_TOKEN, "account_id": "fixture-account"}})
                .to_string(),
        )
        .expect("auth.json");
        std::fs::write(codex_home.join("config.toml"), ORIGINAL_CODEX_CONFIG).expect("TOML");
        std::fs::write(root.join("native.json"), r#"{"models":[]}"#).expect("native catalog");
        let config_path = root.join("config.json");
        Self {
            _directory: directory,
            root,
            codex_home,
            config_path,
        }
    }

    /// Four routes, one per upstream protocol, all pointing at `upstream`.
    pub fn with_routes(upstream: &Upstream) -> Self {
        Self::with_routes_in(
            upstream,
            emp_test_support::fixture_root().expect("resolve test fixture root"),
        )
    }

    pub fn with_routes_in(upstream: &Upstream, root: impl AsRef<Path>) -> Self {
        let workspace = Self::new_in(root);
        let providers: Vec<Value> = [
            ("test", "chat_completions"),
            ("anthropic", "anthropic_messages"),
            ("responses", "responses"),
            ("native", "responses"),
        ]
        .iter()
        .map(|(id, protocol)| {
            if *id == "native" {
                json!({"id": id, "base_url": upstream.base_url(), "protocol": protocol,
                       "auth_mode": "forward"})
            } else {
                json!({"id": id, "base_url": upstream.base_url(), "protocol": protocol,
                       "auth_mode": "api_key", "api_key": PROVIDER_KEY})
            }
        })
        .collect();
        let models: Vec<Value> = ["test", "anthropic", "responses", "native"]
            .iter()
            .map(|id| {
                json!({"id": format!("{id}/model"), "provider": id,
                       "upstream_id": "upstream-model", "context_window": 256000,
                       "enabled": true})
            })
            .collect();
        workspace.write_config(json!({"providers": providers, "models": models}));
        workspace
    }

    /// Write an EMP configuration; `native_catalog_path` is always filled in.
    pub fn write_config(&self, mut config: Value) {
        config["native_catalog_path"] = json!(self.root.join("native.json"));
        std::fs::write(&self.config_path, config.to_string()).expect("EMP config");
    }

    pub fn codex_config(&self) -> PathBuf {
        self.codex_home.join("config.toml")
    }

    pub fn read_codex_config(&self) -> String {
        std::fs::read_to_string(self.codex_config()).expect("read Codex TOML")
    }

    pub fn integration_dir(&self) -> PathBuf {
        self.codex_home.join("easy-multi-provider/integration")
    }

    /// Environment for any EMP process acting on this workspace.
    pub fn command(&self) -> Command {
        self.command_for(Path::new(env!("CARGO_BIN_EXE_EMP")))
    }

    pub fn command_for(&self, binary: &Path) -> Command {
        let mut command = emp_command_for(binary);
        command
            .env("CODEX_HOME", &self.codex_home)
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("xdg"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("APPDATA", self.root.join("appdata"))
            .env("LOCALAPPDATA", self.root.join("local-appdata"))
            // Outside the config directory, so the config counts as "custom".
            .current_dir(self.root.join("home"));
        command
    }

    pub fn serve_arguments(&self) -> Vec<String> {
        vec![
            "serve".into(),
            "--config".into(),
            self.config_path.display().to_string(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            "0".into(),
        ]
    }

    pub fn start(&self) -> Emp {
        let mut command = self.command();
        command.args(self.serve_arguments());
        Emp::spawn(command)
    }

    pub fn start_without_path_cli(&self) -> Emp {
        let mut command = self.command();
        command
            .env("PATH", self.root.join("empty-bin"))
            .env_remove("NVM_DIR")
            .args(self.serve_arguments());
        Emp::spawn(command)
    }
}

/// A running EMP service with an authenticated management session.
pub struct Emp {
    child: Child,
    #[cfg(windows)]
    shutdown_budget: emp_test_support::TestBudget,
    pub port: u16,
    pub session: String,
    pub bootstrap: String,
    pub startup_output: Vec<String>,
}

impl Emp {
    pub fn spawn(command: Command) -> Self {
        Self::spawn_with(command, || ()).0
    }

    pub(super) fn spawn_with<T>(mut command: Command, on_spawn: impl FnOnce() -> T) -> (Self, T) {
        #[cfg(windows)]
        let shutdown_budget = super::io_timeout();
        let startup_budget = emp_startup_budget();
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("spawn EMP ({:?}): {error}", command.get_program()));
        let pid = child.id();
        let observation = on_spawn();
        let stdout = child.stdout.take().expect("EMP stdout");
        let stderr = child.stderr.take().expect("EMP stderr");
        let (lines, received) = mpsc::channel::<String>();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let _ = lines.send(line);
            }
        });
        let errors = Arc::new(Mutex::new(Vec::new()));
        let collected = Arc::clone(&errors);
        thread::spawn(move || {
            let mut stderr = stderr;
            let mut buffer = [0; 4096];
            while let Ok(count @ 1..) = stderr.read(&mut buffer) {
                collected
                    .lock()
                    .expect("stderr")
                    .extend_from_slice(&buffer[..count]);
            }
        });
        let mut startup_output = Vec::new();
        let deadline = Deadline::after(startup_budget);
        let opened = loop {
            match received
                .recv_timeout(deadline.remaining())
                .map_err(std::io::Error::other)
                .and_then(|line| deadline.accept(line, "EMP startup stdout"))
            {
                Ok(line) => {
                    let opened = line.strip_prefix("Open in browser: ").map(str::to_owned);
                    startup_output.push(line);
                    if let Some(url) = opened {
                        break url;
                    }
                }
                Err(error) => {
                    let status = child.try_wait();
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "EMP (PID {pid}) did not publish its startup URL ({error}); status before cleanup: {status:?}; stdout: {startup_output:?}; stderr: {}",
                        String::from_utf8_lossy(&errors.lock().expect("stderr"))
                    );
                }
            }
        };
        // Keep draining stdout so the service never blocks on a full pipe.
        thread::spawn(move || while received.recv().is_ok() {});
        let (origin, query) = opened
            .split_once("/?bootstrap=")
            .unwrap_or_else(|| panic!("bootstrap URL: {opened}"));
        let port = origin
            .strip_prefix("http://127.0.0.1:")
            .and_then(|port| port.parse().ok())
            .unwrap_or_else(|| panic!("loopback URL: {opened}"));
        let bootstrap = query.to_owned();
        let exchanged = http(
            port,
            "POST",
            "/api/session",
            &[("X-EMP-Bootstrap", &bootstrap)],
            b"",
        );
        assert_eq!(exchanged.status, 200, "{}", exchanged.text());
        let session = exchanged.json()["session"]
            .as_str()
            .expect("session token")
            .to_owned();
        let emp = Self {
            child,
            #[cfg(windows)]
            shutdown_budget,
            port,
            session,
            bootstrap,
            startup_output,
        };
        // `--port 0` is a test-only listener choice; saving settings through
        // the page requires the real port, as a user's config always has.
        let mut config = emp.get("/api/config").json();
        if config["port"] == 0 {
            config["port"] = json!(port);
            let saved = emp.post("/api/config", &config);
            assert_eq!(saved.status, 200, "{}", saved.text());
        }
        (emp, observation)
    }

    pub fn pid(&self) -> i32 {
        i32::try_from(self.child.id()).expect("pid")
    }

    pub fn assert_codex_endpoint(&self, config: &str) {
        let host = if cfg!(any(windows, target_os = "macos")) {
            "localhost"
        } else {
            "127.0.0.1"
        };
        let expected = format!("\"http://{host}:{}/v1\"", self.port);
        assert!(
            config.contains(&expected),
            "expected {expected} in {config}"
        );
    }

    /// Management request carrying the browser session.
    pub fn api(&self, method: &str, path: &str, body: Option<&Value>) -> Response {
        self.api_before(method, path, body, &Deadline::after(super::io_timeout()))
    }

    pub fn api_before(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        deadline: &Deadline,
    ) -> Response {
        let payload = body.map(Value::to_string).unwrap_or_default();
        let mut headers = vec![("X-EMP-Session", self.session.as_str())];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        super::http::http_before(
            self.port,
            method,
            path,
            &headers,
            payload.as_bytes(),
            &deadline.capped(super::io_timeout()),
        )
    }

    pub fn get(&self, path: &str) -> Response {
        self.get_before(path, &Deadline::after(super::io_timeout()))
    }

    pub fn get_before(&self, path: &str, deadline: &Deadline) -> Response {
        self.api_before("GET", path, None, deadline)
    }

    pub fn post(&self, path: &str, body: &Value) -> Response {
        self.api("POST", path, Some(body))
    }

    /// Unauthenticated request (no session, no bearer token).
    pub fn anonymous(&self, method: &str, path: &str) -> Response {
        http(self.port, method, path, &[], b"")
    }

    /// Codex-style model request: the native login token as bearer.
    pub fn codex(&self, method: &str, path: &str, body: Option<&Value>) -> Response {
        let payload = body.map(Value::to_string).unwrap_or_default();
        let bearer = format!("Bearer {NATIVE_TOKEN}");
        let mut headers = vec![("Authorization", bearer.as_str())];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        http(self.port, method, path, &headers, payload.as_bytes())
    }

    pub fn responses(&self, body: &Value) -> Response {
        self.codex("POST", "/v1/responses", Some(body))
    }

    #[cfg(unix)]
    pub fn signal(&self, signal: i32) {
        self.send_signal(signal).expect("signal EMP");
    }

    #[cfg(unix)]
    fn send_signal(&self, signal: i32) -> std::io::Result<()> {
        let pid = libc::pid_t::try_from(self.child.id()).map_err(io::Error::other)?;
        // SAFETY: kill(2) on our own live child process id.
        if unsafe { libc::kill(pid, signal) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// Wait for the process to exit and return its exit code.
    pub fn wait_exit(&mut self) -> Option<i32> {
        self.wait_exit_before(&Deadline::after(test_timeout(Duration::from_secs(8))))
    }

    pub fn wait_exit_before(&mut self, deadline: &Deadline) -> Option<i32> {
        while !deadline.is_expired() {
            if let Some(status) = self.child.try_wait().expect("poll EMP") {
                return deadline
                    .accept(status.code(), "EMP exit")
                    .expect("EMP did not exit before deadline");
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
            )]
            thread::sleep(deadline.remaining().min(Duration::from_millis(10)));
        }
        panic!("EMP did not exit before deadline");
    }

    /// Graceful stop (SIGTERM), as a user closing the service would do.
    pub fn stop(mut self) {
        self.shutdown().expect("send EMP shutdown signal");
    }

    fn shutdown(&mut self) -> std::io::Result<()> {
        if self.child.try_wait().ok().flatten().is_some() {
            return Ok(());
        }
        #[cfg(unix)]
        let signal = self.send_signal(libc::SIGTERM);
        #[cfg(windows)]
        let signal = {
            let deadline = Deadline::after(self.shutdown_budget);
            super::http::send_request(
                self.port,
                "POST",
                "/api/quit",
                &[
                    ("X-EMP-Session", &self.session),
                    ("Content-Type", "application/json"),
                ],
                b"{}",
                &deadline,
            )
            .and_then(|stream| Response::read_before(stream, &deadline))
            .map(|_| ())
        };
        for _ in 0..500 {
            if self.child.try_wait().ok().flatten().is_some() {
                return signal;
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
            )]
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        signal
    }
}

impl Drop for Emp {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            let _ = writeln!(io::stderr(), "EMP shutdown signal: {error}");
        }
    }
}
