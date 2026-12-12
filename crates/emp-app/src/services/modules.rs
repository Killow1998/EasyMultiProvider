mod packages;
mod v3;

pub(crate) use v3::V3Host;

use crate::error::AppError;
use crate::modules::{
    AeroRetirement, GatewayClientsHandle, host, legacy_policy, legacy_runtime,
    registry::{Claim, ModuleRegistry, Protocol, Runtime, Selection},
    team_client,
};
use crate::services::configuration::{CommittedChange, after_commit};
use emp_modules::{Module, peer::ProcessDiagnostics};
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
    collections::BTreeMap,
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
    v3: Option<V3Host>,
    packages: Packages,
    pub(crate) gateway_clients: GatewayClientsHandle,
    save_error: OnceLock<&'static str>,
    save_on_recovery: bool,
    recovered: AtomicBool,
    pending_installs: Mutex<Option<InstallBaseline>>,
    team_writes: Mutex<()>,
    aero_exit: Mutex<Option<AeroRetirement>>,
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
        if let Some(retirement) = self.aero_exit.lock().unwrap().take() {
            retirement.stop();
        }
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

    fn diagnostics(&self, module: Module) -> Option<ProcessDiagnostics> {
        self.v3.as_ref().map(|host| host.launch(module.id()).1)
    }

    pub(crate) fn mark_unavailable(&self, module: Module, error: &'static str) {
        self.retire(self.registry.clear(module, Some(error)), "unavailable");
    }

    fn retire(&self, retired: Option<Runtime>, reason: &'static str) {
        if let Some(Runtime::V2(worker)) = &retired {
            worker.retiring(reason);
        }
        if let Some(Runtime::V3(active)) = retired
            && let Some(process) = active.take_process()
        {
            let _ = self
                .v3
                .as_ref()
                .expect("API3 host")
                .runtime
                .block_on(process.retire(&active.id, reason));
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
                let serving = runtime.protocol.zip(artifact);
                let (query, repair) = current
                    .map(|install| self.release_query(module, install, serving))
                    .unwrap_or_default();
                let selected = current.and_then(|install| {
                    if runtime.protocol != Some(Protocol::V2)
                        && self.v3.is_some()
                        && let Some(candidate) = install.v3_candidates().next()
                    {
                        return Some((candidate.digest.as_str(), candidate.version.as_str()));
                    }
                    Some((
                        install
                            .selected_digest()
                            .filter(|_| runtime.protocol != Some(Protocol::V3))?,
                        install.selected_version().unwrap_or(crate::VERSION),
                    ))
                });
                let installed_version = artifact
                    .map(|artifact| artifact.version.as_str())
                    .or_else(|| selected.map(|(_, version)| version))
                    .or_else(|| current.and_then(|install| install.version(None)));
                let pending = selected
                    .map(|(digest, _)| digest)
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
                    .or(repair.then_some("module_artifact_missing"))
                    .or(runtime.error)
                    .or(rolled_back.then_some(MODULE_UPDATE_ROLLED_BACK));
                json!({
                    "id":module,
                    "ui":runtime.ui,
                    "version":module.version(),
                    "installed_version":installed_version,
                    "api2_version":query.api2_version,
                    "api3_version":query.api3_version,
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
        let mut updates = Vec::new();
        let mut repairs = Vec::new();
        for (&module, install) in &saved {
            let running = self.registry.running(module);
            let artifact = running.runtime.as_ref().and_then(Runtime::artifact);
            let (query, repair) =
                self.release_query(module, install, running.protocol.zip(artifact));
            let group = if repair { &mut repairs } else { &mut updates };
            group.push((module, query));
        }
        let mut offers_by_module = BTreeMap::new();
        for (updates_only, group) in [(true, updates), (false, repairs)] {
            let (modules, queries): (Vec<_>, Vec<_>) = group.into_iter().unzip();
            let offers = updater
                .official_module_releases(&queries, None, updates_only, self.packages.compatible())
                .map_err(|error| error.to_string())?;
            offers_by_module.extend(modules.into_iter().zip(offers).filter_map(
                |(module, offer)| {
                    let offer = offer?;
                    Some((
                        module,
                        json!({
                            "id":module,
                            "current_version":offer.current_version,
                            "latest_version":offer.release.version,
                            "release_notes":offer.release.notes,
                            "revision":offer.release.revision(),
                        }),
                    ))
                },
            ));
        }
        Ok(offers_by_module.into_values().collect())
    }

    pub(crate) fn migrate(&self, state: &Arc<crate::app::ServerState>, pending: &[String]) {
        if self.v3.is_none() || self.registry_error().is_some() {
            return;
        }
        let candidates = self
            .registry
            .installs()
            .iter()
            .filter(|(module, install)| {
                install.enabled
                    && (!install.has_v3()
                        && (install.version(None).is_some() || install.previous.is_some())
                        || self.packages.v3_artifact_missing(**module, install)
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
                updater
                    .migration_release(module.id(), self.packages.compatible())?
                    .map(|release| self.packages.stage(*module, updater, release, true, true))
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
                if probe.original.as_ref() != Some(install)
                    || probe.current.protocol == Some(Protocol::V3)
                {
                    return Ok(None);
                }
                if self.packages.preparing.lock().unwrap().upgrade().is_some() {
                    return Ok(Some(artifact));
                }
                let result = probe.run(Some(install.clone()), None, Some((true, artifact)), None);
                if *module == Module::Team {
                    self.team_usage_ready();
                    legacy_policy(state).team_module_changed();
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
        serving: Option<(Protocol, &Artifact)>,
    ) -> (ModuleQuery, bool) {
        let repair = self.v3.is_some() && self.packages.v3_artifact_missing(module, install);
        let (api2, api3) = match serving {
            Some((Protocol::V3, artifact)) => (None, Some(artifact)),
            Some((Protocol::V2, artifact)) => (
                Some(artifact),
                repair.then(|| install.v3_candidates().next()).flatten(),
            ),
            None => (None, install.v3_candidates().next()),
        };
        (
            ModuleQuery {
                api3: self.v3.as_ref().map(|_| module.id()),
                api2: (!repair && !matches!(serving, Some((Protocol::V3, _)))).then(|| {
                    (
                        legacy_runtime(module.id()).release_channel(),
                        module.asset(),
                    )
                }),
                api3_version: api3.map(|artifact| artifact.version.clone()),
                api2_version: install.version(api2).map(str::to_owned),
            },
            repair,
        )
    }

    fn probe(&self, module: Module) -> Result<Probe<'_>, &'static str> {
        let owner = self.registry.claim(module.id())?;
        if module == Module::Aero {
            let mut exit = self.aero_exit.lock().unwrap();
            if let Some(pending) = exit.as_mut()
                && !pending.reaped()
            {
                return Err("module exit unavailable");
            }
            *exit = None;
        }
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

    pub(crate) fn team_legacy_background(&self) -> bool {
        self.team_recovered() && self.registry.running(Module::Team).protocol != Some(Protocol::V3)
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
        let downloaded = match action {
            Action::Install | Action::Update => {
                if action == Action::Update && updated.is_none() {
                    return Err("module_not_installed".into());
                }
                let install = updated.get_or_insert_with(Install::enabled);
                let artifact = probe.current.runtime.as_ref().and_then(Runtime::artifact);
                let (query, repair) =
                    self.release_query(module, install, probe.current.protocol.zip(artifact));
                let download = if action == Action::Update || expected_revision.is_some() {
                    ModuleDownload::Update(expected_revision)
                } else {
                    ModuleDownload::Install(crate::VERSION)
                };
                let (api3, release) = if repair && let ModuleDownload::Update(revision) = download {
                    let offer = updater
                        .official_module_releases(
                            &[query],
                            revision,
                            false,
                            self.packages.compatible(),
                        )
                        .map_err(|error| error.to_string())?
                        .pop()
                        .flatten();
                    if revision.is_some_and(|expected| {
                        offer
                            .as_ref()
                            .is_none_or(|offer| offer.release.revision() != expected)
                    }) {
                        return Err("module_update_changed".into());
                    }
                    let offer = offer.ok_or("package_missing")?;
                    (offer.api3, offer.release)
                } else {
                    updater
                        .select_module(&query, download, self.packages.compatible())
                        .map_err(|error| error.to_string())?
                };
                Some((
                    api3,
                    self.packages.stage(module, updater, release, api3, false)?,
                ))
            }
            Action::Enable | Action::Disable => {
                updated.as_mut().ok_or("module_not_installed")?.enabled = action == Action::Enable;
                None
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
            if let Some(state) = &state {
                legacy_policy(state).team_module_changed();
            }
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
                    .and_then(Runtime::artifact),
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
        if target.core_host_apis.as_ref().is_none_or(Vec::is_empty) {
            return Err(updater.module_preparation_error("invalid_release"));
        }
        let _changes = self.registry.claim_all();
        let original = self.registry.installs().clone();
        let mut plan = ModulePreparation::default();
        for (&module, install) in original.iter().filter(|(_, install)| install.enabled) {
            let running = self.registry.running(module);
            let serving = running
                .protocol
                .zip(running.runtime.as_ref().and_then(Runtime::artifact));
            let candidate = self
                .update_candidate(updater, release, &target, module, install, serving)
                .map_err(|error| {
                    updater.module_preparation_error(&format!("{}: {error}", module.id()))
                })?;
            let Some((api3, artifact)) = candidate else {
                plan.pending_restore.push(module.id().into());
                continue;
            };
            plan.required.push(PreparedModule {
                id: module.id().into(),
                host_api: if api3 { 3 } else { 2 },
                version: artifact.version,
                digest: artifact.digest,
            });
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

    fn update_candidate(
        &self,
        updater: &UpdateManager,
        release: &CoreRelease,
        target: &Compatibility<ApiRequirement, HostApi>,
        module: Module,
        install: &Install,
        serving: Option<(Protocol, &Artifact)>,
    ) -> Result<Option<(bool, Artifact)>, String> {
        let id = module.id();
        let apis = target.core_host_apis.as_deref().unwrap_or_default();
        let api2 = apis.iter().any(|api| api.major == 2);
        let api3 = apis.iter().any(|api| api.major == 3);
        if api3 && !api2 && !install.has_v3() && install.selected_digest().is_some() {
            return Ok(None);
        }
        let requirements = target
            .core_required_capabilities
            .as_ref()
            .and_then(|all| all.get(id));
        let known = api3
            && requirements.is_none_or(|required| {
                required
                    .iter()
                    .all(|(name, version)| required_capabilities(id).contains(&(name, *version)))
            });
        let verified = |artifact: &Artifact| self.packages.verified_path(id, &artifact.digest);
        if let Some((protocol, artifact)) = serving
            && (if protocol == Protocol::V2 {
                api2
            } else {
                known
            })
            && verified(artifact).is_ok()
        {
            return Ok(Some((protocol == Protocol::V3, artifact.clone())));
        }
        let probe_v3 = |artifact: &Artifact| -> Result<Artifact, String> {
            let host = self.v3.as_ref().ok_or("incompatible_module")?;
            let prepared = host.prepare(self, module, artifact, verified(artifact)?, false);
            if let Err(StartError::Candidate(reason)) = prepared {
                self.packages
                    .rejected_v3
                    .record(id, &artifact.version, &artifact.digest, reason);
            }
            Ok(prepared.map_err(|error| error.code())?.artifact.clone())
        };
        if known {
            for artifact in install.v3_candidates() {
                if !self
                    .packages
                    .rejected_v3
                    .contains(id, &artifact.version, &artifact.digest)
                    && let Ok(candidate) = probe_v3(artifact)
                {
                    return Ok(Some((true, candidate)));
                }
            }
        }
        let probe_v2 = |artifact: Artifact| -> Result<Artifact, String> {
            let version = legacy_runtime(id)
                .probe_version(&verified(&artifact)?, self.diagnostics(module))?;
            artifact
                .verified_version(version, None)?
                .ok_or_else(|| "incompatible_module".into())
        };
        if api2
            && let Some(digest) = install.selected_digest()
            && let Ok(artifact) = probe_v2(Artifact {
                digest: digest.into(),
                version: String::new(),
            })
        {
            return Ok(Some((false, artifact)));
        }
        let compatible = self.packages.compatible();
        updater
            .core_module(
                release,
                target,
                id,
                api2.then(|| module.asset()).as_deref(),
                |record| {
                    apis.iter().any(|api| record.host_api.accepts(*api))
                        && compatible(record)
                        && requirements.is_none_or(|required| {
                            required.iter().all(|(name, version)| {
                                record.capabilities.get(name) == Some(version)
                            })
                        })
                },
                |api3, asset| {
                    let artifact = self.packages.stage(module, updater, asset, api3, true)?;
                    if api3 {
                        probe_v3(&artifact)
                    } else {
                        probe_v2(artifact)
                    }
                    .map(|artifact| (api3, artifact))
                },
            )
            .map(Some)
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

    fn start_v2(
        &self,
        install: &Install,
        previous: bool,
    ) -> Result<(Arc<crate::modules::ActiveWorker>, Option<String>), &'static str> {
        let selected = install.selected_digest();
        let previous = install
            .previous
            .as_ref()
            .map(|artifact| artifact.digest.as_str())
            .filter(|digest| previous && Some(*digest) != selected);
        self.open_v2(
            [selected, previous],
            self.current.runtime.as_ref().and_then(Runtime::v2),
        )
    }

    fn open_v2(
        &self,
        digests: [Option<&str>; 2],
        current: Option<&Arc<crate::modules::ActiveWorker>>,
    ) -> Result<(Arc<crate::modules::ActiveWorker>, Option<String>), &'static str> {
        legacy_runtime(self.module.id()).start_installed(
            digests,
            current,
            |digest| {
                self.modules
                    .packages
                    .verified_path(self.module.id(), digest)
            },
            || self.modules.diagnostics(self.module),
        )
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
            && let Some(Runtime::V3(active)) = &self.current.runtime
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
        aero_upgrade: bool,
        pending: Option<&mut Deployment<'a>>,
        publish: impl FnOnce(&Self) -> Result<(), StartError> + 'a,
    ) -> Result<(), StartError> {
        if let Some(pending) = pending {
            if startup != Some(Startup::Normal) && updated != self.original {
                pending.install.clone_from(&updated);
            }
            pending.publish = Some(Box::new(move |probe| {
                probe.deploy(updated, None, replacing, aero_upgrade, None, publish)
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
        let mut retired = None;
        let publish = || {
            if replacing
                && self.module == Module::Aero
                && let Some(old) = self.current.runtime.as_ref().and_then(Runtime::v2)
            {
                let runtime = &modules.v3.as_ref().expect("Aero host").runtime;
                let state = modules
                    .registry
                    .host_state
                    .get()
                    .and_then(std::sync::Weak::upgrade);
                let mut retirement = old
                    .handoff(if aero_upgrade {
                        "protocol_upgrade"
                    } else {
                        reason
                    })
                    .map_err(StartError::Host)?;
                let status = runtime.block_on(retirement.wait_for_exit_or_core_shutdown(state));
                let Some(Ok(Ok(status))) = status else {
                    *modules.aero_exit.lock().unwrap() = Some(retirement);
                    modules.mark_unavailable(self.module, "module_stopped");
                    return Err(StartError::change("module exit unavailable"));
                };
                retired = Some(old.artifact());
                if !status.success() {
                    return Err(StartError::change("module_start_failed"));
                }
            }
            publish(self)
        };
        let result = if startup.is_none() && updated != self.original {
            self.activate(updated, publish)
        } else {
            let published = publish();
            let installed = matches!(published, Ok(()) | Err(StartError::PrivateState(_)));
            if installed && updated != self.original {
                let mut saved = modules.registry.installs();
                *saved = self.merge(&saved, updated);
            }
            published
        };
        if result.is_err()
            && let Some(artifact) = retired
        {
            let restart = self.check_private_state(true).and_then(|()| {
                self.open_v2([Some(&artifact.digest), None], None)
                    .map_err(StartError::Candidate)
            });
            match restart {
                Ok((worker, _)) => {
                    worker.published();
                    let rollback = self
                        .original
                        .as_ref()
                        .and_then(Install::selected_digest)
                        .filter(|digest| *digest != artifact.digest)
                        .map(str::to_owned);
                    self.owner.configure_v2(Some(worker), rollback);
                }
                Err(error) => {
                    modules.mark_unavailable(self.module, error.code());
                }
            }
        }
        result?;
        if let Some(drain) = drain {
            drain.finish();
        }
        if replacing {
            modules.retire(self.current.runtime.clone(), reason);
        }
        Ok(())
    }

    fn check_private_state(&self, api2: bool) -> Result<(), StartError> {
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
                    let storage = if api2 {
                        "module_start_failed"
                    } else {
                        unavailable
                    };
                    legacy_policy(&state)
                        .prepare_team(api2)
                        .map_err(|error| {
                            if api2 && error.kind() != io::ErrorKind::InvalidData {
                                state.backend.diagnostics.journal.event(
                                    "warning",
                                    "module_start_failed",
                                    &json!({"module":"team","stage":"private_state","error":error.to_string()}),
                                );
                            }
                            StartError::state(error, unavailable, storage)
                        })?;
                }
                Ok(())
            }
            Module::Aero if api2 => check_aero_state(
                &modules
                    .packages
                    .v3_state_dir(self.module.id())
                    .map_err(StartError::Storage)?,
            ),
            _ => Ok(()),
        }
    }

    fn run(
        &self,
        mut updated: Option<Install>,
        startup: Option<Startup>,
        downloaded: Option<(bool, Artifact)>,
        mut pending: Option<&mut Deployment<'a>>,
    ) -> Result<(), StartError> {
        let deferred = pending.is_some();
        let planned = startup == Some(Startup::PlannedUpdate);
        let modules = self.modules;
        let packages = &modules.packages;
        let id = self.module.id();
        let enabled = updated.as_ref().filter(|install| install.enabled);
        let serving = self.current.runtime.as_ref().and_then(Runtime::artifact);
        let check_previous = downloaded.is_none();
        let mut candidate_error = None;
        if let Some(host) = &modules.v3 {
            let recorded = enabled
                .into_iter()
                .filter(|_| {
                    downloaded.is_none()
                        && (startup.is_some() || self.current.protocol != Some(Protocol::V2))
                })
                .flat_map(Install::v3_candidates);
            let offered = downloaded
                .as_ref()
                .and_then(|(api3, artifact)| api3.then_some(artifact));
            let mut candidates = offered.into_iter().chain(recorded).peekable();
            let selected = candidates.peek().map(|artifact| artifact.digest.as_str());
            for artifact in candidates {
                let digest = artifact.digest.as_str();
                if serving.is_some_and(|artifact| {
                    artifact.digest == digest
                        && offered.is_none_or(|staged| staged.version == artifact.version)
                }) && matches!(self.current.runtime.as_ref(), Some(Runtime::V3(active)) if !*active.disconnected.borrow() && team_client::dispatching(active))
                {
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
                let deployment = host
                    .prepare(modules, self.module, artifact, path, offered.is_none())
                    .and_then(|candidate| {
                        let mut next = updated.clone();
                        if offered.is_some() {
                            next.as_mut().unwrap().set_v3(
                                candidate.artifact.clone(),
                                serving
                                    .filter(|_| self.current.protocol == Some(Protocol::V3))
                                    .cloned(),
                            );
                        }
                        let publish = next.as_ref().is_some_and(|install| install.enabled);
                        let rollback = selected
                            .filter(|selected| *selected != digest)
                            .map(str::to_owned);
                        if let Some(pending) = &mut pending {
                            self.check_private_state(false)?;
                            let disconnected = candidate.check_ready(self)?;
                            pending.running = Some(Box::new(move || !*disconnected.borrow()));
                        }
                        self.deploy(
                            next,
                            startup,
                            true,
                            self.module == Module::Aero && publish,
                            pending.as_deref_mut(),
                            move |probe| {
                                if publish {
                                    if !deferred {
                                        probe.check_private_state(false)?;
                                    }
                                    candidate.publish(probe, rollback, deferred)
                                } else {
                                    probe.owner.select_protocol(Protocol::V3);
                                    Ok(())
                                }
                            },
                        )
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
        }
        if planned && matches!(&downloaded, Some((true, _))) {
            return Err(StartError::Candidate("incompatible_module"));
        }
        if let Some((false, staged)) = downloaded {
            let install = updated.as_mut().unwrap();
            let artifact = if planned {
                staged
            } else {
                let path = packages
                    .verified_path(id, &staged.digest)
                    .map_err(StartError::Candidate)?;
                let version = legacy_runtime(id)
                    .probe_version(&path, modules.diagnostics(self.module))
                    .map_err(StartError::Candidate)?;
                let Some(artifact) = staged
                    .verified_version(
                        version,
                        serving
                            .map(|artifact| artifact.version.as_str())
                            .or_else(|| install.selected_version()),
                    )
                    .map_err(StartError::change)?
                else {
                    return Ok(());
                };
                artifact
            };
            if install.selected_digest() != Some(&artifact.digest)
                || planned && install.selected_version() != Some(artifact.version.as_str())
            {
                install.previous = serving.cloned().or_else(|| install.artifact.take());
                install.artifact = Some(artifact);
            }
        }
        let enabled = updated.as_ref().filter(|install| install.enabled);
        let required = enabled.is_some_and(|install| match startup {
            Some(Startup::BundledUpdate) => install.selected_digest().is_some(),
            Some(Startup::Normal) => false,
            _ => true,
        });
        let previous = check_previous && (startup.is_none() || !required);
        let recorded_api2 = enabled.is_some_and(|install| {
            install.selected_digest().is_some() || previous && install.previous.is_some()
        });
        let mut started_v2 = None;
        let bundled = if startup == Some(Startup::BundledUpdate)
            && let Some(install) = enabled
            && !(install.has_v3() && recorded_api2)
        {
            modules
                .packages
                .bundled_fallback(self.module, install, previous, || {
                    started_v2 = self.start_v2(install, previous).ok();
                    started_v2.is_some()
                })
                .map_err(StartError::change)?
        } else {
            None
        };
        let (next, rollback) = if let Some(install) = bundled.as_ref().or(enabled) {
            let started = started_v2
                .map_or_else(|| self.start_v2(install, previous && bundled.is_none()), Ok);
            match started {
                Ok((worker, _))
                    if planned
                        && install.selected_version() != Some(&worker.artifact().version) =>
                {
                    return Err(StartError::Candidate("incompatible_module"));
                }
                Ok((worker, rollback)) => (Some(worker), rollback),
                Err(error) => {
                    let error = if recorded_api2 {
                        error
                    } else {
                        candidate_error.unwrap_or(error)
                    };
                    return Err(if required || bundled.is_some() {
                        StartError::change(error)
                    } else {
                        StartError::Candidate(error)
                    });
                }
            }
        } else {
            (None, None)
        };
        if startup.is_some() {
            if bundled.is_some() {
                updated = bundled;
            } else if let Some(install) = &mut updated
                && let Some(worker) = &next
                && !install.has_v3()
                && install.artifact.as_ref().map(|artifact| &artifact.digest)
                    != Some(&worker.artifact().digest)
                && startup != Some(Startup::BundledUpdate)
            {
                install.artifact = Some(worker.artifact().clone());
                install.previous = None;
            }
        }
        let current = self.current.runtime.as_ref().and_then(Runtime::v2);
        let replacing =
            !matches!((&next, current), (Some(next), Some(old)) if Arc::ptr_eq(next, old));
        let aero_preflight =
            self.module == Module::Aero && replacing && next.is_some() && current.is_some();
        if aero_preflight || deferred && next.is_some() {
            match self.check_private_state(true) {
                Err(StartError::PrivateState(code)) if deferred && !planned => {
                    return self.deploy(updated, startup, false, false, pending, move |probe| {
                        probe.modules.mark_unavailable(probe.module, code);
                        Ok(())
                    });
                }
                result => result?,
            }
        }
        if let (Some(pending), Some(worker)) = (&mut pending, &next) {
            let worker = Arc::clone(worker);
            pending.running = Some(Box::new(move || worker.is_running()));
        }
        self.deploy(updated, startup, replacing, false, pending, move |probe| {
            if let Some(worker) = &next {
                if startup.is_some() && probe.module == Module::Gateway {
                    probe.owner.select_protocol(Protocol::V2);
                }
                if !deferred {
                    probe.check_private_state(true)?;
                }
                if (aero_preflight || deferred) && !worker.is_running() {
                    return Err(StartError::Candidate("module_stopped"));
                }
                worker.published();
            }
            probe.owner.configure_v2(next, rollback);
            Ok(())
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
            let Some(module) = module.filter(|_| matches!(item.host_api, 2 | 3)) else {
                return Err(io::Error::other(format!("{id}: incompatible_module")).into());
            };
            let artifact = Artifact {
                digest: item.digest.clone(),
                version: item.version.clone(),
            };
            requested.push((module, Some((item.host_api == 3, artifact))));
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
            let mut file = tempfile::tempfile_in(path.parent().unwrap())?;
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
        if matches!(startup, Startup::Normal | Startup::PlannedUpdate) {
            return Ok(());
        }
        if startup == Startup::BundledUpdate {
            packages::bundled_intact().map_err(io::Error::other)?;
        }
        let saved = self
            .installs
            .as_ref()
            .map_err(|&error| io::Error::other(error))?;
        let enabled = saved
            .iter()
            .flatten()
            .filter(|(_, install)| install.enabled);
        if enabled.clone().any(|(_, install)| install.has_v3()) {
            return Ok(());
        }
        for (&module, install) in enabled {
            let selected = install.selected_digest();
            if startup == Startup::PreparedUpdate
                || matches!(module, Module::Team | Module::Aero) && selected.is_some()
            {
                let digest = selected.ok_or_else(|| io::Error::other("incompatible_module"))?;
                self.packages
                    .verified_path(module.id(), digest)
                    .map_err(io::Error::other)?;
            }
        }
        Ok(())
    }

    pub(crate) fn activate(
        self,
        startup: Startup,
        config: &Value,
        gateway_clients: Result<(GatewayClientsHandle, Option<bool>), AppError>,
        v3: Option<V3Host>,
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
        if let Some(host) = &v3 {
            assert!(registry.callbacks.set(host.callbacks()).is_ok());
        }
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
            aero_exit: Mutex::default(),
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
    #[cfg(unix)]
    use super::{Action, Installs, Modules, Startup, UpdateManager, legacy_runtime};
    use super::{Module, Packages, json};
    use crate::{
        app::ServerState,
        modules::{
            registry::{ActiveModule, GenerationLease},
            team_client::{Command, OperationGuard, Operations},
        },
        server::http::error::EntryError,
    };
    use emp_modules::team_host::{CompletionReceipt, OperationClaim, OperationResult};
    #[cfg(unix)]
    use emp_updater::release::UpdateEndpoints;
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
        let mut record = json!({"gateway":{"enabled":true,"versions":{},
            "artifact":{"digest":legacy,"version":"2.0.0"}}});
        std::fs::write(packages.settings_path(), record.to_string()).unwrap();
        let old = packages.load().unwrap().unwrap();
        assert!(!old[&Module::Gateway].has_v3());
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
        record["gateway"]["versions"] = json!({"0.14.3":history});
        record["gateway"]["previous"] = json!({"digest":legacy_previous,"version":"1.0.0"});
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
                Some(host),
            )
            .and_then(|modules| modules.recover_startup(Startup::Normal, None, || Ok(())));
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
        modules
            .recover_startup(Startup::Normal, None, || Ok(()))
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
        modules
            .recover_startup(Startup::Normal, None, || Ok(()))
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
            .start_installed(
                [Some(&next_digest), None],
                None,
                |digest| modules.packages.verified_path(Module::Team.id(), digest),
                || None,
            )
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
