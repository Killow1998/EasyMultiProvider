use super::{
    gateway_http::{GatewayRead, json_reply},
    runtime::{LegacyRuntime, V2Handle},
    team_http, ui,
};
use crate::{
    app::ServerState,
    http::request::Request,
    modules::registry::{Protocol, Runtime},
    server::http::error::{EntryError, HttpReply, JsonReply},
};
use emp_modules::{Module, manifest::READ_PANEL};
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) struct LegacyUrl<'a>(&'a ServerState);

pub(crate) fn legacy_url(state: &ServerState) -> LegacyUrl<'_> {
    LegacyUrl(state)
}

impl LegacyUrl<'_> {
    pub(crate) fn required_module(&self, path: &str) -> Option<LegacyRuntime> {
        let module = match path {
            "/api/gateway" | "/api/gateway/clients" | "/api/gateway/usage" => Module::Gateway,
            _ if path.starts_with("/api/team/") => Module::Team,
            _ => return None,
        };
        Some(LegacyRuntime(module))
    }

    pub(crate) fn require_active(&self, module: LegacyRuntime) -> Result<(), EntryError> {
        self.require(module.0).map(drop)
    }

    fn require(&self, module: Module) -> Result<V2Handle, EntryError> {
        self.0
            .backend
            .modules
            .v2(module)
            .ok_or(EntryError::MODULE_DISABLED)
    }

    pub(crate) fn panel(&self, id: &str, request: Request<'_>) -> HttpReply {
        let module = super::module_by_id(id);
        let revision = request.target.split_once('?').and_then(|(_, query)| {
            query
                .split('&')
                .find_map(|part| part.strip_prefix("revision="))
        });
        let modules = &self.0.backend.modules;
        let slot = modules.registry.running(module);
        let source = if slot.protocol == Some(Protocol::V3) {
            slot.runtime.and_then(|runtime| {
                if let Some(revision) = revision
                    && runtime.artifact()?.digest != revision
                {
                    return None;
                }
                let Runtime::V3(active) = runtime else {
                    return None;
                };
                let panel = active.panels.values().next()?;
                let reply = active
                    .connection
                    .call(READ_PANEL, json!(panel.entry), Duration::from_secs(5))
                    .ok()?;
                serde_json::from_value::<String>(reply).ok()
            })
        } else {
            modules
                .v2_in(module, slot)
                .and_then(|handle| handle.worker()?.panel(revision))
        };
        match source {
            Some(source) => HttpReply::new(200, source.into_bytes())
                .with_content_type("text/javascript; charset=utf-8")
                .with_header("Cache-Control", "no-store"),
            None => HttpReply::new(404, Vec::new()).with_content_type("text/plain"),
        }
    }

    pub(crate) fn gateway_read(&self, request: Request<'_>) -> Result<JsonReply, EntryError> {
        let read = GatewayRead::for_path(request.raw_path()).ok_or(EntryError::NotFound)?;
        self.require(Module::Gateway)?;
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
    pub(crate) fn panel_entry(&self, v3: bool, has_panel: bool) -> impl serde::Serialize {
        ui::entry(self.0, v3, has_panel)
    }
}
