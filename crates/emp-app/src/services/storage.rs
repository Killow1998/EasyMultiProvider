mod program;
mod uninstall;

use regex::Regex;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use emp_state::filesystem::{ensure_managed_write_path, metadata_is_link_or_reparse};
use emp_storage::usage::ledger::{LedgerCompaction, UsageLedger};

pub(crate) fn program_context() -> Option<(PathBuf, &'static str)> {
    program::Program::detect()
        .ok()
        .map(|program| (program.executable, program.method))
}

pub(crate) use uninstall::{Context, Disposal, bind, record_integration_owner};

const MAX_ENTRIES: usize = 50_000;
const MAX_DEPTH: usize = 12;
pub(super) const USAGE_DB: &str = "state/usage.sqlite3";
pub(super) const SKILL_DIR: &str = "skills/emp-management";
pub(super) const INTEGRATION_DIR: &str = "easy-multi-provider";

static LOG_PART: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^emp-\d{8}T\d{6}Z-(\d+)-[0-9a-f]{16}-p\d+\.jsonl$").unwrap());

#[derive(Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Category {
    Usage,
    UsageSidecars,
    HistoryRepair,
    Quota,
    Images,
    Modules,
    Diagnostics,
    Feedback,
    Guide,
    Configuration,
    Integration,
    Other,
    Program,
}

#[derive(Clone, Copy, Serialize, serde::Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Cleanup {
    PreviousLogs,
    TutorialCache,
    HistoryRepairBackups,
}

#[derive(Clone, Copy, Default, Serialize)]
pub(crate) struct Size {
    pub(crate) bytes: u64,
    pub(crate) files: u64,
}

impl Size {
    fn add_file(&mut self, size: u64) {
        self.bytes = self.bytes.saturating_add(size);
        self.files += 1;
    }
}

#[derive(Serialize)]
pub(crate) struct Inventory {
    categories: BTreeMap<Category, Size>,
    cleanable: BTreeMap<Cleanup, Size>,
    total: Size,
    skipped: u64,
    partial: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Area {
    Settings,
    Integration,
}

struct FileEntry {
    category: Category,
    size: u64,
    cleanup: Option<Cleanup>,
}

#[derive(Default)]
pub(super) struct Scan {
    visited: usize,
    skipped: u64,
    partial: bool,
}

impl Scan {
    pub(super) fn visit(
        &mut self,
        path: &Path,
        depth: usize,
        callback: &mut impl FnMut(&Path, &fs::Metadata),
    ) {
        if depth > MAX_DEPTH || self.visited == MAX_ENTRIES {
            self.partial = true;
            return;
        }
        self.visited += 1;
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(_) => {
                self.partial = true;
                return;
            }
        };
        if metadata_is_link_or_reparse(&metadata) {
            self.skipped += 1;
        } else if metadata.is_file() {
            callback(path, &metadata);
        } else if metadata.is_dir()
            && let Ok(entries) = fs::read_dir(path)
        {
            for entry in entries {
                if self.visited == MAX_ENTRIES {
                    self.partial = true;
                    break;
                }
                match entry {
                    Ok(entry) => self.visit(&entry.path(), depth + 1, callback),
                    Err(_) => self.partial = true,
                }
            }
        } else {
            self.partial = true;
        }
    }
}

pub(crate) fn safe_path(path: &Path) -> io::Result<()> {
    ensure_managed_write_path(path).map_err(io::Error::other)
}

pub(super) fn strip(path: &Path, root: &Path) -> Option<String> {
    let path = path.strip_prefix(root).ok()?.to_str()?;
    Some(path.replace(std::path::MAIN_SEPARATOR, "/"))
}

fn category(relative: &str, area: Area) -> Category {
    match area {
        Area::Integration => {
            return if relative.starts_with("integration/history-repair/") {
                Category::HistoryRepair
            } else {
                Category::Integration
            };
        }
        Area::Settings => {}
    }
    if relative == USAGE_DB {
        Category::Usage
    } else if relative.starts_with("state/usage.sqlite3-") {
        Category::UsageSidecars
    } else if relative.starts_with("state/quota_history.sqlite3")
        || relative.starts_with("state/claude_quota_history.sqlite3")
    {
        Category::Quota
    } else if relative.starts_with("state/generated_images/") {
        Category::Images
    } else if relative.starts_with("state/modules/") {
        Category::Modules
    } else if relative.starts_with("state/logs/") || relative == "state/startup-failure.json" {
        Category::Diagnostics
    } else if relative.starts_with("state/feedback/") {
        Category::Feedback
    } else if relative.starts_with("state/hot-adapter/guide/") {
        Category::Guide
    } else if relative.starts_with("state/accounts/") || !relative.contains('/') {
        Category::Configuration
    } else {
        Category::Other
    }
}

fn previous_log(name: &str, running: bool) -> bool {
    LOG_PART
        .captures(name)
        .is_some_and(|match_| !running || match_[1].parse::<u32>().ok() != Some(std::process::id()))
}

fn cleanup_category(relative: &str, path: &Path, running: bool) -> Option<Cleanup> {
    if relative
        .strip_prefix("state/logs/")
        .is_some_and(|name| previous_log(name, running))
    {
        Some(Cleanup::PreviousLogs)
    } else if let Some(name) = relative.strip_prefix("state/hot-adapter/guide/")
        && crate::services::guide_assets::matches_embedded(name, path)
    {
        Some(Cleanup::TutorialCache)
    } else {
        None
    }
}

