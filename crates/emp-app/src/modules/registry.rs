use super::{
    callbacks::CallbackHost,
    panel_ui,
    process::{DataEndpoint, ModuleProcess, ValidatedManifest},
};
use crate::http::{
    auth::SESSION_HEADER,
    request::{MODULE_RUNTIME_PREFIX, REQUEST_VERSION, request_head_end},
};
use crate::{
    app::ServerState,
    server::ModuleHooks,
    services::{
        management_events::{Change, ManagementEvents},
        modules::{Artifact, Installs},
    },
};
use axum::http::HeaderValue;
use emp_modules::{
    Module,
    manifest::{Contribution, HookPhase, RouteAuth, panel::Panel},
    peer::{CallError, PeerHandle},
};
use serde_json::{Value, json};
use std::time::Instant;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::watch;

#[derive(Default)]
pub(crate) struct Admission {
    state: Mutex<(bool, usize)>,
    idle: Condvar,
}

impl Admission {
    pub(crate) fn acquire(self: &Arc<Self>) -> Option<Arc<GenerationLease>> {
        let mut state = self.state.lock().unwrap();
        if state.0 {
            return None;
        }
        state.1 += 1;
        Some(Arc::new(GenerationLease(self.clone())))
    }

    pub(crate) fn draining(&self) -> bool {
        self.state.lock().unwrap().0
    }

    pub(crate) fn pause<'a>(self: &Arc<Self>, catalog: Option<&'a ModuleRegistry>) -> Drain<'a> {
        self.state.lock().unwrap().0 = true;
        if let Some(registry) = catalog {
            registry.invalidate_catalog();
        }
        Drain {
            gate: Some(self.clone()),
            catalog,
        }
    }
}

pub(crate) struct GenerationLease(Arc<Admission>);

impl Drop for GenerationLease {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.1 -= 1;
        if state.1 == 0 {
            self.0.idle.notify_all();
        }
    }
}

pub(crate) struct Drain<'a> {
    gate: Option<Arc<Admission>>,
    catalog: Option<&'a ModuleRegistry>,
}

impl Drain<'_> {
    pub(crate) fn wait(&self, deadline: Instant) -> Result<(), &'static str> {
        let gate = self.gate.as_ref().unwrap();
        let (state, _) = gate
            .idle
            .wait_timeout_while(
                gate.state.lock().unwrap(),
                deadline.saturating_duration_since(Instant::now()),
                |state| state.1 != 0,
            )
            .unwrap();
        if state.1 != 0 {
            Err("module_busy")
        } else {
            Ok(())
        }
    }

    pub(crate) fn finish(mut self) {
        self.gate.take();
    }
}

impl Drop for Drain<'_> {
    fn drop(&mut self) {
        let Some(gate) = &self.gate else { return };
        gate.state.lock().unwrap().0 = false;
        if let Some(registry) = self.catalog {
            if let Some(state) = registry.host_state.get().and_then(Weak::upgrade) {
                crate::services::catalog::request_publication(&state);
            } else {
                registry.invalidate_catalog();
            }
        }
    }
}

type Slots = BTreeMap<Arc<str>, Arc<Mutex<ModuleSlot>>>;

pub struct ModuleRegistry {
    slots: Mutex<Slots>,
    catalog_generation: Arc<AtomicU64>,
    pub(crate) management_events: Arc<ManagementEvents>,
    official: BTreeMap<Module, Arc<Mutex<ModuleSlot>>>,
    changes: [Mutex<()>; Module::ALL.len()],
    pub(crate) saved: Mutex<Installs>,
    pub(crate) load_error: Option<&'static str>,
    pub(crate) callbacks: OnceLock<CallbackHost>,
    pub(crate) host_state: OnceLock<Weak<ServerState>>,
    pub(crate) probes: ModuleHooks,
    pub(super) displayed_team_notices: Mutex<BTreeSet<String>>,
}

