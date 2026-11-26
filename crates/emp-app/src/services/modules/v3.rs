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
    ) -> Result<(), &'static str> {
        let mut first_error = None;
        for (index, artifact) in [&record.artifact, &record.previous]
            .into_iter()
            .take(if require_current { 1 } else { 2 })
            .enumerate()
        {
            let Some(artifact) = artifact else { continue };
            let active = match self.runtime.block_on(async {
                let path = packages.verified_path(id, &artifact.digest)?;
                let state_dir = packages.v3_state_dir(id);
                emp_state::filesystem::create_private_directory(&state_dir)
                    .map_err(|_| "module_directory_unavailable")?;
                let (process, manifest) = ModuleProcess::start(
                    Command::new(path),
                    &state_dir,
                    Handlers::default(),
                    Duration::from_secs(5),
                    registry.callbacks.get(),
                )
                .await
                .map_err(|_| "incompatible_module")?;
                if manifest.id() != id {
                    let _ = process.stop().await;
                    return Err("incompatible_module");
                }
                let artifact = Artifact {
                    digest: artifact.digest.clone(),
                    version: manifest.module_version.clone(),
                };
                let generation = self.generation.fetch_add(1, Ordering::Relaxed);
                match ActiveModule::from_manifest(
                    manifest,
                    generation,
                    &process,
                    self.public_port,
                    self.key_len,
                ) {
                    Ok(mut active) => {
                        active.attach(artifact, process);
                        Ok(Arc::new(active))
                    }
                    Err(_) => {
                        let _ = process.stop().await;
                        Err("incompatible_module")
                    }
                }
            }) {
                Ok(active) => active,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let rolled_back = record
                .artifact
                .as_ref()
                .filter(|_| index != 0)
                .map(|artifact| artifact.digest.clone());
            let published = {
                let mut saved = registry.saved.lock().expect("module settings");
                registry.configure_v3(&active, rolled_back, || {
                    if let Some(updated) = updated {
                        packages.save(updated)?;
                        *saved = updated.clone();
                    }
                    Ok(())
                })
            };
            if let Err(error) = published {
                let process = active.take_process().expect("installed API3 process");
                let _ = self.runtime.block_on(process.stop());
                if error != "module_stopped" {
                    return Err(error);
                }
                first_error.get_or_insert(error);
                continue;
            }
            let registry = Arc::downgrade(registry);
            let mut disconnected = active.disconnected.clone();
            let generation = active.generation;
            let id = active.id.clone();
            self.runtime.spawn(async move {
                let _ = disconnected.wait_for(|closed| *closed).await;
                if let Some(registry) = registry.upgrade() {
                    registry.revoke(&id, generation);
                }
            });
            return Ok(());
        }
        Err(first_error.unwrap_or("incompatible_module"))
    }
}
