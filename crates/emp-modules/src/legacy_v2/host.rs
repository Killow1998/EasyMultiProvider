use super::{Command, HOST_API, Hello, Module, PROTOCOL, Reply};
use crate::peer::{ProcessDiagnostics, StderrCapture};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::{Child, Command as Process, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    time::Duration,
};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub type ChildHandle = Arc<Mutex<Option<Child>>>;
pub trait ChildMonitor: Send {
    fn has_exited(&self, child: &mut Child) -> io::Result<bool>;
    fn wait(&self, child: &mut Child) -> io::Result<ExitStatus>;
}

pub struct Worker {
    module: Module,
    pub module_version: String,
    pub panel: String,
    pub child: ChildHandle,
    commands: Option<SyncSender<Vec<u8>>>,
    replies: Receiver<Vec<u8>>,
    diagnostics: Option<ProcessDiagnostics>,
    stderr: Option<StderrCapture>,
    monitor: Option<Box<dyn ChildMonitor>>,
}

impl Worker {
    pub fn open(
        mut process: Process,
        module: Module,
        diagnostics: Option<ProcessDiagnostics>,
        capture_stderr: impl FnOnce(&ProcessDiagnostics, &mut Process) -> io::Result<StderrCapture>,
        activating: bool,
        manage: impl FnOnce(&Child) -> io::Result<Option<Box<dyn ChildMonitor>>>,
    ) -> Result<Self, &'static str> {
        let start_failed = |stage: &str, error: &dyn std::fmt::Debug| {
            if let Some(log) = &diagnostics {
                log.identified(None, false);
                log.event(
                    "module_start_failed",
                    json!({"stage":stage,"error":format!("{error:?}")}),
                );
            }
            "module_start_failed"
        };
        process
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let stderr = diagnostics
            .as_ref()
            .map(|log| capture_stderr(log, &mut process))
            .transpose()
            .map_err(|error| start_failed("capture_stderr", &error))?;
        let mut child = process
            .spawn()
            .map_err(|error| start_failed("spawn", &error))?;
        drop(process);
        let monitor = match manage(&child) {
            Ok(wait) => wait,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(start_failed("attach_process_tree", &error));
            }
        };
        let mut writer = child.stdin.take().expect("piped stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
        let (sender, replies) = mpsc::sync_channel(1);
        let (commands, input) = mpsc::sync_channel::<Vec<u8>>(1);
        let control = diagnostics.clone();
        let mut worker = Self {
            module,
            module_version: String::new(),
            panel: String::new(),
            child: Arc::new(Mutex::new(Some(child))),
            commands: Some(commands),
            replies,
            diagnostics: diagnostics.clone(),
            stderr,
            monitor,
        };
        std::thread::Builder::new()
            .name(format!("empmod-{}", module.id()))
            .spawn(move || {
                let reason = loop {
                    let mut line = Vec::new();
                    match reader
                        .by_ref()
                        .take(MAX_FRAME_BYTES as u64)
                        .read_until(b'\n', &mut line)
                    {
                        Ok(0) => break "eof",
                        Ok(_) if line.last() == Some(&b'\n') => {}
                        Ok(_) => break "invalid_frame",
                        Err(_) => break "read_failed",
                    }
                    if sender.send(line).is_err() {
                        return;
                    }
                    let Ok(message) = input.recv() else { return };
                    if writer.write_all(&message).is_err() {
                        break "write_failed";
                    }
                };
                if let Some(log) = control {
                    log.event("module_control_closed", json!({"reason":reason}));
                }
            })
            .map_err(|error| start_failed("start_control_thread", &error))?;
        let line = worker
            .replies
            .recv_timeout(Duration::from_secs(5))
            .map_err(|error| start_failed("receive_hello", &error))?;
        let hello: Hello = serde_json::from_slice(&line)
            .map_err(|_| worker.bad_frame("invalid_module_handshake"))?;
        if hello.module != module || hello.protocol != PROTOCOL || hello.host_api != Some(HOST_API)
        {
            return Err("incompatible_module");
        }
        worker.module_version = hello
            .module_version
            .filter(|version| !version.is_empty())
            .ok_or("invalid_module_handshake")?;
        if let Some(log) = &worker.diagnostics {
            log.identified(Some(&worker.module_version), false);
            if activating {
                log.phase("activating");
            }
        }
        let panel = worker
            .call(&Command::ReadPanel)?
            .map_err(|_| "invalid_module_panel")?;
        worker.panel = serde_json::from_value(panel).map_err(|_| "invalid_module_panel")?;
        if worker.panel.is_empty() {
            return Err("invalid_module_panel");
        }
        Ok(worker)
    }

    pub fn call(&mut self, command: &Command) -> Result<Result<Value, String>, &'static str> {
        let mut message = serde_json::to_vec(command).map_err(|_| "invalid_module_command")?;
        if message.len() >= MAX_FRAME_BYTES {
            return Ok(Err("invalid_module_command".into()));
        }
        message.push(b'\n');
        self.commands
            .as_ref()
            .expect("module command channel")
            .try_send(message)
            .map_err(|_| "module_stopped")?;
        let line = self
            .replies
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "module_unresponsive")?;
        let reply: Reply =
            serde_json::from_slice(&line).map_err(|_| self.bad_frame("invalid_module_reply"))?;
        Ok(match reply.error {
            Some(error) => Err(error),
            None => Ok(reply.value),
        })
    }
    fn bad_frame(&self, error: &'static str) -> &'static str {
        if let Some(log) = &self.diagnostics {
            log.event("module_control_closed", json!({"reason":"invalid_frame"}));
        }
        error
    }

    pub fn retire(&mut self, reason: &'static str, handoff: bool) -> io::Result<ExitStatus> {
        let Some(mut child) = self
            .child
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        else {
            return Err(io::Error::other("module exit unavailable"));
        };
        if let Some(log) = &self.diagnostics {
            log.identified(None, false);
            log.retiring(reason);
        }
        self.commands.take();
        if self.module == Module::Aero && !handoff {
            let until = std::time::Instant::now() + Duration::from_secs(5);
            let mut running = || match &self.monitor {
                Some(monitor) => matches!(monitor.has_exited(&mut child), Ok(false)),
                None => matches!(child.try_wait(), Ok(None)),
            };
            while std::time::Instant::now() < until && running() {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "关闭 Aero 命令通道后按固定间隔等待其自行退出，再执行强制清理"
                )]
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if !handoff {
            let _ = child.kill();
        }
        let status = match self.monitor.take() {
            Some(monitor) => monitor.wait(&mut child),
            None => child.wait(),
        };
        drop(self.stderr.take());
        if let Some(log) = &self.diagnostics {
            log.exited(&status);
        }
        status
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.retire("worker_dropped", false);
    }
}
