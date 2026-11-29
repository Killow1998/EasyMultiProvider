use super::aero::Endpoint;
use crate::{
    modules::{
        process::capture_stderr,
        registry::{Admission, GenerationLease, Runtime},
    },
    process_tree::ProcessTree,
    services::modules::{Artifact, Modules},
};
use emp_modules::{
    Command, Module,
    legacy_v2::{
        HOST_API,
        host::{ChildHandle, ChildMonitor, Worker},
    },
    peer::ProcessDiagnostics,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    io,
    path::{Path, PathBuf},
    process::{Child, Command as Process, ExitStatus},
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::oneshot::{self, error::TryRecvError};

struct AeroTree(Arc<ProcessTree>);

impl ChildMonitor for AeroTree {
    fn has_exited(&self, child: &mut Child) -> io::Result<bool> {
        self.0.has_exited(child)
    }

    fn wait(&self, child: &mut Child) -> io::Result<ExitStatus> {
        self.0.wait(child)
    }
}

pub(crate) struct ActiveWorker {
    artifact: Artifact,
    pub(crate) admission: Arc<Admission>,
    process: Mutex<Option<Worker>>,
    child: ChildHandle,
    aero_tree: Option<Arc<ProcessTree>>,
    diagnostics: Option<ProcessDiagnostics>,
    pub(super) aero: Mutex<Option<Endpoint>>,
}

impl ActiveWorker {
    fn retire(&self, reason: &'static str) -> io::Result<ExitStatus> {
        let mut worker = self
            .process
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| std::io::Error::other("module exit unavailable"))?;
        worker.retire(reason, true)
    }

    pub(crate) fn handoff(self: &Arc<Self>, reason: &'static str) -> io::Result<AeroRetirement> {
        let worker = self.clone();
        let (complete, exited) = oneshot::channel();
        std::thread::Builder::new()
            .name("empmod-aero-retire".into())
            .spawn(move || {
                let _ = complete.send(worker.retire(reason));
            })?;
        Ok(AeroRetirement {
            worker: self.clone(),
            exited: Some(exited),
        })
    }

    pub(crate) fn published(&self) {
        if let Some(log) = &self.diagnostics {
            log.phase("active");
        }
    }

    pub(crate) fn retiring(&self, reason: &'static str) {
        if let Some(log) = &self.diagnostics {
            log.retiring(reason);
        }
    }

    pub(super) fn call(&self, command: &Command) -> Result<Value, String> {
        self.call_until(command, None)
    }

    fn call_until(
        &self,
        command: &Command,
        deadline: Option<std::time::Instant>,
    ) -> Result<Value, String> {
        let mut process = self.process.lock().map_err(|_| "module_unavailable")?;
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err("module_timeout".into());
        }
        match process.as_mut().ok_or("module_unavailable")?.call(command) {
            Ok(result) => result,
            Err(error) => {
                *process = None;
                Err(error.into())
            }
        }
    }

    pub(crate) fn artifact(&self) -> &Artifact {
        &self.artifact
    }

    pub(crate) fn is_running(&self) -> bool {
        self.child.lock().ok().is_some_and(|mut child| {
            child.as_mut().is_some_and(|child| match &self.aero_tree {
                Some(tree) => matches!(tree.has_exited(child), Ok(false)),
                None => matches!(child.try_wait(), Ok(None)),
            })
        })
    }

    pub(crate) fn panel(&self, revision: Option<&str>) -> Option<String> {
        if revision.is_some_and(|revision| revision != self.artifact.digest) {
            return None;
        }
        let process = self.process.lock().ok()?;
        Some(process.as_ref()?.panel.clone())
    }
}

pub(crate) struct AeroRetirement {
    worker: Arc<ActiveWorker>,
    exited: Option<oneshot::Receiver<io::Result<ExitStatus>>>,
}

impl AeroRetirement {
    pub(crate) async fn wait_for_exit_or_core_shutdown(
        &mut self,
        state: Option<Arc<crate::app::ServerState>>,
    ) -> Option<Result<io::Result<ExitStatus>, oneshot::error::RecvError>> {
        let exited = self.exited.as_mut().expect("pending Aero retirement");
        let result = tokio::select! {
            result = exited => result,
            () = async {
                if let Some(state) = state {
                    state.wait_for_shutdown().await;
                } else {
                    std::future::pending().await
                }
            } => return None,
            () = tokio::time::sleep(std::time::Duration::from_secs(5)) => return None,
        };
        self.exited = None;
        Some(result)
    }

    pub(crate) fn reaped(&mut self) -> bool {
        if let Some(exited) = &mut self.exited {
            match exited.try_recv() {
                Ok(Ok(_)) => return true,
                Ok(Err(_)) | Err(TryRecvError::Closed) => self.exited = None,
                Err(TryRecvError::Empty) => return false,
            }
        }
        self.worker.child.lock().unwrap().is_none()
            && self
                .worker
                .aero_tree
                .as_ref()
                .expect("Aero process tree")
                .is_stopped()
    }

