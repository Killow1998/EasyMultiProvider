use super::{
    callbacks::{CallbackHost, GenerationCallbacks},
    registry::Admission,
};
use crate::{process_tree::ProcessTree, util::random_hex};
use axum::http::HeaderValue;
use emp_modules::{
    handshake::{AERO_ID, INITIALIZE, Initialize, Initialized},
    manifest::{Contribution, HOST_API_V3, ManifestError, ModuleManifest},
    peer::{CallError, Handlers, Peer, PeerHandle, ProcessDiagnostics, Side, StderrCapture},
};
use std::{
    fmt, io,
    io::BufReader,
    num::NonZeroU16,
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};
use tokio::sync::{oneshot, watch};

#[cfg(unix)]
use crate::process_tree::pipes::{Reader, Writer, interruptible};
#[cfg(windows)]
use std::io::{PipeReader as Reader, PipeWriter as Writer};

pub(crate) fn capture_stderr(
    log: &ProcessDiagnostics,
    command: &mut Command,
) -> io::Result<StderrCapture> {
    let (reader, writer) = io::pipe()?;
    command.stderr(writer);
    #[cfg(unix)]
    {
        let (_, unused) = io::pipe()?;
        let (reader, _, stop) = interruptible(reader, unused)?;
        Ok(StderrCapture::new(
            move || drop(stop),
            log.capture_reader(reader)?,
        ))
    }
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let reader = log.capture_reader(StderrPipe {
            reader,
            stopped,
            drain: None,
        })?;
        let thread = reader.thread().clone();
        Ok(StderrCapture::new(
            move || {
                stop.store(true, Ordering::Release);
                thread.unpark();
            },
            reader,
        ))
    }
}

#[cfg(windows)]
struct StderrPipe {
    reader: Reader,
    stopped: Arc<std::sync::atomic::AtomicBool>,
    drain: Option<usize>,
}

#[cfg(windows)]
impl io::Read for StderrPipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        use std::{os::windows::io::AsRawHandle, ptr::null_mut, sync::atomic::Ordering};
        use windows_sys::Win32::{Foundation::ERROR_BROKEN_PIPE, System::Pipes::PeekNamedPipe};
        while !buffer.is_empty() {
            let stopping = self.stopped.load(Ordering::Acquire);
            let mut available = 0;
            // SAFETY: The reader owns the pipe handle and available is a writable DWORD.
            if unsafe {
                PeekNamedPipe(
                    self.reader.as_raw_handle(),
                    null_mut(),
                    0,
                    null_mut(),
                    &mut available,
                    null_mut(),
                )
            } == 0
            {
                let error = io::Error::last_os_error();
                return if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
                    Ok(0)
                } else {
                    Err(error)
                };
            }
            if stopping {
                let remaining = self.drain.get_or_insert(available as usize);
                if *remaining == 0 {
                    return Ok(0);
                }
                available = available.min(*remaining as u32);
            }
            let size = buffer.len().min(available as usize);
            if size == 0 {
                thread::park_timeout(Duration::from_millis(20));
                continue;
            }
            let count = self.reader.read(&mut buffer[..size])?;
            if let Some(remaining) = &mut self.drain {
                *remaining -= count;
            }
            return Ok(count);
        }
        Ok(0)
    }
}

pub struct ModuleProcess {
    connection: PeerHandle,
    pub(crate) data_endpoint: Option<DataEndpoint>,
    pub(crate) state_check: bool,
    generation: Arc<Generation>,
    exit: oneshot::Receiver<io::Result<ExitStatus>>,
    pub(crate) diagnostics: Option<ProcessDiagnostics>,
}

struct Generation {
    tree: ProcessTree,
    admission: Arc<Admission>,
    disconnected: watch::Sender<bool>,
    callbacks: Option<GenerationCallbacks>,
}

impl Generation {
    fn invalidate(&self) {
        self.disconnected.send_if_modified(|closed| {
            if *closed {
                return false;
            }
            self.tree.request_group_stop();
            if let Some(callbacks) = &self.callbacks {
                callbacks.revoke();
            }
            *closed = true;
            true
        });
    }
}

