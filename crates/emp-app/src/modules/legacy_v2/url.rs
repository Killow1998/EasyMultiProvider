use super::{
    policy::legacy_policy,
    runtime::{LegacyRuntime, V2Handle},
};
use crate::{
    app::ServerState,
    modules::team_client,
    server::http::error::{EntryError, JsonReply},
};
use emp_modules::Module;
use serde_json::Value;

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
            Ok(worker) => legacy_policy(self.0).legacy_team_read(&worker, notices),
            Err(error) => error.reply(),
        }
    }

    pub(crate) fn team_write(
        &self,
        path: &str,
        body: Value,
        disconnected: tokio::sync::oneshot::Receiver<()>,
        admission: &std::sync::Arc<team_client::TeamAdmission>,
    ) -> JsonReply {
        if let Some(active) = team_client::active(self.0) {
            return team_client::request(
                self.0,
                &active,
                path,
                Some((body, disconnected, admission)),
            );
        }
        match self.require(Module::Team) {
            Ok(worker) => legacy_policy(self.0).legacy_team_command(path, body, &worker),
            Err(error) => error.reply(),
        }
    }
}
