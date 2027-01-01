use super::{Launch, ServerHandle, UpdateStartupMarkers, after_ready, signals::ExitSignals};
use crate::app::{BackendSources, BackendState, ServerState};
use crate::cli::is_loopback;
use crate::error::AppError;
use crate::http::auth::{BOOTSTRAP_LIFETIME_SECONDS, BootstrapToken, SessionStore};
use crate::server::transport::HttpListener;
use crate::services::connection_admission::{ConnectionAdmission, ConnectionAdmissionConfig};
use crate::services::modules::Startup;
use crate::services::observation::diagnostics::Diagnostics;
use crate::util::system_now;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use emp_state::{WEB_SESSION_TOKEN_BYTES, load_or_create_web_session, web_session_path};
use emp_storage::diagnostics::ServiceOwner;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::watch;

type WorkerStart = watch::Receiver<bool>;

#[cfg(test)]
mod tests;

struct StartupContext<'a> {
    host: IpAddr,
    port: u16,
    config_path: &'a Path,
    codex_binary: &'a str,
    native_auth_path: PathBuf,
    launch: Launch,
    markers: UpdateStartupMarkers,
    http_client_override: Option<emp_transport::HttpClient>,
    admission: ConnectionAdmissionConfig,
    enable_catalog_refresh_worker: bool,
    external_key: bool,
    official_models: emp_state::official_registry::RegistrySource,
}

impl ServerHandle {
    #[cfg(test)]
    pub fn start_with_config(
        host: IpAddr,
        port: u16,
        config_path: &Path,
    ) -> Result<Self, AppError> {
        let codex_home = config_path.with_file_name("codex");
        Self::start_with_config_options(
            host,
            port,
            config_path,
            "missing-test-codex",
            codex_home.join("auth.json"),
        )
    }