fn check_root(scan: &mut Scan, root: &Path) -> bool {
    if safe_path(root.join(".emp-storage-probe").as_path()).is_err() {
        scan.skipped += 1;
        false
    } else {
        true
    }
}

fn inventory_files(config: &Path, home: &Path, mut callback: impl FnMut(FileEntry)) -> Scan {
    let mut scan = Scan::default();
    let Some(settings_root) = config.parent() else {
        scan.partial = true;
        return scan;
    };
    let integration = home.join(INTEGRATION_DIR);
    if check_root(&mut scan, settings_root) {
        let mut record = |path: &Path, metadata: &fs::Metadata| {
            let relative = strip(path, settings_root).unwrap_or_default();
            callback(FileEntry {
                category: category(&relative, Area::Settings),
                size: metadata.len(),
                cleanup: cleanup_category(&relative, path, true),
            });
        };
        scan.visit(config, 0, &mut record);
        scan.visit(&settings_root.join("state"), 0, &mut record);
        if check_root(&mut scan, &settings_root.join("skills")) {
            scan.visit(&settings_root.join(SKILL_DIR), 0, &mut record);
        }
    }
    if check_root(&mut scan, &integration) {
        scan.visit(&integration, 0, &mut |path, metadata| {
            callback(FileEntry {
                category: category(
                    &strip(path, &integration).unwrap_or_default(),
                    Area::Integration,
                ),
                size: metadata.len(),
                cleanup: None,
            });
        });
    }
    if let Ok(path) = std::env::current_exe() {
        scan.visit(&path, 0, &mut |_, metadata| {
            callback(FileEntry {
                category: Category::Program,
                size: metadata.len(),
                cleanup: None,
            });
        });
    }
    scan
}

pub(crate) fn inventory(config: &Path, home: &Path) -> Inventory {
    let mut result = Inventory {
        categories: BTreeMap::new(),
        cleanable: BTreeMap::new(),
        total: Size::default(),
        skipped: 0,
        partial: false,
    };
    let scan = inventory_files(config, home, |entry| {
        result
            .categories
            .entry(entry.category)
            .or_default()
            .add_file(entry.size);
        result.total.add_file(entry.size);
        if let Some(cleanup) = entry.cleanup {
            result
                .cleanable
                .entry(cleanup)
                .or_default()
                .add_file(entry.size);
        }
    });
    result.skipped = scan.skipped;
    result.partial = scan.partial;
    result
}

pub(crate) fn clean(config: &Path, home: &Path, cleanup: Cleanup) -> io::Result<(Size, u64)> {
    let relative = match cleanup {
        Cleanup::PreviousLogs => "state/logs",
        Cleanup::TutorialCache => "state/hot-adapter/guide",
        Cleanup::HistoryRepairBackups => {
            let report = emp_codex::sessions::repair::clean_committed_backups(home)
                .map_err(io::Error::other)?;
            return Ok((
                Size {
                    bytes: report.removed_bytes,
                    files: report.removed_files as u64,
                },
                report.retained_files as u64,
            ));
        }
    };
    let root = config.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let directory = root.join(relative);
    let mut scan = Scan::default();
    if !check_root(&mut scan, &directory) {
        return Err(io::Error::other(
            "EMP cleanup directory is not a direct directory",
        ));
    }
    let mut removed = Size::default();
    let mut failures = 0;
    scan.visit(&directory, 0, &mut |path, metadata| {
        let entry = strip(path, root).and_then(|relative| cleanup_category(&relative, path, true));
        if entry != Some(cleanup) {
            return;
        }
        match uninstall::remove_file(path) {
            Ok(Some(_)) => removed.add_file(metadata.len()),
            Ok(None) => (),
            Err(_) => failures += 1,
        }
    });

    Ok((removed, failures + u64::from(scan.partial)))
}

pub(crate) fn checked_usage_database(config: &Path) -> io::Result<Option<PathBuf>> {
    let path = config.with_file_name(USAGE_DB);
    safe_path(&path)?;
    let exists = path.try_exists()?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = path.with_file_name(format!("usage.sqlite3{suffix}"));
        safe_path(&sidecar)?;
        if !exists && sidecar.try_exists()? {
            return Err(io::Error::other(
                "The usage ledger is missing but a SQLite sidecar still exists",
            ));
        }
    }
    Ok(exists.then_some(path))
}

pub(crate) fn pending_team_reports(config: &Path) -> io::Result<u64> {
    if let Some(path) = checked_usage_database(config)? {
        emp_storage::usage::ledger::UsageLedger::count_pending_team_reports(&path)
            .map_err(io::Error::other)
    } else {
        Ok(0)
    }
}

pub(crate) fn ledger_maintenance(config: &Path) -> serde_json::Value {
    let status = checked_usage_database(config).and_then(|path| {
        path.map_or(Ok(None), |path| {
            UsageLedger::maintenance_status(&path).map_err(io::Error::other)
        })
    });
    match status {
        Ok(Some(status)) => serde_json::json!(status),
        Ok(None) => serde_json::json!({"state": "empty"}),
        Err(_) => serde_json::json!({"state": "unavailable"}),
    }
}

pub(crate) fn maintain_ledger(
    config: &Path,
    ledger: &UsageLedger,
) -> io::Result<Option<LedgerCompaction>> {
    if checked_usage_database(config)?.is_some() {
        ledger.maintain_after_shutdown().map_err(io::Error::other)
    } else {
        Ok(None)
    }
}
