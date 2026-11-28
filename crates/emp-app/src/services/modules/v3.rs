use super::{Artifact, Install, Probe};
use crate::modules::{
    CallbackHost, host,
    process::{ModuleProcess, StartError as ProcessStartError},
    registry::ActiveModule,
    team_client,
};
use emp_modules::handshake::{AERO_ACTIVATE, AERO_ID};
use emp_state::FileTransaction;
use std::{
    io,
    num::NonZeroU16,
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
            Self::Candidate(error) => io::Error::other(error),
            Self::Host(error) => error,
        }
    }
}

impl Probe<'_> {
    pub(super) fn start_v3(
        &self,
        host: &V3Host,
        artifact: &Artifact,
        updated: Option<&Install>,
        rolled_back_from: Option<String>,
    ) -> Result<(), StartError> {
        let modules = self.modules;
        let registry = &modules.registry;
        let packages = &modules.packages;
        let id = self.module.id();
        let path = packages
            .verified_path(id, &artifact.digest)
            .map_err(StartError::Candidate)?;
        let state_dir = packages.v3_state_dir(id).map_err(StartError::Candidate)?;
        let team_client = Arc::default();
        let handlers = host::handlers(registry, id, &team_client).map_err(StartError::Host)?;
        let (process, manifest) = host
            .runtime
            .block_on(ModuleProcess::start(
                Command::new(path),
                &state_dir,
                handlers,
                Duration::from_secs(5),
                registry.callbacks.get(),
            ))
            .map_err(|error| match error {
                ProcessStartError::Host(error) => StartError::Host(error),
                _ => StartError::Candidate("incompatible_module"),
            })?;
        let artifact = Artifact {
            digest: artifact.digest.clone(),
            version: manifest.module_version.clone(),
        };
        let mut process = Some(process);
        let mut committed = None;
        let result = (|| {
            if manifest.id() != id {
                return Err(StartError::Candidate("incompatible_module"));
            }
            let mut active = ActiveModule::from_manifest(
                manifest,
                host.generation.fetch_add(1, Ordering::Relaxed),
                process.as_ref().unwrap(),
                host.public_port,
                host.key_len,
            )
            .map_err(|_| StartError::Candidate("incompatible_module"))?;
            if (id == host::TEAM && !team_client::uses_team_routes(&active))
                || (id == AERO_ID && active.data_endpoint.is_none())
            {
                return Err(StartError::Candidate("incompatible_module"));
            }
            if let Some(updated) = updated {
                let mut saved = registry.installs();
                let mut files = FileTransaction::new();
                self.apply(&mut saved, Some(updated.clone()), &mut files)
                    .map_err(|error| StartError::Host(io::Error::other(error)))?;
                committed = Some((saved.clone(), files));
            }
            packages
                .activate_state_dir(id, &state_dir)
                .map_err(StartError::Candidate)?;
            if id == AERO_ID {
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
                active.team_client = team_client;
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
        if let Some(process) = process {
            let _ = host.runtime.block_on(process.retire(id));
        }
        if let Some((committed, mut files)) = committed {
            if result.is_ok() {
                files.commit();
            } else {
                let mut saved = registry.installs();
                if *saved == committed {
                    files.rollback().map_err(|_| {
                        StartError::Host(io::Error::other("module_install_rollback_failed"))
                    })?;
                    *saved = self.merge(&saved, self.original.clone());
                } else {
                    files.commit();
                    self.commit(&mut saved, self.original.clone())
                        .map_err(|_| {
                            StartError::Host(io::Error::other("module_install_rollback_failed"))
                        })?;
                }
            }
        }
        let active = result?;
        if id == host::TEAM {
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
