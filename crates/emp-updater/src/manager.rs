mod catalog;
pub(super) mod diagnostics;
mod operations;
mod pages;
mod rejections;
mod retry;
mod trace;
pub use diagnostics::UpdateDiagnostic;
pub use rejections::RejectedModules;
pub use retry::NETWORK_RETRY_BACKOFF;
#[cfg(test)]
mod tests;

use super::download::download_package;
use super::extract::extract_candidate;
use super::process::{created, spawn};
use super::release::{Asset, MAX_RELEASE_BYTES, UpdateEndpoints, current_asset_name, latest_asset};
use super::worker::{ModulePreparation, installation_target};
use super::{Result, UpdateError};
use reqwest::Url;
use serde::Serialize;
use serde_json::json;
use std::fs;
use std::future::{Future, pending};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_REDIRECTS: usize = 10;

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub failure: Option<UpdateDiagnostic>,
    pub state: String,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_notes: String,
    pub release_history: Vec<serde_json::Value>,
    pub release_history_complete: bool,
    pub progress: u8,
    pub downloads: std::collections::BTreeMap<&'static str, crate::DownloadProgress>,
    pub retry_count: u8,
    pub retry_limit: u8,
    pub error: String,
    pub supported: bool,
    pub manual_update: String,
    pub release_url: String,
}

#[derive(Clone)]
pub struct UpdateManager(Arc<Inner>);

struct Inner {
    diagnostic: Mutex<UpdateDiagnostic>,
    diagnostic_path: Option<PathBuf>,
    snapshot: Mutex<Snapshot>,
    start_transition: Mutex<()>,
    startup_pending: std::sync::atomic::AtomicBool,
    asset: Mutex<Option<Asset>>,
    release_cache: Mutex<Option<catalog::CachedRelease>>,
    executable: PathBuf,
    #[cfg(target_os = "linux")]
    dpkg_query: PathBuf,
    restart_args: Vec<String>,
    endpoints: UpdateEndpoints,
    select_proxy: Option<Arc<SelectProxy>>,
    begin_handoff: Arc<dyn Fn() -> Result<()> + Send + Sync>,
    reopen_handoff: Arc<dyn Fn() + Send + Sync>,
    handoff: Arc<dyn Fn() -> Result<()> + Send + Sync>,
    observe: Arc<UpdateObserver>,
    prepare_modules: Option<Arc<PrepareModules>>,
    trace: Mutex<Option<trace::UpdateTrace>>,
    stop_background: Option<Box<ShutdownRace>>,
}

type ShutdownRace =
    dyn Fn(Option<Duration>, Pin<&mut (dyn Future<Output = ()> + Send)>) -> bool + Send + Sync;

type UpdateObserver = dyn Fn(&str, &serde_json::Value) + Send + Sync;
type SelectProxy = dyn Fn(&Url) -> Result<Option<String>> + Send + Sync;
type PrepareModules = dyn Fn(&UpdateManager, &str) -> Result<PreparedModules> + Send + Sync;
type ModuleHandoff = dyn FnOnce(&dyn Fn() -> Result<()>) -> Result<()>;

pub struct PreparedModules {
    pub plan: Arc<ModulePreparation>,
    pub handoff: Box<ModuleHandoff>,
}

pub struct UpdateHooks {
    begin_handoff: Arc<dyn Fn() -> Result<()> + Send + Sync>,
    reopen_handoff: Arc<dyn Fn() + Send + Sync>,
    handoff: Arc<dyn Fn() -> Result<()> + Send + Sync>,
    observe: Arc<UpdateObserver>,
    prepare_modules: Option<Arc<PrepareModules>>,
    select_proxy: Option<Arc<SelectProxy>>,
    #[cfg(target_os = "linux")]
    dpkg_query: PathBuf,
}

impl UpdateHooks {
    pub fn new<B, R, H>(begin_handoff: B, reopen_handoff: R, handoff: H) -> Self
    where
        B: Fn() -> Result<()> + Send + Sync + 'static,
        R: Fn() + Send + Sync + 'static,
        H: Fn() -> Result<()> + Send + Sync + 'static,
    {
        Self {
            begin_handoff: Arc::new(begin_handoff),
            reopen_handoff: Arc::new(reopen_handoff),
            handoff: Arc::new(handoff),
            observe: Arc::new(|_, _| {}),
            prepare_modules: None,
            select_proxy: None,
            #[cfg(target_os = "linux")]
            dpkg_query: super::linux::default_query().to_owned(),
        }
    }

