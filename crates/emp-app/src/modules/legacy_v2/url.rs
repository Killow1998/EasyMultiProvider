use super::{
    decision,
    gateway_http::{GatewayRead, json_reply},
    team_http, ui,
};
use crate::{
    app::ServerState,
    http::request::Request,
    modules::registry::Runtime,
    server::http::error::{EntryError, HttpReply, JsonReply},
    services::disconnect::DisconnectMonitor,
};
use emp_modules::Module;
use serde_json::{Value, json};

pub(crate) struct LegacyUrl<'a>(&'a ServerState);

pub(crate) fn legacy_url(state: &ServerState) -> LegacyUrl<'_> {
    LegacyUrl(state)
}

fn required_module(path: &str) -> Option<Module> {
    match path {
        "/v1/decisions"
        | "/v1/systemone"
        | "/api/decisions/models"
        | "/api/decisions/connection" => Some(Module::Decision),
        "/api/gateway" | "/api/gateway/clients" | "/api/gateway/usage" => Some(Module::Gateway),
        _ if path.starts_with("/api/team/") => Some(Module::Team),
        _ => None,
    }
}

impl LegacyUrl<'_> {
    pub(crate) fn has_worker_gate(&self, path: &str) -> bool {
        required_module(path).is_some()
    }

    pub(crate) fn require(&self, path: &str) -> Result<(), EntryError> {
        if let Some(module) = required_module(path)
            && !self.0.backend.modules.legacy_active(module)
        {
            return Err(EntryError::Json(
                404,
                "This EMP module is not active",
                Some("module_disabled"),
            ));
        }
        Ok(())
    }

    pub(crate) fn allows_local_key(&self, path: &str) -> bool {
        matches!(path, "/v1/decisions" | "/v1/systemone")
            && self.0.backend.modules.legacy_active(Module::Decision)
    }

    pub(crate) fn panel(&self, module: Module, request: Request<'_>) -> HttpReply {
        let revision = request.target.split_once('?').and_then(|(_, query)| {
            query
                .split('&')
                .find_map(|part| part.strip_prefix("revision="))
        });
        match self
            .0
            .backend
            .modules
            .worker(module)
            .and_then(|worker| worker.panel(revision))
        {
            Some(source) => HttpReply::new(200, source.into_bytes())
                .with_content_type("text/javascript; charset=utf-8")
                .with_header("Cache-Control", "no-store"),
            None => HttpReply::new(404, Vec::new()).with_content_type("text/plain"),
        }
    }

    pub(crate) fn validate_decision(&self, request: Request<'_>) -> Result<(), HttpReply> {
        decision::validate_headers(request)
    }

    pub(crate) fn decide(
        &self,
        disconnect: impl FnOnce() -> Option<DisconnectMonitor>,
        request: Request<'_>,
        body: Value,
    ) -> Option<HttpReply> {
        decision::execute(disconnect, request, body, self.0)
    }

    pub(crate) fn decision_models(&self, body: &Value) -> JsonReply {
        crate::api::catalog::discovery_reply(
            decision::DecisionDiscovery::parse(body)
                .and_then(|operation| decision::discover(self.0, operation)),
            crate::api::router_error_reply,
        )
    }

    pub(crate) fn gateway_read(&self, request: Request<'_>) -> Result<JsonReply, EntryError> {
        let read = GatewayRead::for_path(request.raw_path()).ok_or(EntryError::NotFound)?;
        Ok(read.read(request, self.0))
    }

    pub(crate) fn issue_gateway_client(&self, name: &str, replace: Option<&str>) -> JsonReply {
        let backend = &self.0.backend;
        gateway_write_reply(
            backend
                .gateway_clients
                .issue(
                    name,
                    replace,
                    &backend.configuration.vault,
                    &backend.modules,
                )
                .map(|client| json_reply(&client)),
        )
    }

    pub(crate) fn remove_gateway_client(&self, id: &str) -> JsonReply {
        let backend = &self.0.backend;
        gateway_write_reply(
            backend
                .gateway_clients
                .remove(id, &backend.configuration.vault, &backend.modules)
                .map(|()| json_reply(&json!({"ok":true}))),
        )
    }

    pub(crate) fn team_read(&self, notices: bool) -> JsonReply {
        if notices {
            team_http::notices(self.0)
        } else {
            team_http::read(self.0)
        }
    }

    pub(crate) fn team_write(&self, path: &str, body: Value) -> JsonReply {
        team_http::command(self.0, path, body)
    }
}

fn gateway_write_reply(result: std::io::Result<JsonReply>) -> JsonReply {
    match result {
        Ok(reply) => reply,
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
            JsonReply::error(400, &error.to_string(), None)
        }
        Err(_) => JsonReply::error(503, "Gateway clients could not be saved", None),
    }
}

impl super::runtime::LegacyRuntime {
    pub(crate) fn panel_entry(&self, runtime: &Option<Runtime>) -> Option<impl serde::Serialize> {
        if matches!(runtime, Some(Runtime::V3(_))) {
            None
        } else {
            Some(ui::entry(self.0))
        }
    }
}
