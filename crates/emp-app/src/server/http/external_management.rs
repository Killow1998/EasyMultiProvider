use super::{
    body::JsonBody,
    error::{EntryError, JsonReply},
    management::{ManagementSession, management_bearer, mixed_credentials, same_origin},
    proxy::RequestAccess,
    raw_head,
};
use crate::{
    app::ServerState,
    http::auth::SESSION_HEADER,
    server::{connection::ConnectionContext, run_blocking},
    services::{
        configuration::ChangeError,
        emp_keys::{KeyError, Permission, Scope},
        external_management::{self, ServiceChange},
    },
    util::system_now,
};
use axum::{
    Extension, Router,
    extract::{ConnectInfo, FromRequest, FromRequestParts, Path, State},
    http::request::Parts,
    routing::{MethodRouter, get, patch, post},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Arc};
use uuid::Uuid;

const BASE: &str = "/api/management/v1";

pub(in crate::server) fn service_edit_target(target: &str) -> bool {
    target
        .split('?')
        .next()
        .and_then(|path| path.strip_prefix("/api/management/v1/external-services/"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

pub(in crate::server) fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/api/instance", get(instance))
        .route("/api/management/open", post(open_management))
        .route("/api/keys", get(keys).post(issue_key).delete(revoke_key))
        .nest(
            BASE,
            Router::new()
                .route(
                    "/services",
                    read(Scope::ServicesRead, external_management::list_services),
                )
                .route(
                    "/models",
                    read(Scope::ModelsRead, external_management::list_models),
                )
                .route("/external-services", post(create_service))
                .route("/external-services/{id}", patch(edit_service)),
        )
}

async fn instance(_local: LocalManagement) -> JsonReply {
    JsonReply::ok_json(
        &json!({"product":"EMP", "version":crate::VERSION, "skill":"/skill/SKILL.md",
        "management":{"version":1,"base_path":BASE,"capabilities":Scope::ALL,"authorization":"emp_key"}}),
    )
}

async fn open_management(
    _local: LocalManagement,
    _session: LocalSession,
    State(state): State<Arc<ServerState>>,
    JsonBody(_): JsonBody,
) -> Result<JsonReply, EntryError> {
    run_blocking(move || {
        let url = state.reopen_url().map_err(|_| EntryError::internal())?;
        let opened = crate::cli::desktop::open_browser(&url);
        Ok(JsonReply::ok_json(&json!({"opened":opened})))
    })
    .await
    .map_err(|_| EntryError::internal())?
}

async fn keys(
    _local: LocalManagement,
    _session: LocalSession,
    State(state): State<Arc<ServerState>>,
) -> Result<JsonReply, EntryError> {
    run_blocking(move || {
        let keys = state.backend.emp_keys.list().map_err(key_error)?;
        Ok(JsonReply::ok_json(&json!(keys)))
    })
    .await
    .map_err(|_| EntryError::internal())?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateKey {
    name: Option<String>,
    permission: Option<Permission>,
}

async fn issue_key(
    access: RequestAccess,
    _local: LocalManagement,
    _session: LocalSession,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    StrictBody(body): StrictBody<CreateKey>,
) -> Result<JsonReply, EntryError> {
    connection.retain_request_access(access);
    run_blocking(move || {
        let _connection = connection;
        let issued = state
            .backend
            .emp_keys
            .issue(
                body.name.as_deref(),
                body.permission.unwrap_or(Permission::Model),
            )
            .map_err(key_error)?;
        Ok(JsonReply::ok_json(&json!(issued)))
    })
    .await
    .map_err(|_| EntryError::internal())?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeKey {
    id: Uuid,
}

async fn revoke_key(
    access: RequestAccess,
    _local: LocalManagement,
    _session: LocalSession,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    StrictBody(body): StrictBody<RevokeKey>,
) -> Result<JsonReply, EntryError> {
    connection.retain_request_access(access);
    run_blocking(move || {
        let _connection = connection;
        state.backend.emp_keys.revoke(body.id).map_err(key_error)?;
        Ok(JsonReply::ok_json(&json!({"revoked":true})))
    })
    .await
    .map_err(|_| EntryError::internal())?
}

fn read(
    scope: Scope,
    read: fn(&ServerState) -> Result<Value, ()>,
) -> MethodRouter<Arc<ServerState>> {
    get(
        move |_local: LocalManagement,
              identity: ScopedIdentity,
              State(state): State<Arc<ServerState>>| async move {
            run_blocking(move || {
                identity.authorize(&state, scope)?;
                let data = read(&state).map_err(|_| EntryError::internal())?;
                Ok::<_, EntryError>(JsonReply::ok_json(&data))
            })
            .await
            .map_err(|_| EntryError::internal())?
        },
    )
}

async fn create_service(
    access: RequestAccess,
    _local: LocalManagement,
    identity: ScopedIdentity,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    StrictBody(body): StrictBody<ServiceChange>,
) -> Result<JsonReply, EntryError> {
    connection.retain_request_access(access);
    write(state, connection, identity, body, None).await
}

async fn edit_service(
    access: RequestAccess,
    _local: LocalManagement,
    identity: ScopedIdentity,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    Path(id): Path<String>,
    StrictBody(body): StrictBody<ServiceChange>,
) -> Result<JsonReply, EntryError> {
    connection.retain_request_access(access);
    write(state, connection, identity, body, Some(id)).await
}

async fn write(
    state: Arc<ServerState>,
    connection: ConnectionContext,
    identity: ScopedIdentity,
    body: ServiceChange,
    id: Option<String>,
) -> Result<JsonReply, EntryError> {
    run_blocking(move || {
        identity.authorize(&state, Scope::ExternalServicesWrite)?;
        let reply = match body.apply(&state, connection.request_id(), id.as_deref()) {
            Ok(data) => JsonReply::ok_json(&data),
            Err(ChangeError::Conflict(code)) => {
                let code = match code.as_str() {
                    external_management::SERVICE_EXISTS => external_management::SERVICE_EXISTS,
                    _ => crate::services::configuration::settings::REVISION_CONFLICT,
                };
                JsonReply::error(409, "External service or configuration changed", Some(code))
                    .with_status_text("Conflict")
            }
            Err(ChangeError::Invalid(code)) => match code.as_str() {
                external_management::SERVICE_NOT_FOUND => {
                    JsonReply::error(404, "External service not found", Some(&code))
                }
                external_management::SERVICE_NOT_EDITABLE => {
                    JsonReply::error(403, "Manage this service in EMP", Some(&code))
                }
                external_management::REPLACEMENT_KEY_REQUIRED => JsonReply::error(
                    400,
                    "Supply an API key for the new service URL",
                    Some(&code),
                ),
                external_management::INVALID_MODEL_ID => JsonReply::error(
                    400,
                    "Use a model ID owned by this service and specify its upstream ID",
                    Some(&code),
                ),
                _ => JsonReply::error(
                    400,
                    "Invalid external service settings",
                    Some("external_service_invalid"),
                ),
            },
            Err(ChangeError::Unavailable) => EntryError::internal().reply(),
        };
        Ok(reply)
    })
    .await
    .map_err(|_| EntryError::internal())?
}

struct LocalManagement;

impl FromRequestParts<Arc<ServerState>> for LocalManagement {
    type Rejection = EntryError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let request = raw_head(&parts.extensions)?.request();
        let local = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .is_some_and(|ConnectInfo(peer)| peer.ip().is_loopback());
        if !local || !same_origin(request, state.port) {
            return Err(EntryError::Json(
                403,
                "Local EMP origin is required",
                Some("management_origin_rejected"),
            ));
        }
        Ok(Self)
    }
}

struct LocalSession;

impl FromRequestParts<Arc<ServerState>> for LocalSession {
    type Rejection = EntryError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let request = raw_head(&parts.extensions)?.request();
        if request.header_count("Authorization") != 0 {
            return Err(if request.header_count(SESSION_HEADER) == 0 {
                EntryError::ManagementSession
            } else {
                mixed_credentials()
            });
        }
        ManagementSession::require(request, state, system_now())?;
        Ok(Self)
    }
}

enum ScopedIdentity {
    Local,
    Bearer(String),
}

impl ScopedIdentity {
    fn authorize(&self, state: &ServerState, scope: Scope) -> Result<(), EntryError> {
        match self {
            Self::Local => Ok(()),
            Self::Bearer(token) => state
                .backend
                .emp_keys
                .authorize_scope(token, scope)
                .map_err(key_error),
        }
    }
}

impl FromRequestParts<Arc<ServerState>> for ScopedIdentity {
    type Rejection = EntryError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let request = raw_head(&parts.extensions)?.request();
        if request.header_count(SESSION_HEADER) != 0 {
            if request.header_count("Authorization") != 0 {
                return Err(mixed_credentials());
            }
            ManagementSession::require(request, state, system_now())?;
            return Ok(Self::Local);
        }
        let token = management_bearer(request).ok_or_else(|| key_error(KeyError::Unauthorized))?;
        let identity = Self::Bearer(token.to_owned());
        if request.method != crate::http::request::RequestMethod::Get {
            identity.authorize(state, Scope::ExternalServicesWrite)?;
        }
        Ok(identity)
    }
}

struct StrictBody<T>(T);

impl<T: DeserializeOwned> FromRequest<Arc<ServerState>> for StrictBody<T> {
    type Rejection = EntryError;

    async fn from_request(
        request: axum::extract::Request,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let JsonBody(body) = JsonBody::<Value>::from_request(request, state).await?;
        serde_json::from_value(body).map(Self).map_err(|_| {
            EntryError::Json(
                400,
                "Invalid management request fields",
                Some("management_request_invalid"),
            )
        })
    }
}

fn key_error(error: KeyError) -> EntryError {
    let (status, message, code) = match error {
        KeyError::Invalid => (400, "Invalid EMP Key name or permission", "emp_key_invalid"),
        KeyError::NotFound => (404, "EMP Key not found", "emp_key_not_found"),
        KeyError::Unauthorized => (
            401,
            "An authorized EMP Key is required",
            "management_token_invalid",
        ),
        KeyError::Forbidden => (
            403,
            "This key lacks the required management permission",
            "management_scope_required",
        ),
        KeyError::Unavailable => (503, "EMP Keys are unavailable", "emp_keys_unavailable"),
    };
    EntryError::Json(status, message, Some(code))
}
