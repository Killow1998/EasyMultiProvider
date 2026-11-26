use super::{
    body::JsonBody,
    error::{EntryError, JsonReply},
    management::{ManagementRead, ManagementSession, read_route, write_route},
    proxy::RequestAccess,
    raw_head,
};
use crate::{
    app::ServerState,
    modules::legacy_url,
    server::{connection::ConnectionContext, run_blocking},
};
use axum::{
    Extension, Router,
    extract::{FromRequest, State},
    routing::{MethodFilter, post},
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
    let write = write_route(MethodFilter::POST, |write: TeamWrite, state, _| {
        legacy_url(state).team_write(&write.path, write.body)
    });
    READS.into_iter().fold(
        Router::new()
            .route(PUBLISH_SOURCE, post(publish_source))
            .route(WRITE_PREFIX, write.clone())
            .route("/api/team/{*operation}", write.clone()),
        |router, (path, read)| router.route(path, read_route(read).merge(write.clone())),
    )
}

async fn publish_source(
    access: RequestAccess,
    _session: ManagementSession,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    JsonBody(write): JsonBody<TeamWrite>,
) -> Result<JsonReply, EntryError> {
    connection.retain_request_access(access);
    run_blocking(move || legacy_url(&state).team_write(&write.path, write.body))
        .await
        .map_err(|_| EntryError::internal())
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
