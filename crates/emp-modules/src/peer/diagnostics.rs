use super::{Handlers, Peer, Side};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::ExitStatus,
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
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
    stderr_text: bool,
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
                stderr_text: false,
                pending: Vec::new(),
            }),
        }))
    }

    pub fn identified(&self, version: Option<&str>, stderr_text: bool) {
        let (version, pending) = {
            let mut state = self.0.state.lock().unwrap();
            if state.version.is_some() {
                return;
            }
            let version = version.unwrap_or("unknown").to_owned();
            state.version = Some(version.clone());
            state.stderr_text = stderr_text;
            (version, std::mem::take(&mut state.pending))
        };
        for (event, fields) in pending {
            if event != "module_stderr" || stderr_text {
                self.emit(event, fields, &version);
            }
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
            if event == "module_stderr" && !state.stderr_text {
                return;
            }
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

    pub fn capture_reader(&self, reader: impl Read + Send + 'static) -> io::Result<JoinHandle<()>> {
        let log = self.clone();
        std::thread::Builder::new()
            .name("emp-module-stderr".into())
            .spawn(move || log.drain(BufReader::new(reader), Instant::now))
    }

    fn drain(&self, mut reader: impl BufRead, now: impl Fn() -> Instant) {
        const WINDOW: Duration = Duration::from_secs(1);
        const LINE_LIMIT: usize = 2048;
        const RECORD_LIMIT: usize = 64;
        let mut window = now();
        let mut new_line = true;
        let mut records = 0;
        let mut lines = 0;
        let mut line = Vec::new();
        let mut dropped = 0;
        let mut reported = 0;
        let result = (|| -> io::Result<()> {
            loop {
                let bytes = reader.fill_buf()?;
                if bytes.is_empty() {
                    lines += usize::from(!new_line);
                    if !line.is_empty() {
                        self.event(
                            "module_stderr",
                            json!({"message":String::from_utf8_lossy(&line).trim_end()}),
                        );
                    }
                    return Ok(());
                }
                let size = bytes
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(bytes.len(), |end| end + 1);
                let done = bytes[size - 1] == b'\n';
                let at = now();
                if new_line && at.duration_since(window) >= WINDOW {
                    if dropped > reported {
                        self.event("module_stderr_dropped", json!({"bytes":dropped - reported}));
                    }
                    window = at;
                    records = 0;
                    dropped = 0;
                    reported = 0;
                }
                let keep = if records < RECORD_LIMIT {
                    size.min(LINE_LIMIT - line.len())
                } else {
                    0
                };
                line.extend_from_slice(&bytes[..keep]);
                reader.consume(size);
                dropped += size - keep;
                if reported == 0 && dropped != 0 {
                    reported = dropped;
                    self.event("module_stderr_dropped", json!({"bytes":reported}));
                }
                new_line = done;
                if done {
                    if !line.is_empty() {
                        self.event(
                            "module_stderr",
                            json!({"message":String::from_utf8_lossy(&line).trim_end()}),
                        );
                        line.clear();
                    }
                    lines += 1;
                    records += 1;
                }
            }
        })();
        if dropped > reported {
            self.event("module_stderr_dropped", json!({"bytes":dropped - reported}));
        }
        if lines != 0 {
            self.event("module_stderr_summary", json!({"lines":lines}));
        }
        if let Err(error) = result {
            self.event(
                "module_stderr_read_failed",
                json!({"io_kind":format!("{:?}", error.kind())}),
            );
        }
    }
}

pub struct StderrCapture {
    stop: Option<Box<dyn FnOnce() + Send>>,
    reader: Option<JoinHandle<()>>,
}

impl StderrCapture {
    pub fn new(stop: impl FnOnce() + Send + 'static, reader: JoinHandle<()>) -> Self {
        Self {
            stop: Some(Box::new(stop)),
            reader: Some(reader),
        }
    }
}

impl Drop for StderrCapture {
    fn drop(&mut self) {
        self.stop.take().unwrap()();
        let _ = self.reader.take().unwrap().join();
    }
}

#[cfg(test)]
mod tests {
    use super::ProcessDiagnostics;
    use std::{
        io,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    #[test]
    fn stderr_reports_the_first_discard_and_regains_its_quota() {
        let elapsed = Arc::new(AtomicBool::new(false));
        let advanced = elapsed.clone();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let sink = recorded.clone();
        let log = ProcessDiagnostics::new("aero", 1, move |event, fields| {
            if event == "module_stderr_dropped" {
                advanced.store(true, Ordering::Release);
            }
            sink.lock().unwrap().push((event, fields.clone()));
        });
        log.identified(Some("1.0.0"), true);
        let start = Instant::now();
        let input = "first window\n".repeat(65) + "next window\n";
        log.drain(io::Cursor::new(input), || {
            start + Duration::from_secs(u64::from(elapsed.load(Ordering::Acquire)))
        });
        let events = recorded.lock().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|(event, _)| *event == "module_stderr")
                .count(),
            65
        );
        assert_eq!(events[64].0, "module_stderr_dropped");
        assert_eq!(events[65].1["message"], "next window");
    }
}
