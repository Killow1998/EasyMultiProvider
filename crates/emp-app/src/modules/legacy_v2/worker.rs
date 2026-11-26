use crate::modules::call_error_code;
use emp_modules::{
    Command, Module,
    legacy_v2::{HOST_API, Hello, PROTOCOL, Reply},
    peer::CallError,
};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command as Process, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    time::Duration,
};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub(super) type ChildHandle = Arc<Mutex<Option<Child>>>;

pub(super) struct Worker {
    module: Module,
    pub(super) module_version: String,
    pub(super) panel: String,
    pub(super) child: ChildHandle,
    commands: Option<SyncSender<Vec<u8>>>,
    replies: Receiver<Vec<u8>>,
}

impl Worker {
    pub(super) fn open(path: &Path, module: Module) -> Result<Self, &'static str> {
        let mut process = Process::new(path);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            process.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        let mut child = process
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "module_start_failed")?;
        let mut writer = child.stdin.take().expect("piped stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
        let (sender, replies) = mpsc::sync_channel(1);
        let (commands, input) = mpsc::sync_channel::<Vec<u8>>(1);
        let mut worker = Self {
            module,
            module_version: String::new(),
            panel: String::new(),
            child: Arc::new(Mutex::new(Some(child))),
            commands: Some(commands),
            replies,
        };
        std::thread::Builder::new()
            .name(format!("empmod-{}", module.id()))
            .spawn(move || {
                loop {
                    let mut line = Vec::new();
                    if reader
                        .by_ref()
                        .take(MAX_FRAME_BYTES as u64)
                        .read_until(b'\n', &mut line)
                        .is_err()
                        || line.last() != Some(&b'\n')
                        || sender.send(line).is_err()
                    {
                        break;
                    }
                    let Ok(message) = input.recv() else { break };
                    if writer.write_all(&message).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| "module_start_failed")?;
        let line = worker
            .replies
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "module_start_failed")?;
        let hello: Hello = serde_json::from_slice(&line).map_err(|_| "invalid_module_handshake")?;
        if hello.module != module || hello.protocol != PROTOCOL || hello.host_api != Some(HOST_API)
        {
            return Err("incompatible_module");
        }
        worker.module_version = hello
            .module_version
            .filter(|version| !version.is_empty())
            .ok_or("invalid_module_handshake")?;
        let panel = worker
            .call(&Command::ReadPanel)?
            .map_err(|_| "invalid_module_panel")?;
        worker.panel = serde_json::from_value(panel).map_err(|_| "invalid_module_panel")?;
        if worker.panel.is_empty() {
            return Err("invalid_module_panel");
        }
        Ok(worker)
    }

    pub(super) fn call(
        &mut self,
        command: &Command,
    ) -> Result<Result<Value, String>, &'static str> {
        let mut message = serde_json::to_vec(command).map_err(|_| "invalid_module_command")?;
        if message.len() >= MAX_FRAME_BYTES {
            return Ok(Err("invalid_module_command".into()));
        }
        message.push(b'\n');
        self.commands
            .as_ref()
            .expect("module command channel")
            .try_send(message)
            .map_err(|_| call_error_code(CallError::Disconnected))?;
        let line = self
            .replies
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| call_error_code(CallError::TimedOut))?;
        let reply: Reply =
            serde_json::from_slice(&line).map_err(|_| call_error_code(CallError::InvalidFrame))?;
        Ok(match reply.error {
            Some(error) => Err(error),
            None => Ok(reply.value),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.commands.take();
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .expect("module child");
        if self.module == Module::Aero {
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while matches!(child.try_wait(), Ok(None)) && std::time::Instant::now() < until {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "关闭 Aero 命令通道后按固定间隔等待其自行退出，再执行强制清理"
                )]
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}