impl Default for ModuleRegistry {
    fn default() -> Self {
        let catalog_generation = Arc::new(AtomicU64::new(0));
        let management_events = Arc::new(ManagementEvents::default());
        let new_slot = || {
            Arc::new(Mutex::new(ModuleSlot::new(
                &catalog_generation,
                &management_events,
            )))
        };
        let official: BTreeMap<_, _> = Module::ALL.map(|module| (module, new_slot())).into();
        Self {
            slots: Mutex::new(
                official
                    .iter()
                    .map(|(module, slot)| (Arc::from(module.id()), slot.clone()))
                    .collect(),
            ),
            catalog_generation,
            management_events,
            official,
            changes: Default::default(),
            saved: Mutex::default(),
            load_error: None,
            callbacks: OnceLock::new(),
            host_state: OnceLock::new(),
            probes: ModuleHooks::default(),
            displayed_team_notices: Mutex::default(),
        }
    }
}

#[derive(Default)]
struct ModuleSlot {
    catalog_generation: Arc<AtomicU64>,
    management_events: Arc<ManagementEvents>,
    generation: u64,
    /// The slot has served (or been switched to) an API3 artifact since startup.
    api3: bool,
    runtime: Option<Arc<ActiveModule>>,
    error: Option<&'static str>,
    rolled_back_from: Option<String>,
    retired_team: Option<RetiredTeam>,
}

struct RetiredTeam {
    admission: Arc<Admission>,
    operations: Option<(u64, Arc<super::team_client::TeamClient>)>,
}

impl ModuleSlot {
    fn new(catalog_generation: &Arc<AtomicU64>, management_events: &Arc<ManagementEvents>) -> Self {
        Self {
            catalog_generation: catalog_generation.clone(),
            management_events: management_events.clone(),
            ..Self::default()
        }
    }

    fn dispatching(&self) -> Option<&Arc<ActiveModule>> {
        self.v3()
            .filter(|module| super::team_client::dispatching(module))
    }

    fn v3(&self) -> Option<&Arc<ActiveModule>> {
        self.runtime.as_ref()
    }

    fn selection(&self) -> Selection {
        Selection {
            api3: self.api3,
            runtime: self.runtime.clone(),
        }
    }

    fn draining(&self) -> bool {
        self.runtime
            .as_ref()
            .is_some_and(|runtime| runtime.admission.draining())
    }

    fn projects_catalog(&self) -> bool {
        self.runtime.as_ref().is_some_and(|active| {
            active.hooks.contains(&HookPhase::ProjectAccounts)
                || active.hooks.contains(&HookPhase::ProjectCatalog)
        })
    }

    fn publish_v3(
        &mut self,
        mut active: ActiveModule,
        rolled_back_from: Option<String>,
        prepare: impl FnOnce(&mut ActiveModule),
    ) -> Result<Arc<ActiveModule>, &'static str> {
        if self
            .runtime
            .as_ref()
            .is_some_and(|runtime| !runtime.admission.draining())
        {
            return Err("module_busy");
        }
        let disconnected = active.disconnected.clone();
        let closed = disconnected.borrow();
        if *closed {
            return Err("module_stopped");
        }
        prepare(&mut active);
        let active = Arc::new(active);
        if active.id.as_ref() == super::host::TEAM {
            active.team_client.bind(&active);
        }
        self.transition(&active.id, Some(active.clone()), None, rolled_back_from);
        Ok(active)
    }

    fn transition(
        &mut self,
        id: &str,
        next: Option<Arc<ActiveModule>>,
        error: Option<&'static str>,
        rolled_back_from: Option<String>,
    ) -> Option<Arc<ActiveModule>> {
        if next.is_some() {
            self.api3 = true;
            self.retired_team = None;
        }
        self.error = error;
        self.rolled_back_from = rolled_back_from;
        let retired = std::mem::replace(&mut self.runtime, next);
        if retired.is_some() || self.runtime.is_some() {
            self.generation = self.catalog_generation.fetch_add(1, Ordering::Release) + 1;
            self.management_events.publish(Change::Modules);
        }
        if id == super::host::TEAM
            && let Some(active) = &retired
        {
            active.team_client.revoke(|_| {});
            if self.runtime.is_none() {
                self.retired_team = Some(RetiredTeam {
                    admission: active.admission.clone(),
                    operations: Some((active.generation, active.team_client.clone())),
                });
            }
        }
        retired
    }
}

