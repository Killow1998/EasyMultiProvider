use super::{
    ActiveWorker,
    callbacks::CallbackHost,
    process::{DataEndpoint, ModuleProcess, ValidatedManifest},
};
use crate::http::{
    auth::SESSION_HEADER,
    request::{MODULE_RUNTIME_PREFIX, REQUEST_VERSION, request_head_end},
};
use crate::services::modules::{Action, Artifact};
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

pub struct ModuleRegistry {
    slots: Mutex<BTreeMap<Arc<str>, Slot>>,
    pub(crate) callbacks: OnceLock<CallbackHost>,
}

impl Default for ModuleRegistry {
    fn default() -> Self {
        Self {
            slots: Mutex::new(
                Module::ALL
                    .into_iter()
                    .map(|module| (Arc::from(module.id()), Slot::default()))
                    .collect(),
            ),
            callbacks: OnceLock::new(),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Slot {
    pub(crate) runtime: Option<Runtime>,
    pub(crate) error: Option<&'static str>,
    pub(crate) rolled_back_from: Option<String>,
    draining: Option<Arc<AtomicBool>>,
}

impl Slot {
    pub(crate) fn draining(&self) -> bool {
        self.draining
            .as_ref()
            .is_some_and(|stopped| !stopped.load(Ordering::Acquire))
    }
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

pub(crate) enum Transition<'a> {
    ConfigureV2 {
        next: Option<Arc<ActiveWorker>>,
        action: Action,
        rollback: Option<String>,
    },
    Publish(Arc<ActiveModule>),
    Revoke(u64),
    Stopped(&'a Arc<ActiveWorker>),
    Stop,
    Unavailable(&'static str),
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
    pub(crate) fn snapshot(&self, module: Module) -> Slot {
        self.slots.lock().expect("module registry")[module.id()].clone()
    }

    pub(crate) fn official_snapshot(&self) -> [Slot; Module::ALL.len()] {
        let slots = self.slots.lock().expect("module registry");
        Module::ALL.map(|module| slots[module.id()].clone())
    }

    pub(crate) fn running(&self, module: Module) -> Slot {
        self.probe(module, |worker| worker.is_running())
    }

    pub(crate) fn probe(&self, module: Module, is_running: impl Fn(&ActiveWorker) -> bool) -> Slot {
        loop {
            let slot = self.snapshot(module);
            let Some(worker) = slot.runtime.as_ref().and_then(Runtime::v2) else {
                return slot;
            };
            if is_running(worker) {
                return slot;
            }
            let _ = self.transition(module.id(), Transition::Stopped(worker), || Ok(()));
        }
    }

    pub(crate) fn transition<'a>(
        &self,
        id: &str,
        change: Transition<'a>,
        save: impl FnOnce() -> Result<(), &'static str>,
    ) -> Result<Option<Runtime>, (&'static str, Transition<'a>)> {
        let mut slots = self.slots.lock().expect("module registry");
        let slot = match slots.get_mut(id) {
            Some(slot) => slot,
            None if matches!(change, Transition::Publish(_)) => {
                slots.entry(Arc::from(id)).or_default()
            }
            None => return Ok(None),
        };
        let worker = slot.runtime.as_ref().and_then(Runtime::v2);
        let error = match &change {
            Transition::Publish(_) if worker.is_some() || slot.draining() => Some("module_busy"),
            Transition::ConfigureV2 { .. } if matches!(slot.runtime, Some(Runtime::V3(_))) => {
                Some("module_busy")
            }
            Transition::ConfigureV2 { next, action, .. }
                if id == Module::Aero.id()
                    && (((action == &Action::Uninstall || next.is_some()) && slot.draining())
                        || matches!((worker, next), (Some(old), Some(new))
                            if !Arc::ptr_eq(old, new) && Arc::strong_count(old) > 1)) =>
            {
                Some("module_busy")
            }
            Transition::ConfigureV2 { next: Some(_), .. } => slot
                .error
                .filter(|error| *error == "invalid_gateway_clients"),
            Transition::Stopped(expected)
                if !worker.is_some_and(|worker| Arc::ptr_eq(worker, expected)) =>
            {
                return Ok(None);
            }
            Transition::Revoke(generation) if !matches!(&slot.runtime, Some(Runtime::V3(active)) if active.generation == *generation) =>
            {
                return Ok(None);
            }
            _ => None,
        };
        if let Err(error) = error.map_or_else(save, Err) {
            return Err((error, change));
        }
        let (next, error, rollback) = match change {
            Transition::ConfigureV2 { next, rollback, .. } => (
                next.map(Runtime::V2),
                slot.error
                    .filter(|error| *error == "invalid_gateway_clients"),
                rollback,
            ),
            Transition::Publish(next) => (Some(Runtime::V3(next)), None, None),
            Transition::Stopped(_) => (None, Some("module_stopped"), None),
            Transition::Unavailable(error) => (None, Some(error), None),
            Transition::Stop | Transition::Revoke(_) => (None, None, None),
        };
        if next.is_none()
            && let Some(worker) = worker
        {
            slot.draining = Some(worker.stopped());
        } else if next.is_some() {
            slot.draining = None;
        }
        slot.error = error;
        slot.rolled_back_from = rollback;
        let retired = std::mem::replace(&mut slot.runtime, next);
        if !Module::ALL.iter().any(|module| module.id() == id) && slot.runtime.is_none() {
            slots.remove(id);
        }
        Ok(retired)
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
        self.transition(&id, Transition::Publish(Arc::new(module)), || Ok(()))
            .map(|_| ())
            .map_err(|(error, _candidate)| error.to_owned())
    }

    pub fn get(&self, id: &str) -> Option<Arc<ActiveModule>> {
        let slots = self.slots.lock().expect("module registry");
        match &slots.get(id)?.runtime {
            Some(Runtime::V3(module)) => Some(module.clone()),
            _ => None,
        }
    }

    #[allow(
        dead_code,
        reason = "hook snapshots are used by the unwired dispatcher"
    )]
    pub(crate) fn hooks(&self) -> Vec<Arc<ActiveModule>> {
        self.slots
            .lock()
            .expect("module registry")
            .values()
            .filter_map(|slot| match &slot.runtime {
                Some(Runtime::V3(module)) if !module.hooks.is_empty() => Some(module.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn revoke(&self, id: &str, generation: u64) {
        let _ = self.transition(id, Transition::Revoke(generation), || Ok(()));
    }
}
