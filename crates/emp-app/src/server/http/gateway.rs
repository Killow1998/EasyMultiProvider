use super::{
    body::JsonBody,
    error::{EntryError, JsonReply},
    management::{ManagementSession, write_route},
    proxy::RequestAccess,
    raw_head,
};
use crate::{
    app::ServerState,
    modules::{decision, gateway_http},
    server::run_blocking,
};
use axum::{
    Router,
    extract::{FromRequest, State},
    routing::{MethodFilter, get},
};
use serde_json::Value;
use std::sync::Arc;

pub(crate) const CLIENTS_PATH: &str = "/api/gateway/clients";

pub(in crate::server) fn routes() -> Router<Arc<ServerState>> {
    let write = write_route(
        MethodFilter::POST.or(MethodFilter::DELETE),
        |operation: GatewayClientWrite, state, _| operation.execute(state),
    );
    Router::new()
        .route("/api/gateway", get(read))
        .route(CLIENTS_PATH, get(read).merge(write))
        .route("/api/gateway/usage", get(read))
        .route("/api/decisions/connection", get(read))
}

async fn read(
    _access: RequestAccess,
    _session: ManagementSession,
    State(state): State<Arc<ServerState>>,
    request: axum::extract::Request,
) -> Result<JsonReply, EntryError> {
    let raw = raw_head(request.extensions())?.clone();
    run_blocking(move || {
        if raw.request().raw_path() == "/api/decisions/connection" {
            decision::require_active(&state, raw.request().raw_path())?;
            Ok(
                JsonReply::ok_json(&serde_json::json!({"api_key":state.backend.gateway_key}))
                    .with_header("Cache-Control", "no-store"),
            )
        } else {
            gateway_http::gateway_read(&state, raw.request())
        }
    })
    .await
    .map_err(|_| EntryError::internal())?
}

pub(crate) enum GatewayClientWrite {
    Issue {
        name: String,
        replace: Option<String>,
    },
    Remove {
        id: String,
    },
}

impl GatewayClientWrite {
    pub(crate) fn parse(body: Value, remove: bool) -> Result<Self, EntryError> {
        let missing_id = EntryError::Json(400, "A device key ID is required", None);
        if remove {
            let id = body["id"].as_str().ok_or(missing_id)?;
            return Ok(Self::Remove { id: id.to_owned() });
        }
        let replace = match body.get("id") {
            None => None,
            Some(Value::String(id)) => Some(id.clone()),
            Some(_) => return Err(missing_id),
        };
        Ok(Self::Issue {
            name: body["name"].as_str().unwrap_or_default().to_owned(),
            replace,
        })
    }

    pub(crate) fn execute(self, state: &ServerState) -> JsonReply {
        match self {
            Self::Issue { name, replace } => {
                gateway_http::issue_gateway_client(state, &name, replace.as_deref())
            }
            Self::Remove { id } => gateway_http::remove_gateway_client(state, &id),
        }
    }
}

impl FromRequest<Arc<ServerState>> for JsonBody<GatewayClientWrite> {
    type Rejection = EntryError;

    async fn from_request(
        request: axum::extract::Request,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let remove = request.method() == axum::http::Method::DELETE;
        let JsonBody(body) = JsonBody::<Value>::from_request(request, state).await?;
        Ok(Self(GatewayClientWrite::parse(body, remove)?))
    }
}