pub(crate) struct Selection {
    pub(crate) api3: bool,
    pub(crate) runtime: Option<Arc<ActiveModule>>,
}

pub(crate) struct Status {
    pub(crate) active: bool,
    pub(crate) ui: Value,
    pub(crate) artifact: Option<Artifact>,
    pub(crate) error: Option<&'static str>,
    pub(crate) rolled_back_from: Option<String>,
    pub(crate) draining: bool,
}

pub struct ActiveModule {
    pub id: Arc<str>,
    pub generation: u64,
    pub(crate) admission: Arc<Admission>,
    pub connection: PeerHandle,
    pub(crate) data_endpoint: Option<DataEndpoint>,
    pub(crate) disconnected: watch::Receiver<bool>,
    installed: Option<InstalledV3>,
    pub hooks: BTreeSet<HookPhase>,
    pub catalog: bool,
    pub(crate) settings: Option<emp_modules::manifest::SettingsSection>,
    pub(super) has_plan: bool,
    pub(crate) needs_state_dir: bool,
    pub panels: BTreeMap<String, Panel>,
    pub(crate) routes: BTreeMap<String, BTreeMap<String, HttpRoute>>,
    pub(super) backends: BTreeMap<String, (String, String)>,
    pub(crate) team_management: bool,
    pub(crate) team_client: Arc<super::team_client::TeamClient>,
}

struct InstalledV3 {
    artifact: Artifact,
    process: Mutex<Option<ModuleProcess>>,
}

pub(crate) struct HttpRoute {
    pub(crate) id: HeaderValue,
    pub(crate) auth: RouteAuth,
}

pub(crate) fn shortest_credential_header(auth: RouteAuth, local_proxy_key_len: usize) -> String {
    let (header, prefix, token_len) = match auth {
        RouteAuth::Management => (SESSION_HEADER, "", emp_state::WEB_SESSION_TOKEN_LENGTH),
        RouteAuth::LocalProxy => ("Authorization", "Bearer ", local_proxy_key_len),
        RouteAuth::Proxy => ("Authorization", "Bearer ", 1),
    };
    format!("{header}:{prefix}{}", "x".repeat(token_len))
}

impl ActiveModule {
    fn panel(&self, module: Module) -> Option<Value> {
        let digest = &self.artifact()?.digest;
        let asset = format!("/assets/module-{}.js", module.id());
        let panel = self.panels.values().next()?;
        let revision =
            url::form_urlencoded::byte_serialize(panel.revision.as_bytes()).collect::<String>();
        let url = format!(
            "{asset}?digest={digest}&panel={}&revision={revision}",
            panel.id
        );
        Some(
            json!({"format":panel.format,"id":panel.id,"digest":digest,"revision":panel.revision,
            "generation":self.generation,"url":url,
            "settings":panel.uses.settings,"toolbar":panel.uses.toolbar,"catalog_edit":panel.uses.catalog_edit,
            "background":panel.uses.background,
            "requests":panel.requests.iter().map(|request| request.descriptor()).collect::<Vec<_>>()}),
        )
    }

    pub(crate) fn artifact(&self) -> Option<&Artifact> {
        self.installed.as_ref().map(|installed| &installed.artifact)
    }

