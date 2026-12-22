use super::{
    MANIFEST, ModuleProcess, SIDEBAND, budget, fixture, read_request, sideband, write_initialize,
    write_response,
};
use crate::tests::{internal_events_contract::live_journal, wait_for};
use emp_modules::peer::{CallError, Handlers, ProcessDiagnostics};
use emp_test_support::{Deadline, test_timeout};
use serde_json::{Value, json};
use std::{
    io::{self, BufReader, Read, Write},
    sync::mpsc,
    time::Duration,
};

const CHUNK: usize = 64 * 1024;
const CHUNKS: usize = 64;

pub(super) fn child(mut output: impl Write, close: &str) {
    let mut input = BufReader::new(io::stdin());
    let initialize = read_request(&mut input, "module.initialize");
    if close == "undeclared" {
        writeln!(io::stderr(), "startup diagnostic").unwrap();
        write_initialize(&mut output, &initialize, MANIFEST);
        return;
    }
    let mut manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    manifest["capabilities"] = json!({"diagnostics":1});
    write_initialize(&mut output, &initialize, &manifest.to_string());
    let gate = sideband();
    let flood = std::thread::spawn(move || {
        let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
        let mut side = deadline.io(&gate);
        side.read_exact(&mut [0]).unwrap();
        writeln!(io::stderr(), "startup diagnostic").unwrap();
        side.read_exact(&mut [0]).unwrap();
        let chunk = [b'x'; CHUNK];
        for index in 0..CHUNKS {
            let mut stderr = io::stderr().lock();
            stderr.write_all(&chunk).unwrap();
            stderr.write_all(b"\n").unwrap();
            if index == 0 {
                side.write_all(b"r").unwrap();
            }
        }
        side.read_exact(&mut [0]).unwrap();
    });
    let echo = read_request(&mut input, "module.ping");
    write_response(&mut output, &echo, "true");
    read_request(&mut input, "module.close");
    flood.join().unwrap();
    if close == "broken" {
        output
            .write_all(b"Content-Length: 24\r\n\r\nnot-a-frame-with-private")
            .unwrap();
        output.flush().unwrap();
    }
}

#[test]
fn stderr_flood_keeps_control_responsive_and_records_eof_and_bad_frames() {
    super::registry::with_registry_server(async |server, root| {
        let diagnostics = server.state.backend.diagnostics.clone();
        for (generation, close, reason) in [(17, "broken", "invalid_frame"), (18, "normal", "eof")]
        {
            let (consumed, startup) = mpsc::channel();
            let (entered, gated) = mpsc::channel();
            let (release, released) = mpsc::channel::<()>();
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let mut command = fixture(&format!("diagnostics-{close}"));
            command
                .env(SIDEBAND, listener.local_addr().unwrap().to_string())
                .env("RUST_TEST_THREADS", "1");
            let journal = diagnostics.clone();
            let log =
                ProcessDiagnostics::new("fixture-module", generation, move |event, fields| {
                    journal.journal.event("warning", event, fields);
                    if event == "module_stderr" && fields["message"] == "startup diagnostic" {
                        consumed.send(()).unwrap();
                    }
                });
            let (process, _) = ModuleProcess::start_observed(
                command,
                root,
                Handlers::default(),
                budget(),
                None,
                log.clone(),
            )
            .await
            .unwrap();
            let (mut gate, _) = tokio::time::timeout(budget(), listener.accept())
                .await
                .unwrap()
                .unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            gate.write_all(b"p").await.unwrap();
            startup.recv_timeout(budget()).unwrap();
            log.phase("active");
            diagnostics
                .journal
                .gate_next_event("module_stderr", move || {
                    entered.send(()).unwrap();
                    let _ = released.recv();
                });
            gate.write_all(b"s").await.unwrap();
            assert_eq!(
                tokio::time::timeout(budget(), gate.read_u8())
                    .await
                    .unwrap()
                    .unwrap(),
                b'r'
            );
            gated.recv_timeout(budget()).unwrap();
            let peer = process.connection();
            assert_eq!(
                peer.call(
                    "module.ping",
                    json!({"request":"s12d-private-request"}),
                    budget()
                )
                .unwrap(),
                true
            );
            gate.write_all(b"x").await.unwrap();
            let error = peer
                .call("module.close", Value::Null, budget())
                .unwrap_err();
            assert!(matches!(error, CallError::Disconnected), "{error}");
            drop(release);
            process.stop().await.unwrap();
            let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
            wait_for(&deadline, || {
                let events = live_journal(root);
                events.iter().any(|event| {
                    event["event"] == "module_stderr_dropped"
                        && event["fields"]["generation"] == generation
                })
            });
            let events =
                crate::tests::internal_events_contract::flushed_journal(root, &server.state);
            let records: Vec<_> = events
                .iter()
                .filter(|event| event["fields"]["generation"] == generation)
                .collect();
            assert!(records.iter().all(|event| {
                let fields = &event["fields"];
                fields["version"] == "1.0.0"
                    && fields["module"] == "fixture-module"
                    && matches!(fields["phase"].as_str(), Some("probe" | "active"))
            }));
            assert!(records.iter().any(|event| event["event"] == "module_stderr"
                && event["fields"]["message"] == "startup diagnostic"
                && event["fields"]["phase"] == "probe"));
            assert!(
                records.iter().any(|event| event["event"] == "module_stderr"
                    && event["fields"]["phase"] == "active")
            );
            assert!(
                records
                    .iter()
                    .filter(|event| event["event"] == "module_stderr_dropped")
                    .map(|event| event["fields"]["bytes"].as_u64().unwrap())
                    .sum::<u64>()
                    >= ((CHUNK - 2048) * CHUNKS) as u64
            );
            assert!(
                records
                    .iter()
                    .any(|event| event["event"] == "module_control_closed"
                        && event["fields"]["reason"] == reason)
            );
            assert!(
                records
                    .iter()
                    .any(|event| event["event"] == "module_process_exit")
            );
            let contents = serde_json::to_string(&events).unwrap();
            for forbidden in [
                "s12d-private-request",
                "not-a-frame-with-private",
                "Content-Length:",
            ] {
                assert!(!contents.contains(forbidden));
            }
        }
    });
}

#[test]
fn undeclared_api3_stderr_is_counted_without_recording_text() {
    super::registry::with_registry_server(async |server, root| {
        let journal = server.state.backend.diagnostics.clone();
        let log = ProcessDiagnostics::new("fixture-module", 19, move |event, fields| {
            journal.journal.event("warning", event, fields);
        });
        let (process, _) = ModuleProcess::start_observed(
            fixture("diagnostics-undeclared"),
            root,
            Handlers::default(),
            budget(),
            None,
            log,
        )
        .await
        .unwrap();
        process.stop().await.unwrap();
        let events = crate::tests::internal_events_contract::flushed_journal(root, &server.state);
        assert!(
            events
                .iter()
                .any(|event| event["event"] == "module_stderr_summary"
                    && event["fields"]["generation"] == 19
                    && event["fields"]["lines"].as_u64().unwrap() >= 1)
        );
        assert!(
            events
                .iter()
                .all(|event| event["fields"]["generation"] != 19
                    || event["event"] != "module_stderr")
        );
        assert!(
            !events
                .iter()
                .any(|event| event.to_string().contains("startup diagnostic"))
        );
    });
}
