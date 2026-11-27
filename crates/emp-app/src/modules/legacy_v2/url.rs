use super::{
    runtime::{LegacyRuntime, V2Handle},
    team_http, ui,
};
use crate::{
    app::ServerState,
    http::request::Request,
    modules::{
        registry::{Protocol, Runtime},
        team_client,
    },
    server::http::error::{EntryError, HttpReply, JsonReply},
};
use emp_modules::{
    Module,
    manifest::{PanelRead, READ_PANEL},
};
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) struct LegacyUrl<'a>(&'a ServerState);

pub(crate) fn legacy_url(state: &ServerState) -> LegacyUrl<'_> {
    LegacyUrl(state)
}

impl LegacyUrl<'_> {
    pub(crate) fn required_module(&self, path: &str) -> Option<LegacyRuntime> {
        path.starts_with("/api/team/")
            .then_some(LegacyRuntime(Module::Team))
    }

    pub(crate) fn require_active(&self, module: LegacyRuntime) -> Result<(), EntryError> {
        if module.0 == Module::Team && team_client::active(self.0).is_some() {
            return Ok(());
        }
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
                let input = PanelRead {
                    entry: panel.entry.clone(),
                };
                let reply = active
                    .connection
                    .call(READ_PANEL, json!(input), Duration::from_secs(5))
                    .ok()?;
                serde_json::from_value::<String>(reply)
                    .ok()
                    .filter(|source| !source.is_empty())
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

    pub(crate) fn team_read(&self, notices: bool) -> JsonReply {
        if let Some(active) = team_client::active(self.0) {
            let path = if notices {
                "/api/team/notices"
            } else {
                "/api/team/status"
            };
            return team_client::request(self.0, &active, path, None);
        }
        match self.require(Module::Team) {
            Ok(worker) if notices => team_http::notices(self.0, &worker),
            Ok(worker) => team_http::read(self.0, &worker),
            Err(error) => error.reply(),
        }
    }

    pub(crate) fn team_write(&self, path: &str, body: Value) -> JsonReply {
        if let Some(active) = team_client::active(self.0) {
            return team_client::request(self.0, &active, path, Some(body));
        }
        match self.require(Module::Team) {
            Ok(worker) => team_http::command(self.0, path, body, &worker),
            Err(error) => error.reply(),
        }
    }
}

impl super::runtime::LegacyRuntime {
    pub(crate) fn panel_entry(&self, v3: bool, has_panel: bool) -> impl serde::Serialize {
        ui::entry(self.0, v3, has_panel)
    }
}
