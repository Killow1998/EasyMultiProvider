mod aero_migration;
mod packages;
mod v3;

pub(crate) use v3::V3Host;

use crate::error::AppError;
use crate::modules::{
    GatewayClientsHandle, host, module_policy,
    registry::{ActiveModule, Claim, ModuleRegistry, Selection},
    team_client,
};
use crate::services::configuration::{CommittedChange, after_commit};
use emp_modules::Module;
use emp_modules::{
    handshake::required_capabilities,
    manifest::{ApiRequirement, HostApi},
};
use emp_state::{
    FileTransaction, MAX_TRANSACTION_FILE_BYTES,
    filesystem::{open_regular, read_to_limit},
};
use emp_updater::manager::{PreparedModules, UpdateManager};
use emp_updater::release::{Compatibility, CoreRelease, ModuleDownload, ModuleQuery};
use emp_updater::worker::{ModulePreparation, PreparedModule, StartupPlan};
pub(crate) use packages::{Artifact, Installs};
use packages::{Install, Packages};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use v3::StartError;

const MODULE_UPDATE_ROLLED_BACK: &str = "module_update_rolled_back";
/// An enabled module without an API3 package is paused until the API3 package downloads.
const MODULE_MIGRATION_PENDING: &str = "module_migration_pending";

pub(crate) type SaveUninstall<'a> =
    &'a mut dyn FnMut(&mut FileTransaction) -> Result<(), &'static str>;

struct Probe<'a> {
    modules: &'a Modules,
    module: Module,
    owner: Claim<'a>,
    original: Option<Install>,
    current: Selection,
}

pub(crate) struct Modules {
    pub(crate) registry: Arc<ModuleRegistry>,
    v3: V3Host,
    packages: Packages,
    pub(crate) gateway_clients: GatewayClientsHandle,
    save_error: OnceLock<&'static str>,
    save_on_recovery: bool,
    recovered: AtomicBool,
    pending_installs: Mutex<Option<InstallBaseline>>,
    team_writes: Mutex<()>,
}

