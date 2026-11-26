use super::{
    ActiveWorker,
    callbacks::CallbackHost,
    process::{DataEndpoint, ModuleProcess, ValidatedManifest},
};
use crate::http::{
    auth::SESSION_HEADER,
    request::{MODULE_RUNTIME_PREFIX, REQUEST_VERSION, request_head_end},
};
use crate::{
    server::ModuleHooks,
    services::modules::{Artifact, Installs},
};
use axum::http::HeaderValue;
use emp_modules::{
    Module,
    manifest::{Contribution, HookPhase, RouteAuth},
    peer::PeerHandle,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::watch;

type Slots = BTreeMap<Arc<str>, Arc<Mutex<Slot>>>;

pub struct ModuleRegistry {
    slots: Mutex<Slots>,
    official: BTreeMap<Module, Arc<Mutex<Slot>>>,
    pub(crate) saved: Mutex<Installs>,
    pub(crate) load_error: Option<&'static str>,
    pub(crate) callbacks: OnceLock<CallbackHost>,
    pub(crate) probes: ModuleHooks,
}

impl Default for ModuleRegistry {
    fn default() -> Self {
        let official: BTreeMap<_, _> = Module::ALL
            .map(|module| (module, Arc::new(Mutex::new(Slot::default()))))
            .into();
        Self {
            slots: Mutex::new(
                official
                    .iter()
                    .map(|(module, slot)| (Arc::from(module.id()), slot.clone()))
                    .collect(),
            ),
            official,
            saved: Mutex::default(),
            load_error: None,
            callbacks: OnceLock::new(),
            probes: ModuleHooks::default(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protocol {
    V2,
    V3,
}

#[derive(Default)]
pub(crate) struct Slot {
    protocol: Option<Protocol>,
    startup_required: Option<bool>,
    runtime: Option<Runtime>,
    error: Option<&'static str>,
    rolled_back_from: Option<String>,
    draining: Option<Arc<AtomicBool>>,
}

impl Slot {
    fn check_v3(&self, installed_v2: bool) -> Result<(), &'static str> {
        if self.protocol == Some(Protocol::V2) || installed_v2 {
            return Err("module_busy");
        }
        Ok(())
    }

    fn draining(&self) -> bool {
        self.draining
            .as_ref()
            .is_some_and(|stopped| !stopped.load(Ordering::Acquire))
    }

    fn refresh(&mut self, module: Module) {
        if let Some(Runtime::V2(worker)) = &self.runtime
            && !worker.is_running()
        {
            self.transition(module.id(), None, Some("module_stopped"), None);
        }
    }

    pub(crate) fn check_v2(
        &self,
        module: Module,
        next: Option<&Arc<ActiveWorker>>,
        uninstalling: bool,
    ) -> Result<bool, &'static str> {
        if self.protocol == Some(Protocol::V3) {
            return if next.is_some() {
                Err("module_busy")
            } else {
                Ok(false)
            };
        }
        if module != Module::Aero {
            return Ok(false);
        }
        if (uninstalling || next.is_some()) && self.draining() {
            return Err("module_busy");
        }
        if let (Some(Runtime::V2(old)), Some(next)) = (&self.runtime, next)
            && !Arc::ptr_eq(old, next)
        {
            if Arc::strong_count(old) > 1 {
                return Err("module_busy");
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn configure_v2(
        &mut self,
        module: Module,
        next: Option<Arc<ActiveWorker>>,
        rolled_back_from: Option<String>,
    ) -> Option<Runtime> {
        self.transition(module.id(), next.map(Runtime::V2), None, rolled_back_from)
    }

    fn transition(
        &mut self,
        id: &str,
        next: Option<Runtime>,
        error: Option<&'static str>,
        rolled_back_from: Option<String>,
    ) -> Option<Runtime> {
        if let Some(runtime) = &next {
            match runtime {
                Runtime::V2(_) => self.protocol = Some(Protocol::V2),
                Runtime::V3(_) => self.protocol = Some(Protocol::V3),
            }
            self.draining = None;
        } else if id == Module::Aero.id()
            && let Some(Runtime::V2(worker)) = &self.runtime
        {
            self.draining = Some(worker.stopped());
        }
        self.error = error;
        self.rolled_back_from = rolled_back_from;
        if self.startup_required == Some(true)
            && !matches!((&self.runtime, &next),
                (Some(Runtime::V2(old)), Some(Runtime::V2(new))) if Arc::ptr_eq(old, new))
        {
            self.startup_required = Some(false);
        }
        std::mem::replace(&mut self.runtime, next)
    }
}

pub(crate) struct Selection {
    pub(crate) protocol: Option<Protocol>,
    pub(crate) runtime: Option<Runtime>,
    pub(crate) error: Option<&'static str>,
}

pub(crate) struct Status {
    pub(crate) active: bool,
    pub(crate) protocol: Option<Protocol>,
    pub(crate) artifact: Option<Artifact>,
    pub(crate) error: Option<&'static str>,
    pub(crate) rolled_back_from: Option<String>,
    pub(crate) draining: bool,
}

#[derive(Clone)]
pub(crate) enum Runtime {
    V2(Arc<ActiveWorker>),
    V3(Arc<ActiveModule>),
}

impl Runtime {
    pub(crate) fn v2(&self) -> Option<&Arc<ActiveWorker>> {
        match self {
            Self::V2(worker) => Some(worker),
            Self::V3(_) => None,
        }
    }

    pub(crate) fn artifact(&self) -> Option<&Artifact> {
        match self {
            Self::V2(worker) => Some(worker.artifact()),
            Self::V3(module) => module
                .installed
                .as_ref()
                .map(|installed| &installed.artifact),
        }
    }
}

pub struct ActiveModule {
    pub id: Arc<str>,
    pub generation: u64,
    pub connection: PeerHandle,
    pub(crate) data_endpoint: Option<DataEndpoint>,
    pub(crate) disconnected: watch::Receiver<bool>,
    installed: Option<InstalledV3>,
    pub hooks: BTreeSet<HookPhase>,
    pub catalog: bool,
    pub panels: BTreeMap<String, Panel>,
    pub(crate) routes: BTreeMap<String, BTreeMap<String, HttpRoute>>,
}

struct InstalledV3 {
    artifact: Artifact,
    process: Mutex<Option<ModuleProcess>>,
}

pub struct Panel {
    pub entry: String,
    pub revision: String,
}

#[derive(Clone)]
pub(crate) struct HttpRoute {
    pub(crate) id: HeaderValue,
    pub(crate) auth: RouteAuth,
    pub(crate) public: bool,
}

pub(crate) struct PublicRoute {
    pub(crate) owner: Module,
    pub(crate) method: &'static str,
    pub(crate) path: &'static str,
    pub(crate) auth: RouteAuth,
    pub(crate) limit: usize,
}

const DECISIONS: PublicRoute = PublicRoute {
    owner: Module::Decision,
    method: "POST",
    path: "/v1/decisions",
    auth: RouteAuth::Proxy,
    limit: emp_transport::MAX_EXPANDED_REQUEST_BYTES,
};

const ROUTES: &[PublicRoute] = &[
    DECISIONS,
    PublicRoute {
        path: "/v1/systemone",
        ..DECISIONS
    },
    PublicRoute {
        path: "/api/decisions/models",
        auth: RouteAuth::Management,
        limit: crate::server::http::body::MANAGEMENT_BODY_LIMIT,
        ..DECISIONS
    },
];

pub(crate) fn public_route(method: &str, path: &str) -> Option<&'static PublicRoute> {
    ROUTES
        .iter()
        .find(|route| route.method == method && route.path == path)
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
    pub(crate) fn from_manifest(
        manifest: ValidatedManifest,
        generation: u64,
        process: &ModuleProcess,
        port: u16,
        local_proxy_key_len: usize,
    ) -> Result<Self, String> {
        let (id, contributions) = manifest.into_parts();
        let mut module = Self {
            id: Arc::from(id),
            generation,
            connection: process.connection(),
            data_endpoint: process.data_endpoint.clone(),
            disconnected: process.disconnected(),
            installed: None,
            hooks: BTreeSet::new(),
            catalog: false,
            panels: BTreeMap::new(),
            routes: BTreeMap::new(),
        };
        for contribution in contributions {
            let public = matches!(contribution, Contribution::PublicHttpRoute { .. });
            match contribution {
                Contribution::HttpRoute {
                    id,
                    method,
                    path,
                    auth,
                }
                | Contribution::PublicHttpRoute {
                    id,
                    method,
                    path,
                    auth,
                } => {
                    let target = if public {
                        if !public_route(&method, &path).is_some_and(|route| {
                            route.owner.id() == module.id.as_ref() && route.auth == auth
                        }) {
                            return Err(format!(
                                "public route {id} is not allowed for {}",
                                module.id
                            ));
                        }
                        path.clone()
                    } else {
                        format!("{MODULE_RUNTIME_PREFIX}{}{path}", module.id)
                    };
                    let credential = shortest_credential_header(auth, local_proxy_key_len);
                    let head = format!(
                        "{method} {target} {REQUEST_VERSION}\r\nHost:127.0.0.1:{port}\r\n{credential}\r\n\r\n",
                    );
                    if path.chars().any(char::is_whitespace)
                        || !matches!(request_head_end(head.as_bytes(), 0), Ok(Some(_)))
                    {
                        return Err(format!(
                            "route {} cannot be represented in an HTTP request",
                            id
                        ));
                    }
                    module.routes.entry(path).or_default().insert(
                        method,
                        HttpRoute {
                            id: HeaderValue::from_str(&id).expect("validated route ID"),
                            auth,
                            public,
                        },
                    );
                }
                Contribution::Hook { phase } => {
                    module.hooks.insert(phase);
                }
                Contribution::Catalog => module.catalog = true,
                Contribution::Panel {
                    id,
                    entry,
                    revision,
                } => {
                    module.panels.insert(id, Panel { entry, revision });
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

impl ModuleRegistry {
    pub(crate) fn configure_v3(
        &self,
        mut active: ActiveModule,
        rolled_back_from: Option<String>,
        commit: impl FnOnce(&mut Installs, &mut ActiveModule) -> Result<(), &'static str>,
    ) -> Result<Option<Arc<ActiveModule>>, &'static str> {
        let module = official_module(&active.id).expect("installed module ID");
        let mut saved = self.saved.lock().expect("module settings");
        let mut slot = self.official(module).lock().expect("module runtime");
        slot.check_v3(saved.get(&module).is_some_and(|install| !install.has_v3()))?;
        if slot.runtime.is_some() {
            return Err("module_busy");
        }
        let disconnected = active.disconnected.clone();
        let closed = disconnected.borrow();
        if *closed {
            return Ok(None);
        }
        commit(&mut saved, &mut active)?;
        let active = Arc::new(active);
        slot.transition(
            module.id(),
            Some(Runtime::V3(active.clone())),
            None,
            rolled_back_from,
        );
        Ok(Some(active))
    }

    pub(crate) fn require_at_startup(&self, module: Module) {
        self.official(module).lock().unwrap().startup_required = Some(true);
    }

    pub(crate) fn verify_startup(&self) -> Result<(), &'static str> {
        for module in Module::ALL {
            let mut slot = self.official(module).lock().unwrap();
            if let Some(original) = slot.startup_required {
                slot.refresh(module);
                if !original
                    || !slot.runtime.as_ref().is_some_and(|runtime| match runtime {
                        Runtime::V2(_) => true,
                        Runtime::V3(active) => !*active.disconnected.borrow(),
                    })
                {
                    return Err("module_stopped");
                }
            }
        }
        Ok(())
    }

    pub(crate) fn official(&self, module: Module) -> &Mutex<Slot> {
        &self.official[&module]
    }

    pub(crate) fn official_snapshot(&self) -> [Status; Module::ALL.len()] {
        let _slots = self.slots.lock().expect("module registry");
        Module::ALL.map(|module| {
            let mut slot = self.official(module).lock().expect("module runtime");
            slot.refresh(module);
            Status {
                active: slot.runtime.is_some(),
                protocol: slot.protocol,
                artifact: slot.runtime.as_ref().and_then(Runtime::artifact).cloned(),
                error: slot.error,
                rolled_back_from: slot.rolled_back_from.clone(),
                draining: slot.draining(),
            }
        })
    }

    pub(crate) fn running(&self, module: Module) -> Selection {
        let mut slot = self.probes.read_slot(self.official(module), module.id());
        slot.refresh(module);
        Selection {
            protocol: slot.protocol,
            runtime: slot.runtime.clone(),
            error: slot.error,
        }
    }

    pub(crate) fn clear(&self, module: Module, error: Option<&'static str>) -> Option<Runtime> {
        let _slots = self.slots.lock().expect("module registry");
        self.official(module)
            .lock()
            .expect("module runtime")
            .transition(module.id(), None, error, None)
    }

    pub fn publish(
        &self,
        manifest: ValidatedManifest,
        generation: u64,
        process: &ModuleProcess,
        port: u16,
        local_proxy_key_len: usize,
    ) -> Result<(), String> {
        let module =
            ActiveModule::from_manifest(manifest, generation, process, port, local_proxy_key_len)?;
        let id = module.id.clone();
        let official = official_module(&id);
        let saved = if official.is_some() {
            if let Some(error) = self.load_error {
                return Err(error.into());
            }
            Some(self.saved.lock().map_err(|_| "module_unavailable")?)
        } else {
            None
        };
        let slot = self
            .slots
            .lock()
            .expect("module registry")
            .entry(id.clone())
            .or_default()
            .clone();
        let retired = self.probes.publish(&self.slots, &id, |slots| {
            let mut slot = slots
                .entry(id.clone())
                .or_insert(slot)
                .lock()
                .expect("module runtime");
            slot.check_v3(
                saved
                    .zip(official)
                    .is_some_and(|(saved, id)| saved.contains_key(&id)),
            )?;
            Ok::<_, &'static str>(slot.transition(
                &id,
                Some(Runtime::V3(Arc::new(module))),
                None,
                None,
            ))
        })?;
        drop(retired);
        Ok(())
    }

    /// Blocks while the same ID is mid-handoff (a swap holds its slot until the old process
    /// exits); async callers go through `run_blocking`.
    pub fn get(&self, id: &str) -> Option<Arc<ActiveModule>> {
        let slot = self.slots.lock().expect("module registry").get(id)?.clone();
        match &slot.lock().expect("module runtime").runtime {
            Some(Runtime::V3(module)) => Some(module.clone()),
            _ => None,
        }
    }

    #[allow(
        dead_code,
        reason = "hook snapshots are used by the unwired dispatcher"
    )]
    /// Blocks like [`Self::get`] while any slot is mid-handoff.
    pub(crate) fn hooks(&self) -> Vec<Arc<ActiveModule>> {
        let _saved = self.saved.lock().expect("module settings");
        self.slots
            .lock()
            .expect("module registry")
            .values()
            .filter_map(|slot| {
                let module = match &slot.lock().expect("module runtime").runtime {
                    Some(Runtime::V3(module)) if !module.hooks.is_empty() => module.clone(),
                    _ => return None,
                };
                self.probes.after_first_hook();
                Some(module)
            })
            .collect()
    }

    pub fn revoke(&self, id: &str, generation: u64) {
        let official = official_module(id);
        let _saved = official.map(|_| self.saved.lock().expect("module settings"));
        let retired = {
            let mut slots = self.slots.lock().expect("module registry");
            let Some(slot) = slots.get(id) else { return };
            let mut slot = slot.lock().expect("module runtime");
            if !matches!(&slot.runtime, Some(Runtime::V3(active)) if active.generation == generation)
            {
                return;
            }
            let retired = slot.transition(id, None, official.map(|_| "module_stopped"), None);
            drop(slot);
            if official.is_none() {
                slots.remove(id);
            }
            retired
        };
        drop(retired);
    }
}
