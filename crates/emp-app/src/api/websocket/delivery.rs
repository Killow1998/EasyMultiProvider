use super::control;
use crate::app::ServerState;
use crate::services::observation::request::RequestObservation;
use emp_transport::WebSocketConnection;
use serde_json::Value;
use std::collections::BTreeMap;
use std::net::TcpStream;

pub(super) struct ObservedWebSocket<'a, 'stream> {
    pub(super) inner: &'a mut WebSocketConnection<'stream, TcpStream>,
    pub(super) observation: &'a mut RequestObservation,
    pub(super) control: Option<std::sync::Arc<control::Control>>,
    pub(super) last_response_id: &'a mut Option<String>,
    pub(super) codex: bool,
}
impl ObservedWebSocket<'_, '_> {
    pub(super) fn warmup(&mut self) -> Result<(), emp_transport::WebSocketError> {
        let id = "";
        let usage = serde_json::json!({"input_tokens":0,"input_tokens_details":Value::Null,"output_tokens":0,"output_tokens_details":Value::Null,"total_tokens":0});
        self.send_json(&serde_json::json!({"type":"response.created","response":{"id":id}}))?;
        self.send_json(&serde_json::json!({"type":"response.completed","response":{"id":id,"object":"response","status":"completed","output":[],"usage":usage}}))
    }

    pub(super) fn reject(
        &mut self,
        state: &ServerState,
        route: &emp_core::ResolvedRoute,
        body: &Value,
        headers: &BTreeMap<String, String>,
        event: &Value,
    ) {
        let mut outcome = crate::services::request_outcome::RequestOutcome::new(
            state,
            route,
            body,
            headers,
            None,
            "responses",
        )
        .started_at(self.observation.execution_started())
        .transport("websocket");
        outcome.observe(event);
        let _ = self.send_json(event);
    }
    pub(super) fn send_json(&mut self, event: &Value) -> Result<(), emp_transport::WebSocketError> {
        self.send(event, false)
    }
    pub(super) fn send_upstream_json(
        &mut self,
        event: &Value,
    ) -> Result<(), emp_transport::WebSocketError> {
        self.send(event, true)
    }
    pub(super) fn send_stateless_json(
        &mut self,
        event: &mut Value,
        upstream: bool,
    ) -> Result<(), emp_transport::WebSocketError> {
        if event["type"] != "response.completed" {
            return self.send(event, upstream);
        }
        let id = std::mem::replace(&mut event["response"]["id"], Value::String(String::new()));
        let result = self.send(event, upstream);
        *self.last_response_id = id.as_str().map(str::to_owned);
        event["response"]["id"] = id;
        result
    }
    fn send(&mut self, event: &Value, upstream: bool) -> Result<(), emp_transport::WebSocketError> {
        if !self.codex
            && crate::services::events::codex_event(event["type"].as_str().unwrap_or_default())
        {
            return Ok(());
        }
        let formatted = self.observation.errors().event(event, upstream);
        let event = formatted.as_ref().unwrap_or(event);
        let result = match &self.control {
            Some(control) => match control.send(self.inner, event) {
                Ok(false) => return Ok(()),
                Ok(true) => Ok(()),
                Err(error) => Err(error),
            },
            None => self.inner.send_json(event),
        };
        if upstream {
            self.observation.upstream_event_written(event, result)?;
        } else {
            self.observation.event_written(event, result)?;
        }
        if crate::services::events::terminal_stream_event(event)
            && let Some(id) = event["response"]["id"].as_str()
        {
            *self.last_response_id = Some(id.to_owned());
        }
        Ok(())
    }
    pub(super) fn interrupted(&self) -> bool {
        self.control.as_ref().is_some_and(|control| {
            control
                .interrupted
                .load(std::sync::atomic::Ordering::Acquire)
        })
    }
}