    /// Send content-free update timings to the application's existing journal.
    pub fn with_observer<F>(mut self, observe: F) -> Self
    where
        F: Fn(&str, &serde_json::Value) + Send + Sync + 'static,
    {
        self.observe = Arc::new(observe);
        self
    }

    pub fn with_module_preparation<F>(mut self, prepare: F) -> Self
    where
        F: Fn(&UpdateManager, &str) -> Result<PreparedModules> + Send + Sync + 'static,
    {
        self.prepare_modules = Some(Arc::new(prepare));
        self
    }

    pub fn with_proxy_selection<F>(mut self, select_proxy: F) -> Self
    where
        F: Fn(&Url) -> Result<Option<String>> + Send + Sync + 'static,
    {
        self.select_proxy = Some(Arc::new(select_proxy));
        self
    }

    #[cfg(target_os = "linux")]
    pub fn with_dpkg_query(mut self, query: PathBuf) -> Self {
        self.dpkg_query = query;
        self
    }

    fn immediate<H>(handoff: H) -> Self
    where
        H: Fn() -> Result<()> + Send + Sync + 'static,
    {
        Self::new(|| Ok(()), || {}, handoff)
    }
}

struct HandoffGuard {
    reopen: Arc<dyn Fn() + Send + Sync>,
    armed: bool,
}

impl Drop for HandoffGuard {
    fn drop(&mut self) {
        if self.armed {
            (self.reopen)();
        }
    }
}

impl UpdateManager {
    #[cfg(target_os = "linux")]
    fn system_install_manual(&self, target: &Path) -> Result<bool> {
        let failure = |reason: &str, os_error, exit_code| {
            if let Ok(mut diagnostic) = self.0.diagnostic.lock() {
                diagnostic.reason = Some(reason.into());
                diagnostic.os_error = os_error;
                diagnostic.exit_code = exit_code;
            }
            UpdateError("package_query_failed")
        };
        super::linux::system_install_manual(target, &self.0.dpkg_query, &failure)
    }

    pub fn with_endpoints<F>(
        executable: PathBuf,
        restart_args: Vec<String>,
        version: &str,
        endpoints: UpdateEndpoints,
        handoff: F,
    ) -> Result<Self>
    where
        F: Fn() -> Result<()> + Send + Sync + 'static,
    {
        Self::with_startup_result(executable, restart_args, version, endpoints, false, handoff)
    }

    pub fn with_startup_result<F>(
        executable: PathBuf,
        restart_args: Vec<String>,
        version: &str,
        endpoints: UpdateEndpoints,
        installation_rolled_back: bool,
        handoff: F,
    ) -> Result<Self>
    where
        F: Fn() -> Result<()> + Send + Sync + 'static,
    {
        Self::with_startup_hooks(
            executable,
            restart_args,
            version,
            endpoints,
            installation_rolled_back,
            UpdateHooks::immediate(handoff),
        )
    }

    pub fn with_startup_hooks(
        executable: PathBuf,
        restart_args: Vec<String>,
        version: &str,
        endpoints: UpdateEndpoints,
        installation_rolled_back: bool,
        hooks: UpdateHooks,
    ) -> Result<Self> {
        let supported = installation_target(&executable).is_ok();
        let diagnostic_path = diagnostics::path_for(&restart_args);
        let cached_release = catalog::load(diagnostic_path.as_deref(), &endpoints, version);
        let initial = Snapshot {
            failure: diagnostic_path.as_deref().and_then(diagnostics::read),
            state: if installation_rolled_back {
                "error".to_owned()
            } else {
                "idle".to_owned()
            },
            current_version: version.to_owned(),
            latest_version: cached_release.as_ref().and_then(|cached| cached.version()),
            release_notes: cached_release
                .as_ref()
                .map(|cached| cached.notes())
                .unwrap_or_default(),
            release_history: cached_release
                .as_ref()
                .map(|cached| cached.history(version))
                .unwrap_or_default(),
            release_history_complete: cached_release
                .as_ref()
                .is_none_or(|cached| cached.history_complete(version)),
            progress: 0,
            downloads: Default::default(),
            retry_count: 0,
            retry_limit: retry::MAX_RETRIES,
            error: if installation_rolled_back {
                "install_rolled_back".to_owned()
            } else {
                String::new()
            },
            supported,
            manual_update: String::new(),
            release_url: format!(
                "{}/releases/latest",
                endpoints.repository_url.trim_end_matches('/')
            ),
        };
        Ok(Self(Arc::new(Inner {
            diagnostic: Mutex::new(UpdateDiagnostic::default()),
            diagnostic_path,
            snapshot: Mutex::new(initial),
            start_transition: Mutex::new(()),
            startup_pending: Default::default(),
            asset: Mutex::new(None),
            release_cache: Mutex::new(cached_release),
            executable,
            #[cfg(target_os = "linux")]
            dpkg_query: hooks.dpkg_query,
            restart_args,
            endpoints,
            select_proxy: hooks.select_proxy,
            begin_handoff: hooks.begin_handoff,
            reopen_handoff: hooks.reopen_handoff,
            handoff: hooks.handoff,
            observe: hooks.observe,
            prepare_modules: hooks.prepare_modules,
            trace: Mutex::new(None),
            stop_background: None,
        })))
    }

