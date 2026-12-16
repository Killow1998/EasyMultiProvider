use super::{Artifact, Probe, check_aero_state};
use crate::modules::{
    CallbackHost, host,
    process::{ModuleProcess, StartError as ProcessStartError},
    registry::ActiveModule,
    team_client,
};
use emp_modules::{
    handshake::{ACTIVATE_STATE, AERO_ACTIVATE, AERO_DRAIN, AERO_ID, AeroActivated},
    peer::{CallError, ErrorCode, ProcessDiagnostics},
    team_host::WRITER_PROBE,
};
use std::{
    io,
    num::NonZeroU16,
    path::PathBuf,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{runtime::Handle, sync::watch::Receiver};

pub(crate) struct V3Host {
    pub(super) runtime: Handle,
    public_port: u16,
    callback_port: NonZeroU16,
    key_len: usize,
    generation: AtomicU64,
    diagnostics: Arc<crate::services::observation::diagnostics::Diagnostics>,
}

pub(super) enum StartError {
    Candidate(&'static str),
    LocalExecutable(io::Error),
    /// The module's own state location is unusable: no other candidate is tried, a normal cold
    /// start leaves only this module unavailable.
    Storage(&'static str),
    PrivateState(&'static str),
    InstallUnchanged(io::Error),
    Host(io::Error),
}

impl V3Host {
    pub(crate) fn new(
        runtime: Handle,
        public_port: u16,
        callback_port: NonZeroU16,
        key_len: usize,
        diagnostics: Arc<crate::services::observation::diagnostics::Diagnostics>,
    ) -> Self {
        Self {
            runtime,
            public_port,
            callback_port,
            key_len,
            generation: AtomicU64::new(0),
            diagnostics,
        }
    }

    pub(super) fn launch(&self, id: &'static str) -> (u64, ProcessDiagnostics) {
        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
        let diagnostics = self.diagnostics.clone();
        (
            generation,
            ProcessDiagnostics::new(id, generation, move |event, fields| {
                diagnostics.journal.event("warning", event, fields);
            }),
        )
    }

    pub(super) fn callbacks(&self) -> CallbackHost {
        CallbackHost::new(self.callback_port)
    }
}

impl StartError {
    pub(super) fn change(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Host(io::Error::other(error))
    }

    pub(super) fn state(error: io::Error, corrupt: &'static str, host_io: &'static str) -> Self {
        if error.kind() == io::ErrorKind::InvalidData {
            Self::PrivateState(corrupt)
        } else {
            Self::Storage(host_io)
        }
    }

    pub(super) fn code(&self) -> &'static str {
        match self {
            Self::Candidate(code) | Self::Storage(code) | Self::PrivateState(code) => code,
            Self::LocalExecutable(_) => "incompatible_module",
            Self::Host(_) | Self::InstallUnchanged(_) => "module_start_failed",
        }
    }

    pub(super) fn into_io(self) -> io::Error {
        match self {
            Self::Host(error) | Self::InstallUnchanged(error) => error,
            Self::LocalExecutable(ref source) => io::Error::new(source.kind(), self.code()),
            error => io::Error::other(error.code()),
        }
    }
}

pub(super) struct PreparedV3<'a> {
    host: &'a V3Host,
    id: &'static str,
    process: Option<ModuleProcess>,
    active: Option<ActiveModule>,
    pub(super) artifact: Artifact,
    state_dir: PathBuf,
}

impl Drop for PreparedV3<'_> {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            let _ = self
                .host
                .runtime
                .block_on(process.retire(self.id, "candidate_rejected"));
        }
    }
}

impl V3Host {
    pub(super) fn prepare(
        &self,
        modules: &super::Modules,
        module: super::Module,
        artifact: &Artifact,
        path: PathBuf,
        recorded_api3: bool,
    ) -> Result<PreparedV3<'_>, StartError> {
        let registry = &modules.registry;
        let id = module.id();
        let state_dir = || {
            modules
                .packages
                .v3_state_dir(id)
                .map_err(StartError::Storage)
        };
        let recorded_state_dir = recorded_api3.then(state_dir).transpose()?;
        let team_client = Arc::default();
        let handlers = host::handlers(registry, id, &team_client).map_err(StartError::Host)?;
        let (generation, diagnostics) = self.launch(id);
        let (process, manifest) = self
            .runtime
            .block_on(ModuleProcess::start_observed(
                Command::new(&path),
                &path.join("state"),
                handlers,
                Duration::from_secs(5),
                registry.callbacks.get(),
                diagnostics,
            ))
            .map_err(|error| match error {
                ProcessStartError::Host(error) => StartError::Host(error),
                ProcessStartError::Executable(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                    ) =>
                {
                    StartError::LocalExecutable(error)
                }
                ProcessStartError::Handshake(CallError::Remote(host_resource_failure))
                    if host_resource_failure.code == ErrorCode::InternalError as i32 =>
                {
                    StartError::LocalExecutable(io::Error::other(host_resource_failure.message))
                }
                _ => StartError::Candidate("incompatible_module"),
            })?;
        let version = manifest.module_version.clone();
        let active = (manifest.id() == id && (recorded_api3 || version == artifact.version))
            .then(|| {
                ActiveModule::from_manifest(
                    manifest,
                    generation,
                    &process,
                    self.public_port,
                    self.key_len,
                )
            })
            .and_then(Result::ok)
            .filter(|active| match id {
                host::TEAM => {
                    active.team_management
                        && active
                            .connection
                            .call(
                                WRITER_PROBE,
                                serde_json::Value::Null,
                                Duration::from_secs(5),
                            )
                            .is_ok()
                }
                AERO_ID => {
                    active.data_endpoint.is_some()
                        && matches!(
                            active.connection.call(
                                AERO_DRAIN,
                                serde_json::json!(0),
                                Duration::from_secs(5)
                            ),
                            Ok(serde_json::Value::Bool(true))
                        )
                }
                _ => true,
            });
        let Some(mut active) = active else {
            let _ = self
                .runtime
                .block_on(process.retire(id, "candidate_rejected"));
            return Err(StartError::Candidate("incompatible_module"));
        };
        let state_dir = match recorded_state_dir.map_or_else(state_dir, Ok) {
            Ok(directory) => directory,
            Err(error) => {
                let _ = self
                    .runtime
                    .block_on(process.retire(id, "state_unavailable"));
                return Err(error);
            }
        };
        active.team_client = team_client;
        Ok(PreparedV3 {
            host: self,
            id,
            process: Some(process),
            active: Some(active),
            artifact: Artifact {
                digest: artifact.digest.clone(),
                version,
            },
            state_dir,
        })
    }
}

