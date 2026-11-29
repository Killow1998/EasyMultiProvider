use super::LegacyPolicy;
use crate::services::modules::SaveUninstall;
use std::sync::Mutex;

#[derive(Default)]
pub(in crate::modules::legacy_v2) struct TeamTransition {
    pub(in crate::modules::legacy_v2) operations: Mutex<()>,
    pub(in crate::modules::legacy_v2) events: tokio::sync::Notify,
}

impl LegacyPolicy<'_> {
    pub(crate) fn team_module_changed(&self) {
        if !self.team_active() {
            self.stop_legacy_discovery();
        }
        self.0.backend.team.transition.events.notify_one();
    }

    pub(super) fn purge_team_for_uninstall(&self, save: SaveUninstall<'_>) -> Result<(), String> {
        let state = self.0;
        state
            .backend
            .team
            .profile()
            .purge_local(&state.backend.configuration, Some(save))
            .map_err(|error| error.1)
    }
}
