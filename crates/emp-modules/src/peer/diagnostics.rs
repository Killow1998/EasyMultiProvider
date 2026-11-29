use super::{Handlers, Peer, Side};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::{Command, ExitStatus},
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

type Sink = dyn Fn(&'static str, &Value) + Send + Sync;

#[derive(Clone)]
pub struct ProcessDiagnostics(Arc<Process>);

struct Process {
    sink: Box<Sink>,
    module: &'static str,
    generation: u64,
    state: Mutex<State>,
}

struct State {
    phase: &'static str,
    version: Option<String>,
    pending: Vec<(&'static str, Value)>,
}

impl ProcessDiagnostics {
    pub fn connect(
        self,
        side: Side,
        reader: impl BufRead + Send + 'static,
        writer: impl Write + Send + 'static,
        handlers: Handlers,
    ) -> io::Result<Peer> {
        let write = self.clone();
        Peer::connect_with_exit(
            side,
            reader,
            writer,
            handlers,
            move |kind| {
                let reason = match kind {
                    None => "eof",
                    Some(io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof) => {
                        "invalid_frame"
                    }
                    Some(_) => "read_failed",
                };
                self.event("module_control_closed", json!({"reason":reason}));
            },
            move |kind| {
                if let Some(kind) = kind {
                    write.event(
                        "module_control_closed",
                        json!({"reason":"write_failed","io_kind":format!("{kind:?}")}),
                    );
                }
            },
        )
    }

    pub fn new(
        module: &'static str,
        generation: u64,
        sink: impl Fn(&'static str, &Value) + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Process {
            sink: Box::new(sink),
            module,
            generation,
            state: Mutex::new(State {
                phase: "probe",
                version: None,
                pending: Vec::new(),
            }),
        }))
    }

    pub fn identified(&self, version: Option<&str>) {
        let (version, pending) = {
            let mut state = self.0.state.lock().unwrap();
            let version = state
                .version
                .get_or_insert_with(|| version.unwrap_or("unknown").into());
            (version.clone(), std::mem::take(&mut state.pending))
        };
        for (event, fields) in pending {
            self.emit(event, fields, &version);
        }
    }

    pub fn phase(&self, phase: &'static str) {
        self.0.state.lock().unwrap().phase = phase;
    }

    pub fn retiring(&self, reason: &'static str) {
        {
            let mut state = self.0.state.lock().unwrap();
            if std::mem::replace(&mut state.phase, "retiring") == "retiring" {
                return;
            }
        }
        self.event("module_retiring", json!({"reason":reason}));
    }

    pub fn exited(&self, status: &io::Result<ExitStatus>) {
        self.event(
            "module_process_exit",
            match status {
                Ok(status) => json!({"exit_code":status.code(),"status":status.to_string()}),
                Err(error) => {
                    json!({"reason":"wait_failed","io_kind":format!("{:?}", error.kind())})
                }
            },
        );
    }

    pub fn event(&self, event: &'static str, mut fields: Value) {
        let version = {
            let mut state = self.0.state.lock().unwrap();
            fields["phase"] = json!(state.phase);
            let Some(version) = &state.version else {
                state.pending.push((event, fields));
                return;
            };
            version.clone()
        };
        self.emit(event, fields, &version);
    }

    fn emit(&self, event: &'static str, mut fields: Value, version: &str) {
        fields["module"] = json!(self.0.module);
        fields["version"] = json!(version);
        fields["generation"] = json!(self.0.generation);
        (self.0.sink)(event, &fields);
    }

    pub fn capture(&self, command: &mut Command) -> io::Result<JoinHandle<()>> {
        let (reader, writer) = io::pipe()?;
        let capture = self.capture_reader(reader)?;
        command.stderr(writer);
        Ok(capture)
    }

    pub fn capture_reader(&self, reader: impl Read + Send + 'static) -> io::Result<JoinHandle<()>> {
        let log = self.clone();
        std::thread::Builder::new()
            .name("emp-module-stderr".into())
            .spawn(move || log.drain(BufReader::new(reader)))
    }

    fn drain(&self, mut reader: impl BufRead) {
        const LINE_LIMIT: u64 = 2048;
        const RECORD_LIMIT: usize = 64;
        let mut line = Vec::new();
        let mut dropped = 0;
        let result = (|| -> io::Result<()> {
            for _ in 0..RECORD_LIMIT {
                line.clear();
                if reader
                    .by_ref()
                    .take(LINE_LIMIT)
                    .read_until(b'\n', &mut line)?
                    == 0
                {
                    return Ok(());
                }
                if !line.ends_with(b"\n") {
                    dropped += reader.skip_until(b'\n')?;
                }
                self.event(
                    "module_stderr",
                    json!({"message":String::from_utf8_lossy(&line).trim_end()}),
                );
            }
            loop {
                let size = reader.fill_buf()?.len();
                if size == 0 {
                    return Ok(());
                }
                reader.consume(size);
                dropped += size;
            }
        })();
        if dropped != 0 {
            self.event("module_stderr_dropped", json!({"bytes":dropped}));
        }
        if let Err(error) = result {
            self.event(
                "module_stderr_read_failed",
                json!({"io_kind":format!("{:?}", error.kind())}),
            );
        }
    }
}
