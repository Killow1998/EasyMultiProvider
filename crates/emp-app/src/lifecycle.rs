pub(crate) mod instance;
pub(crate) mod login;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod memory;
mod resources;
mod shutdown;
mod signals;
mod startup;
pub(crate) mod startup_diagnostic;
pub(crate) use startup::startup_error_class;
#[cfg(windows)]
mod windows;

use crate::app::ServerState;
use crate::error::AppError;
use emp_storage::diagnostics::ServiceOwner;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use tokio::sync::watch;

pub(crate) struct ServerHandle {
    local_addr: SocketAddr,
    pub(crate) state: Arc<ServerState>,
    listener: Option<JoinHandle<Result<(), crate::server::ServeError>>>,
    workers: Vec<JoinHandle<()>>,
    service_owner: Arc<ServiceOwner>,
}

#[derive(Clone, Default)]
struct UpdateStartupMarkers {
    ready_path: Option<PathBuf>,
    rolled_back: bool,
}

impl ServerHandle {
    fn confirm_worker_startup_failure(&self, fields: &serde_json::Value) {
        self.state.request_shutdown();
        self.signal_worker_stop(shutdown::WorkerStop::All);
        self.state
            .backend
            .diagnostics
            .journal
            .event_and_flush_blocking("warning", "startup_failure", fields);
    }

    #[cfg(all(test, unix))]
    pub(crate) fn listener_finished(&self) -> bool {
        self.listener.as_ref().is_some_and(JoinHandle::is_finished)
    }

    #[cfg(test)]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn bootstrap_url(&self) -> String {
        format!(
            "http://{}/?bootstrap={}",
            self.local_addr, self.state.bootstrap.token
        )
    }

    #[cfg(test)]
    pub fn session_token(&self) -> String {
        let session = self
            .state
            .sessions
            .session
            .lock()
            .expect("session lock is not poisoned");
        session.token().to_owned()
    }

    fn reconcile_startup(&self, launch: Launch) {
        let result = if launch.shared() {
            crate::services::startup::recover_existing(&self.state)
        } else {
            crate::services::startup::reconcile(&self.state)
        };
        self.state.backend.diagnostics.journal.event(
            if result.is_ok() { "info" } else { "warning" },
            "startup_reconcile",
            &serde_json::json!({"success": result.is_ok()}),
        );
        if result.is_err() {
            eprintln!(
                "EMP integration recovery is unavailable; inspect integration status before applying changes"
            );
        }
    }
}