    pub fn migrate_modules<T, A>(
        &self,
        pending: Vec<T>,
        stop: impl Fn(Option<Duration>, Pin<&mut (dyn Future<Output = ()> + Send)>) -> bool
        + Send
        + Sync
        + 'static,
        mut stage: impl FnMut(&Self, &T) -> std::result::Result<Option<A>, String>,
        mut commit: impl FnMut(&T, A) -> std::result::Result<Option<A>, String>,
    ) {
        let mut updater = Self::with_endpoints(
            self.0.executable.clone(),
            Vec::new(),
            &self.snapshot().current_version,
            self.0.endpoints.clone(),
            || Ok(()),
        )
        .expect("module update client configuration is valid");
        let inner = Arc::get_mut(&mut updater.0).unwrap();
        inner.diagnostic_path.clone_from(&self.0.diagnostic_path);
        inner.observe = Arc::clone(&self.0.observe);
        inner.select_proxy = self.0.select_proxy.clone();
        inner.stop_background = Some(Box::new(stop));
        let mut pending: Vec<_> = pending.into_iter().map(|item| (item, None)).collect();
        while !pending.is_empty() {
            pending.retain_mut(|(item, staged)| {
                if updater.background_stopped(Duration::ZERO) {
                    return false;
                }
                let candidate = match staged.take() {
                    Some(artifact) => Ok(Some(artifact)),
                    None => stage(&updater, item),
                };
                match candidate.and_then(|artifact| match artifact {
                    Some(artifact) => commit(item, artifact),
                    None => Ok(None),
                }) {
                    Ok(deferred) => {
                        *staged = deferred;
                        staged.is_some()
                    }
                    Err(error) => updater.network_failure(&error).is_some(),
                }
            });
            if pending.is_empty()
                || updater.background_stopped(NETWORK_RETRY_BACKOFF.last().unwrap().get())
            {
                break;
            }
        }
    }

    fn background_stopped(&self, wait: Duration) -> bool {
        self.0
            .stop_background
            .as_ref()
            .is_some_and(|stop| stop(Some(wait), pin!(pending())))
    }

