mod packages;
mod v3;

pub(crate) use v3::V3Host;

use crate::error::AppError;
use crate::modules::{
    GatewayClientsHandle, host, legacy_runtime,
    registry::{ModuleRegistry, Protocol, Runtime},
    team_client,
};
use emp_modules::Module;
use emp_updater::{manager::UpdateManager, release::module_version as module_version_rank};
pub(crate) use packages::{Artifact, Installs};
use packages::{Install, Packages};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};
use v3::StartError;

const MODULE_UPDATE_ROLLED_BACK: &str = "module_update_rolled_back";

/// Saves the install table inside the caller's file transaction: the table is remembered first,
/// so any save error (including one reported after the file was already replaced) rolls it back
/// together with the caller's other files.
pub(crate) type SaveUninstall<'a> =
    &'a dyn Fn(&mut emp_state::FileTransaction) -> Result<(), &'static str>;

fn save_install(
    packages: &Packages,
    registry: &ModuleRegistry,
    installs: &Installs,
    files: &mut emp_state::FileTransaction,
) -> Result<(), &'static str> {
    files
        .remember(&packages.settings_path())
        .map_err(|_| "module_directory_unavailable")?;
    registry.probes.save_install(|| packages.save(installs))
}

pub(crate) struct Modules {
    pub(crate) registry: Arc<ModuleRegistry>,
    v3: Option<V3Host>,
    packages: Packages,
    pub(crate) gateway_clients: GatewayClientsHandle,
    save_error: Option<&'static str>,
    changes: Mutex<()>,
    team_writes: Mutex<()>,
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

pub(crate) struct PendingModules {
    packages: Packages,
    installs: Result<Option<Installs>, &'static str>,
}

impl Modules {
    pub(crate) fn team_host_change(&self) -> Result<MutexGuard<'_, ()>, &'static str> {
        self.registry
            .probes
            .lock_change(&self.team_writes)
            .map_err(|_| "module_unavailable")
    }

    pub(crate) fn open(root: PathBuf) -> PendingModules {
        let packages = Packages::new(root);
        let installs = packages.load();
        PendingModules { packages, installs }
    }

    pub(crate) fn registry_error(&self) -> Option<&'static str> {
        self.registry.load_error.or(self.save_error)
    }

    pub(crate) fn bind_team(
        &self,
        state: &crate::app::ServerState,
        startup: Startup,
    ) -> Result<(), AppError> {
        if self.registry.running(Module::Team).protocol != Some(Protocol::V3) {
            return Ok(());
        }
        if let Some(active) = self.registry.get(host::TEAM)
            && team_client::activate(state, &active).is_ok()
        {
            host::usage_ready(&active);
            return Ok(());
        }
        self.retire(
            self.registry
                .clear(Module::Team, Some("incompatible_module")),
        );
        let saved = self.registry.saved.lock().expect("module settings");
        let [selected, previous] = saved[&Module::Team].start_candidates();
        let require_selected =
            startup != Startup::Normal && (startup != Startup::BundledUpdate || selected.is_some());
        let candidates = [selected, previous.filter(|_| !require_selected)];
        match legacy_runtime(host::TEAM).start_installed(candidates, None, |digest| {
            self.packages.verified_path(host::TEAM, digest)
        }) {
            Ok((worker, rolled_back_from)) => {
                self.registry
                    .official(Module::Team)
                    .lock()
                    .expect("module runtime")
                    .configure_v2(Module::Team, Some(worker), rolled_back_from);
            }
            Err(error) if require_selected => return Err(std::io::Error::other(error).into()),
            Err(_) => {}
        }
        Ok(())
    }

    pub(crate) fn team_legacy_background(&self) -> bool {
        self.registry.running(Module::Team).protocol != Some(Protocol::V3)
    }

    pub(crate) fn stop(&self) {
        let _change = self.changes.lock().expect("module changes");
        if let Some(active) = self.registry.get(host::TEAM) {
            let _ = team_client::drain(&active, &self.registry.probes);
        }
        let _writes = self.team_host_change();
        for module in Module::ALL {
            self.retire(self.registry.clear(module, None));
        }
    }

    pub(crate) fn mark_unavailable(&self, module: Module, error: &'static str) {
        self.retire(self.registry.clear(module, Some(error)));
    }

