use emp_context::context::SummaryCache;
use emp_storage::VaultStore;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub(crate) struct Checkpoints {
    path: PathBuf,
    cache: OnceLock<SummaryCache>,
}

impl Checkpoints {
    pub(crate) fn new(state_root: &Path) -> Self {
        Self {
            path: state_root.join("history-checkpoints.enc"),
            cache: OnceLock::new(),
        }
    }

    pub(crate) fn load(&self, vault: &VaultStore) -> &SummaryCache {
        self.cache.get_or_init(|| {
            vault
                .read_encrypted_bytes(&self.path)
                .map(|bytes| SummaryCache::from_checkpoints(&bytes))
                .unwrap_or_default()
        })
    }

    pub(crate) fn save(&self, vault: &VaultStore) -> bool {
        vault
            .write_encrypted_bytes(&self.path, &self.load(vault).encode_checkpoints())
            .is_ok()
    }
}
