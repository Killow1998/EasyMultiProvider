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

pub struct ModuleRegistry {
    slots: Mutex<BTreeMap<Arc<str>, Slot>>,
    pub(crate) saved: Mutex<Installs>,
    pub(crate) callbacks: OnceLock<CallbackHost>,
    pub(crate) probes: ModuleHooks,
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
            saved: Mutex::default(),
            callbacks: OnceLock::new(),
            probes: ModuleHooks::default(),
        }
    }
}

#[derive(Default)]
struct Slot {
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

pub(crate) enum Transition {
    ConfigureV2 {
        next: Option<Arc<ActiveWorker>>,
        rollback: Option<String>,
    },
    Publish(Arc<ActiveModule>),
    Revoke(u64),
    BeginUninstall(Module),
    Clear(Option<&'static str>),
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
    pub(crate) fn official_snapshot(&self) -> [Status; Module::ALL.len()] {
        let mut slots = self.slots.lock().expect("module registry");
        Module::ALL.map(|module| {
            let slot = slots.get_mut(module.id()).expect("official module");
            Self::refresh(slot, module);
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
        let mut slots = self.slots.lock().expect("module registry");
        let slot = slots.get_mut(module.id()).expect("official module");
        Self::refresh(slot, module);
        Selection {
            runtime: slot.runtime.clone(),
            error: slot.error,
        }
    }

    fn refresh(slot: &mut Slot, module: Module) {
        if let Some(Runtime::V2(worker)) = &slot.runtime
            && !worker.is_running()
        {
            drop(Self::replace(
                slot,
                module.id(),
                Transition::Clear(Some("module_stopped")),
            ));
        }
    }

    pub(crate) fn transition(
        &self,
        id: &str,
        change: Transition,
        save: impl FnOnce(&mut Installs) -> Result<(), &'static str>,
    ) -> Result<Option<Runtime>, (&'static str, Transition)> {
        let Ok(mut saved) = self.saved.lock() else {
            return Err(("module_unavailable", change));
        };
        if matches!(&change, Transition::Publish(_)) && saved.keys().any(|module| module.id() == id)
        {
            return Err(("module_busy", change));
        }
        let mut slots = self.slots.lock().expect("module registry");
        let slot = match slots.get_mut(id) {
            Some(slot) => slot,
            None if matches!(change, Transition::Publish(_)) => {
                slots.entry(Arc::from(id)).or_default()
            }
            None => return Ok(None),
        };
        let worker = slot.runtime.as_ref().and_then(Runtime::v2);
        let mut replacing = false;
        match &change {
            Transition::BeginUninstall(module) => {
                let install = saved.get(module);
                let error = match install {
                    None => Some("module_not_installed"),
                    Some(install) if install.enabled || slot.runtime.is_some() => {
                        Some("module_disable_before_uninstall")
                    }
                    Some(_) if slot.draining() => Some("module_busy"),
                    Some(_) => None,
                };
                return error.map_or(Ok(None), |error| Err((error, change)));
            }
            Transition::ConfigureV2 { next, .. } => {
                if matches!(slot.runtime, Some(Runtime::V3(_))) {
                    return Err(("module_busy", change));
                }
                replacing =
                    matches!((worker, next), (Some(old), Some(new)) if !Arc::ptr_eq(old, new));
                if id == Module::Aero.id()
                    && next.is_some()
                    && (slot.draining()
                        || replacing && worker.is_some_and(|old| Arc::strong_count(old) > 1))
                {
                    return Err(("module_busy", change));
                }
            }
            Transition::Revoke(generation) if !matches!(&slot.runtime, Some(Runtime::V3(active)) if active.generation == *generation) =>
            {
                return Ok(None);
            }
            _ => {}
        }
        if let Err(error) = save(&mut saved) {
            return Err((error, change));
        }
        if replacing {
            let retired = slot.runtime.take();
            drop(slots);
            drop(retired);
            slots = self.slots.lock().expect("module registry");
        }
        let slot = slots.get_mut(id).expect("module slot");
        let retired = Self::replace(slot, id, change);
        if !Module::ALL.iter().any(|module| module.id() == id) && slot.runtime.is_none() {
            slots.remove(id);
        }
        Ok(retired)
    }

    fn replace(slot: &mut Slot, id: &str, change: Transition) -> Option<Runtime> {
        let (next, error, rollback) = match change {
            Transition::ConfigureV2 { next, rollback } => (next.map(Runtime::V2), None, rollback),
            Transition::Publish(next) => (Some(Runtime::V3(next)), None, None),
            Transition::Clear(error) => (None, error, None),
            Transition::Revoke(_) => (None, None, None),
            Transition::BeginUninstall(_) => unreachable!(),
        };
        if id == Module::Aero.id()
            && next.is_none()
            && let Some(Runtime::V2(worker)) = &slot.runtime
        {
            slot.draining = Some(worker.stopped());
        }
        slot.error = error;
        slot.rolled_back_from = rollback;
        std::mem::replace(&mut slot.runtime, next)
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
        self.probes.publish(
            &id,
            || self.slots.lock().unwrap().contains_key(&id),
            || self.slots.try_lock().is_err(),
            || {
                self.transition(&id, Transition::Publish(Arc::new(module)), |_| Ok(()))
                    .map(|_| ())
                    .map_err(|(error, _candidate)| error.to_owned())
            },
        )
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
                Some(Runtime::V3(module)) if !module.hooks.is_empty() => {
                    let module = module.clone();
                    self.probes.after_first_hook();
                    Some(module)
                }
                _ => None,
            })
            .collect()
    }

    pub fn revoke(&self, id: &str, generation: u64) {
        let _ = self.transition(id, Transition::Revoke(generation), |_| Ok(()));
    }
}
