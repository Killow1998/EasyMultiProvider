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

#[derive(Default)]
pub(crate) struct Slot {
    runtime: Option<Runtime>,
    error: Option<&'static str>,
    rolled_back_from: Option<String>,
    draining: Option<Arc<AtomicBool>>,
}

impl Slot {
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
        if matches!(self.runtime, Some(Runtime::V3(_))) {
            return Err("module_busy");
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
        if next.is_some() {
            self.draining = None;
        } else if id == Module::Aero.id()
            && let Some(Runtime::V2(worker)) = &self.runtime
        {
            self.draining = Some(worker.stopped());
        }
        self.error = error;
        self.rolled_back_from = rolled_back_from;
        std::mem::replace(&mut self.runtime, next)
    }
}

pub(crate) struct Selection {
    pub(crate) runtime: Option<Runtime>,
    pub(crate) error: Option<&'static str>,
}

pub(crate) struct Status {
    pub(crate) active: bool,
    pub(crate) v3: bool,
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
        self.v2().map(|worker| worker.artifact())
    }
}

pub struct ActiveModule {
    pub id: Arc<str>,
    pub generation: u64,
    pub connection: PeerHandle,
    pub(crate) data_endpoint: Option<DataEndpoint>,
    pub hooks: BTreeSet<HookPhase>,
    pub catalog: bool,
    pub panels: BTreeMap<String, Panel>,
    pub(crate) routes: BTreeMap<String, BTreeMap<String, HttpRoute>>,
}

pub struct Panel {
    pub entry: String,
    pub revision: String,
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

impl ModuleRegistry {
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
                v3: matches!(slot.runtime, Some(Runtime::V3(_))),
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
            runtime: slot.runtime.clone(),
            error: slot.error,
        }
    }

    pub(crate) fn clear(&self, module: Module, error: Option<&'static str>) {
        let retired = {
            let _slots = self.slots.lock().expect("module registry");
            self.official(module)
                .lock()
                .expect("module runtime")
                .transition(module.id(), None, error, None)
        };
        drop(retired);
    }

    pub fn publish(
        &self,
        manifest: ValidatedManifest,
        generation: u64,
        process: &ModuleProcess,
        port: u16,
        local_proxy_key_len: usize,
    ) -> Result<(), String> {
        let (id, contributions) = manifest.into_parts();
        let mut module = ActiveModule {
            id: Arc::from(id),
            generation,
            connection: process.connection(),
            data_endpoint: process.data_endpoint.clone(),
            hooks: BTreeSet::new(),
            catalog: false,
            panels: BTreeMap::new(),
            routes: BTreeMap::new(),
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
        let id = module.id.clone();
        let _saved = if let Some(official) = Module::ALL
            .into_iter()
            .find(|official| official.id() == &*id)
        {
            if let Some(error) = self.load_error {
                return Err(error.into());
            }
            let saved = self.saved.lock().map_err(|_| "module_unavailable")?;
            if saved.contains_key(&official) {
                return Err("module_busy".into());
            }
            Some(saved)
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
            slots
                .entry(id.clone())
                .or_insert(slot)
                .lock()
                .expect("module runtime")
                .transition(&id, Some(Runtime::V3(Arc::new(module))), None, None)
        });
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
        let retired = {
            let mut slots = self.slots.lock().expect("module registry");
            let Some(slot) = slots.get(id) else { return };
            let mut slot = slot.lock().expect("module runtime");
            if !matches!(&slot.runtime, Some(Runtime::V3(active)) if active.generation == generation)
            {
                return;
            }
            let retired = slot.transition(id, None, None, None);
            drop(slot);
            if !Module::ALL.iter().any(|module| module.id() == id) {
                slots.remove(id);
            }
            retired
        };
        drop(retired);
    }
}
