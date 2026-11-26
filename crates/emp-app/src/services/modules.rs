mod packages;

use crate::modules::{
    legacy_runtime,
    registry::{ModuleRegistry, Runtime, Transition},
};
use emp_modules::Module;
use emp_updater::{manager::UpdateManager, release::module_version as module_version_rank};
pub(crate) use packages::Artifact;
use packages::{Install, Installs, Packages};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Mutex};

const MODULE_UPDATE_ROLLED_BACK: &str = "module_update_rolled_back";

pub(crate) struct Modules {
    pub(crate) registry: ModuleRegistry,
    packages: Packages,
    saved: Mutex<Installs>,
    pub(crate) registry_error: Option<&'static str>,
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
        has_gateway_devices: Option<bool>,
    ) -> Result<Self, String> {
        let update = startup != Startup::Normal;
        let mut modules = Self {
            registry: ModuleRegistry::default(),
            packages: Packages::new(root),
            saved: Mutex::new(Installs::new()),
            registry_error: None,
            changes: Mutex::new(()),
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
            let (worker, rolled_back_from) =
                match legacy_runtime(module.id()).start_installed(candidates, None, |digest| {
                    modules.packages.verified_path(module, digest)
                }) {
                    Ok(started) => started,
                    Err(error) if require_selected => return Err(error.into()),
                    Err(error) => {
                        modules.mark_unavailable(module, error);
                        continue;
                    }
                };
            let artifact = worker.artifact();
            if !bundled_transition
                && install.artifact.as_ref().map(|old| &old.digest) != Some(&artifact.digest)
            {
                install.artifact = Some(artifact.clone());
                install.previous = None;
                changed = true;
            }
            modules
                .registry
                .transition(
                    module.id(),
                    Transition::ConfigureV2 {
                        next: Some(worker),
                        action: Action::Enable,
                        rollback: rolled_back_from,
                    },
                    || Ok(()),
                )
                .map_err(|(error, _candidate)| error)?;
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
        for module in Module::ALL {
            let _ = self
                .registry
                .transition(module.id(), Transition::Stop, || Ok(()));
        }
    }

    pub(crate) fn mark_unavailable(&self, module: Module, error: &'static str) {
        let _ = self
            .registry
            .transition(module.id(), Transition::Unavailable(error), || Ok(()));
    }

    pub(crate) fn status(&self) -> Vec<Value> {
        for module in Module::ALL {
            self.registry.running(module);
        }
        let (saved, running) = {
            let saved = self.saved.lock().expect("module settings");
            (saved.clone(), self.registry.official_snapshot())
        };
        Module::ALL
            .into_iter()
            .zip(running)
            .map(|(module, runtime)| {
                let current = saved.get(&module);
                let enabled = current.is_some_and(|install| install.enabled);
                let running = &runtime.runtime;
                let artifact = running.as_ref().and_then(Runtime::artifact);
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
                    "ui":legacy_runtime(module.id()).panel_entry(running),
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
        before_uninstall: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if let Some(error) = self.registry_error {
            return Err(error.into());
        }
        let _change = self.changes.lock().map_err(|_| "module_unavailable")?;
        let mut updated = self.saved.lock().map_err(|_| "module_unavailable")?.clone();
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
                before_uninstall()?;
                updated.remove(&module);
            }
        }
        let (next, rolled_back_from) =
            if let Some(install) = updated.get(&module).filter(|install| install.enabled) {
                if self.registry.snapshot(module).error == Some("invalid_gateway_clients") {
                    return Err("invalid_gateway_clients".into());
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
        let result = self.commit_install(
            module,
            updated,
            Transition::ConfigureV2 {
                next,
                action,
                rollback: rolled_back_from,
            },
        );
        match result {
            Ok(retired) => drop(retired),
            Err((error, candidate)) => {
                drop(_change);
                drop(candidate);
                return Err(error.into());
            }
        }
        if matches!(action, Action::Install | Action::Update | Action::Uninstall) {
            let saved = self.saved.lock().map_err(|_| "module_unavailable")?;
            self.packages.remove_unused(module, saved.get(&module))?;
        }
        Ok(())
    }

    fn commit_install<'a>(
        &self,
        module: Module,
        updated: Installs,
        change: Transition<'a>,
    ) -> Result<Option<Runtime>, (&'static str, Transition<'a>)> {
        let Ok(mut saved) = self.saved.lock() else {
            return Err(("module_unavailable", change));
        };
        self.registry.transition(module.id(), change, || {
            self.packages.save(&updated)?;
            *saved = updated;
            Ok(())
        })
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
        let modules = Modules::open(root.to_owned(), Startup::Normal, &json!({}), None).unwrap();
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

        let next_digest = legacy_runtime(Module::Team.id()).team_artifact(root, "0.10.3");
        let (next, _) = legacy_runtime(Module::Team.id())
            .start_installed([Some(&next_digest), None], None, |digest| {
                modules.packages.verified_path(Module::Team, digest)
            })
            .unwrap();
        let mut updated = modules.saved.lock().unwrap().clone();
        updated.get_mut(&Module::Team).unwrap().artifact = Some(next.artifact().clone());
        drop(next);
        modules.packages.save(&updated).unwrap();
        *modules.saved.lock().unwrap() = updated;

        let pending = team_status();
        assert_eq!(pending["active_revision"], previous, "{pending}");
        assert_eq!(pending["restart_required"], true, "{pending}");
        assert!(pending["error"].is_null(), "{pending}");
    }
    #[test]
    fn busy_aero_update_releases_status_reads_before_candidate_exit() {
        use crate::{
            lifecycle::ServerHandle,
            modules::registry::Transition,
            server::http::tests::{
                assert_wire, install_worker_fixture, json_body, json_request, request,
            },
            tests::{OneShotUpstream, wait_for},
        };
        use emp_test_support::{Deadline, test_timeout};
        use std::{io::Write, os::unix::fs::OpenOptionsExt, time::Duration};

        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let (arrived, accepted) = tokio::sync::oneshot::channel();
        let mut arrived = Some(arrived);
        let (finish_request, resume_request) = tokio::sync::oneshot::channel();
        let mut resume_request = Some(resume_request);
        let upstream = OneShotUpstream::serve(1, move |stream| {
            let _ = arrived.take().unwrap().send(());
            if resume_request.take().unwrap().blocking_recv().is_ok() {
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
            }
        });
        let finish_request = finish_request;
        let started = json!({"value":{"endpoint":upstream.base_url()}});
        let old = install_worker_fixture(
            root,
            Module::Aero,
            "old panel",
            &format!("while read -r line; do printf '%s\\n' '{started}'; done"),
        );
        let server = ServerHandle::start_for_test(
            [127, 0, 0, 1].into(),
            &root.join("config.json"),
            root.join("auth.json"),
        )
        .unwrap();
        let state = &server.state;
        state.backend.configuration.test_config().lock().unwrap()["aero_profiles"] = json!([{
            "name":"fixture", "route_names":[], "planner":{"model":"demo/model"}, "executor":{"model":"demo/model"}
        }]);
        let address = server.local_addr();
        let session = format!("X-EMP-Session: {}", server.session_token());
        let inference = json_request(
            address.port(),
            "/v1/responses",
            &[&session, "session_id: fixture"],
            br#"{"model":"aero/fixture","input":"fixture"}"#,
        );
        let status = request(address.port(), "GET", "/api/modules", &[&session], b"");

        let gate = root.join("exit");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&gate)
                .status()
                .unwrap()
                .success()
        );
        let staged = root.join("candidate");
        let next = install_worker_fixture(
            &staged,
            Module::Aero,
            "candidate panel",
            &format!(
                "while read -r line; do :; done\nread -r release < '{}'",
                gate.display()
            ),
        );
        let (candidate, _) = legacy_runtime(Module::Aero.id())
            .start_installed([Some(&next), None], None, |digest| {
                Ok(staged.join("state/modules").join(format!("aero-{digest}")))
            })
            .unwrap();
        let modules = state.backend.modules.clone();
        let mut updated = modules.saved.lock().unwrap().clone();
        updated.get_mut(&Module::Aero).unwrap().artifact = Some(candidate.artifact().clone());

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let in_flight =
                    tokio::spawn(async move { assert_wire(address, &inference, false, 200).await });
                tokio::time::timeout(test_timeout(Duration::from_secs(5)).duration(), accepted)
                    .await
                    .unwrap()
                    .unwrap();
                let rejected = tokio::task::spawn_blocking(move || {
                    let change = Transition::ConfigureV2 {
                        next: Some(candidate),
                        action: Action::Update,
                        rollback: None,
                    };
                    match modules.commit_install(Module::Aero, updated, change) {
                        Err((error, _candidate)) => error,
                        Ok(_) => panic!("busy Aero update unexpectedly committed"),
                    }
                });

                let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
                let mut exit = None;
                wait_for(&deadline, || {
                    exit = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(&gate)
                        .ok();
                    exit.is_some()
                });
                let exit = exit.as_mut().unwrap();
                let response = json_body(&assert_wire(address, &status, false, 200).await);
                let aero = response["modules"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["id"] == "aero")
                    .unwrap();
                assert_eq!(aero["active_revision"], old);
                assert!(
                    !rejected.is_finished(),
                    "status waited for the rejected Aero worker"
                );
                exit.write_all(b"exit\n").unwrap();
                assert_eq!(rejected.await.unwrap(), "module_busy");
                finish_request.send(()).unwrap();
                in_flight.await.unwrap();
            });
        server.shutdown().unwrap();
    }
}
