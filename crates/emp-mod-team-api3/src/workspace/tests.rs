use super::*;

#[test]
fn weekly_budget_supersedes_daily_and_limit_is_inclusive() {
    let enforce = |value| enforce_budget(serde_json::from_value(value).unwrap());
    assert_eq!(
        enforce(json!({"day":1,"used":2,"limit":2})),
        Err(Denied::DailyBudgetReached)
    );
    assert_eq!(
        enforce(
            json!({"day":1,"used":2,"limit":2,"weekly":{"day":1,"used":2,"limit":3,"kind":"weekly_usd"}})
        ),
        Ok(())
    );
    assert_eq!(
        enforce(
            json!({"day":1,"used":0,"limit":2,"weekly":{"day":1,"used":3,"limit":3,"kind":"weekly_usd"}})
        ),
        Err(Denied::WeeklyBudgetReached)
    );
}

#[test]
fn budget_maps_workspace_permission_failures_separately_from_network_failures() {
    for status in [401, 403] {
        assert_eq!(
            budget_failure(failure(status, "fixture")),
            Denied::ShareUnavailable
        );
    }
    assert_eq!(
        budget_failure(failure(503, "fixture")),
        Denied::BudgetUnavailable
    );
}

#[cfg(unix)]
#[test]
fn cancelled_check_does_not_query_tail_after_waiting_for_the_report_lock() {
    use emp_modules::{
        manifest::HookPhase,
        peer::{Handlers, Peer, Side},
    };
    use std::{
        io::BufReader,
        sync::{atomic::AtomicUsize, mpsc},
    };

    let (host_input, module_output) = io::pipe().unwrap();
    let (module_input, host_output) = io::pipe().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let tails = calls.clone();
    let mut handlers = Handlers::default();
    handlers.register(USAGE_TAIL, move |_, _, _| {
        tails.fetch_add(1, Ordering::Relaxed);
        Ok(Value::Null)
    });
    let host = Peer::connect(
        Side::Host,
        BufReader::new(host_input),
        host_output,
        handlers,
    )
    .unwrap();
    let client = Arc::new(Client::new().unwrap());
    let (checking, entering) = mpsc::channel();
    let (cancelled, cancellation) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let mut handlers = Handlers::default();
    let check = client.clone();
    let phase = HookPhase::CheckAccess;
    handlers.register(phase.method(), move |_, cancel, peer| {
        let cancelled = cancelled.clone();
        cancel.on_cancel(move || cancelled.send(()).unwrap());
        checking.send(()).unwrap();
        finished
            .send(
                check
                    .reports
                    .begin_check(&Host::unleased(peer), "fixture", &cancel)
                    .map(drop),
            )
            .unwrap();
        Ok(Value::Null)
    });
    let module = Peer::connect(
        Side::Module,
        BufReader::new(module_input),
        module_output,
        handlers,
    )
    .unwrap();
    let reports = client.reports.state.lock().unwrap();
    let deadline = Instant::now() + phase.local_budget();
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let request = host
        .handle()
        .start_request(phase.method(), Value::Null)
        .unwrap();
    entering.recv_timeout(remaining()).unwrap();
    request.canceller().cancel();
    cancellation.recv_timeout(remaining()).unwrap();
    drop(reports);
    let result = result.recv_timeout(remaining()).unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(result, Err(Denied::BudgetUnavailable));
    drop((host, module));
}

#[cfg(unix)]
#[test]
fn concurrent_budget_status_requests_can_reach_the_workspace_before_either_replies() {
    use emp_modules::peer::{Handlers, Peer, Side};
    use std::io::BufReader;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader};

    let (host_input, module_output) = io::pipe().unwrap();
    let (module_input, host_output) = io::pipe().unwrap();
    let mut handlers = Handlers::default();
    handlers.register(USAGE_TAIL, |_, _, _| Ok(Value::Null));
    let host = Peer::connect(
        Side::Host,
        BufReader::new(host_input),
        host_output,
        handlers,
    )
    .unwrap();
    let module = Peer::connect(
        Side::Module,
        BufReader::new(module_input),
        module_output,
        Handlers::default(),
    )
    .unwrap();
    let client = Client::new().unwrap();
    let listener = client
        .runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let session: Session = serde_json::from_value(json!({
        "base":format!("http://{}", listener.local_addr().unwrap()),
        "token":"fixture","identity":{}
    }))
    .unwrap();
    let observed = client.runtime.spawn(async move {
        let sockets = [
            listener.accept().await.unwrap().0,
            listener.accept().await.unwrap().0,
        ];
        for mut socket in sockets {
            let mut reader = AsyncBufReader::new(&mut socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(
                line.starts_with("GET /workspace/v1/budget-status "),
                "{line}"
            );
            while line != "\r\n" {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{\"day\":1}",
                )
                .await
                .unwrap();
        }
    });
    let peer = module.handle();
    let outcomes = std::thread::scope(|scope| {
        let query = || {
            client.budget(
                &Host::unleased(&peer),
                &session,
                Some("fixture"),
                &CancellationToken::default(),
            )
        };
        let first = scope.spawn(query);
        let second = scope.spawn(query);
        [first.join().unwrap(), second.join().unwrap()]
    });
    assert_eq!(outcomes, [Ok(()), Ok(())]);
    client.runtime.block_on(observed).unwrap();
    drop((host, module));
}
