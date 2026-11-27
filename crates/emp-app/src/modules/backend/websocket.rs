use super::http::await_module;
use crate::{
    api::{
        emp_websocket_error,
        websocket::{ObservedWebSocket, TurnResult},
    },
    app::ServerState,
    services::{
        disconnect::{DisconnectMonitor, DisconnectRace},
        events::terminal_stream_event,
    },
};
use emp_transport::{HttpResponse, SseJsonParser};
use serde_json::{Value, json};

pub(in crate::modules) async fn relay_response(
    state: &ServerState,
    websocket: &mut ObservedWebSocket<'_>,
    monitor: &mut DisconnectMonitor,
    mut response: HttpResponse,
    rejected: (&str, &str),
    incomplete: (&str, &str),
) -> TurnResult {
    let status = response.status();
    if !(200..300).contains(&status) {
        let result = await_module(state, monitor, response.read_limited(64 * 1024)).await;
        let error = match result {
            DisconnectRace::Ready(Ok(bytes)) => serde_json::from_slice::<Value>(&bytes).ok(),
            DisconnectRace::Ready(Err(_)) => None,
            DisconnectRace::Disconnected if monitor.generation_disconnected() => None,
            DisconnectRace::Disconnected => return TurnResult::Closed,
        };
        let error = error.as_ref().and_then(|value| value.get("error"));
        if let Some(error) = error.filter(|error| error["code"] == "history_reconstruction_failed")
            && let Some(reason) = error["reason"].as_str()
        {
            let event = crate::api::history_stream_error(
                &emp_context::HistoryError::new(reason),
                websocket.observation,
            );
            return send(websocket, &event).await;
        }
        let code = error
            .and_then(|value| value["code"].as_str())
            .unwrap_or(rejected.0);
        let message = error
            .and_then(|value| value["message"].as_str())
            .unwrap_or(rejected.1);
        return send(websocket, &emp_websocket_error(status, code, message)).await;
    }
    let mut parser = SseJsonParser::new();
    let mut response_id = None;
    loop {
        let events = match await_module(state, monitor, response.next_chunk()).await {
            DisconnectRace::Disconnected if monitor.generation_disconnected() => break,
            DisconnectRace::Disconnected => {
                return if websocket.interrupted() {
                    TurnResult::Finished
                } else {
                    TurnResult::Closed
                };
            }
            DisconnectRace::Ready(Ok(Some(chunk))) => match parser.push(&chunk) {
                Ok(events) => events,
                Err(_) => break,
            },
            DisconnectRace::Ready(Ok(None) | Err(_)) => break,
        };
        for event in events {
            let event = Value::Object(event);
            if event["type"] == "response.created" {
                response_id = event["response"]["id"].as_str().map(str::to_owned);
            }
            if websocket.send_json(&event).await.is_err() {
                return TurnResult::Closed;
            }
            if terminal_stream_event(&event) {
                return TurnResult::Finished;
            }
        }
    }
    let error = emp_websocket_error(502, incomplete.0, incomplete.1);
    match response_id {
        Some(id) => {
            send(
                websocket,
                &json!({"type":"response.failed","response":{
                    "id":id, "object":"response", "status":"failed", "error":error["error"]
                }}),
            )
            .await
        }
        None => send(websocket, &error).await,
    }
}

pub(in crate::modules) async fn send(
    websocket: &mut ObservedWebSocket<'_>,
    event: &Value,
) -> TurnResult {
    match websocket.send_json(event).await {
        Ok(()) => TurnResult::Finished,
        Err(_) => TurnResult::Closed,
    }
}
