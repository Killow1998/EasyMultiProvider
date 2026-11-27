use super::{
    CallParent,
    callback::AeroRoute,
    http::{RelayError, open},
};
use crate::api::{
    emp_websocket_error, history_stream_error,
    websocket::{ObservedWebSocket, TurnResult},
};
use crate::http::request::Request;
use crate::modules::backend::websocket::{relay_response, send};
use crate::services::disconnect::DisconnectMonitor;
use serde_json::Value;
use std::collections::BTreeMap;

impl AeroRoute<'_> {
    pub(crate) async fn serve(
        &self,
        body: &Value,
        request: (Request<'_>, &BTreeMap<String, String>),
        websocket: &mut ObservedWebSocket<'_>,
        monitor: &mut DisconnectMonitor,
    ) -> TurnResult {
        let state = self.state;
        let mut call = None;
        let upstream = match open(
            self,
            body,
            request,
            websocket.observation,
            (false, |caller, authorization, lease| {
                let slot = lease
                    .as_ref()
                    .expect("Aero WebSocket lease")
                    .connection
                    .clone();
                let delegation =
                    state
                        .backend
                        .aero_callers
                        .delegate(caller, authorization, lease, || {
                            CallParent::Connection(slot)
                        })?;
                let key = delegation.key.clone();
                call = Some(delegation);
                Some(key)
            }),
            monitor,
        )
        .await
        {
            Ok(upstream) => upstream,
            Err(RelayError::Disconnected) => return TurnResult::Closed,
            Err(RelayError::Request(status, code, message)) => {
                drop(call.take());
                return send(websocket, &emp_websocket_error(status, code, message)).await;
            }
            Err(RelayError::History(error)) => {
                drop(call.take());
                let event = history_stream_error(&error, websocket.observation);
                return send(websocket, &event).await;
            }
        };
        relay_response(
            state,
            websocket,
            monitor,
            upstream.response,
            ("aero_error", "The Aero module rejected the request."),
            (
                "aero_stream_incomplete",
                "The Aero stream ended before a terminal event.",
            ),
        )
        .await
    }
}
