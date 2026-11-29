use crate::workspace::{Client, Failure, Host, failure, host, host_failure};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use emp_modules::{
    handshake::{OPERATION_HEADER, ROUTE_ID_HEADER},
    peer::{CallError, PeerHandle, PendingRequest},
    team_host::{
        BEGIN_OPERATION, COMMAND_ROUTE, COMPLETE_OPERATION, ManagementClaim, ManagementCommand,
        NOTICES_ROUTE, OperationClaim, OperationId, OperationResult, STATUS_ROUTE,
    },
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io,
    num::NonZeroU16,
    sync::{Arc, Mutex},
};

type Results = Mutex<HashMap<String, (u16, Bytes)>>;

#[derive(Clone)]
struct Management {
    client: Arc<Client>,
    peer: PeerHandle,
    bearer: String,
    results: Arc<Results>,
}

pub(super) fn listen(
    client: Arc<Client>,
    peer: PeerHandle,
    bearer: String,
) -> io::Result<NonZeroU16> {
    let (listener, port) = client.runtime.block_on(emp_transport::bind_loopback())?;
    let app = Router::new().fallback(any(request)).with_state(Management {
        client: client.clone(),
        peer,
        bearer: format!("Bearer {bearer}"),
        results: Arc::default(),
    });
    client.runtime.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(port)
}

async fn request(State(state): State<Management>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    let method = parts.method;
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        != Some(&state.bearer)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let route = headers
        .get(ROUTE_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let operation = headers
        .get(OPERATION_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if method == Method::GET && route.as_deref() == Some(COMMAND_ROUTE) {
        return state
            .results
            .lock()
            .expect("Team command result")
            .get(&operation)
            .map_or_else(
                || StatusCode::NOT_FOUND.into_response(),
                |(status, body)| response(*status, body.clone()),
            );
    }
    let Ok(bytes) = to_bytes(body, 16 * 1024 * 1024).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let result = tokio::task::spawn_blocking(move || {
        let permit = state
            .client
            .enter()
            .ok_or_else(|| failure(404, "module_disabled"))?;
        let read = || {
            Host::inherit(
                &state.peer,
                (!operation.is_empty()).then_some(operation.as_str()),
            )
        };
        match (method, route.as_deref()) {
            (Method::GET, Some(STATUS_ROUTE)) => state.client.status(&read()),
            (Method::GET, Some(NOTICES_ROUTE)) => state.client.notice_history(&read()),
            (Method::POST, Some(COMMAND_ROUTE)) => {
                let ManagementCommand { command, body } = serde_json::from_slice(&bytes)
                    .map_err(|_| failure(400, "invalid_workspace_request"))?;
                let commands = state.client.commands.lock().expect("Team commands");
                let id: OperationId = host(
                    &Host::unleased(&state.peer),
                    BEGIN_OPERATION,
                    OperationClaim::Management(ManagementClaim {
                        key: operation.clone(),
                        command: command.clone(),
                    }),
                )
                .map_err(host_failure)?;
                let (status, result) = reply(state.client.command(
                    &read(),
                    &command,
                    body,
                    operation.clone(),
                ));
                let pending = state.complete(&id, status, result, command == "backup");
                drop(commands);
                drop(permit);
                reclaim_result(
                    &state.results,
                    &id.operation_id,
                    pending.and_then(|pending| pending.wait_until(None)),
                );
                Ok(Value::Null)
            }
            _ => Err(failure(404, "module_disabled")),
        }
    })
    .await
    .unwrap_or_else(|_| Err(failure(503, "workspace_local_storage_unavailable")));
    let (status, body) = reply(result);
    response(
        status,
        serde_json::to_vec(&body)
            .expect("workspace response")
            .into(),
    )
}

fn reclaim_result(results: &Results, operation: &str, ack: Result<Value, CallError>) {
    if ack.is_ok() || matches!(ack, Err(CallError::Remote(error)) if error.code == 410) {
        results
            .lock()
            .expect("Team command results")
            .remove(operation);
    }
}

impl Management {
    fn complete(
        &self,
        id: &OperationId,
        status: u16,
        body: Value,
        backup: bool,
    ) -> Result<PendingRequest, CallError> {
        let send = |result| {
            self.peer
                .start_request(COMPLETE_OPERATION, json!({"id":id,"result":result}))
        };
        if !backup {
            match send(OperationResult::Inline {
                status,
                body: body.clone(),
            }) {
                Err(CallError::InvalidFrame) => {}
                pending => return pending,
            }
        }
        let bytes = serde_json::to_vec(&body).expect("workspace response");
        self.results
            .lock()
            .expect("Team command results")
            .insert(id.operation_id.clone(), (status, bytes.into()));
        send(OperationResult::Data { status })
    }
}

fn reply(result: Result<Value, Failure>) -> (u16, Value) {
    match result {
        Ok(body) => (200, body),
        Err((status, code)) => (
            status,
            json!({"error":{"origin":"emp","message":"Workspace request could not be completed","code":code}}),
        ),
    }
}

fn response(status: u16, body: Bytes) -> Response {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("workspace response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use emp_modules::peer::ResponseError;

    #[test]
    fn command_cache_is_reclaimed_only_on_success_or_expiry() {
        let remote = |code| {
            Err(CallError::Remote(ResponseError {
                code,
                message: "fixture".into(),
                data: None,
            }))
        };
        for (ack, retained) in [
            (remote(503), true),
            (Err(CallError::Disconnected), true),
            (Ok(Value::Null), false),
            (remote(410), false),
        ] {
            let results = Results::new(HashMap::from([(
                "operation".into(),
                (200, Bytes::from_static(b"{}")),
            )]));
            reclaim_result(&results, "operation", ack);
            assert_eq!(
                results.into_inner().unwrap().contains_key("operation"),
                retained
            );
        }
    }
}