pub(crate) fn after_ready(
    start: &watch::Receiver<bool>,
    state: Arc<ServerState>,
    run: impl FnOnce(Arc<ServerState>) + Send + 'static,
) -> impl FnOnce() + Send + 'static {
    let mut start = start.clone();
    move || {
        let ready = start.wait_for(|ready| *ready);
        if state.backend.transport.runtime.block_on(ready).is_ok() {
            run(state);
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Launch {
    Server,
    Shared { open_browser: bool },
    Desktop,
    CustomDesktop,
    Login,
}

impl Launch {
    pub(crate) fn opens_browser(self) -> bool {
        matches!(
            self,
            Self::Desktop | Self::CustomDesktop | Self::Shared { open_browser: true }
        )
    }

    pub(crate) fn shared(self) -> bool {
        matches!(self, Self::Shared { .. })
    }

    pub(crate) fn desktop(self) -> bool {
        matches!(self, Self::Desktop | Self::CustomDesktop | Self::Login)
    }
}

pub(crate) fn run_server(
    config: Option<&Path>,
    host: IpAddr,
    port: u16,
    launch: Launch,
) -> Result<(), AppError> {
    let markers = consume_startup_markers();
    let config_path = config
        .map(Path::to_path_buf)
        .unwrap_or_else(emp_state::config_path);
    let updating = markers.ready_path.is_some() || markers.rolled_back;
    let resume = login::LoginItem::for_launch(launch, updating, &config_path);
    if launch == Launch::Login && !resume.as_ref().is_some_and(login::LoginItem::registered) {
        return Ok(());
    }
    let result = ServerHandle::start_for_launch(
        host,
        port,
        &config_path,
        "codex",
        emp_state::config::configured_codex_home().join("auth.json"),
        launch,
        markers,
    );
    let (server, signals) = match result {
        Err(AppError::ServiceOwned) if launch == Launch::Login => return Ok(()),
        Err(AppError::ServiceOwned)
            if !updating
                && (launch.opens_browser() || launch.shared())
                && crate::cli::desktop::reuse_healthy(&config_path, port, launch) =>
        {
            return Ok(());
        }
        result => result.inspect_err(|error| {
            startup_diagnostic::record(&config_path, launch, updating, error)
        })?,
    };
    if launch == Launch::Desktop
        && !updating
        && let Some(item) = &resume
    {
        item.register(&server.state);
    }
    run_started_server(server, launch, resume, updating, signals)
}

fn run_started_server(
    server: ServerHandle,
    launch: Launch,
    resume: Option<login::LoginItem>,
    updating: bool,
    signals: signals::ExitSignals,
) -> Result<(), AppError> {
    let pending = server.state.lifecycle.updates().manager.startup_pending();
    let mut restore = shutdown::RestoreBeforeExit::new(Arc::clone(&server.state));
    if crate::services::storage::bind(
        &server.state.backend.configuration.config_path,
        &server.state.backend.codex.home,
    )
    .is_err()
    {
        server.state.backend.diagnostics.journal.event(
            "warning",
            "storage_owner_unavailable",
            &serde_json::json!({}),
        );
    }
    if !pending {
        if crate::skill::sync(&server.state.backend.configuration.config_path).is_err() {
            server.state.backend.diagnostics.journal.event(
                "warning",
                "skill_sync_failed",
                &serde_json::json!({}),
            );
        }
        crate::services::catalog::refresh_backend_routes(&server.state);
        server.reconcile_startup(launch);
    }
    let external_exit = server.state.backend.transport.runtime.block_on(async {
        let local_addr = server.local_addr;
        println!("EMP listening on http://{local_addr}");
        let bootstrap_url = server.bootstrap_url();
        if !launch.shared() {
            println!(
                "Configuration file: {}",
                server.state.backend.configuration.config_path.display()
            );
            println!(
                "Network proxy: {}",
                server
                    .state
                    .backend
                    .transport
                    .support_network
                    .source_at_startup
            );
            println!("Open in browser: {bootstrap_url}");
        }
        if launch.opens_browser() && !updating && !crate::cli::desktop::open_browser(&bootstrap_url)
        {
            if launch.shared() {
                eprintln!("Could not open the management page. Check the default browser.");
            } else {
                println!("Browser did not open automatically; use the URL above.");
            }
        }
        if !launch.desktop() || !crate::tray::wait(Arc::clone(&server.state)) {
            server.state.wait_for_shutdown().await;
        }
        signals.external_exit()
    });
    let handoff = pending
        || !external_exit && server.state.lifecycle.updates().snapshot().state == "installing";
    if handoff {
        restore.disarm();
    }
    let user_quit = server
        .state
        .lifecycle
        .user_quit
        .load(std::sync::atomic::Ordering::Acquire);
    if user_quit
        && !handoff
        && let Some(item) = resume
    {
        item.remove();
    }
    let cleanup = server.shutdown_with_handoff(handoff, || signals.finish());
    restore.disarm();
    cleanup
}

fn consume_startup_markers() -> UpdateStartupMarkers {
    let ready_path = std::env::var_os("EMP_UPDATE_READY").map(PathBuf::from);
    let rolled_back =
        std::env::var_os("EMP_UPDATE_RESULT").is_some_and(|value| value == "rolled_back");
    // SAFETY: run_server is entered synchronously before it creates BackendState, runtimes,
    // or any application threads that could concurrently access the process environment.
    unsafe {
        std::env::remove_var("EMP_UPDATE_READY");
        std::env::remove_var("EMP_UPDATE_RESULT");
    }
    UpdateStartupMarkers {
        ready_path,
        rolled_back,
    }
}
