use crate::{
    app::ServerState,
    server::http::stream::BodyOutput,
    services::{
        disconnect::{DisconnectMonitor, DisconnectRace},
        observation::request::RequestObservation,
    },
};
use axum::body::Bytes;
use emp_transport::{HttpMethod, HttpResponse, HttpTransportError, SseFrame, SseJsonParser};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) async fn await_module<F: std::future::Future>(
    state: &ServerState,
    monitor: &mut DisconnectMonitor,
    future: F,
) -> DisconnectRace<F::Output> {
    let legacy = !monitor.watches_generation();
    tokio::select! {
            biased;
            _ = state.wait_for_shutdown(), if legacy => DisconnectRace::Disconnected,
            result = monitor.race(future) => result,
    }
}

pub(in crate::modules) async fn open_json(
    state: &ServerState,
    monitor: &mut DisconnectMonitor,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: &impl serde::Serialize,
) -> DisconnectRace<Result<HttpResponse, HttpTransportError>> {
    let future = state.backend.transport.client.open(
        HttpMethod::Post,
        url,
        headers.clone(),
        Some(serde_json::to_vec(body).expect("request JSON")),
        true,
    );
    await_module(state, monitor, future).await
}

pub(in crate::modules) fn relay_response(
    state: &ServerState,
    downstream: &mut BodyOutput,
    observation: &mut RequestObservation,
    monitor: &mut DisconnectMonitor,
    response: &mut HttpResponse,
) {
    let status = response.status();
    let content_type = response
        .header("content-type")
        .unwrap_or("application/json");
    let sse = content_type.starts_with("text/event-stream");
    if observation
        .written(
            downstream.head(status, content_type, std::iter::empty()),
            false,
        )
        .is_err()
    {
        let _ = downstream.finish_module_stream(false);
        return;
    }
    let mut parser = sse.then(SseJsonParser::new);
    loop {
        let next = state
            .backend
            .transport
            .runtime
            .block_on(monitor.race(response.next_chunk()));
        match next {
            DisconnectRace::Ready(Ok(Some(chunk))) => {
                let mut events = Vec::new();
                if let Some(parser) = &mut parser {
                    let mut malformed = false;
                    for frame in parser.push_frame_results(&chunk) {
                        match frame {
                            Ok(SseFrame::Json(event)) => {
                                observation.observe_terminal_event(
                                    event
                                        .get("type")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default(),
                                );
                                events.push(event);
                            }
                            Ok(SseFrame::Done) => {}
                            Err(_) => malformed = true,
                        }
                    }
                    if malformed {
                        events.clear();
                    }
                }
                if downstream.flush_frame().is_err() {
                    break;
                }
                let diagnostics = observation.frame_chunk(events);
                if downstream
                    .write_frame(Bytes::from(chunk), Some(diagnostics))
                    .is_err()
                {
                    break;
                }
            }
            DisconnectRace::Ready(Ok(None)) => {
                if downstream.finish_module_stream(true).is_ok() && !sse {
                    observation.http_response(&json!(status), Ok(()));
                }
                return;
            }
            _ => break,
        }
    }
    let _ = downstream.finish_module_stream(false);
}

pub(super) fn history_error(response: &HttpResponse) -> Option<emp_context::HistoryError> {
    (response.status() == 409)
        .then(|| {
            response
                .header("x-aero-history")
                .map(emp_context::HistoryError::new)
        })
        .flatten()
}