    pub(crate) fn stop(self) {
        self.worker
            .aero_tree
            .as_ref()
            .expect("Aero process tree")
            .request_group_stop();
        if !matches!(
            self.exited.map(oneshot::Receiver::blocking_recv),
            Some(Ok(Ok(_)))
        ) {
            let _ = self.worker.retire("shutdown");
        }
    }
}

pub(crate) struct LegacyRuntime(pub(super) Module);

pub(crate) fn legacy_runtime(id: &str) -> LegacyRuntime {
    LegacyRuntime(super::module_by_id(id))
}

impl LegacyRuntime {
    fn start(
        &self,
        path: &Path,
        digest: &str,
        diagnostics: Option<ProcessDiagnostics>,
    ) -> Result<Arc<ActiveWorker>, &'static str> {
        let mut command = Self::command(path);
        if self.0 == Module::Aero {
            ProcessTree::configure(
                &mut command,
                #[cfg(windows)]
                windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
            );
        }
        let mut aero_tree = None;
        let worker = Worker::open(
            command,
            self.0,
            diagnostics.clone(),
            capture_stderr,
            true,
            |child| {
                if self.0 != Module::Aero {
                    return Ok(None);
                }
                let tree = Arc::new(ProcessTree::attach(child)?);
                aero_tree = Some(tree.clone());
                Ok(Some(Box::new(AeroTree(tree))))
            },
        )?;
        Ok(Arc::new(ActiveWorker {
            admission: Arc::default(),
            artifact: Artifact {
                digest: digest.to_owned(),
                version: worker.module_version.clone(),
            },
            child: worker.child.clone(),
            aero_tree,
            process: Mutex::new(Some(worker)),
            diagnostics,
            aero: Mutex::new(None),
        }))
    }

    pub(crate) fn start_installed(
        &self,
        [selected, previous]: [Option<&str>; 2],
        current: Option<&Arc<ActiveWorker>>,
        verified_path: impl Fn(&str) -> Result<PathBuf, &'static str>,
        diagnostics: impl Fn() -> Option<ProcessDiagnostics>,
    ) -> Result<(Arc<ActiveWorker>, Option<String>), &'static str> {
        let start = |digest: &str| match current {
            Some(worker) if worker.artifact.digest == digest => Ok(Arc::clone(worker)),
            _ => self.start(&verified_path(digest)?, digest, diagnostics()),
        };
        let error = match selected.ok_or("incompatible_module").and_then(start) {
            Ok(worker) => return Ok((worker, None)),
            Err(error) => error,
        };
        match previous.and_then(|digest| start(digest).ok()) {
            Some(worker) => Ok((worker, selected.map(str::to_owned))),
            None => Err(error),
        }
    }

    pub(crate) fn release_channel(&self) -> String {
        format!("emp-mod-{}-api{}-v", self.0.id(), HOST_API)
    }

    fn command(path: &Path) -> Process {
        let command = Process::new(path);
        #[cfg(windows)]
        let command = {
            use std::os::windows::process::CommandExt;
            let mut command = command;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
            command
        };
        command
    }

    pub(crate) fn probe_version(
        &self,
        path: &Path,
        diagnostics: Option<ProcessDiagnostics>,
    ) -> Result<String, &'static str> {
        let mut worker = Worker::open(
            Self::command(path),
            self.0,
            diagnostics,
            capture_stderr,
            false,
            |_| Ok(None),
        )?;
        let version = worker.module_version.clone();
        let _ = worker.retire("probe_complete", false);
        Ok(version)
    }
}

type TestModuleHandler = fn(Command) -> Result<Value, &'static str>;

#[cfg(test)]
fn test_module_handler(module: Module) -> Option<TestModuleHandler> {
    match module {
        Module::Decision => Some(emp_mod_decision::handle),
        Module::Gateway => Some(emp_mod_gateway::handle),
        Module::Aggregate => Some(emp_mod_aggregate::handle),
        Module::Team | Module::Aero => None,
    }
}

#[cfg(not(test))]
fn test_module_handler(_: Module) -> Option<TestModuleHandler> {
    None
}

#[derive(Clone)]
pub(crate) struct V2Handle(V2Instance);

#[derive(Clone)]
enum V2Instance {
    Worker {
        worker: Arc<ActiveWorker>,
        _lease: Arc<GenerationLease>,
    },
    Fixture(TestModuleHandler),
}

#[derive(Clone)]
pub(crate) struct V2Ref(Weak<ActiveWorker>);

impl V2Ref {
    pub(super) fn capture(slot: crate::modules::registry::Selection) -> Option<Self> {
        Some(Self(Arc::downgrade(slot.runtime.as_ref()?.v2()?)))
    }

