use emp_context::HistoryError;
pub(crate) use records::{
    HistoryBase, session_meta_history_base, session_meta_history_mode, session_meta_id, token,
    uuid_shape,
};
use std::fs;
use std::path::{Path, PathBuf};
mod records;
pub mod tool_timing;
pub mod window;

pub(crate) const MAX_LINEAGE_SEGMENTS: usize = 32;
pub(crate) const MAX_ROLLOUT_LINE_BYTES: usize = 64 * 1024 * 1024;
const MAX_ROLLOUT_SCAN_BYTES: u64 = 2 * 1024 * 1024 * 1024;

pub(crate) struct CodexHomeHistoryReader {
    home: PathBuf,
}

impl CodexHomeHistoryReader {
    pub(crate) fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }
    pub(crate) fn latest_state_database(&self) -> Result<PathBuf, HistoryError> {
        fs::read_dir(&self.home)
            .map_err(|_| HistoryError::new("state_database_missing"))?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|extension| extension.to_str()) != Some("sqlite") {
                    return None;
                }
                let name = path.file_stem()?.to_str()?;
                let version = name.strip_prefix("state_")?.parse::<u64>().ok()?;
                path.is_file().then_some((version, path))
            })
            .max_by_key(|(version, _)| *version)
            .map(|(_, path)| path)
            .ok_or_else(|| HistoryError::new("state_database_missing"))
    }

    /// Before opening, require a canonical regular file inside Codex home to reject FIFOs and escapes.
    pub(super) fn contained_rollout_path(&self, path: &Path) -> Result<PathBuf, HistoryError> {
        let home = self
            .home
            .canonicalize()
            .map_err(|_| HistoryError::new("history_unavailable"))?;
        let path = path
            .canonicalize()
            .map_err(|_| HistoryError::new("source_missing"))?;
        if !path.starts_with(&home) {
            return Err(HistoryError::new("rollout_outside_codex_home"));
        }
        let metadata = fs::metadata(&path).map_err(|_| HistoryError::new("source_missing"))?;
        if !metadata.is_file() {
            return Err(HistoryError::new("source_missing"));
        }
        Ok(path)
    }
}
