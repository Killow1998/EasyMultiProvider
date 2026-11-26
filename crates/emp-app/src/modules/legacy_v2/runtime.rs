use super::{aero::Endpoint, worker::Worker};
use crate::{
    modules::registry::{Runtime, Slot},
    services::modules::{Action, Artifact, Modules},
};
use emp_modules::{Command, Module, legacy_v2::HOST_API};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) struct ActiveWorker {
    artifact: Artifact,
    process: Mutex<Option<Worker>>,
    pub(super) aero: Mutex<Option<Endpoint>>,
    stopped: Arc<AtomicBool>,
}

impl Drop for ActiveWorker {
    fn drop(&mut self) {
        self.process
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        self.stopped.store(true, Ordering::Release);
    }
}

impl ActiveWorker {
    pub(super) fn call(&self, command: &Command) -> Result<Value, String> {
        let mut process = self.process.lock().map_err(|_| "module_unavailable")?;
        match process.as_mut().ok_or("module_unavailable")?.call(command) {
            Ok(result) => result,
            Err(error) => {
                *process = None;
                Err(error.into())
            }
        }
    }

    pub(crate) fn artifact(&self) -> &Artifact {
        &self.artifact
    }

    pub(crate) fn is_running(&self) -> bool {
        self.process
            .lock()
            .ok()
            .is_some_and(|mut process| process.as_mut().is_some_and(Worker::is_running))
    }

    pub(super) fn panel(&self, revision: Option<&str>) -> Option<String> {
        if revision.is_some_and(|revision| revision != self.artifact.digest) {
            return None;
        }
        let process = self.process.lock().ok()?;
        Some(process.as_ref()?.panel.clone())
    }
}

pub(crate) struct LegacyRuntime(pub(super) Module);

pub(crate) fn legacy_runtime(module: Module) -> LegacyRuntime {
    LegacyRuntime(module)
}

impl LegacyRuntime {
    fn start(&self, path: &Path, digest: &str) -> Result<Arc<ActiveWorker>, &'static str> {
        let worker = Worker::open(path, self.0)?;
        Ok(Arc::new(ActiveWorker {
            artifact: Artifact {
                digest: digest.to_owned(),
                version: worker.module_version.clone(),
            },
            process: Mutex::new(Some(worker)),
            aero: Mutex::new(None),
            stopped: Arc::new(AtomicBool::new(false)),
        }))
    }

    pub(crate) fn start_installed(
        &self,
        [selected, previous]: [Option<&str>; 2],
        current: Option<&Arc<ActiveWorker>>,
        verified_path: impl Fn(&str) -> Result<PathBuf, &'static str>,
    ) -> Result<(Arc<ActiveWorker>, Option<String>), &'static str> {
        let start = |digest: &str| match current {
            Some(worker) if worker.artifact.digest == digest => Ok(Arc::clone(worker)),
            _ => self.start(&verified_path(digest)?, digest),
        };
        let error = match selected.ok_or("incompatible_module").and_then(start) {
            Ok(worker) => return Ok((worker, None)),
            Err(error) => error,
        };
        match previous.and_then(|digest| start(digest).ok()) {
            Some(worker) => Ok((worker, selected.map(str::to_owned))),
            None => Err(error),
        }
    }

    pub(crate) fn release_channel(&self) -> String {
        format!("emp-mod-{}-api{}-v", self.0.id(), HOST_API)
    }

    pub(crate) fn probe_version(&self, path: &Path) -> Result<String, &'static str> {
        Ok(Worker::open(path, self.0)?.module_version.clone())
    }

    pub(crate) fn stop(&self, slot: &Mutex<Slot>) {
        let retired = slot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .runtime
            .take();
        drop(retired);
    }

    pub(crate) fn replace(
        &self,
        slot: &mut Slot,
        current: &mut Option<Runtime>,
        next: Option<Runtime>,
        action: Action,
        save: impl FnOnce() -> Result<(), &'static str>,
    ) -> Result<Option<Runtime>, String> {
        let worker = current.as_ref().and_then(Runtime::v2);
        let replacing = match (worker, next.as_ref()) {
            (Some(worker), Some(next)) => next.v2().is_none_or(|next| !Arc::ptr_eq(worker, next)),
            _ => false,
        };
        if self.0 == Module::Aero
            && ((replacing && worker.is_some_and(|worker| Arc::strong_count(worker) > 2))
                || ((next.is_some() || action == Action::Uninstall) && slot.draining()))
        {
            return Err("module_busy".into());
        }
        save()?;
        if self.0 == Module::Aero {
            if next.is_none()
                && let Some(worker) = worker
            {
                slot.draining = Some(worker.stopped.clone());
            }
            if replacing {
                slot.runtime.take();
                current.take();
            }
        }
        Ok(std::mem::replace(&mut slot.runtime, next))
    }
}

type TestModuleHandler = fn(Command) -> Result<Value, &'static str>;

#[cfg(test)]
fn test_module_handler(module: Module) -> Option<TestModuleHandler> {
    match module {
        Module::Decision => Some(emp_mod_decision::handle),
        Module::Gateway => Some(emp_mod_gateway::handle),
        Module::Aggregate => Some(emp_mod_aggregate::handle),
        Module::Team | Module::Aero => None,
    }
}

#[cfg(not(test))]
fn test_module_handler(_: Module) -> Option<TestModuleHandler> {
    None
}

impl Modules {
    pub(super) fn worker(&self, module: Module) -> Option<Arc<ActiveWorker>> {
        match self.registry.running(module.id())? {
            Runtime::V2(worker) => Some(worker),
            Runtime::V3(_) => None,
        }
    }

    pub(super) fn legacy_active(&self, module: Module) -> bool {
        self.worker(module).is_some()
            || (test_module_handler(module).is_some() && self.test_legacy_enabled(module))
    }

    fn test_legacy_enabled(&self, module: Module) -> bool {
        let slot = self.registry.official_slot(module);
        let slot = slot.lock().expect("module runtime");
        slot.runtime.is_none() && slot.error.is_none() && self.registry_error.is_none()
    }

    pub(super) fn call(&self, module: Module, command: Command) -> Result<Value, String> {
        if let Some(run) = test_module_handler(module)
            && self.test_legacy_enabled(module)
        {
            return run(command).map_err(str::to_owned);
        }
        let worker = self.worker(module).ok_or("module_disabled")?;
        worker.call(&command)
    }

    pub(super) fn call_typed<T: DeserializeOwned>(
        &self,
        module: Module,
        command: Command,
    ) -> Result<T, String> {
        self.call(module, command).and_then(|reply| {
            serde_json::from_value(reply).map_err(|_| "invalid_module_reply".into())
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{LegacyRuntime, Path};

    impl LegacyRuntime {
        pub(crate) fn team_artifact(&self, root: &Path, version: &str) -> String {
            use sha2::{Digest, Sha256};
            use std::{fs, os::unix::fs::PermissionsExt};
            let hello = serde_json::json!({
                "module": self.0,
                "version": version,
                "module_version": version,
                "protocol": emp_modules::legacy_v2::PROTOCOL,
                "host_api": emp_modules::legacy_v2::HOST_API,
            });
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' '{hello}'\nwhile read -r request; do\n\
                 printf '%s\\n' '{{\"value\":\"export default {{}}\",\"error\":null}}'\ndone\n"
            );
            let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
            let path = root.join(format!("{}-{digest}", self.0.id()));
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            digest
        }
    }
}
