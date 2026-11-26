use super::{
    callbacks::CallbackHost,
    legacy_v2::runtime::ActiveWorker,
    process::{DataEndpoint, ModuleProcess, ValidatedManifest},
};
use crate::http::{
    auth::SESSION_HEADER,
    request::{MODULE_RUNTIME_PREFIX, REQUEST_VERSION, request_head_end},
};
use crate::services::modules::Artifact;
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
    slots: Mutex<BTreeMap<Arc<str>, Arc<Mutex<Slot>>>>,
    pub(crate) callbacks: OnceLock<CallbackHost>,
}

impl Default for ModuleRegistry {
    fn default() -> Self {
        Self {
            slots: Mutex::new(
                Module::ALL
                    .into_iter()
                    .map(|module| (Arc::from(module.id()), Arc::default()))
                    .collect(),
            ),
            callbacks: OnceLock::new(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Slot {
    pub(crate) runtime: Option<Runtime>,
    pub(crate) error: Option<&'static str>,
    pub(crate) rolled_back_from: Option<String>,
    pub(crate) draining: Option<Arc<AtomicBool>>,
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
    pub(crate) fn official_slot(&self, module: Module) -> Arc<Mutex<Slot>> {
        self.slots.lock().expect("module registry")[module.id()].clone()
    }

    pub(crate) fn running(&self, id: &str) -> Option<Runtime> {
        let slot = self.slots.lock().expect("module registry").get(id)?.clone();
        loop {
            let runtime = slot.lock().ok()?.runtime.clone()?;
            let Some(worker) = runtime.v2() else {
                return Some(runtime);
            };
            if worker.is_running() {
                return Some(runtime);
            }
            let mut slot = slot.lock().ok()?;
            if slot
                .runtime
                .as_ref()
                .and_then(Runtime::v2)
                .is_some_and(|current| Arc::ptr_eq(current, worker))
            {
                slot.runtime = None;
                slot.error = Some("module_stopped");
                return None;
            }
        }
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
        let slot = self
            .slots
            .lock()
            .expect("module registry")
            .entry(module.id.clone())
            .or_default()
            .clone();
        let replaced = slot
            .lock()
            .expect("module runtime")
            .runtime
            .replace(Runtime::V3(Arc::new(module)));
        drop(replaced);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<Arc<ActiveModule>> {
        let slot = self.slots.lock().expect("module registry").get(id)?.clone();
        match &slot.lock().ok()?.runtime {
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
            .filter_map(|slot| match &slot.lock().expect("module runtime").runtime {
                Some(Runtime::V3(module)) if !module.hooks.is_empty() => Some(module.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn revoke(&self, id: &str, generation: u64) {
        let Some(slot) = self.slots.lock().expect("module registry").get(id).cloned() else {
            return;
        };
        let removed = {
            let mut slot = slot.lock().expect("module runtime");
            match &slot.runtime {
                Some(Runtime::V3(module)) if module.generation == generation => slot.runtime.take(),
                _ => None,
            }
        };
        drop(removed);
    }
}