    fn client_builder(&self, url: &Url) -> Result<reqwest::ClientBuilder> {
        let mut client_builder = reqwest::Client::builder()
            .https_only(!self.0.endpoints.allow_loopback_http)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(20))
            .user_agent(format!("EMP/{}", self.snapshot().current_version));
        if self.0.endpoints.allow_loopback_http {
            client_builder = client_builder.no_proxy();
        } else if let Some(select_proxy) = &self.0.select_proxy {
            client_builder = client_builder.no_proxy();
            if let Some(proxy) = select_proxy(url)? {
                client_builder = client_builder
                    .proxy(reqwest::Proxy::all(proxy).map_err(|_| UpdateError("update_failed"))?);
            }
        }
        Ok(client_builder)
    }

    pub fn startup_pending(&self) -> bool {
        self.0
            .startup_pending
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn set_startup_pending(&self, pending: bool) {
        self.0
            .startup_pending
            .store(pending, std::sync::atomic::Ordering::Release);
    }

    pub fn startup_confirmation_timed_out(&self) {
        (self.0.observe)("update_confirmation_timeout", &serde_json::json!({}));
    }

    pub(crate) fn partial_package_path(&self, asset: &Asset) -> Option<PathBuf> {
        let state = self.0.diagnostic_path.as_ref()?.parent()?;
        Some(
            state
                .join("update-partials")
                .join(format!("{}.part", asset.name)),
        )
    }

    pub fn snapshot(&self) -> Snapshot {
        self.0
            .snapshot
            .lock()
            .map(|snapshot| snapshot.clone())
            .unwrap_or_else(|_| Snapshot {
                failure: None,
                state: "error".to_owned(),
                current_version: String::new(),
                latest_version: None,
                release_notes: String::new(),
                release_history: Vec::new(),
                release_history_complete: true,
                progress: 0,
                downloads: Default::default(),
                retry_count: 0,
                retry_limit: retry::MAX_RETRIES,
                error: "update_failed".to_owned(),
                supported: false,
                manual_update: String::new(),
                release_url: format!(
                    "{}/releases/latest",
                    self.0.endpoints.repository_url.trim_end_matches('/')
                ),
            })
    }

    fn set(&self, state: &str, error: &str, latest: Option<String>, progress: u8) {
        if let Ok(mut snapshot) = self.0.snapshot.lock() {
            snapshot.state = state.to_owned();
            snapshot.error = error.to_owned();
            snapshot.latest_version = latest;
            snapshot.progress = progress;
        }
    }

    fn set_checked(&self, state: &str, latest: Option<String>, migration: bool) {
        if let Ok(mut snapshot) = self.0.snapshot.lock() {
            snapshot.state = state.to_owned();
            snapshot.error.clear();
            snapshot.latest_version = latest;
            snapshot.progress = 0;
            snapshot.manual_update = if migration {
                "linux_system_migration".to_owned()
            } else {
                String::new()
            };
        }
    }
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn create_job(parent: &Path, manager: &UpdateManager) -> Result<PathBuf> {
    for _ in 0..10 {
        let path = parent.join(format!(".emp-update-{}-{}", std::process::id(), nonce()?));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(manager.io_error("create_staging", error)),
        }
    }
    Err(UpdateError("update_failed"))
}

fn probe_candidate_version(
    binary: &Path,
    version: &str,
    job: &Path,
    timeout: Duration,
    manager: Option<&UpdateManager>,
    on_spawn: impl FnOnce(&std::process::Child),
) -> Result<()> {
    let report = |error| match manager {
        Some(manager) => manager.io_error("verify_version", error),
        None => UpdateError::from(error),
    };
    let output = job.join("candidate-version.stdout");
    let stdout = fs::File::create(&output).map_err(report)?;
    let mut command = Command::new(binary);
    command
        .arg("--version")
        .env("PYINSTALLER_RESET_ENVIRONMENT", "1")
        .env_remove("EMP_UPDATE_READY")
        .env_remove("EMP_UPDATE_RESULT")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(windows)]
    let child = super::process::spawn_quiet_reporting(&mut command, report).map_err(|error| {
        if error == UpdateError("worker_failed") {
            UpdateError("update_failed")
        } else {
            error
        }
    })?;
    #[cfg(not(windows))]
    let child = command.spawn().map_err(report)?;
    on_spawn(&child);
    let status = wait_for_candidate_version(child, timeout, manager, report)?;
    if !status.success() {
        if let Some(manager) = manager
            && let Ok(mut diagnostic) = manager.0.diagnostic.lock()
        {
            diagnostic.exit_code = status.code();
        }
        return Err(UpdateError("version_mismatch"));
    }
    let stdout = fs::read(output).map_err(report)?;
    if String::from_utf8_lossy(&stdout).trim() != format!("EMP {version}") {
        return Err(UpdateError("version_mismatch"));
    }
    Ok(())
}

fn wait_for_candidate_version(
    mut child: std::process::Child,
    timeout: Duration,
    manager: Option<&UpdateManager>,
    report: impl Fn(std::io::Error) -> UpdateError,
) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
                )]
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(manager) = manager
                    && let Ok(mut diagnostic) = manager.0.diagnostic.lock()
                {
                    diagnostic.reason = Some("timeout".into());
                }
                return Err(UpdateError("update_failed"));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(report(error));
            }
        }
    }
}

fn nonce() -> Result<String> {
    nonce_with(getrandom::getrandom)
}

fn nonce_with(
    fill: impl FnOnce(&mut [u8]) -> std::result::Result<(), getrandom::Error>,
) -> Result<String> {
    let mut bytes = [0_u8; 16];
    fill(&mut bytes).map_err(|_| UpdateError("update_failed"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