impl PreparedV3<'_> {
    pub(super) fn check_ready(&self, probe: &Probe<'_>) -> Result<Receiver<bool>, StartError> {
        match self.id {
            AERO_ID => check_aero_state(&self.state_dir),
            host::TEAM => self.activate_team(probe, self.active.as_ref().unwrap()),
            _ => Ok(()),
        }?;
        Ok(self.active.as_ref().unwrap().disconnected.clone())
    }

    fn activate_team(&self, probe: &Probe<'_>, active: &ActiveModule) -> Result<(), StartError> {
        let registry = &probe.modules.registry;
        let state = registry
            .host_state
            .get()
            .and_then(std::sync::Weak::upgrade)
            .expect("ready Team host");
        team_client::activate(&state, active, Duration::from_secs(5)).map_err(|error| match error {
            CallError::Remote(error) if error.code == -32010 => {
                StartError::PrivateState("workspace_local_storage_unavailable")
            }
            CallError::Remote(error) if error.code == -32011 => {
                StartError::Storage("workspace_local_storage_unavailable")
            }
            _ => StartError::Candidate("incompatible_module"),
        })
    }

    pub(super) fn publish(
        mut self,
        probe: &Probe<'_>,
        rolled_back_from: Option<String>,
        checked: bool,
        aero_snapshot: Option<Arc<serde_json::Value>>,
    ) -> Result<(), StartError> {
        let registry = &probe.modules.registry;
        let id = probe.module.id();
        let packages = &probe.modules.packages;
        let deadline = Duration::from_secs(5);
        let incompatible = |_| StartError::Candidate("incompatible_module");
        let child = self.process.as_ref().unwrap();
        if id == AERO_ID && !checked && !child.state_check {
            check_aero_state(&self.state_dir)?;
        }
        let diagnostics = child.diagnostics.as_ref().unwrap().clone();
        diagnostics.phase("activating");
        packages
            .activate_state_dir(&self.state_dir)
            .map_err(StartError::Storage)?;
        let active = self.active.take().unwrap();
        let migrate_aero_pairs = if id == AERO_ID || active.needs_state_dir {
            let method = if id == AERO_ID {
                AERO_ACTIVATE
            } else {
                ACTIVATE_STATE
            };
            let reply = active
                .connection
                .call(method, serde_json::json!(self.state_dir), deadline)
                .map_err(|error| match error {
                    CallError::Remote(error) if id == AERO_ID && error.code == -32010 => {
                        StartError::PrivateState("aero_runtime_unavailable")
                    }
                    CallError::Remote(error) if id == AERO_ID && error.code == -32011 => {
                        StartError::Storage("aero_runtime_unavailable")
                    }
                    _ => incompatible(error),
                })?;
            id == AERO_ID
                && matches!(
                    serde_json::from_value(reply)
                        .map_err(|_| StartError::Candidate("incompatible_module"))?,
                    Some(AeroActivated::MigrateLegacyPairs)
                )
        } else {
            false
        };
        if id == host::TEAM && !checked {
            self.activate_team(probe, &active)?;
        }
        let process = &mut self.process;
        let artifact = self.artifact.clone();
        let connection = active.connection.clone();
        let publish = |commit: &mut dyn FnMut()| {
            probe
                .owner
                .publish_v3(active, rolled_back_from, |active| {
                    commit();
                    let process = process.take().unwrap();
                    process.authorize_callbacks();
                    diagnostics.phase("active");
                    active.attach(artifact, process);
                })
                .map_err(|error| match error {
                    "module_stopped" => StartError::Candidate(error),
                    _ => StartError::Host(io::Error::other(error)),
                })
        };
        let active = if migrate_aero_pairs {
            probe.migrate_aero_pairs(aero_snapshot, &connection, publish)?
        } else {
            publish(&mut || {})?
        };
        let registry = Arc::downgrade(registry);
        let mut disconnected = active.disconnected.clone();
        let generation = active.generation;
        let id = active.id.clone();
        self.host.runtime.spawn(async move {
            let _ = disconnected.wait_for(|closed| *closed).await;
            if let Some(registry) = registry.upgrade() {
                let _ = tokio::task::spawn_blocking(move || {
                    registry.probes.revoke(|| registry.revoke(&id, generation));
                })
                .await;
            }
        });
        Ok(())
    }
}
