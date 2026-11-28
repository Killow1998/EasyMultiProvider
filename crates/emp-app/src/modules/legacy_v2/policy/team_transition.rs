use super::LegacyPolicy;
use crate::services::modules::SaveUninstall;
use std::sync::Mutex;

#[derive(Default)]
pub(in crate::modules::legacy_v2) struct TeamTransition {
    pub(in crate::modules::legacy_v2) operations: Mutex<()>,
    pub(in crate::modules::legacy_v2) background: Mutex<()>,
    pub(in crate::modules::legacy_v2) events: tokio::sync::Notify,
}

impl LegacyPolicy<'_> {
    pub(crate) fn change_with_legacy_team<T>(
        &self,
        change: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let transition = &self.0.backend.team.transition;
        let _operation = transition
            .operations
            .lock()
            .map_err(|_| "module_unavailable")?;
        let _background = transition
            .background
            .lock()
            .map_err(|_| "module_unavailable")?;
        let result = change()?;
        if !self.team_active() {
            self.stop_legacy_discovery();
        }
        transition.events.notify_one();
        Ok(result)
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
