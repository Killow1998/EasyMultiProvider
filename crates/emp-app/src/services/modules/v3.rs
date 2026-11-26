use super::{Artifact, Installs, Packages, packages::Artifacts};
use crate::modules::{
    CallbackHost,
    process::ModuleProcess,
    registry::{ActiveModule, ModuleRegistry},
};
use emp_modules::peer::Handlers;
use std::{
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
    Host(&'static str),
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
        record: &Artifacts,
        require_current: bool,
        updated: Option<&Installs>,
    ) -> Result<(), StartError> {
        let mut first_error = None;
        for (index, artifact) in [&record.artifact, &record.previous]
            .into_iter()
            .take(if require_current { 1 } else { 2 })
            .enumerate()
        {
            let Some(artifact) = artifact else { continue };
            let attempt = || {
                let path = packages
                    .verified_path(id, &artifact.digest)
                    .map_err(StartError::Candidate)?;
                let state_dir = packages.v3_state_dir(id).map_err(StartError::Host)?;
                let (process, manifest) = self
                    .runtime
                    .block_on(ModuleProcess::start(
                        Command::new(path),
                        &state_dir,
                        Handlers::default(),
                        Duration::from_secs(5),
                        registry.callbacks.get(),
                    ))
                    .map_err(|_| StartError::Candidate("incompatible_module"))?;
                let version = manifest.module_version.clone();
                let candidate = (manifest.id() == id).then(|| {
                    ActiveModule::from_manifest(
                        manifest,
                        self.generation.fetch_add(1, Ordering::Relaxed),
                        &process,
                        self.public_port,
                        self.key_len,
                    )
                });
                let mut process = Some(process);
                let result = match candidate {
                    Some(Ok(active)) => registry
                        .configure_v3(
                            active,
                            record
                                .artifact
                                .as_ref()
                                .filter(|_| index != 0)
                                .map(|artifact| artifact.digest.clone()),
                            |saved, active| {
                                if let Some(updated) = updated {
                                    registry.probes.save_install(|| packages.save(updated))?;
                                    *saved = updated.clone();
                                }
                                active.attach(
                                    Artifact {
                                        digest: artifact.digest.clone(),
                                        version,
                                    },
                                    process.take().unwrap(),
                                );
                                Ok(())
                            },
                        )
                        .map_err(StartError::Host)
                        .and_then(|active| active.ok_or(StartError::Candidate("module_stopped"))),
                    _ => Err(StartError::Candidate("incompatible_module")),
                };
                if let Some(process) = process {
                    let _ = self.runtime.block_on(process.stop());
                }
                result
            };
            let active = match attempt() {
                Ok(active) => active,
                Err(StartError::Candidate(error)) => {
                    first_error.get_or_insert(error);
                    continue;
                }
                Err(error) => return Err(error),
            };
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
            return Ok(());
        }
        Err(StartError::Candidate(
            first_error.unwrap_or("incompatible_module"),
        ))
    }
}