    pub(crate) fn from_manifest(
        manifest: ValidatedManifest,
        generation: u64,
        process: &ModuleProcess,
        port: u16,
        local_proxy_key_len: usize,
    ) -> Result<Self, String> {
        let (id, contributions) = manifest.into_parts();
        let connection = process.connection();
        type PlanProbe = fn(&PeerHandle) -> Result<(), CallError>;
        let probe = match id.as_str() {
            "aggregate" => Some((
                Contribution::AggregatePlan {},
                super::aggregate::probe as PlanProbe,
            )),
            "decision" => Some((
                Contribution::DecisionPlan {},
                super::decision::probe as PlanProbe,
            )),
            "gateway" => Some((
                Contribution::GatewayPlan {},
                super::gateway::probe as PlanProbe,
            )),
            _ => None,
        };
        let has_plan = if let Some((declaration, probe)) = probe
            && contributions.contains(&declaration)
        {
            probe(&connection).map_err(|error| error.to_string())?;
            true
        } else {
            false
        };
        let team_management = id == super::host::TEAM
            && process.data_endpoint.is_some()
            && emp_modules::team_host::supports_team_management(&contributions);
        let mut module = Self {
            id: Arc::from(id),
            generation,
            admission: process.admission(),
            connection,
            data_endpoint: process.data_endpoint.clone(),
            disconnected: process.disconnected(),
            installed: None,
            hooks: BTreeSet::new(),
            catalog: false,
            settings: None,
            has_plan,
            needs_state_dir: contributions.contains(&Contribution::StateDirectory {}),
            panels: BTreeMap::new(),
            routes: BTreeMap::new(),
            backends: BTreeMap::new(),
            team_management,
            team_client: Default::default(),
        };
        for contribution in contributions {
            match contribution {
                Contribution::HttpRoute {
                    id,
                    method,
                    path,
                    auth,
                } => {
                    let credential = shortest_credential_header(auth, local_proxy_key_len);
                    let head = format!(
                        "{method} {MODULE_RUNTIME_PREFIX}{}{path} {REQUEST_VERSION}\r\nHost:127.0.0.1:{port}\r\n{credential}\r\n\r\n",
                        module.id,
                    );
                    if path.chars().any(char::is_whitespace)
                        || !matches!(request_head_end(head.as_bytes(), 0), Ok(Some(_)))
                    {
                        return Err(format!(
                            "route {} cannot be represented in an HTTP request",
                            String::from_utf8_lossy(id.as_bytes())
                        ));
                    }
                    module
                        .routes
                        .entry(path)
                        .or_default()
                        .insert(method, HttpRoute { id, auth });
                }
                Contribution::InferenceBackend {
                    id,
                    responses,
                    compact,
                } => {
                    if module
                        .data_endpoint
                        .as_ref()
                        .and_then(|endpoint| endpoint.callbacks.as_ref())
                        .is_none()
                    {
                        return Err("inference backend needs a private data endpoint".into());
                    }
                    module.backends.insert(id, (responses, compact));
                }
                Contribution::Hook { phase } => {
                    module.hooks.insert(phase);
                }
                Contribution::StateDirectory {}
                | Contribution::ClaudeCliCallbacks {}
                | Contribution::AggregatePlan {}
                | Contribution::DecisionPlan {}
                | Contribution::GatewayPlan {} => {}
                Contribution::Catalog => module.catalog = true,
                Contribution::SettingsSection { section } => {
                    module.settings = Some(section);
                }
                Contribution::Panel { .. } => unreachable!("validated ESM panel"),
                Contribution::EsmPanel(panel) => {
                    module.panels.insert(panel.id.clone(), panel);
                }
            }
        }
        Ok(module)
    }

    pub(crate) fn attach(&mut self, artifact: Artifact, process: ModuleProcess) {
        self.installed = Some(InstalledV3 {
            artifact,
            process: Mutex::new(Some(process)),
        });
    }

    pub(crate) fn take_process(&self) -> Option<ModuleProcess> {
        self.installed
            .as_ref()?
            .process
            .lock()
            .expect("module process")
            .take()
    }
}

fn official_module(id: &str) -> Option<Module> {
    Module::ALL.into_iter().find(|module| module.id() == id)
}

pub(crate) struct Claim<'a> {
    registry: &'a ModuleRegistry,
    id: Box<str>,
    module: Option<Module>,
    _owner: Option<MutexGuard<'a, ()>>,
}

