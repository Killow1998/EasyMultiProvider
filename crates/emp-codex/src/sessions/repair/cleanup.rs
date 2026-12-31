use super::paths::RolloutPaths;
use super::transaction::{RepairManifest, RepairManifestEntry, file_fingerprint, manifests};
use super::{
    HistoryRepairError, REPAIR_DIRECTORY, acquire_coordination_lock, ensure_repair_root, inventory,
    uuid_shape,
};
use emp_files::filesystem::{metadata_is_link_or_reparse, open_regular};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Seek};
use std::path::Path;

#[derive(Debug, Default, Serialize)]
pub struct BackupCleanupReport {
    pub removed_files: usize,
    pub removed_bytes: u64,
    pub retained_files: usize,
}

pub fn clean_committed_backups(home: &Path) -> Result<BackupCleanupReport, HistoryRepairError> {
    let mut report = BackupCleanupReport::default();
    if !home
        .join(REPAIR_DIRECTORY)
        .try_exists()
        .map_err(|_| HistoryRepairError::new("repair_directory_unavailable"))?
    {
        return Ok(report);
    }
    let home = inventory::canonical_home(home)?;
    let _guard = acquire_coordination_lock(&home, true)?;
    let root = ensure_repair_root(&home)?;
    let paths = RolloutPaths::new(&home)?;
    for child in
        fs::read_dir(&root).map_err(|_| HistoryRepairError::new("repair_directory_unavailable"))?
    {
        let child = child.map_err(|_| HistoryRepairError::new("repair_directory_unavailable"))?;
        if child
            .path()
            .extension()
            .is_some_and(|suffix| suffix == "original")
            && child.file_type().is_ok_and(|t| t.is_file())
        {
            report.retained_files += 1;
        }
    }
    for (path, manifest) in manifests(&home, &root, |_| true)? {
        if manifest.status == "committed" {
            retire(&home, &path, &manifest, Some(&paths), &mut report);
        } else {
            report.retained_files += manifest
                .entries
                .iter()
                .filter(|e| {
                    uuid_shape(&e.thread_id)
                        && path
                            .with_file_name(format!("{}.original", e.thread_id))
                            .exists()
                })
                .count();
        }
    }
    Ok(report)
}

pub(super) fn retire(
    home: &Path,
    path: &Path,
    manifest: &RepairManifest,
    legacy: Option<&RolloutPaths>,
    report: &mut BackupCleanupReport,
) {
    let Some(dir) = path.parent() else { return };
    let Some(name) = dir.file_name().and_then(|v| v.to_str()) else {
        return;
    };
    let Ok(relative) = dir.strip_prefix(home) else {
        return;
    };
    if !name.starts_with("repair-") || relative.parent() != Some(Path::new(REPAIR_DIRECTORY)) {
        report.retained_files += manifest.entries.len();
        return;
    }
    for entry in &manifest.entries {
        if !uuid_shape(&entry.thread_id)
            || entry.backup != relative.join(format!("{}.original", entry.thread_id))
        {
            report.retained_files += 1;
            continue;
        }
        let original = home.join(&entry.backup);
        let meta = match fs::symlink_metadata(&original) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                report.retained_files += 1;
                continue;
            }
        };
        if !meta.is_file()
            || metadata_is_link_or_reparse(&meta)
            || meta.len() != entry.before_bytes
            || legacy.is_some_and(|paths| !verified(paths, entry, &original))
            || fs::remove_file(&original).is_err()
        {
            report.retained_files += 1;
            continue;
        }
        report.removed_files += 1;
        report.removed_bytes += meta.len();
    }
    if fs::read_dir(dir).is_ok_and(|mut files| files.all(|f| f.is_ok_and(|f| f.path() == path)))
        && fs::remove_file(path).is_ok()
    {
        let _ = fs::remove_dir(dir);
    }
}

fn verified(paths: &RolloutPaths, entry: &RepairManifestEntry, original: &Path) -> bool {
    let Ok(target) = paths.find(&entry.thread_id) else {
        return false;
    };
    let Ok(Some((mut file, meta))) = open_regular(&target) else {
        return false;
    };
    if entry.after_bytes == 0
        || !file_fingerprint(original)
            .is_ok_and(|(n, h)| n == entry.before_bytes && h == entry.before_sha256)
    {
        return false;
    }
    let compressed = target.extension().is_some_and(|ext| ext == "zst");
    let was_compressed = entry.target.extension().is_some_and(|ext| ext == "zst");
    let matched = if was_compressed {
        compressed
            && matches_prefix(&mut file, entry).unwrap_or(false)
            && file.rewind().is_ok()
            && zstd::stream::read::Decoder::new(file)
                .is_ok_and(|mut reader| io::copy(&mut reader, &mut io::sink()).is_ok())
    } else if compressed {
        zstd::stream::read::Decoder::new(file)
            .is_ok_and(|decoder| matches_prefix(decoder, entry).unwrap_or(false))
    } else {
        matches_prefix(file, entry).unwrap_or(false)
    };
    matched
        && fs::symlink_metadata(target)
            .is_ok_and(|end| end.len() == meta.len() && end.modified().ok() == meta.modified().ok())
}

fn matches_prefix(mut reader: impl Read, entry: &RepairManifestEntry) -> io::Result<bool> {
    let mut digest = Sha256::new();
    let bytes = io::copy(&mut reader.by_ref().take(entry.after_bytes), &mut digest)?;
    if bytes != entry.after_bytes || format!("{:x}", digest.finalize()) != entry.after_sha256 {
        return Ok(false);
    }
    io::copy(&mut reader, &mut io::sink())?;
    Ok(true)
}
