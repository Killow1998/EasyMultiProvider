use crate::app::ServerState;
use crate::server::disconnect::{UpstreamCancel, WebSocketDisconnect};
use crate::services::history::{
    DestinationPrepareError, WindowBudget, prepare_destination_context,
};
use crate::services::observation::request::{Phase, RequestObservation};
use crate::services::request_preparation::{
    PreparedRequest, RequestOperation, RequestPreparationError, prepare_request,
};
use emp_context::HistoryError;
use emp_domain::ResolvedRoute;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Instant;
use tokio::task::block_in_place;

pub(crate) enum PrepareFailure<'a> {
    Request(RequestPreparationError),
    History(HistoryError),
    Destination(DestinationPrepareError, &'a ResolvedRoute),
}

pub(crate) fn resolve(
    state: &ServerState,
    body: Value,
    operation: RequestOperation,
    (incoming, monitor): (&BTreeMap<String, String>, Option<&mut UpstreamCancel<'_>>),
    deadline: Option<Instant>,
    observation: &mut RequestObservation,
) -> Result<PreparedRequest, PrepareFailure<'static>> {
    let context = crate::modules::AccessContext::new(incoming, monitor).with_deadline(deadline);
    let prepared = match operation {
        RequestOperation::Responses => {
            crate::services::memory_routing::prepare(state, body, context)
        }
        RequestOperation::Compact | RequestOperation::Images => {
            prepare_request(state, body, operation, context)
        }
    }
    .map_err(PrepareFailure::Request)?;
    observation.selected(&prepared.route);
    Ok(prepared)
}

pub(crate) struct ContextPreparation<'a> {
    state: &'a ServerState,
    route: &'a ResolvedRoute,
    headers: &'a BTreeMap<String, String>,
    budget: WindowBudget,
}

impl<'a> ContextPreparation<'a> {
    pub(crate) fn begin(
        state: &'a ServerState,
        route: &'a ResolvedRoute,
        headers: &'a BTreeMap<String, String>,
        observation: &mut RequestObservation,
    ) -> Self {
        observation.phase(Phase::PrepareHistory);
        Self {
            state,
            route,
            headers,
            budget: WindowBudget {
                answer_pending: observation.preparing_first_response(),
                ..WindowBudget::default()
            },
        }
    }

    pub(crate) fn prepare(
        mut self,
        body: Value,
        observation: &mut RequestObservation,
        disconnect: impl FnOnce() -> Option<UpstreamCancel<'static>>,
    ) -> Result<Value, PrepareFailure<'a>> {
        let body = self.history(body)?;
        observation.phase(Phase::PrepareDestination);
        self.destination(body, disconnect().as_mut())
    }

    pub(crate) async fn prepare_websocket(
        mut self,
        body: Value,
        observation: &mut RequestObservation,
        disconnect: Option<&WebSocketDisconnect>,
        upstream_websocket: Option<bool>,
    ) -> Result<Value, PrepareFailure<'a>> {
        let mut body = websocket_object(block_in_place(|| self.history(body))?)?;
        observation.phase(Phase::PrepareDestination);
        if self.route.can_try_cpa_websocket() {
            if body["previous_response_id"].is_string() {
                crate::services::collaboration::validate(self.state, &body, self.headers)
                    .map_err(|error| PrepareFailure::Destination(error, self.route))?;
                return Ok(body);
            }
            body.as_object_mut().unwrap().remove("previous_response_id");
            self.budget.websocket_collaboration = upstream_websocket;
        }
        self.stream_destination(body, disconnect).await
    }

    pub(crate) async fn stream_destination(
        self,
        body: Value,
        disconnect: Option<&WebSocketDisconnect>,
    ) -> Result<Value, PrepareFailure<'a>> {
        let body = if let Some(disconnect) = disconnect {
            disconnect
                .watch(|monitor| {
                    self.destination(body, Some(&mut UpstreamCancel::WebSocketPeer(monitor)))
                })
                .await
        } else {
            block_in_place(|| self.destination(body, None))
        }?;
        websocket_object(body)
    }

    fn history(&mut self, body: Value) -> Result<Value, PrepareFailure<'a>> {
        self.budget.prior_estimate = self.state.backend.usage_windows.estimate(
            &self.state.backend.codex.home,
            self.route,
            &body,
            self.headers,
        );
        emp_context::prepare_window(
            body,
            self.headers,
            self.route.dialect == emp_domain::Dialect::CodexNative,
        )
        .map_err(PrepareFailure::History)
    }

    fn destination(
        &self,
        body: Value,
        monitor: Option<&mut UpstreamCancel<'_>>,
    ) -> Result<Value, PrepareFailure<'a>> {
        prepare_destination_context(
            self.state,
            self.route,
            body,
            self.headers,
            self.budget,
            monitor,
        )
        .map_err(|error| PrepareFailure::Destination(error, self.route))
    }
}

fn websocket_object(body: Value) -> Result<Value, PrepareFailure<'static>> {
    if body.is_object() {
        Ok(body)
    } else {
        Err(PrepareFailure::History(HistoryError::new(
            "invalid_history_projection",
        )))
    }
}