    #[cfg(test)]
    pub(crate) fn start_for_test(
        host: IpAddr,
        config_path: &Path,
        native_auth_path: PathBuf,
    ) -> Result<Self, AppError> {
        Self::start_with_test_options(
            host,
            config_path,
            native_auth_path,
            "missing-test-codex",
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_with_test_options(
        host: IpAddr,
        config_path: &Path,
        native_auth_path: PathBuf,
        codex_binary: &str,
        http_client_override: Option<emp_transport::HttpClient>,
    ) -> Result<Self, AppError> {
        Self::start_with_config_options_inner(StartupContext {
            host,
            port: 0,
            config_path,
            codex_binary,
            native_auth_path,
            launch: Launch::Server,
            markers: UpdateStartupMarkers::default(),
            http_client_override,
            admission: ConnectionAdmissionConfig::default(),
            enable_catalog_refresh_worker: false,
            external_key: false,
            official_models: emp_state::official_registry::bundled_snapshot,
        })
    }

    #[cfg(test)]
    pub(crate) fn start_with_config_options(
        host: IpAddr,
        port: u16,
        config_path: &Path,
        codex_binary: &str,
        native_auth_path: PathBuf,
    ) -> Result<Self, AppError> {
        Self::start_with_config_options_inner(StartupContext {
            host,
            port,
            config_path,
            codex_binary,
            native_auth_path,
            launch: Launch::Server,
            markers: UpdateStartupMarkers::default(),
            http_client_override: None,
            admission: ConnectionAdmissionConfig::default(),
            enable_catalog_refresh_worker: false,
            external_key: false,
            official_models: emp_state::official_registry::bundled_snapshot,
        })
    }

    pub(super) fn start_for_launch(
        host: IpAddr,
        port: u16,
        config_path: &Path,
        codex_binary: &str,
        native_auth_path: PathBuf,
        launch: Launch,
        markers: UpdateStartupMarkers,
    ) -> Result<(Self, ExitSignals), AppError> {
        let (handle, signals) = Self::start_with_workers(
            StartupContext {
                host,
                port,
                config_path,
                codex_binary,
                native_auth_path,
                launch,
                markers,
                http_client_override: None,
                admission: ConnectionAdmissionConfig::default(),
                enable_catalog_refresh_worker: true,
                external_key: crate::startup_recovery::external_key(),
                official_models: emp_state::official_registry::snapshot,
            },
            Self::spawn_workers,
            true,
        )?;
        Ok((
            handle,
            signals.expect("exit notifications registered during startup"),
        ))
    }

    #[cfg(all(test, unix))]
    pub(crate) fn start_with_catalog_refresh_for_test(
        host: IpAddr,
        port: u16,
        config_path: &Path,
        codex_binary: &str,
        native_auth_path: PathBuf,
    ) -> Result<Self, AppError> {
        Self::start_with_config_options_inner(StartupContext {
            host,
            port,
            config_path,
            codex_binary,
            native_auth_path,
            launch: Launch::Server,
            markers: UpdateStartupMarkers::default(),
            http_client_override: None,
            admission: ConnectionAdmissionConfig::default(),
            enable_catalog_refresh_worker: true,
            external_key: false,
            official_models: emp_state::official_registry::bundled_snapshot,
        })
    }

    #[cfg(test)]
    pub(crate) fn start_with_config_options_and_http_client(
        host: IpAddr,
        port: u16,
        config_path: &Path,
        codex_binary: &str,
        native_auth_path: PathBuf,
        client: emp_transport::HttpClient,
    ) -> Result<Self, AppError> {
        Self::start_with_config_options_inner(StartupContext {
            host,
            port,
            config_path,
            codex_binary,
            native_auth_path,
            launch: Launch::Server,
            markers: UpdateStartupMarkers::default(),
            http_client_override: Some(client),
            admission: ConnectionAdmissionConfig::default(),
            enable_catalog_refresh_worker: false,
            external_key: false,
            official_models: emp_state::official_registry::bundled_snapshot,
        })
    }

    #[cfg(test)]
    pub(crate) fn start_with_connection_admission_for_test(
        host: IpAddr,
        port: u16,
        config_path: &Path,
        admission: ConnectionAdmissionConfig,
    ) -> Result<Self, AppError> {
        let native_auth_path = config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("codex/auth.json");
        Self::start_with_config_options_inner(StartupContext {
            host,
            port,
            config_path,
            codex_binary: "missing-test-codex",
            native_auth_path,
            launch: Launch::Server,
            markers: UpdateStartupMarkers::default(),
            http_client_override: None,
            admission,
            enable_catalog_refresh_worker: false,
            external_key: false,
            official_models: emp_state::official_registry::bundled_snapshot,
        })
    }

    fn start_with_workers(
        context: StartupContext<'_>,
        spawn_workers: impl FnOnce(&mut Self, bool, &WorkerStart) -> Result<(), AppError>,
        service_workers: bool,
    ) -> Result<(Self, Option<ExitSignals>), AppError> {
        let budget = super::resources::prepare();
        let config_path = emp_state::config::resolve_user_path(context.config_path);
        let state_root = config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("state");
        let mut diagnostics = Diagnostics::new(&state_root);
        diagnostics.journal.event(
            "info",
            "process_start",
            &serde_json::json!({
                "version":crate::VERSION, "platform":std::env::consts::OS, "pid":std::process::id(),
            }),
        );
        diagnostics.journal.event(
            "info",
            "descriptor_budget",
            &serde_json::json!({
                "initial_limit":budget.before,"soft_limit":budget.soft,
                "raised":budget.raised,"os_error":budget.os_error,
            }),
        );
        let owner = if is_loopback(context.host) {
            ServiceOwner::acquire(&state_root).map_err(AppError::from)
        } else {
            Err(AppError::HostNotLoopback)
        };
        let owner = match owner {
            Ok(owner) => Arc::new(owner),
            Err(AppError::ServiceOwned) if context.launch != Launch::Server => {
                diagnostics.journal.abandon_unowned(
                    "info",
                    "desktop_instance_busy",
                    &startup_error_fields(&AppError::ServiceOwned),
                );
                return Err(AppError::ServiceOwned);
            }
            Err(error) => {
                diagnostics.journal.abandon_unowned(
                    "warning",
                    "startup_failure",
                    &startup_error_fields(&error),
                );
                return Err(error);
            }
        };
        diagnostics.journal.attach(Arc::clone(&owner));
        let new_install = web_session_path(&config_path).is_ok_and(|path| !path.exists());
        if diagnostics.feedback.initialize(new_install).is_err() {
            diagnostics.journal.event(
                "warning",
                "feedback_storage_unavailable",
                &serde_json::Value::Null,
            );
        }
        let diagnostics = Arc::new(diagnostics);
        let context = StartupContext {
            config_path: &config_path,
            admission: budget.admission(context.admission),
            ..context
        };
        let enable_catalog_refresh_worker = context.enable_catalog_refresh_worker;
        let record_failure = |error: &AppError| {
            diagnostics.journal.close_with_event_blocking(
                "warning",
                "startup_failure",
                &startup_error_fields(error),
            );
        };
        let receipt = context
            .markers
            .ready_path
            .as_ref()
            .map(|path| emp_updater::worker::StartupPlan::open(crate::VERSION, path))
            .transpose()
            .map_err(|error| AppError::Io(std::io::Error::other(error)))
            .inspect_err(record_failure)?;
        let startup = match receipt.as_ref().map(|receipt| &receipt.plan) {
            None => Startup::Normal,
            Some(plan) if plan.module_preparation.is_some() => Startup::PlannedUpdate,
            Some(plan) if plan.modules_prepared => Startup::PreparedUpdate,
            Some(_) => Startup::BundledUpdate,
        };
        let (ready, start) = watch::channel(false);
        let (mut handle, listener, callbacks) =
            Self::start_recorded(context, Arc::clone(&diagnostics), owner, startup, &start)
                .inspect_err(record_failure)?;
        let state = Arc::clone(&handle.state);
        if diagnostics
            .feedback
            .reconcile_continuations(&state.backend.usage.ledger)
            .is_err()
        {
            diagnostics.journal.event(
                "warning",
                "feedback_reconciliation_unavailable",
                &serde_json::Value::Null,
            );
        }
        let modules = &state.backend.modules;
        let manager = &state.lifecycle.updates().manager;
        let mut signals = None;
        let mut usage_spawn_failed = false;
        let started = (|| {
            let listen = || {
                handle.listener = Some(listener.start(callbacks, Arc::clone(&handle.state))?);
                diagnostics.journal.event(
                    "info",
                    "service_listening",
                    &serde_json::json!({"port": handle.local_addr.port()}),
                );
                spawn_workers(&mut handle, enable_catalog_refresh_worker, &start)?;
                if service_workers {
                    crate::services::usage::workers(&state, &mut handle.workers, &start)
                        .inspect_err(|_| usage_spawn_failed = true)?;
                    let _entered = state.backend.transport.runtime.enter();
                    signals = Some(ExitSignals::new(Arc::clone(&state))?);
                    let pending = receipt
                        .as_ref()
                        .and_then(|receipt| receipt.plan.module_preparation.as_ref())
                        .map_or_else(Vec::new, |plan| plan.pending_restore.clone());
                    handle.spawn_waiting(&start, "emp-module-migration", move |state| {
                        state.backend.modules.migrate(&state, &pending)
                    })?;
                }
                Ok(())
            };
            if !modules.recover_startup(startup, receipt.as_ref(), listen)? {
                manager.startup_confirmation_timed_out();
                return Ok(());
            }
            if let Some(receipt) = receipt {
                receipt.cleanup();
                manager.set_startup_pending(false);
            }
            if enable_catalog_refresh_worker {
                crate::services::catalog::request_refresh(&state, false);
            }
            ready.send_replace(true);
            Ok(())
        })();
        drop(ready);
        if let Err(error) = started {
            let fields = if usage_spawn_failed {
                serde_json::json!({"stage":"background_workers", "error_class":"startup_error"})
            } else {
                startup_error_fields(&error)
            };
            handle.confirm_worker_startup_failure(&fields);
            let _ = handle.shutdown();
            return Err(error);
        }
        Ok((handle, signals))
    }

    fn start_recorded(
        context: StartupContext<'_>,
        diagnostics: Arc<Diagnostics>,
        service_owner: Arc<ServiceOwner>,
        update: Startup,
        start: &WorkerStart,
    ) -> Result<(Self, HttpListener, HttpListener), AppError> {
        let StartupContext {
            host,
            port,
            config_path,
            codex_binary,
            native_auth_path,
            launch,
            markers,
            http_client_override,
            admission,
            enable_catalog_refresh_worker: _,
            external_key,
            official_models,
        } = context;
        let now = system_now();
        let session_path = web_session_path(config_path)?;
        let session =
            load_or_create_web_session(&session_path, now).map_err(AppError::WebSession)?;
        let (backend, listener, callbacks, local_addr) = BackendState::open(
            config_path,
            codex_binary,
            native_auth_path,
            http_client_override,
            diagnostics,
            update,
            BackendSources {
                listen: (host, port),
                external_key,
                official_models,
            },
        )?;
        let sessions = Arc::new(SessionStore::new(session, session_path));
        let mut random = [0_u8; WEB_SESSION_TOKEN_BYTES];
        getrandom::getrandom(&mut random).map_err(|_| AppError::RandomUnavailable)?;
        let lifecycle =
            Arc::new_cyclic(|control: &std::sync::Weak<crate::server::ServerControl>| {
                let control = control.clone();
                crate::server::ServerControl::new(Arc::new(ConnectionAdmission::new(admission)))
                    .with_backend(
                        crate::services::updates::UpdateState::new(
                            config_path,
                            crate::VERSION,
                            local_addr,
                            launch,
                            markers.rolled_back,
                            (update != Startup::Normal).then(|| start.clone()),
                            move || {
                                if let Some(control) = control.upgrade() {
                                    control.stop(crate::server::ShutdownReason::Requested);
                                }
                                Ok(())
                            },
                            Arc::clone(&backend.diagnostics),
                            Arc::clone(&backend.modules),
                        ),
                        Arc::clone(&backend.management_events),
                    )
            });
        let state = Arc::new(ServerState {
            test_sideband_address: Default::default(),
            lifecycle,
            catalog: crate::services::catalog::CatalogState::default(),
            sessions,
            bootstrap: BootstrapToken {
                token: URL_SAFE_NO_PAD.encode(random),
                used: AtomicBool::new(false),
                expires_at: system_now() + BOOTSTRAP_LIFETIME_SECONDS,
            },
            reopen_bootstrap: std::sync::Mutex::new(None),
            backend,
            port: local_addr.port(),
            base_url: crate::services::integration::endpoint::codex_base_url(local_addr),
        });
        let registry = &state.backend.modules.registry;
        assert!(registry.host_state.set(Arc::downgrade(&state)).is_ok());
        let journal = &state.backend.diagnostics.journal;
        journal.event(
            "info",
            "proxy_selected",
            &serde_json::json!({
                "source": state.backend.transport.support_network.source_at_startup,
            }),
        );
        let handle = Self {
            local_addr,
            state,
            listener: None,
            workers: Vec::new(),
            service_owner,
        };
        Ok((handle, listener, callbacks))
    }

    fn spawn_workers(&mut self, refresh: bool, start: &WorkerStart) -> Result<(), AppError> {
        if refresh {
            self.spawn_waiting(start, "emp-catalog-refresh", |state| {
                crate::services::catalog::run_refresh_worker(&state);
            })?;
        }
        self.spawn_waiting(start, "emp-quota-sampler", |state| {
            crate::services::quota::run_sampler(&state);
        })?;
        self.spawn_waiting(start, "emp-runtime-watch", |state| {
            crate::services::runtime::watch_runtime(&state);
        })?;
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        self.spawn_waiting(start, "emp-heap-reclaim", super::memory::run)?;
        Ok(())
    }

    fn spawn_waiting(
        &mut self,
        start: &WorkerStart,
        name: &str,
        run: impl FnOnce(Arc<ServerState>) + Send + 'static,
    ) -> Result<(), AppError> {
        let worker = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(after_ready(start, Arc::clone(&self.state), run))?;
        self.workers.push(worker);
        Ok(())
    }
}

pub(crate) fn startup_error_class(error: &AppError) -> &'static str {
    match error {
        AppError::HostNotLoopback => "host_not_loopback",
        AppError::ServiceOwned => "service_owned",
        AppError::ServiceLock(error) => match error {
            emp_state::LockError::PathUnsafe => "service_lock_path",
            emp_state::LockError::OpenFailed => "service_lock_open",
            emp_state::LockError::AcquireFailed => "service_lock_acquire",
            _ => "service_lock_unavailable",
        },
        AppError::WebSession(_) => "web_session_error",
        AppError::Config(_) => "config_error",
        AppError::Filesystem(_) => "filesystem_error",
        AppError::Io(error) if error.kind() == std::io::ErrorKind::AddrInUse => "port_in_use",
        AppError::Io(_) => "io_error",
        AppError::Transport(_) => "transport_error",
        AppError::RequestLimits(_) => "request_limits_error",
        AppError::RandomUnavailable => "random_unavailable",
        _ => "startup_error",
    }
}

fn startup_error_fields(error: &AppError) -> serde_json::Value {
    serde_json::json!({"error_class": startup_error_class(error)})
}
