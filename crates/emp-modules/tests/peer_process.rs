#![cfg(unix)]

use emp_modules::peer::{CallError, ErrorCode, Handlers, Peer, PendingRequest, Side};
use emp_test_support::{Deadline, Observation, OwnedChild, test_timeout};
use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::{self, BufReader, PipeReader, PipeWriter, Write},
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

const CHILD_MODE: &str = "EMP_TEST_API3_PEER";

fn budget() -> Duration {
    test_timeout(Duration::from_secs(5)).duration()
}

fn module(mode: &str, handlers: Handlers) -> (Peer, OwnedChild) {
    let (reader, writer, child) = spawn_module(mode);
    let peer = Peer::connect(Side::Host, reader, writer, handlers).unwrap();
    (peer, child)
}

fn spawn_module(mode: &str) -> (BufReader<PipeReader>, PipeWriter, OwnedChild) {
    let (reader, stdout) = io::pipe().unwrap();
    let (stdin, writer) = io::pipe().unwrap();
    let mut command = Command::new("sh");
    command
        .args(["-c", r#"exec "$@" 3>&1 1>&2"#, "sh"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "module_fixture", "--nocapture"])
        .env(CHILD_MODE, mode)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(Stdio::null());
    let child = OwnedChild::spawn(command).unwrap();
    (BufReader::new(reader), writer, child)
}

#[test]
fn module_fixture() {
    let Ok(mode) = std::env::var(CHILD_MODE) else {
        return;
    };
    match mode.as_str() {
        "broken-write" => return check_broken_write_pipe(),
        "broken-write-duplicate-request" => {
            return check_protocol_error_while_draining(
                Request::new("m:1".to_owned().into(), "host.active".into(), ()).into(),
            );
        }
        "broken-write-invalid-request" => {
            return check_protocol_error_while_draining(
                Request::new("h:1".to_owned().into(), "host.echo".into(), ()).into(),
            );
        }
        "broken-write-invalid-cancellation" => {
            for params in [json!({}), json!({"id": "h:1"})] {
                check_protocol_error_while_draining(
                    Notification::new("$/cancelRequest".into(), params).into(),
                );
            }
            return;
        }
        _ => {}
    }
    let mut output = OpenOptions::new().write(true).open("/dev/fd/3").unwrap();
    let mut input = BufReader::new(io::stdin());
    if matches!(
        mode.as_str(),
        "oversized" | "wrong-prefix" | "duplicate-key" | "truncated"
    ) {
        let request = Message::read(&mut input).unwrap().unwrap();
        assert!(matches!(request, Message::Request(req) if req.id == "h:1".to_owned().into()));
        match mode.as_str() {
            "oversized" => output
                .write_all(b"Content-Length: 16777217\r\n\r\n")
                .unwrap(),
            "wrong-prefix" => Message::Response(Response::new_ok("m:1".to_owned().into(), true))
                .write(&mut output)
                .unwrap(),
            "duplicate-key" => {
                let json = r#"{"id":"h:1","result":[{"ready":false,"ready":true}]}"#;
                write!(output, "Content-Length: {}\r\n\r\n{json}", json.len()).unwrap();
            }
            "truncated" => {
                output.write_all(b"Content-Length: 100\r\n\r\n{").unwrap();
                output.flush().unwrap();
                return;
            }
            _ => unreachable!(),
        }
        assert!(Message::read(&mut input).unwrap().is_none());
        return;
    }
    let mut handlers = Handlers::default();
    handlers.register("module.echo", |params, _, _| Ok(params));
    handlers.register("module.callback", |params, token, peer| {
        let reply = peer.call("host.echo", params, budget()).unwrap();
        peer.notify("host.finished", json!([reply, token.is_cancelled()]))
            .unwrap();
        Ok(reply)
    });
    handlers.register("module.panic", |_, _, _| panic!("fixture handler panic"));
    handlers.register("module.oversized", |_, _, _| {
        Ok(Value::String("x".repeat(16 * 1024 * 1024)))
    });
    let gates = Arc::new(Mutex::new(HashMap::new()));
    let waiting = gates.clone();
    handlers.register("module.gated", move |params, token, peer| {
        let key = params.as_u64().unwrap();
        let (release, gate) = mpsc::channel();
        waiting.lock().unwrap().insert(key, release);
        let (early, early_ran) = mpsc::channel();
        let callback = peer.clone();
        token.on_cancel(move || {
            early.send(()).unwrap();
            let _ = callback.notify("host.cancelled", json!(key));
        });
        peer.notify("host.started", params.clone()).unwrap();
        gate.recv_timeout(budget()).unwrap();
        let (late, late_ran) = mpsc::channel();
        token.on_cancel(move || late.send(()).unwrap());
        let callbacks = early_ran.try_recv().is_ok() && late_ran.try_recv().is_ok();
        assert_eq!(callbacks, token.is_cancelled(), "on_cancel callbacks");
        peer.notify("host.finished", json!([params, token.is_cancelled()]))
            .unwrap();
        Ok(params)
    });
    handlers.register("module.release", move |params, _, _| {
        gates
            .lock()
            .unwrap()
            .remove(&params.as_u64().unwrap())
            .unwrap()
            .send(())
            .unwrap();
        Ok(Value::Null)
    });
    handlers.register("module.exit", |_, _, _| std::process::exit(0));
    if mode == "cancellation" {
        let (reader, writer) = io::pipe().unwrap();
        let peer = Peer::connect(Side::Module, input, writer, handlers).unwrap();
        let mut reader = BufReader::new(reader);
        let mut finished = None;
        while let Some(message) = Message::read(&mut reader).unwrap() {
            if matches!(&message, Message::Notification(notification) if notification.method == "host.finished")
            {
                assert!(finished.replace(message).is_none());
                continue;
            }
            message.write(&mut output).unwrap();
            if let Message::Response(response) = &message
                && let Some(Message::Notification(marker)) = &finished
                && response.response_result.as_ref().ok() == marker.params.get(0)
            {
                finished.take().unwrap().write(&mut output).unwrap();
            }
        }
        peer.wait().unwrap();
    } else {
        let result = Peer::connect(Side::Module, input, output, handlers)
            .unwrap()
            .wait();
        if mode == "duplicate-id" {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn a_module_calls_back_while_the_host_waits_and_unknown_methods_fail() {
    let mut handlers = Handlers::default();
    handlers.register("host.echo", |params, _, _| {
        Ok(json!(["host replied", params]))
    });
    let (peer, _child) = module("peer", handlers);
    let host = peer.handle();
    assert_eq!(
        host.call("module.callback", json!(17), budget()).unwrap(),
        json!(["host replied", 17])
    );
    assert!(matches!(
        host.call("module.unknown", Value::Null, budget()),
        Err(CallError::Remote(error)) if error.code == ErrorCode::MethodNotFound as i32
    ));
}

#[test]
fn out_of_order_responses_reach_the_correct_waiters() {
    let mut handlers = Handlers::default();
    let (started, starting) = mpsc::channel();
    handlers.register("host.started", move |params, _, _| {
        started.send(params).unwrap();
        Ok(Value::Null)
    });
    let (peer, _child) = module("peer", handlers);
    let host = peer.handle();
    let slow = host.start_request("module.gated", json!(1)).unwrap();
    assert_eq!(starting.recv_timeout(budget()).unwrap(), json!(1));
    let fast = host.start_request("module.echo", json!(2)).unwrap();
    assert_eq!(fast.wait(budget()).unwrap(), json!(2));
    host.call("module.release", json!(1), budget()).unwrap();
    assert_eq!(slow.wait(budget()).unwrap(), json!(1));
}

#[test]
fn an_oversized_reply_fails_only_its_request() {
    let mut handlers = Handlers::default();
    let (started, starting) = mpsc::channel();
    handlers.register("host.started", move |params, _, _| {
        started.send(params).unwrap();
        Ok(Value::Null)
    });
    let (peer, _child) = module("peer", handlers);
    let host = peer.handle();
    let first = host.start_request("module.gated", json!(1)).unwrap();
    assert_eq!(starting.recv_timeout(budget()).unwrap(), json!(1));
    let second = host.start_request("module.gated", json!(2)).unwrap();
    assert_eq!(starting.recv_timeout(budget()).unwrap(), json!(2));

    let Err(CallError::Remote(error)) = host.call("module.oversized", Value::Null, budget()) else {
        panic!("an oversized reply must return an RPC error");
    };
    assert_eq!(error.code, ErrorCode::InternalError as i32);
    assert_eq!(error.message, "invalid frame length");
    assert_eq!(error.data, None);

    host.call("module.release", json!(2), budget()).unwrap();
    assert_eq!(second.wait(budget()).unwrap(), json!(2));
    host.call("module.release", json!(1), budget()).unwrap();
    assert_eq!(first.wait(budget()).unwrap(), json!(1));
}

#[test]
fn an_oversized_notification_reports_a_disconnected_peer() {
    let (peer, _child) = module("peer", Handlers::default());
    let host = peer.handle();
    host.close();
    let oversized = Value::String("x".repeat(16 * 1024 * 1024));
    assert!(matches!(
        host.notify("module.echo", oversized),
        Err(CallError::Disconnected)
    ));
}

#[test]
fn cancellation_releases_the_waiter_before_the_handler_and_reaches_its_token() {
    let mut handlers = Handlers::default();
    let (started, starting) = mpsc::channel();
    let (finished, finishing) = mpsc::channel();
    let (cancelled, cancellation) = mpsc::channel();
    handlers.register("host.cancelled", move |params, _, _| {
        cancelled.send(params).unwrap();
        Ok(Value::Null)
    });
    handlers.register("host.started", move |params, _, _| {
        started.send(params).unwrap();
        Ok(Value::Null)
    });
    handlers.register("host.finished", move |params, _, _| {
        finished.send(params).unwrap();
        Ok(Value::Null)
    });
    let (peer, _child) = module("cancellation", handlers);
    let host = peer.handle();
    let request = host.start_request("module.gated", json!(1)).unwrap();
    assert_eq!(starting.recv_timeout(budget()).unwrap(), json!(1));
    cancel_while_waiting(request);
    assert_eq!(cancellation.recv_timeout(budget()).unwrap(), json!(1));
    host.call("module.release", json!(1), budget()).unwrap();
    assert_eq!(finishing.recv_timeout(budget()).unwrap(), json!([1, true]));
    assert_eq!(
        host.call("module.echo", json!(2), budget()).unwrap(),
        json!(2)
    );
}

#[test]
fn cancelling_a_parent_does_not_block_an_active_callback() {
    let mut handlers = Handlers::default();
    let (started, starting) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (finished, finishing) = mpsc::channel();
    let gate = Mutex::new(gate);
    handlers.register("host.echo", move |params, _, _| {
        started.send(()).unwrap();
        gate.lock().unwrap().recv_timeout(budget()).unwrap();
        Ok(params)
    });
    handlers.register("host.finished", move |params, _, _| {
        finished.send(params).unwrap();
        Ok(Value::Null)
    });
    let (peer, _child) = module("cancellation", handlers);
    let host = peer.handle();
    let parent = host.start_request("module.callback", json!(5)).unwrap();
    starting.recv_timeout(budget()).unwrap();
    cancel_while_waiting(parent);
    host.call("module.echo", json!(null), budget()).unwrap();
    release.send(()).unwrap();
    assert_eq!(finishing.recv_timeout(budget()).unwrap(), json!([5, true]));
    assert_eq!(
        host.call("module.echo", json!(6), budget()).unwrap(),
        json!(6)
    );
}

fn cancel_while_waiting(request: PendingRequest) {
    let canceller = request.canceller();
    let (entered, entering) = mpsc::channel();
    let waiter = Observation::spawn(move |probe| {
        probe.observe(|deadline| {
            request.wait_registered(deadline.remaining(), || entered.send(()).unwrap())
        });
    });
    let result = waiter.begin(
        Deadline::after(test_timeout(Duration::from_secs(5))),
        "cancelled waiter",
    );
    entering.recv_timeout(budget()).unwrap();
    canceller.cancel();
    assert!(matches!(result.wait().unwrap(), Err(CallError::Cancelled)));
}

fn wire_peer(handlers: Handlers) -> (Observation<Message>, Peer, PipeWriter) {
    let (input, inbound) = io::pipe().unwrap();
    let (output, writer) = io::pipe().unwrap();
    let outbound = Observation::spawn(move |probe| {
        let mut output = BufReader::new(output);
        while probe.observe(|_| Message::read(&mut output).unwrap().unwrap()) {}
    });
    let peer = Peer::connect(Side::Host, BufReader::new(input), writer, handlers).unwrap();
    (outbound, peer, inbound)
}

fn outbound_frame(outbound: &Observation<Message>) -> Message {
    outbound
        .begin(
            Deadline::after(test_timeout(Duration::from_secs(5))),
            "outbound peer frame",
        )
        .wait()
        .unwrap()
}

#[test]
fn timeout_claims_the_request_before_a_late_reply() {
    let (outbound, peer, mut inbound) = wire_peer(Handlers::default());
    let host = peer.handle();
    let pending = host.start_request("module.late", Value::Null).unwrap();
    let Message::Request(request) = outbound_frame(&outbound) else {
        panic!("expected the request that will time out");
    };
    let (preparing, prepare) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let waiter = Observation::spawn(move |probe| {
        probe.observe(|deadline| {
            let deadline = *deadline;
            pending.wait_before_cancel_frame(Duration::ZERO, move || {
                preparing.send(()).unwrap();
                paused.recv_timeout(deadline.remaining()).unwrap();
            })
        });
    });
    let result = waiter.begin(
        Deadline::after(test_timeout(Duration::from_secs(5))),
        "timed out waiter",
    );
    prepare.recv_timeout(budget()).unwrap();

    let confirmation = host.start_request("module.confirm", Value::Null).unwrap();
    let Message::Request(confirm) = outbound_frame(&outbound) else {
        panic!("expected the confirmation request");
    };
    Message::from(Response::new_ok(request.id.clone(), "late"))
        .write(&mut inbound)
        .unwrap();
    Message::from(Response::new_ok(confirm.id, "confirmed"))
        .write(&mut inbound)
        .unwrap();
    assert_eq!(confirmation.wait(budget()).unwrap(), json!("confirmed"));

    resume.send(()).unwrap();
    assert!(matches!(result.wait().unwrap(), Err(CallError::TimedOut)));
    let Message::Notification(cancel) = outbound_frame(&outbound) else {
        panic!("expected a cancellation notification");
    };
    assert_eq!(cancel.method, "$/cancelRequest");
    assert_eq!(cancel.params, json!({"id": request.id}));
}

#[test]
fn child_exit_disconnects_every_waiter() {
    let mut handlers = Handlers::default();
    let (started, starting) = mpsc::channel();
    handlers.register("host.started", move |_, _, _| {
        started.send(()).unwrap();
        Ok(Value::Null)
    });
    let (peer, _child) = module("peer", handlers);
    let host = peer.handle();
    let first = host.start_request("module.gated", json!(1)).unwrap();
    let second = host.start_request("module.gated", json!(2)).unwrap();
    let prepared = host.prepare_request("module.echo", Value::Null).unwrap();
    starting.recv_timeout(budget()).unwrap();
    starting.recv_timeout(budget()).unwrap();
    host.notify("module.exit", Value::Null).unwrap();
    assert!(matches!(first.wait(budget()), Err(CallError::Disconnected)));
    assert!(matches!(
        second.wait(budget()),
        Err(CallError::Disconnected)
    ));
    assert!(matches!(
        host.start_request("module.echo", Value::Null),
        Err(CallError::RequestNotSent)
    ));
    assert!(matches!(
        prepared.enqueue(None),
        Err(CallError::RequestNotSent)
    ));
}

/// Discards frames and holds the second one until the test decides whether
/// its write completes.
struct HoldSecondFrame {
    flushed: usize,
    gate: Option<(mpsc::Sender<()>, mpsc::Receiver<bool>)>,
}

impl Write for HoldSecondFrame {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.flushed == 1
            && let Some((entered, release)) = self.gate.take()
            && !{
                entered.send(()).unwrap();
                release.recv_timeout(budget()).unwrap()
            }
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushed += 1;
        Ok(())
    }
}

#[test]
fn a_closed_read_pipe_settles_each_request_by_how_far_it_was_written() {
    for (cancel, write_completes, expected) in [
        (false, true, "Err(Disconnected)"),
        (false, false, "Err(RequestNotSent)"),
        (true, true, "Err(Cancelled)"),
    ] {
        let (reader, output) = io::pipe().unwrap();
        let (entered, writing) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let peer = Peer::connect(
            Side::Host,
            BufReader::new(reader),
            HoldSecondFrame {
                flushed: 0,
                gate: Some((entered, gate)),
            },
            Handlers::default(),
        )
        .unwrap();
        let host = peer.handle();
        let written = host.start_request("module.echo", json!(1)).unwrap();
        let in_write = host.start_request("module.echo", json!(2)).unwrap();
        writing.recv_timeout(budget()).unwrap();
        let queued = host.start_request("module.echo", json!(3)).unwrap();
        drop(output);
        let result = queued.wait(budget());
        assert!(
            matches!(result, Err(CallError::RequestNotSent)),
            "{result:?}"
        );
        let result = written.wait(budget());
        assert!(matches!(result, Err(CallError::Disconnected)), "{result:?}");
        if cancel {
            in_write.canceller().cancel();
        } else {
            release.send(write_completes).unwrap();
        }
        assert_eq!(format!("{:?}", in_write.wait(budget())), expected);
        let _ = release.send(write_completes);
        peer.join().unwrap();
    }
}

#[test]
fn invalid_frames_disconnect_and_report_the_protocol_error() {
    for mode in ["wrong-prefix", "oversized", "duplicate-key"] {
        let (peer, mut child) = module(mode, Handlers::default());
        let host = peer.handle();
        assert!(
            matches!(
                host.call("module.echo", Value::Null, budget()),
                Err(CallError::Disconnected)
            ),
            "{mode}"
        );
        assert_eq!(
            peer.wait().unwrap_err().kind(),
            io::ErrorKind::InvalidData,
            "{mode}"
        );
        let exit = child
            .wait_until(Deadline::after(test_timeout(Duration::from_secs(5))))
            .unwrap();
        assert!(exit.status.success(), "{mode}");
    }
}

#[test]
fn inbound_request_ids_are_canonical_and_fit_fixed_error_replies() {
    let mut handlers = Handlers::default();
    handlers.register("host.oversized", |_, _, _| {
        Ok(Value::String("x".repeat(16 * 1024 * 1024)))
    });
    let (outbound, peer, mut inbound) = wire_peer(handlers);
    let longest = RequestId::from(format!("m:{}", u64::MAX));
    Message::from(Request::new(longest.clone(), "host.oversized".into(), ()))
        .write(&mut inbound)
        .unwrap();
    let Message::Response(response) = outbound_frame(&outbound) else {
        panic!("expected a fixed error reply for the longest request ID");
    };
    assert_eq!(response.id, longest);
    let error = response.response_result.unwrap_err();
    assert_eq!(error.code, ErrorCode::InternalError as i32);
    assert_eq!(error.message, "invalid frame length");
    assert_eq!(error.data, None);

    Message::from(Request::new(
        "m:01".to_owned().into(),
        "host.unknown".into(),
        (),
    ))
    .write(&mut inbound)
    .unwrap();
    drop(inbound);
    assert_eq!(peer.wait().unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn truncated_frame_keeps_the_read_error_kind_and_public_message() {
    let (peer, mut child) = module("truncated", Handlers::default());
    assert!(matches!(
        peer.handle().call("module.echo", Value::Null, budget()),
        Err(CallError::Disconnected)
    ));
    let error = peer.wait().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(error.to_string(), "cannot read peer frame");
    assert!(
        child
            .wait_until(Deadline::after(test_timeout(Duration::from_secs(5))))
            .unwrap()
            .status
            .success()
    );
}

struct GateSecondFrame {
    pipe: PipeWriter,
    first_flush: bool,
    gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}

impl Write for GateSecondFrame {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.first_flush
            && let Some((entered, release)) = self.gate.take()
        {
            entered.send(()).unwrap();
            release.recv_timeout(budget()).unwrap();
        }
        self.pipe.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pipe.flush()?;
        self.first_flush = true;
        Ok(())
    }
}

#[test]
fn a_broken_write_pipe_releases_unsent_requests_and_keeps_written_replies() {
    run_broken_write_fixture("broken-write");
}

fn run_broken_write_fixture(mode: &str) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "module_fixture", "--nocapture"])
        .env(CHILD_MODE, mode);
    let output = OwnedChild::output(
        command,
        Deadline::after(test_timeout(Duration::from_secs(15))),
    )
    .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn check_broken_write_pipe() {
    let exited;
    let (input, writer) = io::pipe().unwrap();
    let (reader, mut output) = io::pipe().unwrap();
    let (entered, writing) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (started, starting) = mpsc::channel();
    let (finish, finishing) = mpsc::channel();
    let finishing = Mutex::new(finishing);
    let (called, callbacks) = mpsc::channel();
    let mut handlers = Handlers::default();
    handlers.register("host.active", move |_, token, _| {
        started.send(token).unwrap();
        finishing.lock().unwrap().recv_timeout(budget()).unwrap();
        Ok(Value::Null)
    });
    handlers.register("host.unexpected", move |params, _, _| {
        called.send(params).unwrap();
        Ok(Value::Null)
    });
    let peer = Peer::connect(
        Side::Host,
        BufReader::new(reader),
        GateSecondFrame {
            pipe: writer,
            first_flush: false,
            gate: Some((entered, gate)),
        },
        handlers,
    )
    .unwrap();
    let host = peer.handle();
    exited = Observation::spawn(move |probe| {
        probe.observe(|_| peer.wait());
    });
    let written = host.start_request("module.echo", json!(1)).unwrap();
    let failing = host.start_request("module.echo", json!(2)).unwrap();
    writing.recv_timeout(budget()).unwrap();
    let queued = host.start_request("module.echo", json!(3)).unwrap();
    let mut input = BufReader::new(input);
    let Some(Message::Request(received)) = Message::read(&mut input).unwrap() else {
        panic!("expected the request written before stdin closed");
    };
    assert_eq!(received.params, json!(1));
    Message::Request(Request::new(
        "m:1".to_owned().into(),
        "host.active".to_owned(),
        Value::Null,
    ))
    .write(&mut output)
    .unwrap();
    let token = starting.recv_timeout(budget()).unwrap();
    drop(input);
    let (registered, registration) = mpsc::channel();
    let waiter = Observation::spawn(move |probe| {
        probe.observe(|deadline| {
            queued.wait_registered(deadline.remaining(), || registered.send(()).unwrap())
        });
    });
    let queued_result = waiter.begin(
        Deadline::after(test_timeout(Duration::from_secs(10))),
        "queued waiter after write failure",
    );
    registration.recv_timeout(budget()).unwrap();
    let write_failure = exited.begin(
        Deadline::after(test_timeout(Duration::from_secs(5))),
        "write failure while stdout is open",
    );
    let disconnect_deadline = Deadline::after(test_timeout(Duration::from_secs(1)));
    release.send(()).unwrap();
    let result = queued_result.wait_for(disconnect_deadline).unwrap();
    assert!(
        matches!(result, Err(CallError::RequestNotSent)),
        "{result:?}"
    );
    assert_eq!(
        write_failure.wait().unwrap().unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    assert!(matches!(
        failing.wait(budget()),
        Err(CallError::RequestNotSent)
    ));
    assert!(matches!(
        host.start_request("module.echo", json!(4)),
        Err(CallError::RequestNotSent)
    ));
    let cancelled_on_drop = token.is_cancelled();
    finish.send(()).unwrap();
    Message::Request(Request::new(
        "m:2".to_owned().into(),
        "host.unexpected".to_owned(),
        json!("request"),
    ))
    .write(&mut output)
    .unwrap();
    Message::Notification(Notification::new(
        "host.unexpected".to_owned(),
        json!("notification"),
    ))
    .write(&mut output)
    .unwrap();
    Message::Response(Response::new_ok(received.id, 1))
        .write(&mut output)
        .unwrap();
    assert_eq!(written.wait(budget()).unwrap(), json!(1));
    drop(output);
    assert_eq!(
        callbacks.recv_timeout(budget()),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(
        cancelled_on_drop,
        "active request was not cancelled on peer drop"
    );
}

#[test]
fn a_broken_write_pipe_still_rejects_a_duplicate_in_flight_request_id() {
    run_broken_write_fixture("broken-write-duplicate-request");
}

#[test]
fn a_broken_write_pipe_still_rejects_an_invalid_request_id() {
    run_broken_write_fixture("broken-write-invalid-request");
}

#[test]
fn a_broken_write_pipe_still_rejects_invalid_cancellation() {
    run_broken_write_fixture("broken-write-invalid-cancellation");
}

fn check_protocol_error_while_draining(invalid: Message) {
    let (input, writer) = io::pipe().unwrap();
    let (reader, mut output) = io::pipe().unwrap();
    let (reader_exited, reader_exit) = mpsc::channel();
    let (started, starting) = mpsc::channel();
    let (finish, finishing) = mpsc::channel();
    let finishing = Mutex::new(finishing);
    let mut handlers = Handlers::default();
    handlers.register("host.active", move |_, token, _| {
        started.send(token).unwrap();
        finishing.lock().unwrap().recv_timeout(budget()).unwrap();
        Ok(Value::Null)
    });
    let peer = Peer::connect_observed(
        Side::Host,
        BufReader::new(reader),
        writer,
        handlers,
        move |error| reader_exited.send(error).unwrap(),
        || {},
    )
    .unwrap();
    let host = peer.handle();
    let sent = host.start_request("module.echo", json!(1)).unwrap();
    let mut input = BufReader::new(input);
    let Some(Message::Request(request)) = Message::read(&mut input).unwrap() else {
        panic!("expected the request written before stdin closed");
    };
    assert_eq!(request.id, RequestId::from("h:1".to_owned()));
    Message::Request(Request::new(
        "m:1".to_owned().into(),
        "host.active".into(),
        (),
    ))
    .write(&mut output)
    .unwrap();
    let token = starting.recv_timeout(budget()).unwrap();

    drop(input);
    host.notify("module.notify", Value::Null).unwrap();
    assert_eq!(peer.wait().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    assert!(token.is_cancelled());

    let mut frames = Vec::new();
    invalid.write(&mut frames).unwrap();
    Message::Response(Response::new_ok(request.id, 1))
        .write(&mut frames)
        .unwrap();
    output.write_all(&frames).unwrap();
    let result = sent.wait(budget());
    assert!(
        matches!(result, Err(CallError::Disconnected)),
        "{invalid:?}: {result:?}"
    );
    assert_eq!(
        reader_exit.recv_timeout(budget()).unwrap(),
        Some(io::ErrorKind::InvalidData),
        "{invalid:?}"
    );
    finish.send(()).unwrap();
}

#[test]
fn an_unknown_method_cannot_reuse_an_in_flight_request_id() {
    let (reader, writer, mut child) = spawn_module("duplicate-id");
    let mut injection = writer.try_clone().unwrap();
    let (started, starting) = mpsc::channel();
    let mut handlers = Handlers::default();
    handlers.register("host.started", move |_, _, _| {
        started.send(()).unwrap();
        Ok(Value::Null)
    });
    let peer = Peer::connect(Side::Host, reader, writer, handlers).unwrap();
    let request = peer
        .handle()
        .start_request("module.gated", json!(1))
        .unwrap();
    starting.recv_timeout(budget()).unwrap();
    Message::Request(Request::new(
        "h:1".to_owned().into(),
        "module.unknown".into(),
        (),
    ))
    .write(&mut injection)
    .unwrap();
    drop(injection);
    assert!(matches!(
        request.wait(budget()),
        Err(CallError::Disconnected)
    ));
    peer.wait().unwrap();
    let exit = child
        .wait_until(Deadline::after(test_timeout(Duration::from_secs(5))))
        .unwrap();
    assert!(exit.status.success());
}

#[test]
fn a_panicking_handler_replies_with_internal_error_and_releases_its_id() {
    let (mut reader, writer, child) = spawn_module("peer");
    let responses = Observation::spawn(move |probe| {
        while probe.observe(|_| Message::read(&mut reader).unwrap().unwrap()) {}
    });
    let (mut writer, mut child) = (writer, child);
    let id = RequestId::from("h:1".to_owned());
    for method in ["module.panic", "module.echo"] {
        Message::Request(Request::new(id.clone(), method.into(), 7))
            .write(&mut writer)
            .unwrap();
        let message = responses
            .begin(
                Deadline::after(test_timeout(Duration::from_secs(5))),
                "handler response",
            )
            .wait()
            .unwrap();
        let Message::Response(response) = message else {
            panic!("expected a response, got {message:?}");
        };
        assert_eq!(response.id, id);
        if method == "module.panic" {
            assert_eq!(
                response.response_result.unwrap_err().code,
                ErrorCode::InternalError as i32
            );
        } else {
            assert_eq!(response.response_result.unwrap(), json!(7));
        }
    }
    drop(writer);
    let exit = child
        .wait_until(Deadline::after(test_timeout(Duration::from_secs(5))))
        .unwrap();
    assert!(exit.status.success());
}
