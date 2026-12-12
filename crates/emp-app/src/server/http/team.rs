use super::{
    body::JsonBody,
    error::{EntryError, no_response},
    management::{ManagementRead, ManagementSession, read_route},
    proxy::RequestAccess,
    raw_head,
};
use crate::{
    app::ServerState,
    modules::{legacy_url, team_client::TeamAdmission},
    server::{
        connection::{ConnectionContext, wait_for_team_disconnect},
        run_blocking_with_business,
        transport::ConnectionIo,
    },
};
use axum::{
    Extension, Router,
    extract::{FromRequest, State},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::Value;
use std::sync::Arc;

const READS: [(&str, ManagementRead); 2] = [
    ("/api/team/status", |state| {
        legacy_url(state).team_read(false)
    }),
    ("/api/team/notices", |state| {
        legacy_url(state).team_read(true)
    }),
];
const WRITE_PREFIX: &str = "/api/team/";
const PUBLISH_SOURCE: &str = "/api/team/publish_source";

pub(in crate::server) fn routes() -> Router<Arc<ServerState>> {
    let write = post(team_write);
    READS.into_iter().fold(
        Router::new()
            .route(PUBLISH_SOURCE, write.clone())
            .route(WRITE_PREFIX, write.clone())
            .route("/api/team/{*operation}", write.clone()),
        |router, (path, read)| router.route(path, read_route(read).merge(write.clone())),
    )
}

async fn team_write(
    access: RequestAccess,
    _session: ManagementSession,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    Extension(socket): Extension<ConnectionIo>,
    JsonBody(write): JsonBody<TeamWrite>,
) -> Result<Response, EntryError> {
    let update_permit = access.permit.clone();
    connection.retain_request_access(access);
    let (_online, disconnected) = tokio::sync::oneshot::channel();
    tokio::select! {
        biased;
        reply = run_blocking_with_business(move |business| {
            let admission = Arc::new(TeamAdmission {
                business: business.take(),
                _update_permit: update_permit,
            });
            let reply = legacy_url(&state).team_write(&write.path, write.body, disconnected, &admission);
            if let Ok(admission) = Arc::try_unwrap(admission) {
                *business = admission.business;
            }
            reply
        }) => {
            reply.map(IntoResponse::into_response).map_err(|_| EntryError::internal())
        }
        () = wait_for_team_disconnect(socket) => Ok(no_response()),
    }
}

struct TeamWrite {
    path: String,
    body: Value,
}

impl FromRequest<Arc<ServerState>> for JsonBody<TeamWrite> {
    type Rejection = EntryError;

    async fn from_request(
        request: axum::extract::Request,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let raw = raw_head(request.extensions())?.clone();
        let JsonBody(body) = JsonBody::<Value>::from_request(request, state).await?;
        Ok(Self(TeamWrite {
            path: raw.request().raw_path().to_owned(),
            body,
        }))
    }
}
