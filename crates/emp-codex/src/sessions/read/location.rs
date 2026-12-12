use super::records::{locate, session_meta_history_mode, session_meta_id};
use super::source::{read_history_base, read_session_meta};
use super::{CodexHomeHistoryReader, MAX_LINEAGE_SEGMENTS, uuid_shape};
use emp_context::HistoryError;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

const MAX_SESSION_DIRECTORY_DEPTH: usize = 8;

pub(super) struct Location {
    pub(super) path: PathBuf,
    pub(super) mode: String,
    pub(super) source_model: Option<String>,
}

pub(super) struct LineageSegment {
    pub(super) thread: String,
    pub(super) location: Location,
    /// Records at or above this ordinal belong to the next-younger segment.
    pub(super) bound: Option<u64>,
    /// Frozen prefix (`history_base.end_byte_offset`); 0 leaves only the ordinal bound.
    pub(super) byte_offset: u64,
}

/// Codex may rotate a thread's physical rollout without changing its session ID.
/// A history_base identifies the physical segment, while session_meta.id names its owner.
fn rollout_ids(path: &Path) -> Option<(&str, &str)> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".jsonl.zst")
        .or_else(|| name.strip_suffix(".jsonl"))?;
    let (stem, generation) = match stem.rsplit_once('_') {
        Some((stem, generation)) if uuid_shape(generation) => (stem, Some(generation)),
        _ => (stem, None),
    };
    let (prefix, thread) = stem.split_at_checked(stem.len().checked_sub(36)?)?;
    if !uuid_shape(thread)
        || !(prefix.is_empty()
            || prefix
                .strip_prefix("rollout-")?
                .strip_suffix('-')
                .is_some_and(|timestamp| !timestamp.is_empty()))
    {
        return None;
    }
    Some((thread, generation.unwrap_or(thread)))
}

impl CodexHomeHistoryReader<'_> {
    /// Resolve paginated ancestors oldest first, child last; reject cycles, excessive depth and
    /// missing ancestors (`source_missing`) rather than silently returning incomplete history.
    pub(super) fn lineage_segments(
        &self,
        database: &Path,
        location: Location,
        thread: &str,
    ) -> Result<Vec<LineageSegment>, HistoryError> {
        let path = self.contained_rollout_path(&location.path)?;
        let mut visited =
            BTreeSet::from([rollout_ids(&path).map_or(thread, |(_, id)| id).to_owned()]);
        let mut next_base = read_history_base(&path)?;
        let mut segments = vec![LineageSegment {
            thread: thread.to_owned(),
            location,
            bound: None,
            byte_offset: 0,
        }];
        while let Some(base) = next_base {
            if !visited.insert(base.thread_id.clone()) {
                return Err(HistoryError::new("lineage_cycle"));
            }
            if segments.len() >= MAX_LINEAGE_SEGMENTS {
                return Err(HistoryError::new("lineage_depth_exceeded"));
            }
            let parent_id = base.thread_id;
            let bound = base.end_ordinal_exclusive;
            let byte_offset = base.end_byte_offset;
            let (owner, parent_location) = self.locate_parent(database, &parent_id)?;
            next_base = read_history_base(&parent_location.path)?;
            segments.push(LineageSegment {
                thread: owner,
                location: parent_location,
                bound: Some(bound),
                byte_offset,
            });
        }
        segments.reverse();
        Ok(segments)
    }

    /// `threads.rollout_path` follows the newest generation, even when the requested
    /// `history_base` names the original rollout.
    fn locate_parent(
        &self,
        database: &Path,
        rollout_id: &str,
    ) -> Result<(String, Location), HistoryError> {
        let roots = self.canonical_session_roots()?;
        match locate(database, rollout_id) {
            Ok(location) => {
                if !self.is_under_session_root(&location.path, &roots) {
                    return Err(HistoryError::new("rollout_outside_session_root"));
                }
                if rollout_ids(&location.path).is_none_or(|(_, id)| id == rollout_id) {
                    return Ok((rollout_id.to_owned(), location));
                }
            }
            Err(error) if error.reason() != "thread_missing" => return Err(error),
            Err(_) => {}
        }
        let mut found = BTreeSet::new();
        for root in &roots {
            let mut stack = vec![(root.clone(), 0usize)];
            while let Some((directory, depth)) = stack.pop() {
                let metadata = match fs::symlink_metadata(&directory) {
                    Ok(metadata) => metadata,
                    Err(_) => continue,
                };
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    continue;
                }
                let entries = match fs::read_dir(&directory) {
                    Ok(entries) => entries,
                    Err(_) => continue,
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    let file_type = match entry.file_type() {
                        Ok(file_type) => file_type,
                        Err(_) => continue,
                    };
                    if file_type.is_symlink() {
                        continue;
                    }
                    if file_type.is_dir() {
                        if depth < MAX_SESSION_DIRECTORY_DEPTH {
                            stack.push((path, depth + 1));
                        }
                        continue;
                    }
                    if file_type.is_file()
                        && rollout_ids(&path).is_some_and(|(_, id)| id == rollout_id)
                        && let Ok(canonical) = path.canonicalize()
                        && canonical.starts_with(root)
                    {
                        found.insert(canonical);
                    }
                }
            }
        }
        match found.len() {
            0 => Err(HistoryError::new("source_missing")),
            1 => {
                let path = found.into_iter().next().expect("one parent file");
                let meta = read_session_meta(&path)?
                    .ok_or_else(|| HistoryError::new("session_meta_missing"))?;
                let id = session_meta_id(&meta)
                    .ok_or_else(|| HistoryError::new("session_meta_missing"))?;
                if rollout_ids(&path).is_none_or(|(owner, _)| owner != id) {
                    return Err(HistoryError::new("thread_mismatch"));
                }
                let mode =
                    session_meta_history_mode(&meta)?.unwrap_or_else(|| "paginated".to_owned());
                Ok((
                    id,
                    Location {
                        path,
                        mode,
                        source_model: None,
                    },
                ))
            }
            _ => Err(HistoryError::new("lineage_source_ambiguous")),
        }
    }

    fn canonical_session_roots(&self) -> Result<Vec<PathBuf>, HistoryError> {
        let home = self
            .home
            .canonicalize()
            .map_err(|_| HistoryError::new("history_unavailable"))?;
        let mut roots = Vec::new();
        for name in ["sessions", "archived_sessions"] {
            let path = home.join(name);
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                continue;
            }
            if let Ok(canonical) = path.canonicalize()
                && canonical.starts_with(&home)
            {
                roots.push(canonical);
            }
        }
        Ok(roots)
    }

    fn is_under_session_root(&self, path: &Path, roots: &[PathBuf]) -> bool {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            match std::env::current_dir() {
                Ok(directory) => directory.join(path),
                Err(_) => return false,
            }
        };
        let Ok(canonical) = absolute.canonicalize() else {
            return false;
        };
        if !canonical.is_file() {
            return false;
        }
        roots.iter().any(|root| {
            if !canonical.starts_with(root) {
                return false;
            }
            let Some(relative) = absolute.ancestors().skip(1).find_map(|ancestor| {
                (ancestor.canonicalize().ok()? == *root)
                    .then(|| absolute.strip_prefix(ancestor).ok())
                    .flatten()
            }) else {
                return false;
            };
            let mut current = root.clone();
            for component in relative.components() {
                let Component::Normal(name) = component else {
                    return false;
                };
                current.push(name);
                let Ok(metadata) = fs::symlink_metadata(&current) else {
                    return false;
                };
                if metadata.file_type().is_symlink() {
                    return false;
                }
            }
            true
        })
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
