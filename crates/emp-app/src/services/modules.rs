mod packages;

use crate::modules::{AeroEndpoint, Worker, panel_entry, registry::ModuleRegistry};
use emp_modules::{Command, Module};
use emp_updater::{manager::UpdateManager, release::module_version as module_version_rank};
use packages::{Artifact, Install, Installs, Packages, release_channel};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

const MODULE_UPDATE_ROLLED_BACK: &str = "module_update_rolled_back";

pub(crate) struct Modules {
    pub(crate) registry: ModuleRegistry,
    packages: Packages,
    saved: Mutex<Installs>,
    registry_error: Option<&'static str>,
    changes: Mutex<()>,
    runtime: BTreeMap<Module, Mutex<Runtime>>,
}

#[derive(Default)]
struct Runtime {
    worker: Option<Arc<ActiveWorker>>,
    error: Option<&'static str>,
    rolled_back_from: Option<String>,
    draining: Option<Arc<AtomicBool>>,
}

pub(crate) struct ActiveWorker {
    artifact: Artifact,
    process: Mutex<Option<Worker>>,
    pub(crate) aero: Mutex<Option<AeroEndpoint>>,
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
    pub(crate) fn call(&self, command: &Command) -> Result<Value, String> {
        let mut process = self.process.lock().map_err(|_| "module_unavailable")?;
        match process.as_mut().ok_or("module_unavailable")?.call(command) {
            Ok(result) => result,
            Err(error) => {
                *process = None;
                Err(error.into())
            }
        }
    }
}

impl Runtime {
    fn draining(&self) -> bool {
        self.draining
            .as_ref()
            .is_some_and(|stopped| !stopped.load(Ordering::Acquire))
    }

