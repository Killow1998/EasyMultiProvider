use super::{Artifact, Installs, Packages, save_install};
use crate::modules::{
    CallbackHost, host,
    process::{ModuleProcess, StartError as ProcessStartError},
    registry::{ActiveModule, ModuleRegistry},
    team_client,
};
use emp_modules::handshake::{AERO_ACTIVATE, AERO_ID};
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

    pub(super) fn try_start(
        &self,
        packages: &Packages,
        registry: &Arc<ModuleRegistry>,
        id: &str,
        artifact: &Artifact,
        updated: Option<&Installs>,
    ) -> Result<(), StartError> {
        let path = packages
            .verified_path(id, &artifact.digest)
            .map_err(StartError::Candidate)?;
        let state_dir = packages
            .v3_state_dir(id)
            .map_err(|error| StartError::Host(io::Error::other(error)))?;
        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
        let team_client = Arc::default();
        let handlers = host::handlers(registry, id, &team_client).map_err(StartError::Host)?;
        let (process, manifest) = self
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
        let version = manifest.module_version.clone();
        let mut candidate = (manifest.id() == id).then(|| {
            ActiveModule::from_manifest(
                manifest,
                generation,
                &process,
                self.public_port,
                self.key_len,
            )
        });
        if let Some(Ok(active)) = candidate.as_mut()
            && id == host::TEAM
        {
            active.team_client = team_client;
            if !team_client::uses_team_routes(active)
                || registry
                    .host_state
                    .get()
                    .and_then(std::sync::Weak::upgrade)
                    .is_some_and(|state| team_client::activate(&state, active).is_err())
            {
                let _ = self.runtime.block_on(process.stop());
                return Err(StartError::Candidate("incompatible_module"));
            }
        }
        let mut process = Some(process);
        let result = match candidate {
            Some(Ok(active)) if id != AERO_ID || active.data_endpoint.is_some() => (|| {
                if id == AERO_ID {
                    emp_state::filesystem::create_private_directory(&state_dir)
                        .map_err(|_| StartError::Candidate("module_directory_unavailable"))?;
                    active
                        .connection
                        .call(
                            AERO_ACTIVATE,
                            serde_json::Value::Null,
                            Duration::from_secs(5),
                        )
                        .map_err(|_| StartError::Candidate("incompatible_module"))?;
                }
                registry
                    .configure_v3(active, |saved, active| {
                        if let Some(updated) = updated {
                            let mut files = emp_state::FileTransaction::new();
                            save_install(packages, registry, updated, &mut files)?;
                            files.commit();
                            *saved.expect("official module installation") = updated.clone();
                        }
                        active.attach(
                            Artifact {
                                digest: artifact.digest.clone(),
                                version,
                            },
                            process.take().unwrap(),
                        );
                        Ok(())
                    })
                    .map_err(|error| StartError::Host(io::Error::other(error)))
                    .and_then(|active| active.ok_or(StartError::Candidate("module_stopped")))
            })(),
            _ => Err(StartError::Candidate("incompatible_module")),
        };
        if let Some(process) = process {
            let _ = self.runtime.block_on(process.retire(id));
        }
        let active = result?;
        if id == host::TEAM && registry.host_state.get().is_some() {
            host::usage_ready(&active);
        }
        let registry = Arc::downgrade(registry);
        let mut disconnected = active.disconnected.clone();
        let generation = active.generation;
        let id = active.id.clone();
        self.runtime.spawn(async move {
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