impl<'a> Claim<'a> {
    fn writable_slot(&self) -> MutexGuard<'_, ModuleSlot> {
        self.registry
            .official(self.module.expect("official module"))
            .lock()
            .expect("module runtime")
    }

    pub(crate) fn select_api3(&self) {
        self.writable_slot().api3 = true;
    }

    /// Stops serving the module without recording an error (disable or uninstall).
    pub(crate) fn stop_serving(&self) {
        self.writable_slot().transition(&self.id, None, None, None);
    }

    pub(crate) fn pause(&self) -> Option<Drain<'a>> {
        let slot = self.writable_slot();
        let gate = slot
            .runtime
            .as_ref()
            .map(|active| &active.admission)
            .or(slot.retired_team.as_ref().map(|team| &team.admission))?;
        let catalog = slot.projects_catalog().then_some(self.registry);
        let drain = gate.pause(catalog);
        if self.module == Some(Module::Team)
            && let Some(team) = slot.v3()
        {
            team.team_client.cancel_queued();
        }
        Some(drain)
    }

    pub(crate) fn publish_v3(
        &self,
        active: ActiveModule,
        rolled_back_from: Option<String>,
        prepare: impl FnOnce(&mut ActiveModule),
    ) -> Result<Arc<ActiveModule>, &'static str> {
        let registry = self.registry;
        if active.id.as_ref() != self.id.as_ref() {
            return Err("incompatible_module");
        }
        if let Some(module) = self.module {
            if let Some(error) = registry.load_error {
                return Err(error);
            }
            let saved = registry.installs();
            let mut slot = self.writable_slot();
            if saved.get(&module).is_some_and(|install| !install.has_v3()) {
                return Err("module_busy");
            }
            slot.publish_v3(active, rolled_back_from, prepare)
        } else {
            let id = active.id.clone();
            registry.probes.publish(&registry.slots, &id, |slots| {
                if slots.contains_key(&id) {
                    return Err("module_busy");
                }
                let mut slot =
                    ModuleSlot::new(&registry.catalog_generation, &registry.management_events);
                let active = slot.publish_v3(active, rolled_back_from, prepare)?;
                slots.insert(id.clone(), Arc::new(Mutex::new(slot)));
                Ok(active)
            })
        }
    }
}

impl ModuleRegistry {
    pub(crate) fn claim(&self, id: &str) -> Result<Claim<'_>, &'static str> {
        let module = official_module(id);
        let owner = module
            .map(|module| self.changes[module as usize].try_lock())
            .transpose()
            .map_err(|error| match error {
                std::sync::TryLockError::WouldBlock => "module_busy",
                std::sync::TryLockError::Poisoned(_) => "module_unavailable",
            })?;
        Ok(Claim {
            registry: self,
            id: id.into(),
            module,
            _owner: owner,
        })
    }

    pub(crate) fn claim_all(&self) -> [MutexGuard<'_, ()>; Module::ALL.len()] {
        self.changes
            .each_ref()
            .map(|change| change.lock().expect("module change"))
    }

    pub(crate) fn with_aero_generation<T>(
        &self,
        generation: u64,
        commit: impl FnOnce() -> T,
    ) -> Option<T> {
        let slot = self.official(Module::Aero).lock().ok()?;
        let active = slot
            .dispatching()
            .filter(|active| active.generation == generation)?;
        let disconnected = active.disconnected.borrow();
        (!*disconnected).then(commit)
    }

    fn official(&self, module: Module) -> &Mutex<ModuleSlot> {
        &self.official[&module]
    }