    pub(in crate::modules) fn upgrade(&self) -> Option<V2Handle> {
        V2Handle::admit(self.0.upgrade()?)
    }
}

impl V2Handle {
    fn admit(worker: Arc<ActiveWorker>) -> Option<Self> {
        let lease = worker.admission.acquire()?;
        Some(Self(V2Instance::Worker {
            worker,
            _lease: lease,
        }))
    }

    pub(super) fn worker(&self) -> Option<&Arc<ActiveWorker>> {
        match &self.0 {
            V2Instance::Worker { worker, .. } => Some(worker),
            V2Instance::Fixture(_) => None,
        }
    }

    pub(in crate::modules) fn plan_gateway<T: DeserializeOwned>(
        &self,
        request: emp_modules::gateway_plan::Request,
    ) -> Result<T, String> {
        self.call_typed(request.into())
    }

    pub(in crate::modules) fn plan_aggregate(
        &self,
        input: emp_modules::aggregate_plan::Request,
        deadline: Option<std::time::Instant>,
        runtime: &tokio::runtime::Runtime,
    ) -> Result<Result<emp_modules::aggregate_plan::BindingPlan, String>, String> {
        let (request, ids) = input.into_indexed();
        let mut ids: Vec<_> = ids.into_iter().map(Some).collect();
        self.call_typed_until::<emp_modules::aggregate::BindingPlan>(
            Command::Aggregate { request },
            deadline,
            runtime,
        )?
        .take_ids(&mut ids)
        .map(Ok)
        .ok_or_else(|| "invalid_module_reply".into())
    }

    pub(super) fn call_typed_until<T: DeserializeOwned>(
        &self,
        command: Command,
        deadline: Option<std::time::Instant>,
        runtime: &tokio::runtime::Runtime,
    ) -> Result<T, String> {
        let Some(deadline) = deadline else {
            return self.call_typed(command);
        };
        let worker = self.clone();
        runtime.block_on(async move {
            if std::time::Instant::now() >= deadline {
                return Err("module_timeout".into());
            }
            let call = tokio::task::spawn_blocking(move || match worker.0 {
                V2Instance::Worker { worker, _lease } => {
                    worker.call_until(&command, Some(deadline))
                }
                V2Instance::Fixture(run) => run(command).map_err(str::to_owned),
            });
            let reply = tokio::time::timeout_at(deadline.into(), call)
                .await
                .map_err(|_| "module_timeout")?
                .map_err(|_| "module_unavailable")??;
            serde_json::from_value(reply).map_err(|_| "invalid_module_reply".into())
        })
    }

    pub(super) fn call_typed<T: DeserializeOwned>(&self, command: Command) -> Result<T, String> {
        let reply = match &self.0 {
            V2Instance::Worker { worker, .. } => worker.call(&command),
            V2Instance::Fixture(run) => run(command).map_err(str::to_owned),
        }?;
        serde_json::from_value(reply).map_err(|_| "invalid_module_reply".into())
    }
}

impl Modules {
    pub(super) fn v2(&self, module: Module) -> Option<V2Handle> {
        self.v2_in(module, self.registry.running(module))
    }

    pub(in crate::modules) fn v2_in(
        &self,
        module: Module,
        slot: crate::modules::registry::Selection,
    ) -> Option<V2Handle> {
        match slot.runtime {
            Some(Runtime::V2(worker)) => V2Handle::admit(worker),
            None if slot.error.is_none() && self.registry_error().is_none() => {
                Some(V2Handle(V2Instance::Fixture(test_module_handler(module)?)))
            }
            _ => None,
        }
    }

    pub(super) fn legacy_active(&self, module: Module) -> bool {
        self.v2(module).is_some()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{LegacyRuntime, Path};

    impl LegacyRuntime {
        pub(crate) fn hold_for_test(&self, modules: &super::Modules) -> Option<super::V2Handle> {
            modules.v2(self.0)
        }

        pub(crate) fn team_artifact(&self, root: &Path, version: &str) -> String {
            use sha2::{Digest, Sha256};
            use std::{fs, os::unix::fs::PermissionsExt};
            let hello = serde_json::json!({
                "module": self.0,
                "version": version,
                "module_version": version,
                "protocol": emp_modules::legacy_v2::PROTOCOL,
                "host_api": emp_modules::legacy_v2::HOST_API,
            });
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' '{hello}'\nwhile read -r request; do\n\
                 printf '%s\\n' '{{\"value\":\"export default {{}}\",\"error\":null}}'\ndone\n"
            );
            let digest = format!("{:x}", Sha256::digest(script.as_bytes()));
            let path = root.join(format!("{}-{digest}", self.0.id()));
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            digest
        }
    }
}

pub(in crate::modules) fn team_worker(state: &crate::app::ServerState) -> Option<V2Ref> {
    let modules = &state.backend.modules;
    V2Ref::capture(modules.registry.running(Module::Team))
}
