use super::QuotaState;
use std::path::Path;

impl QuotaState {
    pub(crate) fn test_history_path(&self) -> &Path {
        self.history.path()
    }
}
