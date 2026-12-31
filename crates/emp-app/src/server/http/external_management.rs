use super::{
    body::JsonBody,
    error::{EntryError, JsonReply},
    management::{ManagementSession, same_origin},
    proxy::RequestAccess,
    raw_head,
};
use crate::{
    app::ServerState,
    http::{auth::SESSION_HEADER, request::Request},
    server::{connection::ConnectionContext, run_blocking},
    services::{
        configuration::ChangeError,
        external_management::{self, ServiceChange},
        management_grants::{GrantError, Scope},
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
use std::{collections::BTreeSet, net::SocketAddr, sync::Arc};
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
        .route(
            "/api/management/grants",
            get(grants).post(issue_grant).delete(revoke_grant),
        )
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
        "management":{"version":1,"base_path":BASE,"capabilities":Scope::ALL,"authorization":"webui"}}),
    )
}

async fn open_management(
    _local: LocalManagement,
    _admin: Admin,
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

async fn grants(
    _local: LocalManagement,
    _admin: Admin,
    State(state): State<Arc<ServerState>>,
) -> Result<JsonReply, EntryError> {
    run_blocking(move || {
        let grants = state
            .backend
            .management_grants
            .list()
            .map_err(grant_error)?;
        Ok(JsonReply::ok_json(
            &json!({"grants":grants, "scopes":Scope::ALL}),
        ))
    })
    .await
    .map_err(|_| EntryError::internal())?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateGrant {
    name: String,
    scopes: BTreeSet<Scope>,
}

async fn issue_grant(
    access: RequestAccess,
    _local: LocalManagement,
    _admin: Admin,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    StrictBody(body): StrictBody<CreateGrant>,
) -> Result<JsonReply, EntryError> {
    connection.retain_request_access(access);
    run_blocking(move || {
        let _connection = connection;
        let issued = state
            .backend
            .management_grants
            .issue(&body.name, body.scopes)
            .map_err(grant_error)?;
        Ok(JsonReply::ok_json(&json!(issued)))
    })
    .await
    .map_err(|_| EntryError::internal())?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeGrant {
    id: Uuid,
}

async fn revoke_grant(
    access: RequestAccess,
    _local: LocalManagement,
    _admin: Admin,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    StrictBody(body): StrictBody<RevokeGrant>,
) -> Result<JsonReply, EntryError> {
    connection.retain_request_access(access);
    run_blocking(move || {
        let _connection = connection;
        state
            .backend
            .management_grants
            .revoke(body.id)
            .map_err(grant_error)?;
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
              identity: ReadIdentity,
              State(state): State<Arc<ServerState>>| async move {
            run_blocking(move || {
                if let ReadIdentity::Grant(token) = identity {
                    token.authorize(&state, scope)?;
                }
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
    token: ManagementToken,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    StrictBody(body): StrictBody<ServiceChange>,
) -> Result<JsonReply, EntryError> {
    connection.retain_request_access(access);
    write(state, connection, token, body, None).await
}

async fn edit_service(
    access: RequestAccess,
    _local: LocalManagement,
    token: ManagementToken,
    State(state): State<Arc<ServerState>>,
    Extension(connection): Extension<ConnectionContext>,
    Path(id): Path<String>,
    StrictBody(body): StrictBody<ServiceChange>,
) -> Result<JsonReply, EntryError> {
    connection.retain_request_access(access);
    write(state, connection, token, body, Some(id)).await
}

async fn write(
    state: Arc<ServerState>,
    connection: ConnectionContext,
    token: ManagementToken,
    body: ServiceChange,
    id: Option<String>,
) -> Result<JsonReply, EntryError> {
    run_blocking(move || {
        token.authorize(&state, Scope::ExternalServicesWrite)?;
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

struct Admin;

impl FromRequestParts<Arc<ServerState>> for Admin {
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

enum ReadIdentity {
    Admin,
    Grant(ManagementToken),
}

impl FromRequestParts<Arc<ServerState>> for ReadIdentity {
    type Rejection = EntryError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let request = raw_head(&parts.extensions)?.request();
        if request.header_count("Authorization") == 0 && request.header_count(SESSION_HEADER) != 0 {
            ManagementSession::require(request, state, system_now())?;
            return Ok(Self::Admin);
        }
        ManagementToken::parse(request).map(Self::Grant)
    }
}

struct ManagementToken(String);

impl ManagementToken {
    fn parse(request: Request<'_>) -> Result<Self, EntryError> {
        if request.header_count("Authorization") == 0 {
            return Err(grant_error(GrantError::Unauthorized));
        }
        if request.header_count(SESSION_HEADER) != 0 {
            return Err(mixed_credentials());
        }
        (request.header_count("Authorization") == 1)
            .then(|| request.header("Authorization"))
            .flatten()
            .and_then(emp_transport::bearer_token)
            .map(|token| Self(token.to_owned()))
            .ok_or_else(|| grant_error(GrantError::Unauthorized))
    }

    fn authorize(&self, state: &ServerState, scope: Scope) -> Result<(), EntryError> {
        state
            .backend
            .management_grants
            .authorize(&self.0, scope)
            .map_err(grant_error)
    }
}

impl FromRequestParts<Arc<ServerState>> for ManagementToken {
    type Rejection = EntryError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let token = Self::parse(raw_head(&parts.extensions)?.request())?;
        token.authorize(state, Scope::ExternalServicesWrite)?;
        Ok(token)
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

fn mixed_credentials() -> EntryError {
    EntryError::Json(
        400,
        "Send only one EMP management credential",
        Some("management_identity_conflict"),
    )
}

fn grant_error(error: GrantError) -> EntryError {
    let (status, message, code) = match error {
        GrantError::Invalid => (
            400,
            "Provide an application name and select permissions",
            "management_grant_invalid",
        ),
        GrantError::NotFound => (
            404,
            "Management authorization not found",
            "management_grant_not_found",
        ),
        GrantError::Unauthorized => (
            401,
            "EMP management token is required or no longer valid",
            "management_token_invalid",
        ),
        GrantError::Forbidden => (
            403,
            "This authorization does not grant the required permission",
            "management_scope_required",
        ),
        GrantError::Unavailable => (
            503,
            "Management authorizations are unavailable",
            "management_grants_unavailable",
        ),
    };
    EntryError::Json(status, message, Some(code))
}
