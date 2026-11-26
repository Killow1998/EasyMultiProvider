use super::{
    body::{BodyError, JsonBody},
    error::{EntryError, JsonReply},
    proxy::AdmittedCallback,
};
use crate::{
    app::ServerState,
    http::request::{Request, RequestMethod},
    server::{connection::ConnectionContext, run_blocking},
};
use axum::{
    Extension, Router,
    extract::{FromRequest, Request as AxumRequest, State},
    routing::{get, post},
};
use emp_modules::host::{ACCOUNTS_SNAPSHOT_PATH, UPSTREAM_CALL_PATH, UpstreamCall};
use std::sync::Arc;

const UNAUTHORIZED: EntryError =
    EntryError::Json(403, "module callback authorization failed", None);

pub(in crate::server) fn is_callback(request: Request<'_>) -> bool {
    matches!(
        (request.method, request.raw_path()),
        (RequestMethod::Get, ACCOUNTS_SNAPSHOT_PATH) | (RequestMethod::Post, UPSTREAM_CALL_PATH)
    )
}

pub(in crate::server) fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route(ACCOUNTS_SNAPSHOT_PATH, get(snapshot))
        .route(UPSTREAM_CALL_PATH, post(upstream))
}

async fn snapshot(
    State(state): State<Arc<ServerState>>,
    Extension(call): Extension<AdmittedCallback>,
) -> Result<JsonReply, EntryError> {
    let (operation, _) = call.accounts.ok_or(UNAUTHORIZED)?;
    run_blocking(move || {
        let snapshot = operation.snapshot(&state)?;
        Ok(JsonReply::new(
            200,
            serde_json::to_vec(snapshot).expect("account snapshot"),
        ))
    })
    .await
    .map_err(|_| EntryError::internal())?
}

async fn upstream(
    State(state): State<Arc<ServerState>>,
    Extension(call): Extension<AdmittedCallback>,
    Extension(connection): Extension<ConnectionContext>,
    request: AxumRequest,
) -> Result<JsonReply, EntryError> {
    let (operation, cancellation) = call.accounts.ok_or(UNAUTHORIZED)?;
    let JsonBody(body) = JsonBody::<serde_json::Value>::from_request(request, &state).await?;
    let call = serde_json::from_value::<UpstreamCall>(body)
        .map_err(|error| BodyError::Invalid(error.to_string()))?;
    let request_id = connection.request_id().map(str::to_owned);
    run_blocking(move || {
        let reply = operation.call(&state, call, &cancellation, request_id)?;
        let mut response = JsonReply::new(reply.status, reply.body);
        for (name, value) in reply.headers {
            response = if name == "content-type" {
                response.with_content_type(value)
            } else {
                response.with_header(name, value)
            };
        }
        Ok(response)
    })
    .await
    .map_err(|_| EntryError::internal())?
}
