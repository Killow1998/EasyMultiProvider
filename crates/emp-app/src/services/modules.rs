mod packages;

use crate::error::AppError;
use crate::modules::{
    GatewayClientsHandle, legacy_runtime,
    registry::{ModuleRegistry, Runtime},
};
use emp_modules::Module;
use emp_updater::{manager::UpdateManager, release::module_version as module_version_rank};
pub(crate) use packages::{Artifact, Installs};
use packages::{Install, Packages};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Mutex};

const MODULE_UPDATE_ROLLED_BACK: &str = "module_update_rolled_back";

/// Saves the install table inside the caller's file transaction: the table is remembered first,
/// so any save error (including one reported after the file was already replaced) rolls it back
/// together with the caller's other files.
pub(crate) type SaveUninstall<'a> =
    &'a dyn Fn(&mut emp_state::FileTransaction) -> Result<(), &'static str>;

pub(crate) struct Modules {
    pub(crate) registry: ModuleRegistry,
    packages: Packages,
    pub(crate) gateway_clients: GatewayClientsHandle,
    save_error: Option<&'static str>,
    changes: Mutex<()>,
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

impl Modules {
    pub(crate) fn open(
        root: PathBuf,
        startup: Startup,
        config: &Value,
        gateway_clients: Result<(GatewayClientsHandle, Option<bool>), AppError>,
    ) -> Result<Self, AppError> {
        let update = startup != Startup::Normal;
        let packages = Packages::new(root);
        let mut registry = ModuleRegistry::default();
        let mut save_error = None;
        match packages.load() {
            Ok(saved) => {
                let bundled_transition = startup == Startup::BundledUpdate;
                let mut changed = saved.is_none() || bundled_transition;
                let mut saved = saved.unwrap_or_default();
                if bundled_transition {
                    let devices = gateway_clients
                        .as_ref()
                        .ok()
                        .and_then(|(_, devices)| *devices);
                    packages
                        .bundled_transition(config, devices, &mut saved)
                        .map_err(std::io::Error::other)?;
                }
                for (&module, install) in saved.iter_mut().filter(|(_, install)| install.enabled) {
                    let [selected, previous] = install.start_candidates();
                    let require_selected = update && (!bundled_transition || selected.is_some());
                    let candidates = [selected, previous.filter(|_| !require_selected)];
                    let (worker, rolled_back_from) = match legacy_runtime(module.id())
                        .start_installed(candidates, None, |digest| {
                            packages.verified_path(module, digest)
                        }) {
                        Ok(started) => started,
                        Err(error) if require_selected => {
                            return Err(std::io::Error::other(error).into());
                        }
                        Err(error) => {
                            registry.clear(module, Some(error));
                            continue;
                        }
                    };
                    let artifact = worker.artifact();
                    if !bundled_transition
                        && install.artifact.as_ref().map(|old| &old.digest)
                            != Some(&artifact.digest)
                    {
                        install.artifact = Some(artifact.clone());
                        install.previous = None;
                        changed = true;
                    }
                    registry
                        .official(module)
                        .lock()
                        .expect("module runtime")
                        .configure_v2(module, Some(worker), rolled_back_from);
                }
                if changed && let Err(error) = packages.save(&saved) {
                    if update {
                        return Err(std::io::Error::other(error).into());
                    }
                    save_error = Some(error);
                }
                *registry.saved.get_mut().expect("module settings") = saved;
            }
            Err(error) if update => return Err(std::io::Error::other(error).into()),
            Err(error) => registry.load_error = Some(error),
        }
        let (gateway_clients, _) = gateway_clients?;
        let modules = Self {
            registry,
            packages,
            gateway_clients,
            save_error,
            changes: Mutex::new(()),
        };
        if let Some(error) = modules.gateway_clients.load_error() {
            modules.mark_unavailable(Module::Gateway, error);
        }
        Ok(modules)
    }

    pub(crate) fn registry_error(&self) -> Option<&'static str> {
        self.registry.load_error.or(self.save_error)
    }

    pub(crate) fn stop(&self) {
        for module in Module::ALL {
            self.registry.clear(module, None);
        }
    }

    pub(crate) fn mark_unavailable(&self, module: Module, error: &'static str) {
        self.registry.clear(module, Some(error));
    }