    pub(crate) fn installs(&self) -> MutexGuard<'_, Installs> {
        self.saved.lock().expect("module settings")
    }

    pub(crate) fn official_snapshot(&self) -> (Installs, [Status; Module::ALL.len()]) {
        let saved = self.installs();
        let _slots = self.slots.lock().expect("module registry");
        let running = Module::ALL.map(|module| {
            let slot = self.probes.read_slot(self.official(module), module.id());
            Status {
                active: slot.runtime.is_some(),
                ui: panel_ui::entry(
                    module.id(),
                    slot.runtime
                        .as_ref()
                        .and_then(|active| active.panel(module)),
                ),
                artifact: slot
                    .runtime
                    .as_ref()
                    .and_then(|active| active.artifact())
                    .cloned(),
                error: slot.error,
                rolled_back_from: slot.rolled_back_from.clone(),
                draining: slot.draining(),
            }
        });
        (saved.clone(), running)
    }

    pub(crate) fn running(&self, module: Module) -> Selection {
        self.official(module)
            .lock()
            .expect("module runtime")
            .selection()
    }

    pub(crate) fn clear(
        &self,
        module: Module,
        error: Option<&'static str>,
    ) -> Option<Arc<ActiveModule>> {
        let _slots = self.slots.lock().expect("module registry");
        self.official(module)
            .lock()
            .expect("module runtime")
            .transition(module.id(), None, error, None)
    }

    pub fn get(&self, id: &str) -> Option<Arc<ActiveModule>> {
        let slot = self.slots.lock().expect("module registry").get(id)?.clone();
        slot.lock().expect("module runtime").dispatching().cloned()
    }

    pub(super) fn team_generation(&self) -> Option<Arc<ActiveModule>> {
        self.official(Module::Team)
            .lock()
            .expect("module runtime")
            .v3()
            .cloned()
    }

    pub fn team_operation_terminal(
        &self,
        id: &emp_modules::team_host::OperationId,
    ) -> Option<Option<(u16, bool)>> {
        let slot = self.official(Module::Team).lock().expect("module runtime");
        let client = match slot.v3() {
            Some(active) if active.generation == id.generation => &active.team_client,
            _ => {
                let (generation, client) = slot.retired_team.as_ref()?.operations.as_ref()?;
                if *generation != id.generation {
                    return None;
                }
                client
            }
        };
        client.take_terminal(&id.operation_id)
    }

    pub(super) fn team_projects_accounts(&self) -> bool {
        self.team_generation()
            .is_some_and(|team| team.hooks.contains(&HookPhase::ProjectAccounts))
    }

    pub(crate) fn catalog_generation(&self) -> u64 {
        self.catalog_generation.load(Ordering::Acquire)
    }

    pub(crate) fn catalog_projection_current(&self, generation: u64) -> bool {
        !self.official.values().any(|slot| {
            let slot = slot.lock().expect("module runtime");
            slot.projects_catalog() && slot.draining()
        }) && generation == self.catalog_generation()
    }

    pub(crate) fn invalidate_catalog(&self) {
        self.catalog_generation.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn has_inference_backends(&self) -> bool {
        self.slots
            .lock()
            .expect("module registry")
            .values()
            .any(|slot| {
                slot.lock()
                    .expect("module runtime")
                    .dispatching()
                    .is_some_and(|module| !module.backends.is_empty())
            })
    }

    pub(crate) fn hooks(&self) -> (Vec<Arc<ActiveModule>>, Selection) {
        let _saved = self.installs();
        let slots = self.slots.lock().expect("module registry");
        let mut team = None;
        let modules = slots
            .iter()
            .filter_map(|(id, slot)| {
                let slot = slot.lock().expect("module runtime");
                if id.as_ref() == super::host::TEAM {
                    team = Some(slot.selection());
                }
                let module = slot
                    .v3()
                    .filter(|module| {
                        id.as_ref() == super::host::TEAM || super::team_client::dispatching(module)
                    })
                    .filter(|module| !module.hooks.is_empty())?
                    .clone();
                drop(slot);
                self.probes.after_first_hook();
                Some(module)
            })
            .collect();
        (modules, team.expect("official Team slot"))
    }

    pub fn revoke(&self, id: &str, generation: u64) {
        let official = official_module(id);
        let state = self.host_state.get().and_then(Weak::upgrade);
        let saved = official.map(|_| self.installs());
        let retired = self.probes.publish(&self.slots, id, |slots| {
            let mut slot = slots.get(id)?.lock().expect("module runtime");
            let active = slot.v3().filter(|active| active.generation == generation)?;
            if id == super::host::TEAM && let Some(state) = &state {
                active.team_client.revoke(|operation_id| state.backend.diagnostics.journal.event(
                    "warning", "team_operation_unconfirmed", &serde_json::json!({"generation": generation, "operation_id": operation_id}),
                ));
            }
            let retired = slot.transition(id, None, official.map(|_| "module_stopped"), None);
            drop(slot);
            if official.is_none() {
                slots.remove(id);
            }
            Some(retired)
        });
        drop(saved);
        if retired.is_some()
            && let Some(state) = state
        {
            drop(retired);
            crate::services::catalog::refresh_backend_routes(&state);
        }
    }
}
