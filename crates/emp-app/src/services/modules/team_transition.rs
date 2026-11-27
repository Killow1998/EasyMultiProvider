use super::Module;
use super::{Modules, Startup};
use crate::{
    error::AppError,
    modules::{host, legacy_runtime, registry::Protocol, team_client},
};

impl Modules {
    pub(crate) fn bind_team(
        &self,
        state: &crate::app::ServerState,
        startup: Startup,
    ) -> Result<(), AppError> {
        if self.registry.running(Module::Team).protocol != Some(Protocol::V3) {
            return Ok(());
        }
        if let Some(active) = self.registry.get(host::TEAM)
            && team_client::activate(state, &active).is_ok()
        {
            host::usage_ready(&active);
            return Ok(());
        }
        self.retire(
            self.registry
                .clear(Module::Team, Some("incompatible_module")),
        );
        let saved = self.registry.saved.lock().expect("module settings");
        let [selected, previous] = saved[&Module::Team].start_candidates();
        let require_selected =
            startup != Startup::Normal && (startup != Startup::BundledUpdate || selected.is_some());
        let candidates = [selected, previous.filter(|_| !require_selected)];
        match legacy_runtime(host::TEAM).start_installed(candidates, None, |digest| {
            self.packages.verified_path(host::TEAM, digest)
        }) {
            Ok((worker, rolled_back_from)) => {
                self.registry
                    .official(Module::Team)
                    .lock()
                    .expect("module runtime")
                    .configure_v2(Module::Team, Some(worker), rolled_back_from);
            }
            Err(error) if require_selected => return Err(std::io::Error::other(error).into()),
            Err(_) => {}
        }
        Ok(())
    }

    pub(crate) fn team_legacy_background(&self) -> bool {
        self.registry.running(Module::Team).protocol != Some(Protocol::V3)
    }
}
