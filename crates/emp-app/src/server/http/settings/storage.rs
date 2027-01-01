use crate::{
    app::ServerState,
    server::http::{
        body::JsonBody,
        error::{EntryError, JsonReply},
        management::{read_route, write_route},
    },
    services::storage as data,
};
use axum::{Router, extract::FromRequest, routing::MethodFilter};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

pub(super) fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/api/storage", read_route(read))
        .route("/api/storage/clean", write_route(MethodFilter::POST, clean))
}

fn read(state: &ServerState) -> JsonReply {
    let config = &state.backend.configuration.config_path;
    let home = &state.backend.codex.home;
    let program = data::program_context();
    JsonReply::ok_json(&json!({
        "inventory": data::inventory(config, home),
        "ledger_maintenance": data::ledger_maintenance(config),
        "uninstall": {
            "config": config,
            "codex_home": home,
            "pending_team_reports": data::pending_team_reports(config).ok(),
            "platform": std::env::consts::OS,
            "executable": program.as_ref().map(|(path, _)| path),
            "program_removal": program.as_ref().map(|(_, method)| method)
        }
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clean {
    category: data::Cleanup,
    confirm: bool,
}

impl FromRequest<Arc<ServerState>> for JsonBody<Clean> {
    type Rejection = EntryError;

    async fn from_request(
        request: axum::extract::Request,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let JsonBody(body) = JsonBody::<serde_json::Value>::from_request(request, state).await?;
        let clean: Clean = serde_json::from_value(body).map_err(|_| {
            EntryError::Json(
                400,
                "Select a supported storage category",
                Some("invalid_storage_category"),
            )
        })?;
        if !clean.confirm {
            return Err(EntryError::Json(
                409,
                "Storage cleanup requires confirmation",
                Some("storage_confirmation_required"),
            ));
        }
        Ok(JsonBody(clean))
    }
}

fn clean(clean: Clean, state: &ServerState, _: Option<&str>) -> JsonReply {
    let config = &state.backend.configuration.config_path;
    let home = &state.backend.codex.home;
    match data::clean(config, home, clean.category) {
        Ok((removed, retained)) => JsonReply::ok_json(&json!({
            "removed": removed,
            "retained": retained,
        })),
        Err(_) => JsonReply::error(
            409,
            "Storage cleanup could not verify these files are safe to remove",
            Some("storage_cleanup_unavailable"),
        ),
    }
}
