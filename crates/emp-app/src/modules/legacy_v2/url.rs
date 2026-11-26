use super::{
    decision,
    gateway_http::{GatewayRead, json_reply},
    runtime::{LegacyRuntime, V2Handle},
    team_http, ui,
};
use crate::{
    app::ServerState,
    http::request::Request,
    server::http::error::{EntryError, HttpReply, JsonReply},
    services::disconnect::DisconnectMonitor,
};
use emp_modules::Module;
use serde_json::{Value, json};

pub(crate) struct LegacyUrl<'a>(&'a ServerState);

pub(crate) fn legacy_url(state: &ServerState) -> LegacyUrl<'_> {
    LegacyUrl(state)
}

impl LegacyUrl<'_> {
    pub(crate) fn required_module(&self, path: &str) -> Option<LegacyRuntime> {
        let module = match path {
            "/v1/decisions"
            | "/v1/systemone"
            | "/api/decisions/models"
            | "/api/decisions/connection" => Module::Decision,
            "/api/gateway" | "/api/gateway/clients" | "/api/gateway/usage" => Module::Gateway,
            _ if path.starts_with("/api/team/") => Module::Team,
            _ => return None,
        };
        Some(LegacyRuntime(module))
    }

    pub(crate) fn require_active(&self, module: LegacyRuntime) -> Result<(), EntryError> {
        let modules = &self.0.backend.modules;
        let slot = modules.registry.running(module.0);
        if module.0 == Module::Decision
            && slot.protocol == Some(crate::modules::registry::Protocol::V3)
        {
            return slot
                .runtime
                .is_some()
                .then_some(())
                .ok_or(EntryError::MODULE_DISABLED);
        }
        modules
            .v2_in(module.0, slot)
            .map(drop)
            .ok_or(EntryError::MODULE_DISABLED)
    }

    fn require(&self, module: Module) -> Result<V2Handle, EntryError> {
        self.0
            .backend
            .modules
            .v2(module)
            .ok_or(EntryError::MODULE_DISABLED)
    }

    pub(crate) fn allows_local_key(&self, path: &str) -> bool {
        matches!(path, "/v1/decisions" | "/v1/systemone")
            && self.0.backend.modules.legacy_active(Module::Decision)
    }

    pub(crate) fn panel(&self, id: &str, request: Request<'_>) -> HttpReply {
        let module = super::module_by_id(id);
        let revision = request.target.split_once('?').and_then(|(_, query)| {
            query
                .split('&')
                .find_map(|part| part.strip_prefix("revision="))
        });
        match self
            .0
            .backend
            .modules
            .v2(module)
            .and_then(|handle| handle.worker()?.panel(revision))
        {
            Some(source) => HttpReply::new(200, source.into_bytes())
                .with_content_type("text/javascript; charset=utf-8")
                .with_header("Cache-Control", "no-store"),
            None => HttpReply::new(404, Vec::new()).with_content_type("text/plain"),
        }
    }

    pub(crate) fn validate_decision(&self, request: Request<'_>) -> Result<(), HttpReply> {
        self.require(Module::Decision).map_err(EntryError::reply)?;
        decision::validate_headers(request)
    }

    pub(crate) fn decide(
        &self,
        disconnect: impl FnOnce() -> Option<DisconnectMonitor>,
        request: Request<'_>,
        body: Value,
    ) -> Option<HttpReply> {
        match self.require(Module::Decision) {
            Ok(worker) => decision::execute(disconnect, request, body, self.0, &worker),
            Err(error) => Some(error.reply()),
        }
    }

    pub(crate) fn decision_models(&self, body: &Value) -> JsonReply {
        let worker = match self.require(Module::Decision) {
            Ok(worker) => worker,
            Err(error) => return error.reply(),
        };
        crate::api::catalog::discovery_reply(
            decision::DecisionDiscovery::parse(body)
                .and_then(|operation| decision::discover(self.0, operation, &worker)),
            crate::api::router_error_reply,
        )
    }

    pub(crate) fn gateway_read(&self, request: Request<'_>) -> Result<JsonReply, EntryError> {
        let read = GatewayRead::for_path(request.raw_path()).ok_or(EntryError::NotFound)?;
        if request.raw_path() == "/api/decisions/connection" {
            self.require_active(LegacyRuntime(Module::Decision))?;
        } else {
            self.require(Module::Gateway)?;
        }
        Ok(read.read(request, self.0))
    }

    pub(crate) fn issue_gateway_client(&self, name: &str, replace: Option<&str>) -> JsonReply {
        let worker = match self.require(Module::Gateway) {
            Ok(worker) => worker,
            Err(error) => return error.reply(),
        };
        let backend = &self.0.backend;
        gateway_write_reply(
            backend
                .modules
                .gateway_clients
                .0
                .issue(name, replace, &backend.configuration.vault, &worker)
                .map(|client| json_reply(&client)),
        )
    }

    pub(crate) fn remove_gateway_client(&self, id: &str) -> JsonReply {
        let worker = match self.require(Module::Gateway) {
            Ok(worker) => worker,
            Err(error) => return error.reply(),
        };
        let backend = &self.0.backend;
        gateway_write_reply(
            backend
                .modules
                .gateway_clients
                .0
                .remove(id, &backend.configuration.vault, &worker)
                .map(|()| json_reply(&json!({"ok":true}))),
        )
    }

    pub(crate) fn team_read(&self, notices: bool) -> JsonReply {
        match self.require(Module::Team) {
            Ok(worker) if notices => team_http::notices(self.0, &worker),
            Ok(worker) => team_http::read(self.0, &worker),
            Err(error) => error.reply(),
        }
    }

    pub(crate) fn team_write(&self, path: &str, body: Value) -> JsonReply {
        match self.require(Module::Team) {
            Ok(worker) => team_http::command(self.0, path, body, &worker),
            Err(error) => error.reply(),
        }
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
    pub(crate) fn panel_entry(&self, v3: bool) -> Option<impl serde::Serialize> {
        if v3 { None } else { Some(ui::entry(self.0)) }
    }
}