    pub(crate) fn status(&self) -> Vec<Value> {
        let (saved, running) = {
            let saved = self.registry.saved.lock().expect("module settings");
            (saved.clone(), self.registry.official_snapshot())
        };
        Module::ALL
            .into_iter()
            .zip(running)
            .map(|(module, runtime)| {
                let current = saved.get(&module);
                let enabled = current.is_some_and(|install| install.enabled);
                let artifact = runtime.artifact.as_ref();
                let installed_version = current.and_then(|install| {
                    artifact
                        .map(|artifact| artifact.version.as_str())
                        .or_else(|| install.version())
                });
                let pending = current
                    .and_then(Install::selected_digest)
                    .filter(|digest| artifact.is_some_and(|artifact| *digest != artifact.digest));
                if module == Module::Aero {
                    self.registry.probes.before_aero_status();
                }
                let rolled_back = pending
                    .is_some_and(|digest| runtime.rolled_back_from.as_deref() == Some(digest));
                let restart_required = enabled && pending.is_some() && !rolled_back;
                let error = self
                    .registry_error()
                    .or_else(|| {
                        (module == Module::Gateway)
                            .then(|| self.gateway_clients.load_error())
                            .flatten()
                    })
                    .or(runtime.error)
                    .or(rolled_back.then_some(MODULE_UPDATE_ROLLED_BACK));
                json!({
                    "id":module,
                    "ui":legacy_runtime(module.id()).panel_entry(runtime.v3),
                    "version":module.version(),
                    "installed_version":installed_version,
                    "active_version": artifact.map(|artifact| &artifact.version),
                    "active_revision": artifact.map(|artifact| &artifact.digest),
                    "enabled":enabled,
                    "active":runtime.active,
                    "draining":runtime.draining,
                    "restart_required":restart_required,
                    "error":error,
                })
            })
            .collect()
    }