    fn active(&mut self) -> Option<Arc<ActiveWorker>> {
        let worker = self.worker.as_ref()?;
        let running = worker
            .process
            .lock()
            .ok()
            .is_some_and(|mut process| process.as_mut().is_some_and(Worker::is_running));
        if running {
            return Some(Arc::clone(worker));
        }
        self.worker = None;
        self.error = Some("module_stopped");
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Startup {
    Normal,
    BundledUpdate,
    PreparedUpdate,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Install,
    Update,
    Enable,
    Disable,
    Uninstall,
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
    pub(crate) fn open(
        root: PathBuf,
        startup: Startup,
        config: &Value,
        has_gateway_devices: Option<bool>,
    ) -> Result<Self, String> {
        let update = startup != Startup::Normal;
        let mut modules = Self {
            registry: ModuleRegistry::default(),
            packages: Packages::new(root),
            saved: Mutex::new(Installs::new()),
            registry_error: None,
            changes: Mutex::new(()),
            runtime: Module::ALL
                .map(|module| (module, Mutex::new(Runtime::default())))
                .into(),
        };
        let saved = match modules.packages.load() {
            Ok(saved) => saved,
            Err(error) if update => return Err(error.into()),
            Err(error) => {
                modules.registry_error = Some(error);
                return Ok(modules);
            }
        };
        let bundled_transition = startup == Startup::BundledUpdate;
        let mut changed = saved.is_none() || bundled_transition;
        let mut saved = saved.unwrap_or_default();
        if bundled_transition {
            modules
                .packages
                .bundled_transition(config, has_gateway_devices, &mut saved)?;
        }
        for (&module, install) in saved.iter_mut().filter(|(_, install)| install.enabled) {
            let [selected, previous] = install.start_candidates();
            let require_selected = update && (!bundled_transition || selected.is_some());
            let candidates = [selected, previous.filter(|_| !require_selected)];
            let (worker, rolled_back_from) = match modules.start_installed(module, candidates, None)
            {
                Ok(started) => started,
                Err(error) if require_selected => return Err(error.into()),
                Err(error) => {
                    modules.mark_unavailable(module, error);
                    continue;
                }
            };
            let artifact = &worker.artifact;
            if !bundled_transition
                && install.artifact.as_ref().map(|old| &old.digest) != Some(&artifact.digest)
            {
                install.artifact = Some(artifact.clone());
                install.previous = None;
                changed = true;
            }
            *modules.runtime[&module].lock().expect("module runtime") = Runtime {
                worker: Some(worker),
                rolled_back_from,
                ..Runtime::default()
            };
        }
        if changed && let Err(error) = modules.packages.save(&saved) {
            if update {
                return Err(error.into());
            }
            modules.registry_error = Some(error);
        }
        modules.saved = Mutex::new(saved);
        Ok(modules)
    }

    pub(crate) fn stop(&self) {
        for runtime in self.runtime.values() {
            let worker = runtime
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .worker
                .take();
            drop(worker);
        }
    }

    fn start(&self, module: Module, digest: &str) -> Result<Arc<ActiveWorker>, &'static str> {
        let path = self.packages.verified_path(module, digest)?;
        let worker = Worker::open(&path, module)?;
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

    fn start_installed(
        &self,
        module: Module,
        [selected, previous]: [Option<&str>; 2],
        current: Option<&Arc<ActiveWorker>>,
    ) -> Result<(Arc<ActiveWorker>, Option<String>), &'static str> {
        let start = |digest: &str| match current {
            Some(worker) if worker.artifact.digest == digest => Ok(Arc::clone(worker)),
            _ => self.start(module, digest),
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

    pub(crate) fn worker(&self, module: Module) -> Option<Arc<ActiveWorker>> {
        self.runtime[&module].lock().ok()?.active()
    }

    pub(crate) fn active(&self, module: Module) -> bool {
        if test_module_handler(module).is_some()
            && self.runtime[&module]
                .lock()
                .expect("module runtime")
                .error
                .is_none()
            && self.registry_error.is_none()
        {
            return true;
        }
        self.worker(module).is_some()
    }

    pub(crate) fn mark_unavailable(&self, module: Module, error: &'static str) {
        *self.runtime[&module].lock().expect("module runtime") = Runtime {
            worker: None,
            error: Some(error),
            ..Runtime::default()
        };
    }

    pub(crate) fn call(&self, module: Module, command: Command) -> Result<Value, String> {
        if let Some(run) = test_module_handler(module) {
            return run(command).map_err(str::to_owned);
        }
        let worker = self.worker(module).ok_or("module_disabled")?;
        worker.call(&command)
    }

    pub(crate) fn call_typed<T: DeserializeOwned>(
        &self,
        module: Module,
        command: Command,
    ) -> Result<T, String> {
        self.call(module, command).and_then(|reply| {
            serde_json::from_value(reply).map_err(|_| "invalid_module_reply".into())
        })
    }

    pub(crate) fn panel(&self, module: Module, revision: Option<&str>) -> Option<String> {
        let worker = self.worker(module)?;
        if revision.is_some_and(|revision| revision != worker.artifact.digest) {
            return None;
        }
        let process = worker.process.lock().ok()?;
        Some(process.as_ref()?.panel.clone())
    }

    pub(crate) fn status(&self) -> Vec<Value> {
        let saved = self.saved.lock().expect("module settings");
        Module::ALL
            .into_iter()
            .map(|module| {
                let current = saved.get(&module);
                let enabled = current.is_some_and(|install| install.enabled);
                let mut runtime = self.runtime[&module].lock().expect("module runtime");
                let running = runtime.active();
                let artifact = running.as_ref().map(|worker| &worker.artifact);
                let installed_version = current.and_then(|install| {
                    artifact
                        .map(|artifact| artifact.version.as_str())
                        .or_else(|| install.version())
                });
                let pending = current
                    .and_then(Install::selected_digest)
                    .filter(|digest| artifact.is_some_and(|artifact| *digest != artifact.digest));
                let rolled_back = pending
                    .is_some_and(|digest| runtime.rolled_back_from.as_deref() == Some(digest));
                let restart_required = enabled && pending.is_some() && !rolled_back;
                let error = self
                    .registry_error
                    .or(runtime.error)
                    .or(rolled_back.then_some(MODULE_UPDATE_ROLLED_BACK));
                json!({
                    "id":module,
                    "ui":panel_entry(module),
                    "version":module.version(),
                    "installed_version":installed_version,
                    "active_version": artifact.map(|artifact| &artifact.version),
                    "active_revision": artifact.map(|artifact| &artifact.digest),
                    "enabled":enabled,
                    "active":running.is_some(),
                    "draining":runtime.draining(),
                    "restart_required":restart_required,
                    "error":error,
                })
            })
            .collect()
    }

    pub(crate) fn check_updates(&self, updater: &UpdateManager) -> Result<Vec<Value>, String> {
        if let Some(error) = self.registry_error {
            return Err(error.into());
        }
        let installed: Vec<_> = self
            .saved
            .lock()
            .map_err(|_| "module_unavailable")?
            .iter()
            .map(|(&module, install)| (module, install.version().map(str::to_owned)))
            .collect();
        let installed: Vec<_> = installed
            .into_iter()
            .filter_map(|(module, saved_version)| {
                let version = self
                    .worker(module)
                    .map(|worker| worker.artifact.version.clone())
                    .or(saved_version)?;
                Some((module, version))
            })
            .collect();
        let targets: Vec<_> = installed
            .iter()
            .map(|(module, _)| (release_channel(*module), module.asset()))
            .collect();
        let targets: Vec<_> = targets
            .iter()
            .map(|(channel, asset)| (channel.as_str(), asset.as_str()))
            .collect();
        let releases = updater
            .official_module_releases(&targets)
            .map_err(|error| error.to_string())?;
        Ok(installed
            .into_iter()
            .zip(releases)
            .filter_map(|((module, current), release)| {
                let release = release?;
                (module_version_rank(&release.version) > module_version_rank(&current)).then(|| {
                    json!({
                        "id":module,
                        "current_version":current,
                        "latest_version":release.version,
                        "release_notes":release.notes,
                        "revision":release.revision(),
                    })
                })
            })
            .collect())
    }

    pub(crate) fn change(
        &self,
        module: Module,
        action: Action,
        expected_revision: Option<&str>,
        updater: &UpdateManager,
        before_uninstall: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if let Some(error) = self.registry_error {
            return Err(error.into());
        }
        let _change = self.changes.lock().map_err(|_| "module_unavailable")?;
        let mut updated = self.saved.lock().map_err(|_| "module_unavailable")?.clone();
        let mut current = self.worker(module);
        match action {
            Action::Install | Action::Update => {
                if action == Action::Update && !updated.contains_key(&module) {
                    return Err("module_not_installed".into());
                }
                let minimum = updated.get(&module).and_then(Install::selected_version);
                let Some(artifact) = self.packages.download(
                    module,
                    crate::VERSION,
                    updater,
                    minimum,
                    expected_revision,
                )?
                else {
                    return Ok(());
                };
                let install = updated.entry(module).or_insert_with(Install::enabled);
                if install.selected_digest() != Some(&artifact.digest) {
                    install.previous = current
                        .as_ref()
                        .map(|worker| worker.artifact.clone())
                        .or_else(|| install.artifact.take());
                    install.artifact = Some(artifact);
                }
            }
            Action::Enable | Action::Disable => {
                let install = updated.get_mut(&module).ok_or("module_not_installed")?;
                install.enabled = action == Action::Enable;
            }
            Action::Uninstall => {
                let install = updated.get(&module).ok_or("module_not_installed")?;
                if install.enabled || current.is_some() {
                    return Err("module_disable_before_uninstall".into());
                }
                before_uninstall()?;
                updated.remove(&module);
            }
        }
        let blocked = self.runtime[&module]
            .lock()
            .map_err(|_| "module_unavailable")?
            .error
            .filter(|error| *error == "invalid_gateway_clients");
        let (next, rolled_back_from) =
            if let Some(install) = updated.get(&module).filter(|install| install.enabled) {
                if let Some(error) = blocked {
                    return Err(error.into());
                }
                let [selected, previous] = install.start_candidates();
                let candidates = [selected, previous.filter(|_| action == Action::Enable)];
                let (worker, rolled_back_from) =
                    self.start_installed(module, candidates, current.as_ref())?;
                (Some(worker), rolled_back_from)
            } else {
                (None, None)
            };
        {
            let mut saved = self.saved.lock().map_err(|_| "module_unavailable")?;
            let mut runtime = self.runtime[&module]
                .lock()
                .map_err(|_| "module_unavailable")?;
            let replacing = match (&current, &next) {
                (Some(current), Some(next)) => !Arc::ptr_eq(current, next),
                _ => false,
            };
            if module == Module::Aero
                && ((replacing
                    && current
                        .as_ref()
                        .is_some_and(|worker| Arc::strong_count(worker) > 2))
                    || (next.is_some() && runtime.draining())
                    || (action == Action::Uninstall && runtime.draining()))
            {
                return Err("module_busy".into());
            }
            self.packages.save(&updated)?;
            if module == Module::Aero
                && next.is_none()
                && let Some(current) = &current
            {
                runtime.draining = Some(Arc::clone(&current.stopped));
            }
            if module == Module::Aero && replacing {
                runtime.worker.take();
                current.take();
            }
            runtime.worker = next;
            runtime.error = blocked;
            runtime.rolled_back_from = rolled_back_from;
            *saved = updated;
        }
        drop(current);
        if matches!(action, Action::Install | Action::Update | Action::Uninstall) {
            let saved = self.saved.lock().map_err(|_| "module_unavailable")?;
            self.packages.remove_unused(module, saved.get(&module))?;
        }
        Ok(())
    }

    pub(crate) fn prepare_update(
        &self,
        updater: &UpdateManager,
        version: &str,
    ) -> emp_updater::Result<()> {
        use emp_updater::UpdateError;
        if let Some(error) = self.registry_error {
            return Err(UpdateError(error));
        }
        let _change = self
            .changes
            .lock()
            .map_err(|_| UpdateError("module_update_failed"))?;
        let mut updated = self
            .saved
            .lock()
            .map_err(|_| UpdateError("module_update_failed"))?
            .clone();
        if !updated.values().any(|install| install.enabled) {
            return Ok(());
        }
        for (&module, install) in updated.iter_mut().filter(|(_, install)| install.enabled) {
            if install.artifact.as_ref().is_some_and(|artifact| {
                self.packages
                    .verified_path(module, &artifact.digest)
                    .is_ok()
            }) {
                continue;
            }
            let artifact = self
                .packages
                .download(module, version, updater, None, None)
                .map_err(|_| UpdateError("module_update_failed"))?
                .ok_or(UpdateError("module_update_failed"))?;
            install.previous = self.worker(module).map(|worker| worker.artifact.clone());
            install.artifact = Some(artifact);
        }
        self.packages
            .save(&updated)
            .map_err(|_| UpdateError("module_update_failed"))?;
        *self
            .saved
            .lock()
            .map_err(|_| UpdateError("module_update_failed"))? = updated;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{Action, Installs, Module, Modules, Packages, Startup, UpdateManager, json};
    use emp_updater::release::UpdateEndpoints;
    use sha2::{Digest, Sha256};
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    fn team_artifact(root: &Path, version: &str) -> String {
        let hello = json!({
            "module": "team",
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
        let path = root.join(format!("team-{digest}"));
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        digest
    }

    #[test]
    fn team_rollback_status_follows_the_current_selection() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let previous = team_artifact(root, "0.10.1");
        let saved: Installs = serde_json::from_value(json!({
            "team": {
                "enabled": false,
                "versions": {},
                "artifact": {"digest": "0".repeat(64), "version": "0.10.2"},
                "previous": {"digest": previous, "version": "0.10.1"}
            }
        }))
        .unwrap();
        Packages::new(root.to_owned()).save(&saved).unwrap();
        let modules = Modules::open(root.to_owned(), Startup::Normal, &json!({}), None).unwrap();
        let updater = UpdateManager::with_endpoints(
            root.join("EMP"),
            Vec::new(),
            crate::VERSION,
            UpdateEndpoints::default(),
            || Ok(()),
        )
        .unwrap();
        modules
            .change(Module::Team, Action::Enable, None, &updater, || Ok(()))
            .unwrap();
        let team_status = || {
            modules
                .status()
                .into_iter()
                .find(|row| row["id"] == "team")
                .unwrap()
        };
        let rolled_back = team_status();
        assert_eq!(rolled_back["active_revision"], previous, "{rolled_back}");
        assert_eq!(
            rolled_back["error"], "module_update_rolled_back",
            "{rolled_back}"
        );
        assert_eq!(rolled_back["restart_required"], false, "{rolled_back}");

        let next_digest = team_artifact(root, "0.10.3");
        let next = modules.start(Module::Team, &next_digest).unwrap();
        let mut updated = modules.saved.lock().unwrap().clone();
        updated.get_mut(&Module::Team).unwrap().artifact = Some(next.artifact.clone());
        drop(next);
        modules.packages.save(&updated).unwrap();
        *modules.saved.lock().unwrap() = updated;

        let pending = team_status();
        assert_eq!(pending["active_revision"], previous, "{pending}");
        assert_eq!(pending["restart_required"], true, "{pending}");
        assert!(pending["error"].is_null(), "{pending}");
    }
}