pub struct ValidatedManifest {
    id: String,
    pub(crate) module_version: String,
    contributions: Vec<Contribution<HeaderValue>>,
}

impl ValidatedManifest {
    fn validate(manifest: ModuleManifest) -> Result<Self, Vec<ManifestError>> {
        manifest.validate_for_activation(HOST_API_V3)?;
        let contributions = manifest
            .contributions
            .into_iter()
            .enumerate()
            .map(|(index, contribution)| {
                Ok(match contribution {
                    Contribution::HttpRoute {
                        id,
                        method,
                        path,
                        auth,
                    } => {
                        let id = HeaderValue::from_str(&id)
                            .map_err(|_| vec![ManifestError::InvalidRouteId { index, id }])?;
                        Contribution::HttpRoute {
                            id,
                            method,
                            path,
                            auth,
                        }
                    }
                    Contribution::InferenceBackend {
                        id,
                        responses,
                        compact,
                    } => Contribution::InferenceBackend {
                        id,
                        responses,
                        compact,
                    },
                    Contribution::Hook { phase } => Contribution::Hook { phase },
                    Contribution::AggregatePlan {} => Contribution::AggregatePlan {},
                    Contribution::DecisionPlan {} => Contribution::DecisionPlan {},
                    Contribution::GatewayPlan {} => Contribution::GatewayPlan {},
                    Contribution::StateDirectory {} => Contribution::StateDirectory {},
                    Contribution::ClaudeCliCallbacks {} => Contribution::ClaudeCliCallbacks {},
                    Contribution::Catalog => Contribution::Catalog,
                    Contribution::SettingsSection { section } => {
                        Contribution::SettingsSection { section }
                    }
                    Contribution::Panel { .. } => unreachable!("validated ESM panel"),
                    Contribution::EsmPanel(panel) => Contribution::EsmPanel(panel),
                })
            })
            .collect::<Result<_, Vec<ManifestError>>>()?;
        Ok(Self {
            id: manifest.id,
            module_version: manifest.module_version,
            contributions,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn into_parts(self) -> (String, Vec<Contribution<HeaderValue>>) {
        (self.id, self.contributions)
    }
}

#[derive(Clone)]
pub(crate) struct DataEndpoint {
    pub(crate) port: NonZeroU16,
    pub(crate) authorization: HeaderValue,
    pub(crate) disconnected: watch::Receiver<bool>,
    pub(crate) callbacks: Option<GenerationCallbacks>,
}

#[derive(Debug)]
pub enum StartError {
    Host(io::Error),
    Executable(io::Error),
    Handshake(CallError),
    InvalidManifest(serde_json::Error),
    Manifest(Vec<ManifestError>),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(error) | Self::Executable(error) => write!(f, "无法启动模组进程: {error}"),
            Self::Handshake(error) => write!(f, "模组初始化失败: {error}"),
            Self::InvalidManifest(error) => write!(f, "无法读取模组 manifest: {error}"),
            Self::Manifest(errors) => {
                f.write_str("模组 manifest 校验失败")?;
                for error in errors {
                    write!(f, "\n{error}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for StartError {}

impl ModuleProcess {
    pub async fn start(
        command: Command,
        state_dir: &Path,
        handlers: Handlers,
        timeout: Duration,
        callbacks: Option<&CallbackHost>,
    ) -> Result<(Self, ValidatedManifest), StartError> {
        Self::start_with_connector(
            command,
            state_dir,
            handlers,
            timeout,
            Peer::connect,
            || {},
            (callbacks, None),
        )
        .await
    }

    pub(crate) async fn start_observed(
        command: Command,
        state_dir: &Path,
        handlers: Handlers,
        timeout: Duration,
        callbacks: Option<&CallbackHost>,
        diagnostics: ProcessDiagnostics,
    ) -> Result<(Self, ValidatedManifest), StartError> {
        let observed = diagnostics.clone();
        Self::start_with_connector(
            command,
            state_dir,
            handlers,
            timeout,
            move |side, reader, writer, handlers| observed.connect(side, reader, writer, handlers),
            || {},
            (callbacks, Some(diagnostics.clone())),
        )
        .await
        .inspect_err(|_| diagnostics.identified(None, false))
    }

    pub(crate) async fn start_with_connector(
        mut command: Command,
        state_dir: &Path,
        handlers: Handlers,
        timeout: Duration,
        connect: impl FnOnce(Side, BufReader<Reader>, Writer, Handlers) -> io::Result<Peer>,
        process_exited: impl FnOnce() + Send + 'static,
        (callbacks, diagnostics): (Option<&CallbackHost>, Option<ProcessDiagnostics>),
    ) -> Result<(Self, ValidatedManifest), StartError> {
        let initialize = Initialize {
            host_api: HOST_API_V3,
            state_dir: state_dir.to_path_buf(),
            callback_port: callbacks.map(|host| host.port),
            module_bearer: random_hex(32)
                .map_err(|error| StartError::Host(io::Error::other(error)))?,
            core_bearer: random_hex(32)
                .map_err(|error| StartError::Host(io::Error::other(error)))?,
        };
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {}", initialize.module_bearer))
                .expect("hex bearer is a valid header value");
        authorization.set_sensitive(true);
        let params = serde_json::to_value(&initialize).map_err(|error| {
            StartError::Host(io::Error::new(io::ErrorKind::InvalidInput, error))
        })?;
        let (module_stdin, writer) = io::pipe().map_err(StartError::Host)?;
        let (reader, module_stdout) = io::pipe().map_err(StartError::Host)?;
        command.stderr(Stdio::null());
        let stderr_reader = diagnostics
            .as_ref()
            .map(|log| capture_stderr(log, &mut command))
            .transpose()
            .map_err(StartError::Host)?;
        #[cfg(unix)]
        let (reader, writer, close_pipes) =
            interruptible(reader, writer).map_err(StartError::Host)?;
        ProcessTree::configure(
            &mut command,
            #[cfg(windows)]
            windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
        );
        command.stdin(module_stdin).stdout(module_stdout);
        let (monitor, start_monitor) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        thread::Builder::new()
            .name("emp-module-monitor".into())
            .spawn(move || {
                if let Ok(wait) = start_monitor.recv() {
                    wait();
                }
            })
            .map_err(StartError::Host)?;
        let mut child = command.spawn().map_err(|error| {
            let invalid_executable = matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            );
            #[cfg(unix)]
            let invalid_executable = invalid_executable
                || error.raw_os_error() == Some(rustix::io::Errno::NOEXEC.raw_os_error());
            #[cfg(target_os = "macos")]
            let invalid_executable = invalid_executable
                || matches!(
                    error.raw_os_error(),
                    Some(libc::EBADEXEC | libc::EBADARCH | libc::EBADMACHO)
                );
            #[cfg(windows)]
            let invalid_executable = invalid_executable
                || matches!(
                    error.raw_os_error().map(|code| code as u32),
                    Some(
                        windows_sys::Win32::Foundation::ERROR_BAD_EXE_FORMAT
                            | windows_sys::Win32::Foundation::ERROR_EXE_MACHINE_TYPE_MISMATCH
                    )
                );
            if invalid_executable {
                StartError::Executable(error)
            } else {
                StartError::Host(error)
            }
        })?;
        drop(command);
        let tree = match ProcessTree::attach(&child) {
            Ok(tree) => tree,
            Err(error) => {
                let _ = child.kill();
                let status = child.wait();
                if let Some(log) = &diagnostics {
                    log.exited(&status);
                }
                return Err(StartError::Host(error));
            }
        };
        let (signal, disconnected) = watch::channel(false);
        let admission = Arc::new(Admission::default());
        let generation = Arc::new(Generation {
            tree,
            disconnected: signal,
            callbacks: callbacks
                .map(|host| host.prepare(&initialize.core_bearer, admission.clone())),
            admission,
        });
        let peer = match connect(Side::Host, BufReader::new(reader), writer, handlers) {
            Ok(peer) => peer,
            Err(error) => {
                generation.invalidate();
                let status = generation.tree.wait(&mut child);
                if let Some(log) = &diagnostics {
                    log.exited(&status);
                }
                return Err(StartError::Host(error));
            }
        };
        let connection = peer.handle();
        let on_disconnect = generation.clone();
        connection.on_disconnect(move || on_disconnect.invalidate());
        let monitored = generation.clone();
        let monitored_diagnostics = diagnostics.clone();
        let (finished, exit) = oneshot::channel();
        monitor
            .send(Box::new(move || {
                let status = monitored
                    .tree
                    .wait_with_group_stop(&mut child, || monitored.invalidate());
                #[cfg(unix)]
                drop(close_pipes);
                process_exited();
                let joined = peer.join();
                drop(stderr_reader);
                if let Some(log) = &monitored_diagnostics {
                    log.exited(&status);
                }
                let _ = finished.send(joined.and(status));
            }))
            .expect("module monitor is waiting for the child");
        let mut process = Self {
            connection,
            data_endpoint: None,
            state_check: false,
            generation,
            exit,
            diagnostics,
        };
        let connection = process.connection();
        let result = tokio::task::spawn_blocking(move || {
            let value = connection
                .call(INITIALIZE, params, timeout)
                .map_err(StartError::Handshake)?;
            let (
                Initialized {
                    manifest,
                    data_port,
                },
                capabilities,
            ) = Initialized::from_runtime_probe(value).map_err(StartError::InvalidManifest)?;
            let manifest = ValidatedManifest::validate(manifest).map_err(StartError::Manifest)?;
            Ok((manifest, data_port, capabilities))
        })
        .await
        .map_err(|error| StartError::Host(io::Error::other(error)))
        .and_then(|result| result);
        if let Some(log) = &process.diagnostics {
            log.identified(
                result
                    .as_ref()
                    .ok()
                    .map(|(manifest, _, _)| manifest.module_version.as_str()),
                result
                    .as_ref()
                    .is_ok_and(|(_, _, capabilities)| capabilities.diagnostics),
            );
        }
        match result {
            Ok((manifest, data_port, capabilities)) => {
                process.state_check = capabilities.state_check;
                process.data_endpoint = data_port.map(|port| DataEndpoint {
                    port,
                    authorization,
                    disconnected,
                    callbacks: process.generation.callbacks.clone().map(|mut callbacks| {
                        callbacks.claude_cli = manifest.id() == AERO_ID
                            && manifest
                                .contributions
                                .contains(&Contribution::ClaudeCliCallbacks {});
                        callbacks
                    }),
                });
                Ok((process, manifest))
            }
            Err(error) => {
                let _ = process.retire("", "handshake_failed").await;
                Err(error)
            }
        }
    }

    pub(super) fn admission(&self) -> Arc<Admission> {
        self.generation.admission.clone()
    }

    pub fn connection(&self) -> PeerHandle {
        self.connection.clone()
    }

    pub(crate) fn disconnected(&self) -> watch::Receiver<bool> {
        self.generation.disconnected.subscribe()
    }

    pub(crate) fn authorize_callbacks(&self) {
        if let Some(callbacks) = &self.generation.callbacks {
            callbacks.register(self.disconnected());
        }
    }

    pub async fn stop(mut self) -> io::Result<ExitStatus> {
        self.generation.invalidate();
        (&mut self.exit).await.map_err(io::Error::other)?
    }

    pub(crate) async fn retire(mut self, id: &str, reason: &'static str) -> io::Result<ExitStatus> {
        if let Some(log) = &self.diagnostics {
            log.retiring(reason);
        }
        if id == AERO_ID {
            self.connection.close_output();
            if let Ok(result) = tokio::time::timeout(Duration::from_secs(5), &mut self.exit).await {
                return result.map_err(io::Error::other)?;
            }
        }
        self.stop().await
    }
}

impl Drop for ModuleProcess {
    fn drop(&mut self) {
        self.generation.invalidate();
    }
}
