pub(crate) mod identities;
mod queries;
use crate::app::ServerState;
use crate::lifecycle::after_ready;
use crate::util::system_now;
use emp_codex::usage_history::UsageHistoryScanner;
use emp_state::usage::{
    ledger::{USAGE_DATABASE_NAME, UsageError, UsageLedger},
    pricing::{PRICE_INTERVAL, PRICE_URL, PriceCatalog},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, atomic::Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use super::management_events::{Change, ManagementEvents};
use super::observation::diagnostics::Diagnostics;

#[derive(Clone)]
pub(crate) struct DeliveryRecorder {
    ledger: Arc<UsageLedger>,
    events: Arc<ManagementEvents>,
    diagnostics: Arc<Diagnostics>,
}

impl DeliveryRecorder {
    pub(crate) fn record(&self, request_id: &str, operation: &str, delivery: &Value) {
        match self
            .ledger
            .record_call_delivery(request_id, operation, delivery)
        {
            Ok(()) if operation != "decisions" => self.events.publish(Change::Usage),
            Ok(()) => {}
            Err(_) => self.diagnostics.journal.event(
                "error",
                "call_delivery_save_failed",
                &json!({"request_id":request_id}),
            ),
        }
    }
}

pub(crate) struct UsageState {
    pub(crate) ledger: Arc<UsageLedger>,
    pub(crate) sessions: emp_codex::session_directory::SessionDirectory,
    pub(crate) tool_timings: emp_codex::history::tool_timing::ToolTimings,
    pub(crate) history: UsageHistoryScanner,
    progress: Mutex<ScanProgress>,
    events: Arc<ManagementEvents>,
    scan_wake: Condvar,
    price_wake: Condvar,
    price_refresh_lock: Mutex<()>,
}
#[derive(Default)]
struct ScanProgress {
    requested: u64,
    acknowledged: u64,
    completed: u64,
}
impl UsageState {
    pub(crate) fn new(root: &Path, events: Arc<ManagementEvents>) -> Self {
        let prices = Arc::new(PriceCatalog::new(
            root.join("api_prices.json"),
            system_now(),
        ));
        Self {
            ledger: Arc::new(UsageLedger::new(root.join(USAGE_DATABASE_NAME), prices)),
            sessions: Default::default(),
            tool_timings: Default::default(),
            history: UsageHistoryScanner::default(),
            progress: Mutex::new(ScanProgress::default()),
            events,
            scan_wake: Condvar::new(),
            price_wake: Condvar::new(),
            price_refresh_lock: Mutex::new(()),
        }
    }
    pub(crate) fn delivery_recorder(&self, diagnostics: &Arc<Diagnostics>) -> DeliveryRecorder {
        DeliveryRecorder {
            ledger: Arc::clone(&self.ledger),
            events: Arc::clone(&self.events),
            diagnostics: Arc::clone(diagnostics),
        }
    }

    pub(super) fn record_completion(
        &self,
        event: &Value,
        now: f64,
        started: f64,
        finished: f64,
    ) -> Result<(), UsageError> {
        self.ledger
            .record_completion(event, now, started, finished)?;
        self.events.publish(Change::Usage);
        Ok(())
    }
    pub(crate) fn queue_scan(&self, state: &ServerState) -> Option<u64> {
        let mut progress = self.progress.lock().expect("history refresh");
        if self.history.stop.load(Ordering::Acquire)
            || state.lifecycle.shutdown.load(Ordering::Acquire)
        {
            return None;
        }
        progress.requested = progress.requested.checked_add(1)?;
        let id = progress.requested;
        state.backend.diagnostics.journal.event(
            "info",
            "usage_scan_queued",
            &json!({"command_id":id}),
        );
        self.scan_wake.notify_all();
        drop(progress);
        self.notify_scan();
        Some(id)
    }
    pub(crate) fn status(&self) -> Value {
        let progress = self.progress.lock().expect("history progress");
        let mut status = self.history.status();
        status["requested"] = json!(progress.requested);
        status["acknowledged"] = json!(progress.acknowledged);
        status["completed"] = json!(progress.completed);
        status["queued"] = json!(progress.requested > progress.acknowledged);
        status["running"] = json!(
            status["running"] == true
                || (!self.history.stop.load(Ordering::Acquire)
                    && progress.acknowledged > progress.completed)
        );
        status["cancelled"] = json!(
            self.history.stop.load(Ordering::Acquire) && progress.completed < progress.requested
        );
        status
    }
    fn publish_scan(&self, state: &ServerState, event: &str, id: u64, summary: &Value) {
        state.backend.diagnostics.journal.event(
            "info",
            event,
            &json!({
                "command_id":id, "files":summary["files"], "updated":summary["updated"],
                "errors":summary["errors"], "cancelled":self.history.stop.load(Ordering::Acquire) || state.lifecycle.shutdown.load(Ordering::Acquire),
            }),
        );
        self.notify_scan();
    }
    fn notify_scan(&self) {
        self.events.publish(Change::Usage);
    }
    pub(crate) fn stop(&self) {
        let _guard = self.progress.lock().expect("usage wakeup");
        self.history.stop.store(true, Ordering::Release);
        self.scan_wake.notify_all();
        self.price_wake.notify_all();
    }
    fn wait_for_scan(&self, state: &ServerState, revision: u64) {
        let guard = self.progress.lock().expect("usage wakeup");
        let _ = self
            .scan_wake
            .wait_timeout_while(guard, Duration::from_secs(60), |progress| {
                !state.lifecycle.shutdown.load(Ordering::Acquire)
                    && !self.history.stop.load(Ordering::Acquire)
                    && progress.requested == revision
            });
    }
    fn wait_for_prices(&self, state: &ServerState, seconds: f64) {
        let guard = self.progress.lock().expect("price wakeup");
        let _ = self.price_wake.wait_timeout_while(
            guard,
            Duration::from_secs_f64(seconds.max(0.0)),
            |_| {
                !state.lifecycle.shutdown.load(Ordering::Acquire)
                    && !self.history.stop.load(Ordering::Acquire)
            },
        );
    }
}

pub(crate) fn workers(
    state: &Arc<ServerState>,
    started: &mut Vec<JoinHandle<()>>,
    start: &tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let history = std::thread::Builder::new()
        .name("emp-usage-history".into())
        .spawn(after_ready(start, Arc::clone(state), |history_state| {
            let usage = &history_state.backend.usage;
            while !history_state.lifecycle.shutdown.load(Ordering::Acquire)
                && !usage.history.stop.load(Ordering::Acquire)
            {
                let revision = {
                    let mut progress = usage.progress.lock().expect("history refresh");
                    progress.acknowledged = progress.requested;
                    progress.requested
                };
                usage.publish_scan(&history_state, "usage_scan_started", revision, &json!({}));
                let config = history_state
                    .backend
                    .configuration
                    .read()
                    .ok()
                    .map(|config| config.clone())
                    .unwrap_or(json!({}));
                if usage.ledger.prices.set_aliases(&config["pricing_aliases"]) {
                    usage
                        .ledger
                        .price_pending(&history_state.lifecycle.shutdown);
                }
                usage.history.scan(
                    &usage.ledger,
                    &history_state.backend.codex.home,
                    &config,
                    system_now(),
                );
                if !history_state.lifecycle.shutdown.load(Ordering::Acquire)
                    && !usage.history.stop.load(Ordering::Acquire)
                {
                    usage.progress.lock().expect("history completion").completed = revision;
                }
                usage.publish_scan(
                    &history_state,
                    "usage_scan_finished",
                    revision,
                    &usage.history.status(),
                );
                usage.wait_for_scan(&history_state, revision);
            }
        }))
        .inspect_err(|_| {
            state.backend.diagnostics.journal.event(
                "warning",
                "worker_spawn_failed",
                &json!({"worker":"usage_history"}),
            )
        })?;
    started.push(history);
    let refresh = after_ready(start, Arc::clone(state), |price_state| {
        let usage = &price_state.backend.usage;
        if usage.ledger.prices.snapshot(system_now())["model_count"]
            .as_u64()
            .unwrap_or(0)
            > 0
        {
            usage.ledger.price_pending(&price_state.lifecycle.shutdown);
        }
        while !price_state.lifecycle.shutdown.load(Ordering::Acquire)
            && !usage.history.stop.load(Ordering::Acquire)
        {
            let snapshot = usage.ledger.prices.snapshot(system_now());
            if snapshot["stale"] == false {
                let delay = (snapshot["fetched_at"]
                    .as_f64()
                    .expect("fresh price timestamp")
                    + PRICE_INTERVAL
                    - system_now())
                .clamp(0.0, 3600.0);
                usage.wait_for_prices(&price_state, delay);
                continue;
            }
            if !refresh_prices(&price_state, false)
                && !price_state.lifecycle.shutdown.load(Ordering::Acquire)
            {
                usage.wait_for_prices(&price_state, 3600.0);
            }
        }
    });
    let prices = state
        .lifecycle
        .test_hooks
        .spawn_price_worker(&state.backend.diagnostics.journal, || {
            std::thread::Builder::new()
                .name("emp-api-prices".into())
                .spawn(refresh)
        })
        .inspect_err(|_| {
            state.backend.diagnostics.journal.event(
                "warning",
                "worker_spawn_failed",
                &json!({"worker":"price_refresh"}),
            );
        })?;
    started.push(prices);
    Ok(())
}
pub(super) fn refresh_prices(state: &ServerState, explicitly_requested: bool) -> bool {
    let usage = &state.backend.usage;
    let guard = usage.price_refresh_lock.lock().expect("price refresh");
    if !explicitly_requested && usage.ledger.prices.snapshot(system_now())["stale"] == false {
        return true;
    }
    let started = std::time::Instant::now();
    let journal = &state.backend.diagnostics.journal;
    journal.event("info", "price_refresh_started", &json!({}));
    let result = fetch_prices(state);
    if result.is_err() && !state.lifecycle.shutdown.load(Ordering::Acquire) {
        usage.ledger.prices.refresh_failed();
    }
    journal.event(if result.is_ok() {"info"} else {"warning"}, "price_refresh_finished", &json!({
        "success":result.is_ok(), "model_count":result.as_ref().ok(),
        "error_class":result.as_ref().err().copied().unwrap_or("none"), "duration_ms":started.elapsed().as_millis() as u64,
    }));
    drop(guard);
    if matches!(result, Ok(Some(_))) {
        usage.ledger.price_pending(&state.lifecycle.shutdown);
    }
    result.is_ok()
}
fn fetch_prices(state: &ServerState) -> Result<Option<usize>, &'static str> {
    let prices = &state.backend.usage.ledger.prices;
    let etag = prices.etag();
    let fetched = state.backend.transport.runtime.block_on(async {
        let operation = async {
            let mut headers = BTreeMap::from([
                ("User-Agent".into(), "EMP-price-catalog".into()),
                ("Accept".into(), "application/json".into()),
            ]);
            if let Some(etag) = &etag {
                headers.insert("If-None-Match".into(), etag.clone());
            }
            let response = state
                .backend
                .transport
                .client
                .open(
                    emp_transport::HttpMethod::Get,
                    PRICE_URL,
                    headers,
                    None,
                    false,
                )
                .await
                .map_err(|_| "transport_error")?;
            if response.status() == 304 && etag.is_some() {
                return Ok(None);
            }
            if !(200..300).contains(&response.status()) {
                return Err("upstream_rejected");
            }
            let etag = response.header("etag").map(str::to_owned);
            let raw = response.read_limited(16 * 1024 * 1024).await.map_err(|_| "read_failed")?;
            let payload = serde_json::from_slice::<Value>(&raw).map_err(|_| "invalid_json")?;
            Ok(Some((payload, etag)))
        };
        tokio::select! {
            result=tokio::time::timeout(Duration::from_secs(20),operation)=>result.map_err(|_| "timeout")?,
            _=state.wait_for_shutdown()=>Err("cancelled"),
        }
    });
    let now = system_now();
    match fetched? {
        Some((payload, etag)) => prices.save_litellm_snapshot(&payload, now, etag).map(Some),
        None => prices.revalidate_snapshot(now).map(|()| None),
    }
}