struct InstallBaseline {
    installs: Installs,
    files: FileTransaction,
    pending: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Startup {
    Normal,
    BundledUpdate,
    PreparedUpdate,
    PlannedUpdate,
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

fn check_aero_state(directory: &std::path::Path) -> Result<(), StartError> {
    const UNAVAILABLE: &str = "aero_runtime_unavailable";
    check_aero_database(directory)
        .map_err(|error| StartError::state(error, UNAVAILABLE, UNAVAILABLE))
}

fn check_aero_database(directory: &std::path::Path) -> std::io::Result<()> {
    use std::{fs, io};
    let path = directory.join("sessions.sqlite3");
    let metadata = match fs::metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    if !metadata.is_file() {
        return Err(io::Error::other("Aero database is not a file"));
    }
    let mut uri = url::Url::from_file_path(std::path::absolute(path)?)
        .map_err(|()| io::Error::from(io::ErrorKind::InvalidInput))?;
    uri.set_query(Some("immutable=1"));
    let db = rusqlite::Connection::open_with_flags(
        uri.as_str(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(aero_database_error)?;
    check_aero_queries(|sql| db.prepare(sql).map(drop))
}

fn check_aero_queries(
    mut prepare: impl FnMut(&str) -> rusqlite::Result<()>,
) -> std::io::Result<()> {
    [
        "SELECT state FROM sessions WHERE id = ?",
        "INSERT INTO sessions VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET state = excluded.state",
    ]
    .into_iter()
    .try_for_each(&mut prepare)
    .map_err(aero_database_error)
}

fn aero_database_error(error: rusqlite::Error) -> std::io::Error {
    use rusqlite::ffi::{SQLITE_CORRUPT, SQLITE_ERROR, SQLITE_NOTADB};
    use std::io::{Error, ErrorKind};
    let primary_code = match &error {
        rusqlite::Error::SqliteFailure(error, _) | rusqlite::Error::SqlInputError { error, .. } => {
            Some(error.extended_code & 0xff)
        }
        _ => None,
    };
    let kind = match primary_code {
        Some(SQLITE_ERROR | SQLITE_CORRUPT | SQLITE_NOTADB) => ErrorKind::InvalidData,
        _ => ErrorKind::Other,
    };
    Error::new(kind, error)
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
        self.registry.load_error.or(self.save_error.get().copied())
    }

    pub(crate) fn stop(&self) {
        let _changes = self.registry.claim_all();
        if let Some(active) = self.registry.get(host::TEAM) {
            let _ = team_client::drain(&active, &self.registry.probes);
        }
        for module in Module::ALL {
            let retired = {
                let _writes = (module == Module::Team).then(|| self.team_host_change());
                self.registry.clear(module, None)
            };
            self.retire(retired, "shutdown");
        }
    }

    pub(crate) fn mark_unavailable(&self, module: Module, error: &'static str) {
        self.retire(self.registry.clear(module, Some(error)), "unavailable");
    }

    fn retire(&self, retired: Option<Arc<ActiveModule>>, reason: &'static str) {
        if let Some(active) = retired
            && let Some(process) = active.take_process()
        {
            let _ = self.v3.runtime.block_on(process.retire(&active.id, reason));
        }
    }

    pub(crate) fn status(&self) -> Vec<Value> {
        let (saved, running) = self.registry.official_snapshot();
        Module::ALL
            .into_iter()
            .zip(running)
            .map(|(module, runtime)| {
                let current = saved.get(&module);
                let enabled = current.is_some_and(|install| install.enabled);
                let artifact = runtime.artifact.as_ref();
                let query = current.map(|install| self.release_query(module, install, artifact));
                let selected = current
                    .and_then(|install| install.v3_candidates().next())
                    .map(|candidate| (candidate.digest.as_str(), candidate.version.as_str()));
                let installed_version = artifact
                    .map(|artifact| artifact.version.as_str())
                    .or_else(|| selected.map(|(_, version)| version))
                    .or_else(|| current.and_then(|install| install.version(None)));
                let pending = selected
                    .map(|(digest, _)| digest)
                    .filter(|digest| artifact.is_some_and(|artifact| *digest != artifact.digest));
                self.registry.probes.before_module_status();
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
                    .or(query
                        .as_ref()
                        .is_some_and(|query| query.repair_api3)
                        .then_some("module_artifact_missing"))
                    .or(runtime.error)
                    .or(rolled_back.then_some(MODULE_UPDATE_ROLLED_BACK));
                json!({
                    "id":module,
                    "ui":runtime.ui,
                    "installed_version":installed_version,
                    "api3_version":query.and_then(|query| query.api3_version),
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
        let saved = self.registry.installs().clone();
        let queries: Vec<_> = saved
            .iter()
            .map(|(&module, install)| {
                let running = self.registry.running(module).runtime;
                let artifact = running.as_ref().and_then(|active| active.artifact());
                self.release_query(module, install, artifact)
            })
            .collect();
        let offers = updater
            .official_module_releases(
                &queries,
                ModuleDownload::Update(None),
                self.packages.compatible(),
            )
            .map_err(|error| error.to_string())?;
        Ok(saved
            .into_keys()
            .zip(offers)
            .filter_map(|(module, offer)| {
                let offer = offer.ok()?;
                Some(json!({
                    "id":module,
                    "current_version":offer.current_version,
                    "latest_version":offer.release.version,
                    "release_notes":offer.release.notes,
                    "revision":offer.release.revision(),
                }))
            })
            .collect())
    }

    pub(crate) fn migrate(&self, state: &Arc<crate::app::ServerState>, pending: &[String]) {
        if self.registry_error().is_some() {
            return;
        }
        let candidates = self
            .registry
            .installs()
            .iter()
            .filter(|(module, install)| {
                install.enabled
                    && (install.legacy_only()
                        || {
                            let running = self.registry.running(**module).runtime;
                            let artifact = running.as_ref().and_then(|active| active.artifact());
                            self.packages.needs_v3_repair(**module, install, artifact)
                        }
                        || pending.iter().any(|id| id == module.id()))
            })
            .map(|(&module, install)| (module, install.clone()))
            .collect();
        let updates = state.lifecycle.updates();
        let stopping = Arc::clone(state);
        updates.manager.migrate_modules(
            candidates,
            move |delay, operation| stopping.backend.transport.runtime.block_on(async {
                tokio::select! {
                    biased;
                    () = stopping.wait_for_shutdown() => true,
                    () = operation => false,
                    () = async { tokio::time::sleep(delay.unwrap()).await }, if delay.is_some() => false,
                }
            }),
            |updater, (module, install)| {
                if self.registry.installs().get(module) != Some(install) {
                    return Ok(None);
                }
                let minimum = install.v3_candidates().next().map(|artifact| artifact.version.clone());
                updater
                    .migration_release(module.id(), minimum, self.packages.compatible())?
                    .map(|release| self.packages.stage(*module, updater, release, true))
                    .transpose()
            },
            |(module, install), artifact| {
                let Some(_permit) = updates.enter() else {
                    return Ok(Some(artifact));
                };
                let probe = match self.probe(*module) {
                    Err("module_busy") => return Ok(Some(artifact)),
                    result => result?,
                };
                if probe.original.as_ref() != Some(install) || probe.current.api3 {
                    return Ok(None);
                }
                if self.packages.preparing.lock().unwrap().upgrade().is_some() {
                    return Ok(Some(artifact));
                }
                let result = probe.run(Some(install.clone()), None, Some(artifact), None);
                if *module == Module::Team {
                    self.team_usage_ready();
                }
                result.map_err(|error| error.into_io().to_string())?;
                drop(probe);
                let _ = after_commit(state, CommittedChange::Module(*module));
                Ok(None)
            },
        );
    }

    fn release_query(
        &self,
        module: Module,
        install: &Install,
        serving: Option<&Artifact>,
    ) -> ModuleQuery {
        let repair_api3 = self.packages.needs_v3_repair(module, install, serving);
        ModuleQuery {
            id: module.id(),
            api3_version: serving
                .or_else(|| install.v3_candidates().next())
                .map(|artifact| artifact.version.clone()),
            legacy_version: install.version(None).map(str::to_owned),
            repair_api3,
        }
    }

    fn probe(&self, module: Module) -> Result<Probe<'_>, &'static str> {
        let owner = self.registry.claim(module.id())?;
        let original = self.registry.installs().get(&module).cloned();
        Ok(Probe {
            modules: self,
            module,
            owner,
            original,
            current: self.registry.running(module),
        })
    }

    pub(crate) fn team_recovered(&self) -> bool {
        self.recovered.load(Ordering::Acquire)
    }

    pub(crate) fn team_usage_ready(&self) {
        if self.team_recovered()
            && let Some(team) = self.registry.get(host::TEAM)
        {
            host::usage_ready(&team);
        }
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
        let probe = self.probe(module)?;
        let mut updated = probe.original.clone();
        let download = |install: &Install, download| -> Result<Artifact, String> {
            let artifact = probe
                .current
                .runtime
                .as_ref()
                .and_then(|active| active.artifact());
            let query = self.release_query(module, install, artifact);
            let release = updater
                .select_module(&query, download, self.packages.compatible())
                .map_err(|error| error.to_string())?;
            self.packages.stage(module, updater, release, false)
        };
        let downloaded = match action {
            Action::Install | Action::Update => {
                if action == Action::Update && updated.is_none() {
                    return Err("module_not_installed".into());
                }
                let install = updated.get_or_insert_with(Install::enabled);
                Some(download(
                    install,
                    if action == Action::Update || expected_revision.is_some() {
                        ModuleDownload::Update(expected_revision)
                    } else {
                        ModuleDownload::Install
                    },
                )?)
            }
            Action::Enable | Action::Disable => {
                let install = updated.as_mut().ok_or("module_not_installed")?;
                install.enabled = action == Action::Enable;
                let enabling_a_package_core_cannot_run = install.enabled && !install.has_v3();
                enabling_a_package_core_cannot_run
                    .then(|| download(install, ModuleDownload::Install))
                    .transpose()?
            }
            Action::Uninstall => {
                if updated.as_ref().ok_or("module_not_installed")?.enabled
                    || probe.current.runtime.is_some()
                {
                    return Err("module_disable_before_uninstall".into());
                }
                updated = None;
                None
            }
        };
        let state = self
            .registry
            .host_state
            .get()
            .and_then(std::sync::Weak::upgrade);
        let result = if module == Module::Team && action == Action::Uninstall {
            let drain = probe.drain()?;
            let _writes = self.team_host_change()?;
            let mut committed = None;
            finish_uninstall(&mut |files| {
                let saved = self.registry.installs();
                let merged = probe.merge(&saved, None);
                let result = probe.write(&merged, files);
                committed = Some((saved, merged));
                result
            })?;
            let (mut saved, merged) = committed.expect("Team installation transaction");
            *saved = merged;
            if let Some(drain) = drain {
                drain.finish();
            }
            Ok(())
        } else {
            probe
                .run(updated, None, downloaded, None)
                .map_err(|error| error.into_io().to_string())
        };
        if module == Module::Team {
            self.team_usage_ready();
        }
        result?;
        if matches!(action, Action::Install | Action::Update | Action::Uninstall)
            && let Err(error) = self.packages.remove_unused(
                module,
                self.registry.installs().get(&module),
                self.registry
                    .running(module)
                    .runtime
                    .as_ref()
                    .and_then(|active| active.artifact()),
            )
        {
            if action != Action::Uninstall {
                return Err(error.into());
            }
            if let Some(state) = state {
                state.backend.diagnostics.journal.event(
                    "warning",
                    "module_artifact_cleanup_failed",
                    &json!({"module":module,"error":error}),
                );
            }
        }
        Ok(())
    }

    pub(crate) fn prepare_update(
        self: &Arc<Self>,
        updater: &UpdateManager,
        release: &CoreRelease,
    ) -> emp_updater::Result<PreparedModules> {
        use emp_updater::UpdateError;
        if let Some(error) = self.registry_error() {
            return Err(UpdateError(error));
        }
        let target = release
            .compatibility::<ApiRequirement, HostApi>()
            .map_err(|error| updater.module_preparation_error(error.0))?;
        let apis = target.core_host_apis.as_deref().unwrap_or_default();
        if apis.is_empty() {
            return Err(updater.module_preparation_error("invalid_release"));
        }
        let _changes = self.registry.claim_all();
        let original = self.registry.installs().clone();
        let mut plan = ModulePreparation::default();
        let mut repairs = Vec::new();
        let mut require = |module: Module, artifact: Artifact| {
            plan.required.push(PreparedModule {
                id: module.id().into(),
                host_api: 3,
                version: artifact.version,
                digest: artifact.digest,
            });
        };
        for (&module, install) in original.iter().filter(|(_, install)| install.enabled) {
            if !apis.iter().any(|api| api.major == 3) {
                return Err(updater
                    .module_preparation_error(&format!("{}: incompatible_module", module.id())));
            }
            if install.legacy_only() {
                plan.pending_restore.push(module.id().into());
                continue;
            }
            let running = self.registry.running(module).runtime;
            let serving = running.as_ref().and_then(|active| active.artifact());
            if let Some(artifact) = self.reusable_module(&target, module, install, serving) {
                require(module, artifact);
            } else {
                repairs.push((module, self.release_query(module, install, serving)));
            }
        }
        if !repairs.is_empty() {
            let (modules, queries): (Vec<_>, Vec<_>) = repairs.into_iter().unzip();
            let compatible = self.packages.compatible();
            let offers = updater
                .official_module_releases(&queries, ModuleDownload::CorePreflight, |record| {
                    compatible(record)
                        && apis.iter().any(|api| record.host_api.accepts(*api))
                        && target
                            .core_required_capabilities
                            .as_ref()
                            .and_then(|all| all.get(&record.id))
                            .is_none_or(|required| {
                                required.iter().all(|(name, version)| {
                                    record.capabilities.get(name) == Some(version)
                                })
                            })
                })
                .map_err(|error| {
                    let ids = queries
                        .iter()
                        .map(|query| query.id)
                        .collect::<Vec<_>>()
                        .join(", ");
                    updater.core_release_error(error, &ids)
                })?;
            for (module, offer) in modules.into_iter().zip(offers) {
                let artifact = offer
                    .map_err(|error| error.to_string())
                    .and_then(|offer| self.packages.stage(module, updater, offer.release, true))
                    .and_then(|artifact| self.probe_update(module, &artifact))
                    .map_err(|error| {
                        updater.module_preparation_error(&format!("{}: {error}", module.id()))
                    })?;
                require(module, artifact);
            }
        }
        let plan = Arc::new(plan);
        *self.packages.preparing.lock().unwrap() = Arc::downgrade(&plan);
        let modules = Arc::clone(self);
        let updater = updater.clone();
        Ok(PreparedModules {
            plan: Arc::clone(&plan),
            handoff: Box::new(move |start_worker| {
                let _changes = modules.registry.claim_all();
                if *modules.registry.installs() != original {
                    return Err(updater.module_preparation_error("module_install_changed"));
                }
                for item in &plan.required {
                    modules
                        .packages
                        .verified_path(&item.id, &item.digest)
                        .map_err(|error| {
                            updater.module_preparation_error(&format!("{}: {error}", item.id))
                        })?;
                }
                start_worker()
            }),
        })
    }

    fn reusable_module(
        &self,
        target: &Compatibility<ApiRequirement, HostApi>,
        module: Module,
        install: &Install,
        serving: Option<&Artifact>,
    ) -> Option<Artifact> {
        let id = module.id();
        let requirements = target
            .core_required_capabilities
            .as_ref()
            .and_then(|all| all.get(id));
        if requirements.is_some_and(|required| {
            required
                .iter()
                .any(|(name, version)| !required_capabilities(id).contains(&(name, *version)))
        }) {
            return None;
        }
        if let Some(artifact) = serving
            && self.packages.verified_path(id, &artifact.digest).is_ok()
        {
            return Some(artifact.clone());
        }
        install
            .v3_candidates()
            .filter(|artifact| {
                !self
                    .packages
                    .rejected_v3
                    .contains(id, &artifact.version, &artifact.digest)
            })
            .find_map(|artifact| self.probe_update(module, artifact).ok())
    }

    fn probe_update(&self, module: Module, artifact: &Artifact) -> Result<Artifact, String> {
        let id = module.id();
        let path = self.packages.verified_path(id, &artifact.digest)?;
        let prepared = self.v3.prepare(self, module, artifact, path, false);
        if let Err(StartError::Candidate(reason)) = prepared {
            self.packages
                .rejected_v3
                .record(id, &artifact.version, &artifact.digest, reason);
        }
        Ok(prepared.map_err(|error| error.code())?.artifact.clone())
    }
}

type Publish<'a> = Box<dyn FnOnce(&Probe<'a>) -> Result<(), StartError> + 'a>;

#[derive(Default)]
struct Deployment<'a> {
    install: Option<Install>,
    publish: Option<Publish<'a>>,
    running: Option<Box<dyn FnOnce() -> bool>>,
}

fn install_bytes(path: &Path) -> io::Result<Option<Vec<u8>>> {
    open_regular(path)?
        .map(|(mut file, _)| read_to_limit(&mut file, MAX_TRANSACTION_FILE_BYTES))
        .transpose()
}

impl<'a> Probe<'a> {
    fn merge(&self, saved: &Installs, updated: Option<Install>) -> Installs {
        let mut saved = saved.clone();
        if let Some(install) = updated {
            saved.insert(self.module, install);
        } else {
            saved.remove(&self.module);
        }
        saved
    }

    fn write(&self, saved: &Installs, files: &mut FileTransaction) -> Result<(), &'static str> {
        let modules = self.modules;
        files
            .remember(&modules.packages.settings_path())
            .map_err(|_| "module_directory_unavailable")?;
        modules
            .registry
            .probes
            .save_install(|| modules.packages.save(saved))
    }

    fn activate(
        &self,
        updated: Option<Install>,
        activate: impl FnOnce() -> Result<(), StartError>,
    ) -> Result<(), StartError> {
        let modules = self.modules;
        let error = |error| StartError::Host(io::Error::other(error));
        {
            let mut saved = modules.registry.installs();
            let mut pending = modules.pending_installs.lock().unwrap();
            let merged = self.merge(&saved, updated);
            let mut files = FileTransaction::new();
            let path = modules.packages.settings_path();
            let original_bytes = install_bytes(&path);
            if let Err(write_error) = self.write(&merged, &mut files) {
                if files.rollback().is_err()
                    && !matches!((original_bytes, install_bytes(&path)),
                        (Ok(original), Ok(current)) if original == current)
                {
                    return Err(error("module_install_rollback_failed"));
                }
                return Err(StartError::InstallUnchanged(io::Error::other(write_error)));
            }
            let original = std::mem::replace(&mut *saved, merged);
            if let Some(baseline) = &mut *pending {
                baseline.pending += 1;
                files.commit();
            } else {
                *pending = Some(InstallBaseline {
                    installs: original,
                    files,
                    pending: 1,
                });
            }
        }
        let result = activate();
        let mut saved = modules.registry.installs();
        let mut pending = modules.pending_installs.lock().unwrap();
        let baseline = pending.as_mut().unwrap();
        baseline.pending -= 1;
        let reverted = result
            .is_err()
            .then(|| self.merge(&saved, self.original.clone()));
        let next = reverted.as_ref().unwrap_or(&saved);
        let restored = if baseline.pending == 0 && *next == baseline.installs {
            baseline
                .files
                .rollback()
                .map_err(|_| "module_install_rollback_failed")
        } else if reverted.is_some() {
            modules
                .packages
                .save(next)
                .map_err(|_| "module_install_rollback_failed")
        } else {
            Ok(())
        };
        if baseline.pending == 0 {
            baseline.files.commit();
            *pending = None;
        }
        restored.map_err(error)?;
        if let Some(reverted) = reverted {
            *saved = reverted;
        }
        result
    }

    fn drain(&self) -> Result<Option<crate::modules::registry::Drain<'_>>, &'static str> {
        let Some(drain) = self.owner.pause() else {
            return Ok(None);
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let registry = &self.modules.registry;
        if self.module == Module::Team {
            registry.probes.team_draining();
        }
        drain.wait(deadline)?;
        if self.module == Module::Team {
            registry.probes.finish_team_drain()?;
        }
        if self.module == Module::Aero
            && let Some(active) = &self.current.runtime
        {
            use emp_modules::peer::CallError;
            let remaining = deadline.saturating_duration_since(Instant::now());
            match active.connection.call(
                emp_modules::handshake::AERO_DRAIN,
                json!(remaining.as_millis()),
                remaining,
            ) {
                Ok(Value::Bool(false)) => return Err("module_busy"),
                Ok(Value::Bool(true))
                | Err(CallError::Disconnected | CallError::RequestNotSent) => {}
                Err(CallError::TimedOut) => return Err("module_busy"),
                _ => return Err("module_unavailable"),
            }
        }
        Ok(Some(drain))
    }

    fn deploy(
        &self,
        updated: Option<Install>,
        startup: Option<Startup>,
        replacing: bool,
        pending: Option<&mut Deployment<'a>>,
        publish: impl FnOnce(&Self) -> Result<(), StartError> + 'a,
    ) -> Result<(), StartError> {
        if let Some(pending) = pending {
            if startup != Some(Startup::Normal) && updated != self.original {
                pending.install.clone_from(&updated);
            }
            pending.publish = Some(Box::new(move |probe| {
                probe.deploy(updated, None, replacing, None, publish)
            }));
            return Ok(());
        }
        let modules = self.modules;
        let drain = replacing
            .then(|| self.drain())
            .transpose()
            .map_err(StartError::change)?
            .flatten();
        let reason = if updated.as_ref().is_some_and(|install| install.enabled) {
            "replaced"
        } else {
            "disabled"
        };
        if startup.is_none() && updated != self.original {
            self.activate(updated, || publish(self))?;
        } else {
            let published = publish(self);
            let installed = matches!(published, Ok(()) | Err(StartError::PrivateState(_)));
            if installed && updated != self.original {
                let mut saved = modules.registry.installs();
                *saved = self.merge(&saved, updated);
            }
            published?;
        }
        if let Some(drain) = drain {
            drain.finish();
        }
        if replacing {
            modules.retire(self.current.runtime.clone(), reason);
        }
        Ok(())
    }

    fn check_private_state(&self) -> Result<(), StartError> {
        let modules = self.modules;
        match self.module {
            Module::Gateway => modules
                .gateway_clients
                .load_error()
                .map_or(Ok(()), |error| Err(StartError::PrivateState(error))),
            Module::Team => {
                if let Some(state) = modules
                    .registry
                    .host_state
                    .get()
                    .and_then(std::sync::Weak::upgrade)
                {
                    let unavailable = "workspace_local_storage_unavailable";
                    module_policy(&state)
                        .prepare_team()
                        .map_err(|error| StartError::state(error, unavailable, unavailable))?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn run(
        &self,
        updated: Option<Install>,
        startup: Option<Startup>,
        downloaded: Option<Artifact>,
        mut pending: Option<&mut Deployment<'a>>,
    ) -> Result<(), StartError> {
        let deferred = pending.is_some();
        let modules = self.modules;
        let packages = &modules.packages;
        let id = self.module.id();
        let enabled = updated.as_ref().filter(|install| install.enabled);
        let serving = self
            .current
            .runtime
            .as_ref()
            .and_then(|active| active.artifact());
        let mut candidate_error = None;
        let host = &modules.v3;
        let recorded = enabled
            .into_iter()
            .filter(|_| downloaded.is_none())
            .flat_map(Install::v3_candidates);
        let offered = downloaded.as_ref();
        let mut candidates = offered.into_iter().chain(recorded).peekable();
        let selected = candidates.peek().map(|artifact| artifact.digest.as_str());
        for artifact in candidates {
            let digest = artifact.digest.as_str();
            if serving.is_some_and(|artifact| {
                artifact.digest == digest
                    && offered.is_none_or(|staged| staged.version == artifact.version)
            }) && self.current.runtime.as_ref().is_some_and(|active| {
                !*active.disconnected.borrow() && team_client::dispatching(active)
            }) {
                return Ok(());
            }
            let path = match packages.verified_path(id, digest) {
                Ok(path) => path,
                Err(error) if offered.is_some() => {
                    return Err(StartError::Candidate(error));
                }
                Err(error) => {
                    candidate_error.get_or_insert(error);
                    continue;
                }
            };
            let aero_snapshot = if self.module == Module::Aero && enabled.is_some() {
                self.aero_migration_snapshot()
            } else {
                None
            };
            let deployment = host
                .prepare(modules, self.module, artifact, path, offered.is_none())
                .and_then(|candidate| {
                    let mut next = updated.clone();
                    if offered.is_some() {
                        next.as_mut()
                            .unwrap()
                            .set_v3(candidate.artifact.clone(), serving.cloned());
                    }
                    let publish = next.as_ref().is_some_and(|install| install.enabled);
                    let rollback = selected
                        .filter(|selected| *selected != digest)
                        .map(str::to_owned);
                    if let Some(pending) = &mut pending {
                        self.check_private_state()?;
                        let disconnected = candidate.check_ready(self)?;
                        pending.running = Some(Box::new(move || !*disconnected.borrow()));
                    }
                    self.deploy(next, startup, true, pending.as_deref_mut(), move |probe| {
                        if publish {
                            if !deferred {
                                probe.check_private_state()?;
                            }
                            candidate.publish(probe, rollback, deferred, aero_snapshot)
                        } else {
                            probe.owner.select_api3();
                            Ok(())
                        }
                    })
                });
            match deployment {
                Ok(()) => return Ok(()),
                Err(error @ (StartError::Candidate(_) | StartError::LocalExecutable(_))) => {
                    if let StartError::Candidate(reason) = error
                        && reason != "module_stopped"
                    {
                        packages
                            .rejected_v3
                            .record(id, &artifact.version, digest, reason);
                    }
                    if offered.is_some() {
                        return Err(error);
                    }
                    candidate_error.get_or_insert(error.code());
                }
                Err(error) => return Err(error),
            }
        }
        if downloaded.is_some() {
            return Err(StartError::Candidate("incompatible_module"));
        }
        let Some(install) = enabled else {
            return self.deploy(updated, startup, true, pending, |probe| {
                probe.owner.stop_serving();
                Ok(())
            });
        };
        if !install.has_v3() {
            return Err(StartError::Candidate(MODULE_MIGRATION_PENDING));
        }
        let error = candidate_error.unwrap_or("incompatible_module");
        Err(if startup == Some(Startup::Normal) {
            StartError::Candidate(error)
        } else {
            StartError::change(error)
        })
    }
}

impl Modules {
    pub(crate) fn recover_startup(
        &self,
        startup: Startup,
        receipt: Option<&StartupPlan>,
        listen: impl FnOnce() -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        self.recovered.store(false, Ordering::Release);
        let mut requested = Vec::new();
        let plan = receipt.and_then(|receipt| receipt.plan.module_preparation.as_ref());
        for item in plan.into_iter().flat_map(|plan| &plan.required) {
            let id = &item.id;
            let module = Module::ALL.into_iter().find(|module| module.id() == id);
            let Some(module) = module.filter(|_| item.host_api == 3) else {
                return Err(io::Error::other(format!("{id}: incompatible_module")).into());
            };
            let artifact = Artifact {
                digest: item.digest.clone(),
                version: item.version.clone(),
            };
            requested.push((module, Some(artifact)));
        }
        for module in Module::ALL {
            if plan.is_some_and(|plan| plan.required.iter().any(|item| item.id == module.id())) {
                continue;
            }
            if plan.is_some_and(|plan| plan.pending_restore.iter().any(|id| id == module.id())) {
                if self
                    .registry
                    .installs()
                    .get(&module)
                    .is_some_and(|install| install.enabled)
                {
                    self.registry
                        .clear(module, Some("module_migration_pending"));
                }
            } else {
                requested.push((module, None));
            }
        }
        let mut pending = Vec::new();
        let mut required_installs = self.registry.installs().clone();
        let mut changed = self.save_on_recovery && startup != Startup::PlannedUpdate;
        for (module, offer) in requested {
            let id = module.id();
            let required = offer.is_some();
            let startup = if startup == Startup::PlannedUpdate && !required {
                Startup::Normal
            } else {
                startup
            };
            let probe = self
                .probe(module)
                .map_err(|error| io::Error::other(format!("{id}: {error}")))?;
            let mut install = probe.original.clone().unwrap_or_default();
            install.enabled |= required;
            if !install.enabled {
                continue;
            }
            let mut deployment = Deployment::default();
            let deferred = receipt.map(|_| &mut deployment);
            match probe.run(Some(install), Some(startup), offer, deferred) {
                Ok(()) => {}
                Err(StartError::Candidate(code) | StartError::PrivateState(code)) if !required => {
                    self.registry.clear(module, Some(code));
                }
                Err(StartError::Storage(code)) if startup == Startup::Normal => {
                    self.registry.clear(module, Some(code));
                }
                Err(error) if required => {
                    return Err(io::Error::other(format!("{id}: {}", error.into_io())).into());
                }
                Err(error) => return Err(error.into_io().into()),
            }
            if let Some(publish) = deployment.publish {
                required_installs.extend(deployment.install.map(|install| (module, install)));
                let running = deployment.running.filter(|_| startup != Startup::Normal);
                pending.push((probe, publish, running));
            } else {
                changed |= self.registry.installs().get(&module) != probe.original.as_ref();
            }
        }
        if receipt.is_none() {
            self.finish_recovery(startup, changed)?;
        }
        listen()?;
        let Some(receipt) = receipt else {
            return Ok(true);
        };
        if changed || required_installs != *self.registry.installs() {
            let path = self.packages.settings_path();
            let mut snapshot = FileTransaction::new();
            snapshot.remember(&path).map_err(io::Error::other)?;
            snapshot.commit();
            let directory = path.parent().unwrap();
            self.packages
                .activate_state_dir(directory)
                .map_err(io::Error::other)?;
            let mut file = tempfile::tempfile_in(directory)?;
            let bytes = serde_json::to_vec(&required_installs).expect("module settings serialize");
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        for (probe, _, running) in &mut pending {
            let id = probe.module.id();
            if running.take().is_some_and(|running| !running()) {
                return Err(io::Error::other(format!("{id}: module_stopped")).into());
            }
        }
        if !receipt.confirm().map_err(io::Error::other)? {
            return Ok(false);
        }
        for (probe, publish, _) in pending {
            if let Err(error) = publish(&probe) {
                let original = probe.original.clone().filter(|install| install.enabled);
                if matches!(
                    error,
                    StartError::Candidate(_) | StartError::InstallUnchanged(_)
                ) && original.is_some()
                    && probe.run(original, None, None, None).is_ok()
                {
                    continue;
                }
                self.mark_unavailable(probe.module, error.code());
            } else if changed {
                changed = self.registry.installs().get(&probe.module) == probe.original.as_ref();
            }
        }
        self.finish_recovery(Startup::Normal, changed)?;
        Ok(true)
    }

    fn finish_recovery(&self, startup: Startup, changed: bool) -> Result<(), AppError> {
        if changed
            && let Err(error) = self
                .registry
                .probes
                .save_install(|| self.packages.save(&self.registry.installs()))
        {
            if startup != Startup::Normal {
                return Err(io::Error::other(error).into());
            }
            let _ = self.save_error.set(error);
        }
        if let Some(error) = self.gateway_clients.load_error() {
            self.mark_unavailable(Module::Gateway, error);
        }
        self.recovered
            .store(self.registry_error().is_none(), Ordering::Release);
        self.team_usage_ready();
        Ok(())
    }
}

impl PendingModules {
    pub(crate) fn validate_required(&self, startup: Startup) -> Result<(), AppError> {
        if startup != Startup::Normal {
            self.installs
                .as_ref()
                .map_err(|&error| io::Error::other(error))?;
        }
        Ok(())
    }

    pub(crate) fn activate(
        self,
        startup: Startup,
        config: &Value,
        gateway_clients: Result<(GatewayClientsHandle, Option<bool>), AppError>,
        v3: V3Host,
    ) -> Result<Modules, AppError> {
        let Self { packages, installs } = self;
        let mut registry = ModuleRegistry::default();
        let bundled = startup == Startup::BundledUpdate;
        let save_on_recovery = installs.as_ref().is_ok_and(|saved| saved.is_none()) || bundled;
        let mut saved = match installs {
            Ok(saved) => saved.unwrap_or_default(),
            Err(error) if startup != Startup::Normal => {
                return Err(io::Error::other(error).into());
            }
            Err(error) => {
                registry.load_error = Some(error);
                Installs::new()
            }
        };
        let (gateway_clients, devices) = gateway_clients.map_err(|error| match startup {
            Startup::Normal => error,
            _ => io::Error::other(format!("gateway: {error}")).into(),
        })?;
        if bundled {
            packages
                .bundled_transition(config, devices, &mut saved)
                .map_err(io::Error::other)?;
        }
        assert!(registry.callbacks.set(v3.callbacks()).is_ok());
        *registry.saved.get_mut().expect("module settings") = saved;
        Ok(Modules {
            registry: Arc::new(registry),
            packages,
            gateway_clients,
            save_error: OnceLock::new(),
            save_on_recovery,
            recovered: AtomicBool::new(false),
            pending_installs: Mutex::default(),
            v3,
            team_writes: Mutex::new(()),
        })
    }
}

pub(crate) use team_operations::TeamClient;

#[cfg(not(test))]
mod team_operations {
    pub(crate) use crate::modules::team_client::Operations as TeamClient;
}

#[cfg(test)]
mod team_operations {
    use super::{Installs, Module, Packages, json};
    #[cfg(unix)]
    use super::{Modules, Startup};
    use crate::{
        app::ServerState,
        modules::{
            registry::{ActiveModule, GenerationLease},
            team_client::{Command, OperationGuard, Operations},
        },
        server::http::error::EntryError,
    };
    use emp_modules::team_host::{CompletionReceipt, OperationClaim, OperationResult};
    use serde_json::Value;
    use std::{num::NonZeroU16, ops::Deref, sync::Arc};
    use tokio::sync::oneshot;

    type Gate = (oneshot::Sender<()>, oneshot::Receiver<()>);

    #[derive(Default)]
    pub(crate) struct TeamOperationProbes {
        receipt: super::Mutex<Option<Gate>>,
        claim: super::Mutex<Option<Gate>>,
        pub(crate) enqueued: super::Mutex<Option<oneshot::Sender<String>>>,
        pub(crate) result_port: super::Mutex<Option<NonZeroU16>>,
        pub(crate) deadline: super::Mutex<Option<Gate>>,
    }

    impl TeamOperationProbes {
        #[cfg(unix)]
        pub(crate) fn pause(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            Self::pause_gate(&self.receipt)
        }

        #[cfg(unix)]
        pub(crate) fn pause_claim(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            Self::pause_gate(&self.claim)
        }

        #[cfg(unix)]
        fn pause_gate(
            slot: &super::Mutex<Option<Gate>>,
        ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (sent, reached) = oneshot::channel();
            let (release, resumed) = oneshot::channel();
            assert!(slot.lock().unwrap().replace((sent, resumed)).is_none());
            (reached, release)
        }

        pub(crate) fn claiming(&self) {
            Self::pass_gate(&self.claim);
        }

        pub(crate) fn received(&self) {
            Self::pass_gate(&self.receipt);
        }

        fn pass_gate(slot: &super::Mutex<Option<Gate>>) {
            let gate = slot.lock().unwrap().take();
            if let Some((sent, resumed)) = gate {
                sent.send(()).unwrap();
                let _ = resumed.blocking_recv();
            }
        }
    }

    #[derive(Default)]
    pub(crate) struct TeamClient {
        operations: Operations,
        pub(crate) probes: TeamOperationProbes,
    }

    impl Deref for TeamClient {
        type Target = Operations;

        fn deref(&self) -> &Operations {
            &self.operations
        }
    }

    impl TeamClient {
        pub(crate) fn queue(
            &self,
            parent: Option<Arc<GenerationLease>>,
            command: Option<Command>,
        ) -> Result<OperationGuard<'_>, EntryError> {
            let operation = self.operations.queue(parent, command)?;
            if let Some(sent) = self.probes.enqueued.lock().unwrap().take() {
                sent.send(operation.key.clone()).unwrap();
            }
            Ok(operation)
        }

        pub(crate) fn begin(
            &self,
            claim: OperationClaim,
        ) -> crate::modules::team_client::TeamResult<Value> {
            if matches!(claim, OperationClaim::Inherited(_)) {
                self.probes.claiming();
            }
            self.operations.begin(claim)
        }

        pub(crate) fn complete(
            &self,
            state: &ServerState,
            receipt: CompletionReceipt,
        ) -> crate::modules::team_client::TeamResult<()> {
            if !matches!(receipt.result, OperationResult::Hook) {
                self.probes.received();
            }
            self.operations.complete(state, receipt)
        }

        pub(crate) fn result_endpoint(&self, active: &ActiveModule) -> NonZeroU16 {
            self.probes
                .result_port
                .lock()
                .unwrap()
                .unwrap_or_else(|| self.operations.result_endpoint(active))
        }

        pub(crate) async fn expire(&self, deadline: tokio::time::Instant) {
            let gate = self.probes.deadline.lock().unwrap().take();
            if let Some((expired, expire)) = gate {
                expire.await.unwrap();
                expired.send(()).unwrap();
            } else {
                self.operations.expire(deadline).await;
            }
        }
    }

    #[test]
    fn aero_host_classifies_an_extended_io_error_during_preparation_as_storage() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, state TEXT)",
            [],
        )
        .unwrap();
        let mut prepared = 0;
        let error = super::check_aero_queries(|sql| {
            prepared += 1;
            if sql.starts_with("INSERT") {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR_READ),
                    None,
                ));
            }
            db.prepare(sql).map(drop)
        })
        .unwrap_err();
        assert_eq!(prepared, 2);
        assert!(matches!(
            super::StartError::state(error, "state", "storage"),
            super::StartError::Storage("storage")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn aero_api3_refuses_a_symlinked_artifact_root() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let state = fixture.path().join("state");
        let artifacts = fixture.path().join("artifacts");
        std::fs::create_dir(&state).unwrap();
        std::fs::create_dir(&artifacts).unwrap();
        let root = state.join("modules");
        std::os::unix::fs::symlink(artifacts, &root).unwrap();

        assert_eq!(
            Packages::new(root).v3_state_dir(Module::Aero.id()),
            Err("module_directory_unavailable")
        );
    }

    #[test]
    fn concurrent_cleanup_keeps_candidates_until_preparation_is_dropped() {
        use emp_test_support::{Deadline, Observation, test_timeout};
        use emp_updater::worker::{ModulePreparation, PreparedModule};
        use sha2::{Digest, Sha256};
        use std::{fs, sync::Arc, time::Duration};

        let root = emp_test_support::fixture_dir().unwrap();
        let packages = Arc::new(Packages::new(root.path().to_owned()));
        let module = Module::Decision;
        let bytes = b"module candidate";
        let digest = format!("{:x}", Sha256::digest(bytes));
        let path = root
            .path()
            .join(format!("decision-{digest}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&path, bytes).unwrap();
        let prepared = Arc::new(ModulePreparation {
            required: vec![PreparedModule {
                id: module.id().into(),
                host_api: 3,
                version: "3.1.0".into(),
                digest: digest.clone(),
            }],
            pending_restore: Vec::new(),
        });
        *packages.preparing.lock().unwrap() = Arc::downgrade(&prepared);
        let sweep = Observation::spawn({
            let packages = Arc::clone(&packages);
            move |probe| {
                probe.observe(|_| packages.remove_unused(module, None, None));
            }
        });
        sweep
            .begin(
                Deadline::after(test_timeout(Duration::from_secs(5))),
                "reclaim unused candidates",
            )
            .wait()
            .unwrap()
            .unwrap();
        assert_eq!(
            fs::read(packages.verified_path(module.id(), &digest).unwrap()).unwrap(),
            bytes
        );
        drop(prepared);
        packages.remove_unused(module, None, None).unwrap();
        assert_eq!(
            packages.verified_path(module.id(), &digest),
            Err("module_not_installed")
        );
    }

    #[test]
    fn install_records_preserve_both_protocols_and_keep_their_artifacts() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let packages = Packages::new(root.to_owned());
        let legacy = "1".repeat(64);
        let current = "2".repeat(64);
        let previous = "3".repeat(64);
        let orphan = "4".repeat(64);
        let history = "5".repeat(64);
        let legacy_previous = "6".repeat(64);
        let serving = "7".repeat(64);
        let historical: Installs = serde_json::from_value(json!({
            "decision":{"enabled":true,"versions":{"0.14.3":history}},
            "gateway":{"enabled":true,"versions":{},"previous":{"digest":legacy_previous,"version":"1.0.0"}},
            "team":{"enabled":true,"versions":{}}
        }))
        .unwrap();
        assert!(historical[&Module::Decision].legacy_only());
        assert!(historical[&Module::Gateway].legacy_only());
        assert!(!historical[&Module::Team].legacy_only());
        let mut record = json!({"gateway":{"enabled":true,"versions":{},
            "artifact":{"digest":legacy,"version":"2.0.0"}}});
        std::fs::write(packages.settings_path(), record.to_string()).unwrap();
        let old = packages.load().unwrap().unwrap();
        assert!(old[&Module::Gateway].legacy_only());
        packages.save(&old).unwrap();
        assert_eq!(serde_json::to_value(&old).unwrap(), record);

        record["gateway"]["by_host_api"] = json!({"3":{
            "artifact":{"digest":current,"version":"3.1.0"},
            "previous":{"digest":previous,"version":"3.0.0"}
        }});
        record["gateway"]["versions"] = json!({"0.14.3":history});
        record["gateway"]["previous"] = json!({"digest":legacy_previous,"version":"1.0.0"});
        std::fs::write(packages.settings_path(), record.to_string()).unwrap();
        let mut loaded = packages.load().unwrap().unwrap();
        let install = loaded.get_mut(&Module::Gateway).unwrap();
        assert!(!install.legacy_only());
        install.enabled = false;
        record["gateway"]["enabled"] = json!(false);
        packages.save(&loaded).unwrap();
        let round_trip: serde_json::Value =
            serde_json::from_slice(&std::fs::read(packages.settings_path()).unwrap()).unwrap();
        assert_eq!(round_trip, record);

        let path = |digest| root.join(format!("gateway-{digest}{}", std::env::consts::EXE_SUFFIX));
        let retained = [
            &legacy,
            &current,
            &previous,
            &history,
            &legacy_previous,
            &serving,
        ];
        for digest in retained.into_iter().chain([&orphan]) {
            std::fs::write(path(digest), digest.as_bytes()).unwrap();
        }
        packages
            .remove_unused(
                Module::Gateway,
                loaded.get(&Module::Gateway),
                Some(&super::Artifact {
                    digest: serving.clone(),
                    version: "3.0.0".into(),
                }),
            )
            .unwrap();
        for digest in retained {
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
    fn v3_host_start_error_fails_startup_without_a_fallback() {
        use sha2::{Digest, Sha256};
        use std::{ffi::OsStr, io::ErrorKind, os::unix::ffi::OsStrExt};

        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path().join(OsStr::from_bytes(b"modules-\xff"));
        std::fs::create_dir(&root).unwrap();
        let api2 = "0".repeat(64);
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
        let host = super::V3Host::new(
            runtime.handle().clone(),
            0,
            1.try_into().unwrap(),
            32,
            std::sync::Arc::new(crate::services::observation::diagnostics::Diagnostics::new(
                &root,
            )),
        );
        let result = Modules::open(root)
            .activate(
                Startup::Normal,
                &json!({}),
                Ok(gateway_fixture(fixture.path())),
                host,
            )
            .and_then(|modules| modules.recover_startup(Startup::Normal, None, || Ok(())));
        assert!(
            matches!(result, Err(super::AppError::Io(error)) if error.kind() == ErrorKind::InvalidInput)
        );
    }

    #[cfg(unix)]
    #[test]
    fn enabled_api2_only_install_waits_for_migration() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let saved: Installs = serde_json::from_value(json!({
            "team": {
                "enabled": true,
                "versions": {},
                "artifact": {"digest": "0".repeat(64), "version": "0.10.1"}
            }
        }))
        .unwrap();
        Packages::new(root.to_owned()).save(&saved).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let host = super::V3Host::new(
            runtime.handle().clone(),
            0,
            1.try_into().unwrap(),
            32,
            Arc::new(crate::services::observation::diagnostics::Diagnostics::new(
                root,
            )),
        );
        let modules = Modules::open(root.to_owned())
            .activate(Startup::Normal, &json!({}), Ok(gateway_fixture(root)), host)
            .unwrap();
        modules
            .recover_startup(Startup::Normal, None, || Ok(()))
            .unwrap();
        assert!(modules.registry.running(Module::Team).runtime.is_none());
        assert!(modules.registry.hooks().0.is_empty());
        let team = modules
            .status()
            .into_iter()
            .find(|row| row["id"] == "team")
            .unwrap();
        assert_eq!(team["enabled"], true, "{team}");
        assert_eq!(team["active"], false, "{team}");
        assert_eq!(team["error"], super::MODULE_MIGRATION_PENDING, "{team}");
        assert_eq!(team["installed_version"], "0.10.1", "{team}");
    }
}
