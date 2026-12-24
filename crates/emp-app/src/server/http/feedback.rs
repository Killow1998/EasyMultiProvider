use super::{
    body::JsonBody,
    error::{EntryError, JsonReply},
    management::{ManagementSession, read_route},
    proxy::RequestAccess,
};
use crate::{
    app::ServerState,
    server::{connection::ConnectionContext, run_blocking},
    services::feedback::{Command, Error},
};
use axum::{Extension, Router, extract::State, routing::post};
use serde_json::Value;
use std::sync::Arc;

pub(in crate::server) fn routes() -> Router<Arc<ServerState>> {
    Router::new().route(
        "/api/feedback",
        read_route(|state| reply(state.backend.diagnostics.feedback.status())).merge(post(execute)),
    )
}

async fn execute(
    access: RequestAccess,
    _session: ManagementSession,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    JsonBody(body): JsonBody,
) -> Result<JsonReply, EntryError> {
    connection.retain_request_access(access);
    let Ok(command) = serde_json::from_value::<Command>(body) else {
        return Ok(reply(Err(Error::InvalidReport)));
    };
    let result = if matches!(command, Command::Send { .. } | Command::Check { .. }) {
        state
            .backend
            .diagnostics
            .feedback
            .execute_network(command, &state.backend.transport.client)
            .await
    } else {
        run_blocking(move || {
            let _connection = connection;
            state.backend.diagnostics.feedback.execute_local(command)
        })
        .await
        .map_err(|_| EntryError::internal())?
    };
    Ok(reply(result))
}

fn reply(result: Result<Value, Error>) -> JsonReply {
    let reply = match result {
        Ok(value) => JsonReply::ok_json(&value),
        Err(error) => {
            let (status, code) = error.response();
            JsonReply::error(status, code, Some(code))
        }
    };
    reply.with_header("Cache-Control", "no-store")
}

pub(super) fn attach_reference(
    reply: JsonReply,
    state: &ServerState,
    request_id: Option<&str>,
) -> JsonReply {
    if let Some(issue) = request_id.and_then(|id| state.backend.diagnostics.feedback.reference(id))
    {
        return reply.with_header("X-EMP-Feedback-Ref", issue.to_string());
    }
    reply
}
