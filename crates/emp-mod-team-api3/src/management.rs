use crate::workspace::{Client, Host, failure};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use emp_modules::{
    handshake::{OPERATION_HEADER, ROUTE_ID_HEADER},
    peer::PeerHandle,
    team_host::{COMMAND_ROUTE, ManagementCommand, NOTICES_ROUTE, STATUS_ROUTE},
};
use serde_json::json;
use std::{io, num::NonZeroU16, sync::Arc};

#[derive(Clone)]
struct Management {
    client: Arc<Client>,
    peer: PeerHandle,
    bearer: String,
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
    let Ok(bytes) = to_bytes(body, 16 * 1024 * 1024).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let result = tokio::task::spawn_blocking(move || {
        let _permit = state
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
                state.client.command(&state.peer, &command, body, operation)
            }
            _ => Err(failure(404, "module_disabled")),
        }
    })
    .await
    .unwrap_or_else(|_| Err(failure(503, "workspace_local_storage_unavailable")));
    let (status, body) = match result {
        Ok(body) => (StatusCode::OK, body),
        Err((status, code)) => (
            StatusCode::from_u16(status).expect("workspace error status"),
            json!({"error":{"origin":"emp","message":"Workspace request could not be completed","code":code}}),
        ),
    };
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&body).expect("workspace response"),
        ))
        .expect("workspace response")
}