    fn retire(&self, retired: Option<Runtime>) {
        if let Some(Runtime::V3(active)) = retired
            && let Some(process) = active.take_process()
        {
            let _ = self
                .v3
                .as_ref()
                .expect("API3 host")
                .runtime
                .block_on(process.stop());
        }
    }

    fn protocol(&self, pinned: Option<Protocol>, install: Option<&Install>) -> Protocol {
        pinned.unwrap_or_else(|| {
            if self.v3.is_some() && install.is_some_and(Install::has_v3) {
                Protocol::V3
            } else {
                Protocol::V2
            }
        })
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
                let v3 = self.protocol(runtime.protocol, current) == Protocol::V3;
                let api3 = current.and_then(Install::v3_artifact);
                let installed_version = if v3 {
                    api3.map(|artifact| artifact.version.as_str())
                } else {
                    current.and_then(|install| install.version(artifact))
                };
                let pending = if v3 {
                    api3.map(|artifact| artifact.digest.as_str())
                } else {
                    current.and_then(Install::selected_digest)
                }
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
                    "ui":legacy_runtime(module.id()).panel_entry(v3, runtime.has_panel),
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
        let saved = self
            .registry
            .saved
            .lock()
            .map_err(|_| "module_unavailable")?;
        let installed: Vec<_> = saved
            .iter()
            .filter_map(|(&module, install)| {
                if install.has_v3() {
                    return None;
                }
                let running = self.registry.running(module);
                let artifact = running.runtime.as_ref().and_then(Runtime::artifact);
                let version = install.version(artifact)?;
                Some((module, version.to_owned()))
            })
            .collect();
        drop(saved);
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
        let selection = self.registry.running(module);
        let protocol = selection.protocol;
        let current = selection.runtime;
        let _team_writes = (module == Module::Team
            && matches!(action, Action::Disable | Action::Uninstall)
            && !matches!(current, Some(Runtime::V3(_))))
        .then(|| self.team_host_change())
        .transpose()?;
        if matches!(action, Action::Install | Action::Update)
            && self.protocol(protocol, updated.get(&module)) == Protocol::V3
        {
            return Err("module_busy".into());
        }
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
                        .and_then(Runtime::v2)
                        .map(|worker| worker.artifact().clone())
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
                        save_install(&self.packages, &self.registry, &updated, files)
                    })?;
                }
            }
        }
        if module == Module::Team
            && action == Action::Disable
            && let Some(Runtime::V3(active)) = &current
        {
            let mut files = emp_state::FileTransaction::new();
            save_install(&self.packages, &self.registry, &updated, &mut files)?;
            files.commit();
            *self.registry.saved.lock().expect("module settings") = updated;
            let drained = team_client::drain(active, &self.registry.probes);
            let _writes = self.team_host_change()?;
            self.retire(self.registry.clear(module, drained.err()));
            return drained.map_err(str::to_owned);
        }
        if module == Module::Gateway
            && updated.get(&module).is_some_and(|install| install.enabled)
            && let Some(error) = self.gateway_clients.load_error()
        {
            return Err(error.into());
        }
        if action == Action::Enable
            && protocol != Some(Protocol::V2)
            && let Some(host) = self.v3.as_ref()
            && let Some(install) = updated.get(&module)
            && let Some(artifact) = install.v3_artifact()
        {
            if let Some(Runtime::V3(active)) = &current {
                if team_client::dispatching(active) {
                    return Ok(());
                }
                self.retire(self.registry.clear(module, None));
            }
            match host.try_start(
                &self.packages,
                &self.registry,
                module.id(),
                artifact,
                Some(&updated),
            ) {
                Ok(()) => return Ok(()),
                Err(StartError::Host(error)) => return Err(error.to_string()),
                Err(StartError::Candidate(error))
                    if protocol == Some(Protocol::V3)
                        || install.start_candidates() == [None, None] =>
                {
                    return Err(error.into());
                }
                Err(_) => {}
            }
        }
        let (next, rolled_back_from) =
            if let Some(install) = updated.get(&module).filter(|install| install.enabled) {
                let [selected, previous] = install.start_candidates();
                let candidates = [selected, previous.filter(|_| action == Action::Enable)];
                let (worker, rolled_back_from) = legacy_runtime(module.id()).start_installed(
                    candidates,
                    current.as_ref().and_then(Runtime::v2),
                    |digest| self.packages.verified_path(module.id(), digest),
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
        self.retire(retired);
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
        let mut enabled = updated
            .iter()
            .filter(|(_, install)| install.enabled)
            .peekable();
        if enabled.peek().is_none() {
            return Ok(());
        }
        if enabled.any(|(_, install)| install.has_v3()) {
            return Err(UpdateError("module_update_api3_unsupported"));
        }
        for (&module, install) in updated.iter_mut().filter(|(_, install)| install.enabled) {
            if install.artifact.as_ref().is_some_and(|artifact| {
                self.packages
                    .verified_path(module.id(), &artifact.digest)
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

impl PendingModules {
    pub(crate) fn activate(
        self,
        startup: Startup,
        config: &Value,
        gateway_clients: Result<(GatewayClientsHandle, Option<bool>), AppError>,
        v3: Option<V3Host>,
    ) -> Result<Modules, AppError> {
        let Self { packages, installs } = self;
        let update = startup != Startup::Normal;
        let bundled_transition = startup == Startup::BundledUpdate;
        let gateway_error = gateway_clients
            .as_ref()
            .ok()
            .and_then(|(clients, _)| clients.load_error());
        let mut registry = ModuleRegistry::default();
        let mut changed =
            installs.as_ref().is_ok_and(|saved| saved.is_none()) || bundled_transition;
        let mut saved = match installs {
            Ok(saved) => saved.unwrap_or_default(),
            Err(error) if update => return Err(std::io::Error::other(error).into()),
            Err(error) => {
                registry.load_error = Some(error);
                Installs::new()
            }
        };
        if bundled_transition {
            let devices = gateway_clients
                .as_ref()
                .ok()
                .and_then(|(_, devices)| *devices);
            packages
                .bundled_transition(config, devices, &mut saved)
                .map_err(std::io::Error::other)?;
        }
        if let Some(host) = &v3 {
            assert!(registry.callbacks.set(host.callbacks()).is_ok());
        }
        *registry.saved.get_mut().expect("module settings") = saved.clone();
        let registry = Arc::new(registry);
        let mut save_error = None;
        for (&module, install) in saved.iter_mut().filter(|(_, install)| install.enabled) {
            let [selected, previous] = install.start_candidates();
            let require_selected = update && (!bundled_transition || selected.is_some());
            let api3 = install.v3_artifact();
            if let Some((host, artifact)) = v3.as_ref().zip(api3) {
                match host.try_start(&packages, &registry, module.id(), artifact, None) {
                    Ok(()) => continue,
                    Err(StartError::Host(error)) => return Err(error.into()),
                    Err(StartError::Candidate(error))
                        if !require_selected && selected.is_none() && previous.is_none() =>
                    {
                        registry.clear(module, Some(error));
                        continue;
                    }
                    Err(StartError::Candidate(_)) => {}
                }
            }
            let candidates = [selected, previous.filter(|_| !require_selected)];
            let (worker, rolled_back_from) =
                match legacy_runtime(module.id()).start_installed(candidates, None, |digest| {
                    packages.verified_path(module.id(), digest)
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
            if api3.is_none()
                && !bundled_transition
                && install.artifact.as_ref().map(|old| &old.digest) != Some(&artifact.digest)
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
        *registry.saved.lock().expect("module settings") = saved;
        let (gateway_clients, _) = gateway_clients?;
        let modules = Modules {
            registry,
            packages,
            gateway_clients,
            save_error,
            v3,
            changes: Mutex::new(()),
            team_writes: Mutex::new(()),
        };
        if let Some(error) = gateway_error {
            modules.mark_unavailable(Module::Gateway, error);
        }
        Ok(modules)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::{Action, Installs, Modules, Startup, UpdateManager, legacy_runtime};
    use super::{Module, Packages, json};
    #[cfg(unix)]
    use emp_updater::release::UpdateEndpoints;

    #[test]
    fn install_records_preserve_both_protocols_and_keep_their_artifacts() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let packages = Packages::new(root.to_owned());
        let legacy = "1".repeat(64);
        let current = "2".repeat(64);
        let previous = "3".repeat(64);
        let orphan = "4".repeat(64);
        let mut record = json!({"gateway":{"enabled":true,"versions":{},
            "artifact":{"digest":legacy,"version":"2.0.0"}}});
        std::fs::write(packages.settings_path(), record.to_string()).unwrap();
        let old = packages.load().unwrap().unwrap();
        assert!(old[&Module::Gateway].v3_artifact().is_none());
        assert_eq!(
            old[&Module::Gateway].selected_digest(),
            Some(legacy.as_str())
        );
        packages.save(&old).unwrap();
        assert_eq!(serde_json::to_value(&old).unwrap(), record);

        record["gateway"]["by_host_api"] = json!({"3":{
            "artifact":{"digest":current,"version":"3.1.0"},
            "previous":{"digest":previous,"version":"3.0.0"}
        }});
        std::fs::write(packages.settings_path(), record.to_string()).unwrap();
        let mut loaded = packages.load().unwrap().unwrap();
        let install = loaded.get_mut(&Module::Gateway).unwrap();
        install.enabled = false;
        record["gateway"]["enabled"] = json!(false);
        packages.save(&loaded).unwrap();
        let round_trip: serde_json::Value =
            serde_json::from_slice(&std::fs::read(packages.settings_path()).unwrap()).unwrap();
        assert_eq!(round_trip, record);

        let path = |digest| root.join(format!("gateway-{digest}{}", std::env::consts::EXE_SUFFIX));
        for digest in [&legacy, &current, &previous, &orphan] {
            std::fs::write(path(digest), digest.as_bytes()).unwrap();
        }
        packages
            .remove_unused(Module::Gateway, loaded.get(&Module::Gateway))
            .unwrap();
        for digest in [&legacy, &current, &previous] {
            assert_eq!(std::fs::read(path(digest)).unwrap(), digest.as_bytes());
        }
        assert!(!path(&orphan).exists());
    }

    #[cfg(unix)]
    fn gateway_fixture(root: &std::path::Path) -> (super::GatewayClientsHandle, Option<bool>) {
        let vault = emp_state::VaultStore::from_sources(None, &root.join("master.key")).unwrap();
        super::GatewayClientsHandle::open(root.join("gateway-clients.json"), &vault).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn v3_host_start_error_prevents_api2_fallback() {
        use sha2::{Digest, Sha256};
        use std::{ffi::OsStr, io::ErrorKind, os::unix::ffi::OsStrExt};

        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path().join(OsStr::from_bytes(b"modules-\xff"));
        std::fs::create_dir(&root).unwrap();
        let api2 = legacy_runtime(Module::Team.id()).team_artifact(&root, "0.10.1");
        let bytes = b"v3 candidate";
        let digest = format!("{:x}", Sha256::digest(bytes));
        std::fs::write(root.join(format!("team-{digest}")), bytes).unwrap();
        let saved: Installs = serde_json::from_value(json!({
            "team": {"enabled":true,"versions":{},"artifact":{"digest":api2,"version":"0.10.1"},
                "by_host_api":{"3":{"artifact":{"digest":digest,"version":"3.1.0"}}}}
        }))
        .unwrap();
        Packages::new(root.clone()).save(&saved).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let host = super::V3Host::new(runtime.handle().clone(), 0, 1.try_into().unwrap(), 32);
        let result = Modules::open(root).activate(
            Startup::Normal,
            &json!({}),
            Ok(gateway_fixture(fixture.path())),
            Some(host),
        );
        assert!(
            matches!(result, Err(super::AppError::Io(error)) if error.kind() == ErrorKind::InvalidInput)
        );
    }

    #[cfg(unix)]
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
        let modules = Modules::open(root.to_owned())
            .activate(Startup::Normal, &json!({}), Ok(gateway_fixture(root)), None)
            .unwrap();
        assert!(modules.registry.running(Module::Team).runtime.is_some());
        assert!(modules.registry.get("team").is_none());
        assert!(modules.registry.hooks().0.is_empty());
    }

    #[cfg(unix)]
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
        let modules = Modules::open(root.to_owned())
            .activate(Startup::Normal, &json!({}), Ok(gateway_fixture(root)), None)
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
                modules.packages.verified_path(Module::Team.id(), digest)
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