    pub(crate) fn check_updates(&self, updater: &UpdateManager) -> Result<Vec<Value>, String> {
        if let Some(error) = self.registry_error() {
            return Err(error.into());
        }
        let installed: Vec<_> = self
            .registry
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
                    .registry
                    .running(module)
                    .runtime
                    .and_then(|runtime| runtime.artifact().map(|artifact| artifact.version.clone()))
                    .or(saved_version)?;
                Some((module, version))
            })
            .collect();
        let targets: Vec<_> = installed
            .iter()
            .map(|(module, _)| {
                (
                    legacy_runtime(module.id()).release_channel(),
                    module.asset(),
                )
            })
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
        finish_uninstall: impl FnOnce(SaveUninstall<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        if let Some(error) = self.registry_error() {
            return Err(error.into());
        }
        let _change = self
            .registry
            .probes
            .lock_change(&self.changes)
            .map_err(|_| "module_unavailable")?;
        let mut updated = self
            .registry
            .saved
            .lock()
            .map_err(|_| "module_unavailable")?
            .clone();
        let current = self.registry.running(module).runtime;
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
                        .and_then(|runtime| runtime.artifact().cloned())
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
                updated.remove(&module);
                if module == Module::Team {
                    finish_uninstall(&|files| {
                        files
                            .remember(&self.packages.settings_path())
                            .map_err(|_| "module_directory_unavailable")?;
                        self.registry
                            .probes
                            .save_install(|| self.packages.save(&updated))
                    })?;
                }
            }
        }
        let (next, rolled_back_from) =
            if let Some(install) = updated.get(&module).filter(|install| install.enabled) {
                if module == Module::Gateway
                    && let Some(error) = self.gateway_clients.load_error()
                {
                    return Err(error.into());
                }
                let [selected, previous] = install.start_candidates();
                let candidates = [selected, previous.filter(|_| action == Action::Enable)];
                let (worker, rolled_back_from) = legacy_runtime(module.id()).start_installed(
                    candidates,
                    current.as_ref().and_then(Runtime::v2),
                    |digest| self.packages.verified_path(module, digest),
                )?;
                (Some(worker), rolled_back_from)
            } else {
                (None, None)
            };
        drop(current);
        let retired = {
            let mut saved = self
                .registry
                .saved
                .lock()
                .map_err(|_| "module_unavailable")?;
            let mut slot = self
                .registry
                .official(module)
                .lock()
                .map_err(|_| "module_unavailable")?;
            let replacing_aero =
                slot.check_v2(module, next.as_ref(), action == Action::Uninstall)?;
            if !(action == Action::Uninstall && module == Module::Team) {
                self.packages.save(&updated)?;
            }
            if replacing_aero {
                drop(slot.configure_v2(module, None, None));
            }
            let retired = slot.configure_v2(module, next, rolled_back_from);
            *saved = updated;
            retired
        };
        drop(retired);
        if matches!(action, Action::Install | Action::Update | Action::Uninstall) {
            let saved = self
                .registry
                .saved
                .lock()
                .map_err(|_| "module_unavailable")?;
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
        if let Some(error) = self.registry_error() {
            return Err(UpdateError(error));
        }
        let _change = self
            .changes
            .lock()
            .map_err(|_| UpdateError("module_update_failed"))?;
        let mut updated = self
            .registry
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
            install.previous = self
                .registry
                .running(module)
                .runtime
                .and_then(|runtime| runtime.artifact().cloned());
            install.artifact = Some(artifact);
        }
        self.packages
            .save(&updated)
            .map_err(|_| UpdateError("module_update_failed"))?;
        *self
            .registry
            .saved
            .lock()
            .map_err(|_| UpdateError("module_update_failed"))? = updated;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        Action, Installs, Module, Modules, Packages, Startup, UpdateManager, json, legacy_runtime,
    };
    use emp_updater::release::UpdateEndpoints;

    fn gateway_fixture(root: &std::path::Path) -> (super::GatewayClientsHandle, Option<bool>) {
        let vault = emp_state::VaultStore::from_sources(None, &root.join("master.key")).unwrap();
        super::GatewayClientsHandle::open(root.join("gateway-clients.json"), &vault).unwrap()
    }

    #[test]
    fn v2_slot_has_no_v3_declarations() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let digest = legacy_runtime(Module::Team.id()).team_artifact(root, "0.10.1");
        let saved: Installs = serde_json::from_value(json!({
            "team": {
                "enabled": true,
                "versions": {},
                "artifact": {"digest": digest, "version": "0.10.1"}
            }
        }))
        .unwrap();
        Packages::new(root.to_owned()).save(&saved).unwrap();
        let modules = Modules::open(
            root.to_owned(),
            Startup::Normal,
            &json!({}),
            Ok(gateway_fixture(root)),
        )
        .unwrap();
        assert!(modules.registry.running(Module::Team).runtime.is_some());
        assert!(modules.registry.get("team").is_none());
        assert!(modules.registry.hooks().is_empty());
    }

    #[test]
    fn team_rollback_status_follows_the_current_selection() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let previous = legacy_runtime(Module::Team.id()).team_artifact(root, "0.10.1");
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
        let modules = Modules::open(
            root.to_owned(),
            Startup::Normal,
            &json!({}),
            Ok(gateway_fixture(root)),
        )
        .unwrap();
        let updater = UpdateManager::with_endpoints(
            root.join("EMP"),
            Vec::new(),
            crate::VERSION,
            UpdateEndpoints::default(),
            || Ok(()),
        )
        .unwrap();
        modules
            .change(Module::Team, Action::Enable, None, &updater, |_| Ok(()))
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

        let next_digest = legacy_runtime(Module::Team.id()).team_artifact(root, "0.10.3");
        let (next, _) = legacy_runtime(Module::Team.id())
            .start_installed([Some(&next_digest), None], None, |digest| {
                modules.packages.verified_path(Module::Team, digest)
            })
            .unwrap();
        let mut updated = modules.registry.saved.lock().unwrap().clone();
        updated.get_mut(&Module::Team).unwrap().artifact = Some(next.artifact().clone());
        drop(next);
        modules.packages.save(&updated).unwrap();
        *modules.registry.saved.lock().unwrap() = updated;

        let pending = team_status();
        assert_eq!(pending["active_revision"], previous, "{pending}");
        assert_eq!(pending["restart_required"], true, "{pending}");
        assert!(pending["error"].is_null(), "{pending}");
    }
}
