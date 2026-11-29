use super::{Artifact, Install, Probe};
use crate::modules::{
    CallbackHost, host,
    process::{ModuleProcess, StartError as ProcessStartError, ValidatedManifest},
    registry::ActiveModule,
    team_client,
};
use emp_modules::handshake::{AERO_ACTIVATE, AERO_ID};
use std::{
    io,
    num::NonZeroU16,
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::runtime::Handle;

pub(crate) struct V3Host {
    pub(super) runtime: Handle,
    public_port: u16,
    callback_port: NonZeroU16,
    key_len: usize,
    generation: AtomicU64,
}

pub(super) enum StartError {
    Candidate(&'static str),
    /// The module's own state location is unusable: no other candidate is tried, a normal cold
    /// start leaves only this module unavailable.
    Storage(&'static str),
    Host(io::Error),
}

impl V3Host {
    pub(crate) fn new(
        runtime: Handle,
        public_port: u16,
        callback_port: NonZeroU16,
        key_len: usize,
    ) -> Self {
        Self {
            runtime,
            public_port,
            callback_port,
            key_len,
            generation: AtomicU64::new(0),
        }
    }

    pub(super) fn callbacks(&self) -> CallbackHost {
        CallbackHost::new(self.callback_port)
    }
}

impl StartError {
    pub(super) fn into_io(self) -> io::Error {
        match self {
            Self::Candidate(error) | Self::Storage(error) => io::Error::other(error),
            Self::Host(error) => error,
        }
    }
}

impl Probe<'_> {
    pub(super) fn start_v3(
        &self,
        host: &V3Host,
        digest: &str,
        updated: Option<&Install>,
        rolled_back_from: Option<String>,
    ) -> Result<(), StartError> {
        let modules = self.modules;
        let registry = &modules.registry;
        let packages = &modules.packages;
        let id = self.module.id();
        let state_dir = packages.v3_state_dir(id).map_err(StartError::Storage)?;
        let path = packages
            .verified_path(id, digest)
            .map_err(StartError::Candidate)?;
        let team_client = Arc::default();
        let start = |executable: &Path, directory: &Path| {
            let handlers = host::handlers(registry, id, &team_client).map_err(StartError::Host)?;
            host.runtime
                .block_on(ModuleProcess::start(
                    Command::new(executable),
                    directory,
                    handlers,
                    Duration::from_secs(5),
                    registry.callbacks.get(),
                ))
                .map_err(|error| match error {
                    ProcessStartError::Host(error) => StartError::Host(error),
                    _ => StartError::Candidate("incompatible_module"),
                })
        };
        let generation = host.generation.fetch_add(1, Ordering::Relaxed);
        let invalid = |_| StartError::Candidate("incompatible_module");
        let describe = |process: &ModuleProcess, manifest: ValidatedManifest| {
            if manifest.id() != id {
                return Err(StartError::Candidate("incompatible_module"));
            }
            let artifact = Artifact {
                digest: digest.to_owned(),
                version: manifest.module_version.clone(),
            };
            let active = ActiveModule::from_manifest(
                manifest,
                generation,
                process,
                host.public_port,
                host.key_len,
            )
            .map_err(invalid)?;
            if (id == host::TEAM && !team_client::uses_team_routes(&active))
                || (id == AERO_ID && active.data_endpoint.is_none())
            {
                return Err(StartError::Candidate("incompatible_module"));
            }
            Ok((active, artifact))
        };
        let retire = |process: ModuleProcess| {
            let _ = host.runtime.block_on(process.retire(id));
        };
        let (process, manifest) = start(&path, &path.join("state"))?;
        let (mut active, mut artifact) = match describe(&process, manifest) {
            Ok(candidate) => candidate,
            Err(error) => {
                retire(process);
                return Err(error);
            }
        };
        let mut process = Some(process);
        let publish = |process: &mut Option<ModuleProcess>| {
            let result = (|| {
                packages
                    .activate_state_dir(&state_dir)
                    .map_err(StartError::Storage)?;
                if id == AERO_ID {
                    retire(process.take().unwrap());
                    let path = packages
                        .verified_path(id, digest)
                        .map_err(StartError::Candidate)?;
                    let (starting, manifest) = start(&path, &state_dir)?;
                    *process = Some(starting);
                    (active, artifact) = describe(process.as_ref().unwrap(), manifest)?;
                    active
                        .connection
                        .call(
                            AERO_ACTIVATE,
                            serde_json::Value::Null,
                            Duration::from_secs(5),
                        )
                        .map_err(|_| StartError::Candidate("incompatible_module"))?;
                }
                if id == host::TEAM {
                    active.team_client = Arc::clone(&team_client);
                    let state = registry
                        .host_state
                        .get()
                        .and_then(std::sync::Weak::upgrade)
                        .expect("ready Team host");
                    team_client::activate(&state, &active)
                        .map_err(|_| StartError::Candidate("incompatible_module"))?;
                }
                self.owner
                    .publish_v3(active, rolled_back_from, |active| {
                        let process = process.take().unwrap();
                        process.authorize_callbacks();
                        active.attach(artifact, process);
                    })
                    .map_err(|error| match error {
                        "module_stopped" => StartError::Candidate(error),
                        _ => StartError::Host(io::Error::other(error)),
                    })
            })();
            if let Some(process) = process.take() {
                retire(process);
            }
            result
        };
        let active = if let Some(updated) =
            updated.filter(|updated| Some(*updated) != self.original.as_ref())
        {
            self.activate(updated, || publish(&mut process))
        } else {
            publish(&mut process)
        };
        if let Some(process) = process {
            retire(process);
        }
        let active = active?;
        if updated.is_some() && id == host::TEAM {
            host::usage_ready(&active);
        }
        let registry = Arc::downgrade(registry);
        let mut disconnected = active.disconnected.clone();
        let generation = active.generation;
        let id = active.id.clone();
        host.runtime.spawn(async move {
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
