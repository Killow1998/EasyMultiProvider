//! Framed control ownership while a turn uses HTTP or the single-step CLI.
use super::socket::{ClientRequest, Downstream, DownstreamEvent, PendingTurns};
use super::{ObservedWebSocket, TurnResult};
use crate::app::ServerState;
use crate::services::disconnect::{DisconnectMonitor, DisconnectReason};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::{
    sync::{Mutex, oneshot},
    task::JoinSet,
};

#[derive(Default)]
struct Response {
    id: Option<String>,
    terminal: bool,
    interruption_written: bool,
}

#[derive(Default)]
pub(super) struct Control {
    response: Mutex<Response>,
    pub(super) interrupted: Arc<AtomicBool>,
    previous_id: Option<String>,
}

impl Control {
    pub(super) async fn send(
        &self,
        websocket: &Downstream,
        event: &Value,
    ) -> Result<bool, emp_transport::WebSocketError> {
        let mut response = self.response.lock().await;
        let interruption = event["type"] == "response.incomplete"
            && event["response"]["incomplete_details"]["reason"] == "interrupted";
        if self.interrupted.load(Ordering::Acquire) && !interruption {
            return Ok(false);
        }
        websocket.writer.send_json(event).await?;
        if event["type"] == "response.created" {
            response.id = event["response"]["id"].as_str().map(str::to_owned);
        }
        response.terminal |= crate::services::events::terminal_stream_event(event);
        response.interruption_written |= interruption;
        Ok(true)
    }

    async fn incomplete(&self) -> Option<Value> {
        let response = self.response.lock().await;
        if !self.interrupted.load(Ordering::Acquire) || response.interruption_written {
            return None;
        }
        Some(json!({"type":"response.incomplete", "response":{
            "id":response.id.as_deref()?, "object":"response", "status":"incomplete",
            "incomplete_details":{"reason":"interrupted"}, "output":[], "end_turn":false
        }}))
    }
}

type ReaderResult = (
    PendingTurns,
    bool,
    Option<oneshot::Sender<DisconnectReason>>,
);

pub(super) struct TurnControl {
    stop: oneshot::Sender<()>,
    worker: JoinSet<ReaderResult>,
}

impl TurnControl {
    pub(super) fn start(
        state: &Arc<ServerState>,
        websocket: &mut ObservedWebSocket<'_>,
        mut pending: PendingTurns,
    ) -> (Self, DisconnectMonitor) {
        let control = Arc::new(Control {
            previous_id: websocket.last_response_id.clone(),
            ..Control::default()
        });
        let request_id = websocket
            .observation
            .headers(Default::default())
            .get("X-EMP-Request-ID")
            .cloned();
        let (sender, receiver) = oneshot::channel();
        let monitor =
            DisconnectMonitor::from_signal(receiver, Some(Arc::clone(&control.interrupted)));
        let reader = websocket.inner.reader_task();
        let diagnostics = Arc::clone(&state.backend.diagnostics);
        let task_control = Arc::clone(&control);
        let state = Arc::clone(state);
        let credential = websocket.credential.cloned();
        let (stop, mut stopped) = oneshot::channel::<()>();
        let mut worker = JoinSet::new();
        worker.spawn(async move {
            let reason = loop {
                let event = tokio::select! {
                    biased;
                    _ = &mut stopped => break None,
                    _ = super::wait_for_drain(&state) => {
                        reader.close(1001, "EMP connection is draining").await;
                        break Some(DisconnectReason::Draining);
                    }
                    event = reader.read(), if pending.can_read() => event,
                };
                let request = match reader.finish_read(event).await {
                    DownstreamEvent::Text(request) => request,
                    DownstreamEvent::Control => continue,
                    DownstreamEvent::Closed => break Some(DisconnectReason::Client),
                };
                let ClientRequest(text, _) = &request;
                let value = serde_json::from_str::<Value>(text).ok();
                if value
                    .as_ref()
                    .is_none_or(|value| value["type"] != "response.interrupt")
                {
                    pending.push(request);
                    state.lifecycle.test_hooks.websocket_turn_queued();
                    continue;
                }
                if credential.as_ref().and_then(|credential| credential.command_denial(&state)).is_some() {
                    pending.push(request);
                    continue;
                }
                let value = value.unwrap();
                let (valid, previous, terminal) = {
                    let response = task_control.response.lock().await;
                    let id = value["response_id"].as_str();
                    let mode_matches = value["mode"] == "discard_partial_items";
                    let valid =
                        id.is_some_and(|id| Some(id) == response.id.as_deref()) && mode_matches;
                    let previous = id
                        .is_some_and(|id| Some(id) == task_control.previous_id.as_deref())
                        && mode_matches;
                    if valid && !response.terminal {
                        task_control.interrupted.store(true, Ordering::Release);
                    }
                    (valid, previous, response.terminal)
                };
                let journal = Arc::clone(&diagnostics);
                let fields = json!({
                    "type":"response.interrupt", "accepted":valid || previous, "late":terminal || previous,
                    "request_id":request_id,
                    "error_origin":if valid || previous {"none"} else {"emp"},
                    "error_code":if valid || previous {""} else {"invalid_request"},
                    "response_id":value["response_id"].as_str().filter(|id| id.len() <= 128)
                });
                let _ = tokio::task::spawn_blocking(move || {
                    journal.journal.event("info", "websocket_control", &fields);
                })
                .await;
                if !valid && !previous {
                    let _ = reader
                    .writer
                    .send_json(&crate::api::failure_response::emp_websocket_error(
                        400,
                        "invalid_request",
                        "interrupt must target the active response and use discard_partial_items",
                    ))
                    .await;
                } else if valid && !terminal {
                    break Some(DisconnectReason::Interrupted);
                }
            };
            if let Some(reason) = reason {
                let closed = !matches!(reason, DisconnectReason::Interrupted);
                let _ = sender.send(reason);
                (pending, closed, None)
            } else {
                (pending, false, Some(sender))
            }
        });
        websocket.control = Some(control);
        (Self { stop, worker }, monitor)
    }

    pub(super) async fn finish_access(
        self,
        websocket: &mut ObservedWebSocket<'_>,
        pending_request: &mut PendingTurns,
        monitor: &DisconnectMonitor,
    ) -> TurnResult {
        let result = if monitor.is_disconnected() && !monitor.is_interrupted() {
            TurnResult::Closed
        } else {
            TurnResult::Finished
        };
        self.finish(websocket, pending_request, result).await
    }

    pub(super) async fn finish(
        mut self,
        websocket: &mut ObservedWebSocket<'_>,
        pending_request: &mut PendingTurns,
        result: TurnResult,
    ) -> TurnResult {
        drop(self.stop);
        let (pending, closed, _sender) = self
            .worker
            .join_next()
            .await
            .expect("websocket control reader")
            .expect("websocket control reader");
        *pending_request = pending;
        let control = websocket.control.as_ref().expect("websocket turn control");
        let result = if closed {
            TurnResult::Closed
        } else if let Some(event) = control.incomplete().await {
            if websocket.send_json(&event).await.is_ok() {
                TurnResult::Finished
            } else {
                TurnResult::Closed
            }
        } else {
            result
        };
        websocket.control = None;
        result
    }
}
