use super::{
    INTEGRATION_DIR, Scan, Size, USAGE_DB, cleanup_category, pending_team_reports,
    program::Program, safe_path, strip,
};
use crate::services::integration::{HistoryRestore, restore_native_configuration};
use emp_codex::configuration::{
    IntegrationManager, local_auth, preferences::CodexPreferences, search::SearchFeatureManager,
};
use emp_state::filesystem::read_file_limited;
use emp_storage::diagnostics::ServiceOwner;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

const BINDING: &str = "state/storage-owner.json";
const CODEX_OWNER: &str = "integration/storage-owner.json";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    config: PathBuf,
    codex_home: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct CodexOwner {
    binding: Binding,
    instance: String,
}

fn load<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    safe_path(path)?;
    match read_file_limited(path, 32 * 1024) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::other),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn bind(config: &Path, home: &Path) -> io::Result<()> {
    let target = config.with_file_name(BINDING);
    let current = Binding {
        config: config.to_owned(),
        codex_home: home.to_owned(),
    };
    if let Some(saved) = load::<Binding>(&target)? {
        return if saved == current {
            Ok(())
        } else {
            Err(io::Error::other(
                "EMP state belongs to a different configuration or Codex home",
            ))
        };
    }
    emp_state::atomic_write_private_state(&target, &serde_json::to_vec(&current)?)
        .map_err(io::Error::other)
}

pub(crate) fn record_integration_owner(state: &crate::app::ServerState) -> io::Result<()> {
    let config = &state.backend.configuration.config_path;
    let integration = &state.backend.integration;
    let home = &state.backend.codex.home;
    bind(config, home)?;
    let Some(lease) = integration
        .manager
        .status()
        .map_err(io::Error::other)?
        .lease
    else {
        return Ok(());
    };
    let owner = CodexOwner {
        binding: Binding {
            config: config.clone(),
            codex_home: home.clone(),
        },
        instance: lease.instance_id,
    };
    let target = home.join(INTEGRATION_DIR).join(CODEX_OWNER);
    safe_path(&target)?;
    emp_state::atomic_write_private_state(&target, &serde_json::to_vec(&owner)?)
        .map_err(io::Error::other)
}

#[derive(Clone, Copy)]
pub(crate) enum Disposal {
    AfterReporting,
    Discard(u64),
}

#[derive(Serialize)]
pub(crate) struct Plan {
    pub(crate) config: PathBuf,
    pub(crate) codex_home: PathBuf,
    pub(crate) executable: PathBuf,
    pub(crate) program_removal: &'static str,
    pub(crate) pending_team_reports: u64,
    pub(crate) local_data: Size,
    pub(crate) categories: BTreeMap<&'static str, Size>,
    pub(crate) integration_owned: bool,
}

#[derive(Serialize)]
pub(crate) struct Outcome {
    pub(crate) removed: Size,
    pub(crate) discarded_team_reports: u64,
    pub(crate) retained_repair_files: usize,
    pub(crate) program_removed: bool,
    pub(crate) program_removal: &'static str,
    pub(crate) executable: PathBuf,
}

pub(crate) struct Context {
    config: PathBuf,
    home: PathBuf,
}

impl Context {
    pub(crate) fn new(config: PathBuf, home: PathBuf) -> Self {
        Self { config, home }
    }

    fn binding_status(&self) -> io::Result<()> {
        safe_path(&self.config)?;
        if !self.config.is_absolute() || !self.home.is_absolute() {
            return Err(io::Error::other(
                "EMP uninstall needs absolute configuration and Codex paths",
            ));
        }
        let binding = load::<Binding>(&self.config.with_file_name(BINDING))?;
        if binding
            != Some(Binding {
                config: self.config.clone(),
                codex_home: self.home.clone(),
            })
        {
            return Err(io::Error::other(
                "Could not verify ownership of this EMP configuration and Codex home. Use the same configuration and Codex home that ran this version of EMP.",
            ));
        }
        Ok(())
    }

    fn home_integration(&self) -> PathBuf {
        self.home.join(INTEGRATION_DIR)
    }

    fn integration_owned(&self) -> io::Result<bool> {
        let path = self.home_integration().join(CODEX_OWNER);
        let marker = load::<CodexOwner>(&path)?;
        Ok(marker.is_some_and(|owner| {
            owner.binding.config == self.config && owner.binding.codex_home == self.home
        }))
    }

    pub(crate) fn plan(&self) -> io::Result<Plan> {
        self.binding_status()?;
        let integration_owned = self.integration_owned()?;
        let files = self.files(integration_owned)?;
        let mut local_data = Size::default();
        let root = self.config.parent().ok_or(ErrorKind::InvalidInput)?;
        let mut categories = BTreeMap::<_, Size>::new();
        for (path, size) in files {
            local_data.add_file(size);
            let relative = strip(&path, root).unwrap_or_default();
            let scope = if path == self.config
                || relative.starts_with("state/accounts/")
                || relative.starts_with("state/secrets/")
            {
                "configuration_and_credentials"
            } else if relative.starts_with("state/modules/") || relative.starts_with("aero/") {
                "modules"
            } else if relative.starts_with("skills/") {
                "managed_skill"
            } else if path.starts_with(self.home_integration()) {
                "codex_integration"
            } else {
                "local_state_and_logs"
            };
            categories.entry(scope).or_default().add_file(size);
        }
        let program = Program::detect()?;
        Ok(Plan {
            config: self.config.clone(),
            codex_home: self.home.clone(),
            executable: program.executable,
            program_removal: program.method,
            pending_team_reports: pending_team_reports(&self.config)?,
            local_data,
            categories,
            integration_owned,
        })
    }

    pub(crate) fn apply(&self, disposal: Disposal, remove_program: bool) -> io::Result<Outcome> {
        self.binding_status()?;
        let state = self.config.with_file_name("state");
        let _owner = ServiceOwner::acquire(&state).map_err(|_| {
            io::Error::other(
                "EMP is active or its service lock cannot be verified. Quit this EMP instance before uninstalling.",
            )
        })?;
        self.binding_status()?;
        let program = Program::detect()?;
        if remove_program
            && (!program.supports_removal()
                || std::env::var_os(emp_state::CONFIG_PATH_ENV).is_some()
                || self.config != emp_state::config_path())
        {
            return Err(io::Error::other(
                "This executable is not a supported Linux user installation. Omit --remove-program and use the program removal instructions.",
            ));
        }
        let pending = pending_team_reports(&self.config)?;
        match disposal {
            Disposal::AfterReporting if pending == 0 => {}
            Disposal::Discard(confirmed) if pending == confirmed => {}
            _ => {
                return Err(io::Error::other(format!(
                    "{pending} Team usage records are still pending. Let the running Team module report them, or rerun the preview and explicitly confirm the current count with --discard-team-reports."
                )));
            }
        }
        let login = crate::lifecycle::login::LoginItem::for_uninstall(&self.config)?;
        let integration_dir = self.home_integration().join("integration");
        let manager = self.manager(&integration_dir)?;
        let _integration = if self.home.try_exists()? {
            Some(manager.operation_lock().map_err(io::Error::other)?)
        } else {
            None
        };
        let integration_owned = self.integration_owned()?;
        self.files(integration_owned)?;
        self.restore(&manager, &integration_dir, integration_owned)?;
        let repair = if integration_owned {
            emp_codex::sessions::repair::clean_committed_backups(&self.home)
                .map_err(io::Error::other)?
        } else {
            emp_codex::sessions::repair::BackupCleanupReport::default()
        };
        if let Some(login) = login {
            login.remove_owned()?;
        }
        let mut removed = Size {
            bytes: repair.removed_bytes,
            files: repair.removed_files as u64,
        };
        let files = self.files(integration_owned)?;
        let binding = self.config.with_file_name(BINDING);
        let mut directories = BTreeSet::new();
        for (path, size) in files {
            if path == binding {
                continue;
            }
            if let Some(parent) = path.parent() {
                directories.insert(parent.to_owned());
            }
            remove_file(&path)?;
            removed.add_file(size);
        }
        if let Some(size) = remove_file(&binding)? {
            removed.add_file(size);
        }
        for directory in directories.iter().rev() {
            let _ = fs::remove_dir(directory);
        }
        let outcome = Outcome {
            removed,
            discarded_team_reports: pending,
            retained_repair_files: repair.retained_files,
            program_removed: remove_program,
            program_removal: program.method,
            executable: program.executable.clone(),
        };
        if remove_program {
            program.remove()?;
        }
        Ok(outcome)
    }

    fn manager(&self, integration: &Path) -> io::Result<IntegrationManager> {
        IntegrationManager::new(
            self.home.join("config.toml"),
            integration.join("lease.json"),
            None,
        )
        .map(|manager| {
            manager
                .with_home_source(&self.home)
                .with_lock_path(integration.join("lease.lock"))
                .with_lock_timeout(std::time::Duration::ZERO)
        })
        .map_err(io::Error::other)
    }

    fn restore(
        &self,
        manager: &IntegrationManager,
        directory: &Path,
        owned: bool,
    ) -> io::Result<()> {
        if !self.home.try_exists()? {
            return Ok(());
        }
        let auth = self.home.join("auth.json");
        let auth_record = self.home_integration().join("local-auth.json");
        for path in [
            manager.config_path(),
            manager.lease_path(),
            auth.as_path(),
            auth_record.as_path(),
            &directory.join("search.json"),
            &directory.join("compaction.json"),
            &directory.join("memory-model.json"),
        ] {
            safe_path(path)?;
        }
        let status = manager.status().map_err(io::Error::other)?;
        let auth_state = local_auth::read(&auth).map_err(io::Error::other)?;
        let local_login = auth_state.as_ref().is_some_and(local_auth::is_local);
        let recorded_auth = local_auth::read(&auth_record).map_err(io::Error::other)?;
        let key = self.config.with_file_name("state/gateway-key");
        safe_path(&key)?;
        let local_key = emp_state::gateway_key::read(&key).ok();
        let owns_local_login = recorded_auth.as_ref().is_some_and(|record| {
            local_auth::is_local(record)
                && local_key
                    .as_deref()
                    .is_some_and(|key| record["OPENAI_API_KEY"] == key)
        });
        let owner = load::<CodexOwner>(&self.home_integration().join(CODEX_OWNER))?;
        if status.state == "conflict"
            || status.relation == "mixed"
            || status.lease.as_ref().is_some_and(|lease| {
                lease.status != "restored"
                    && (!owned
                        || owner
                            .as_ref()
                            .is_none_or(|owner| owner.instance != lease.instance_id))
            })
            || local_login && (!owns_local_login || recorded_auth != auth_state)
            || owned && recorded_auth.is_some() && !owns_local_login
        {
            return Err(io::Error::other(
                "Codex restoration conflicts or ownership could not be verified. Keep the local files and resolve Codex integration before retrying.",
            ));
        }
        let retained = if auth_state.is_none() || local_login {
            self.retained_subscription()?
        } else {
            None
        };
        if owned {
            let (result, _) = restore_native_configuration(
                manager,
                &SearchFeatureManager::new(
                    manager.config_path().to_owned(),
                    directory.join("search.json"),
                ),
                &CodexPreferences::new(
                    manager.config_path().to_owned(),
                    directory.join("compaction.json"),
                ),
                &self.home,
                HistoryRestore::Required,
            )
            .map_err(|reason| {
                io::Error::other(if reason == "native_history_unverified" {
                    "Could not verify native history for all Codex sessions. Close active Codex sessions and finish native restoration before uninstalling. EMP files were preserved."
                } else {
                    reason
                })
            })?;
            if !result.ok() {
                return Err(io::Error::other(
                    "Native Codex configuration could not be verified",
                ));
            }
        } else if owns_local_login {
            local_auth::restore(&auth).map_err(io::Error::other)?;
        } else if status.fields[emp_codex::configuration::IMAGE_MCP_FIELD].present {
            return Err(io::Error::other(
                "Codex still references EMP image integration without an owned lease",
            ));
        }
        if let Some(retained) = retained
            && !local_auth::install(&auth, &None, &retained).map_err(io::Error::other)?
        {
            return Err(io::Error::other(
                "Codex login changed while restoring; local data was preserved",
            ));
        }
        let verified = manager.status().map_err(io::Error::other)?;
        if !matches!(verified.state.as_str(), "native" | "restored")
            || verified.fields[emp_codex::configuration::IMAGE_MCP_FIELD].present
            || verified.fields["model_catalog_json"]
                .value
                .as_deref()
                .is_some_and(|catalog| {
                    emp_state::config::same_generated_catalog(
                        catalog,
                        &self.home_integration().join("catalog.json"),
                    )
                })
            || local_auth::read(&auth)
                .map_err(io::Error::other)?
                .as_ref()
                .is_some_and(local_auth::is_local)
        {
            return Err(io::Error::other(
                "Codex still references EMP; local data was preserved",
            ));
        }
        Ok(())
    }

    fn retained_subscription(&self) -> io::Result<Option<serde_json::Value>> {
        use crate::services::native_login::retained::Selection;

        let Some(Selection::Kept {
            account_id,
            identity,
        }) = load(
            &self
                .config
                .with_file_name("state/local-key-subscription.json"),
        )?
        else {
            return Ok(None);
        };
        let config = emp_state::load_configuration(Some(&self.config)).map_err(io::Error::other)?;
        let unavailable = || {
            io::Error::other(
                "A retained native Codex login could not be restored. Sign back into Codex before uninstalling.",
            )
        };
        let account = config["accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|account| account["id"] == account_id)
            .ok_or_else(unavailable)?;
        let path = account["auth_file"]
            .as_str()
            .map(Path::new)
            .ok_or_else(unavailable)?;
        let state = self.config.with_file_name("state");
        let vault = crate::startup_recovery::open_vault(
            &config,
            &state,
            crate::startup_recovery::external_key(),
        )
        .map_err(|_| unavailable())?;
        let auth = vault.read_encrypted_json(path).map_err(|_| unavailable())?;
        if emp_state::validate_auth_json(&auth).is_err()
            || emp_state::accounts::account_auth_identity(&auth) != identity
        {
            return Err(unavailable());
        }
        Ok(Some(auth))
    }

    fn files(&self, integration_owned: bool) -> io::Result<Vec<(PathBuf, u64)>> {
        let root = self.config.parent().ok_or(ErrorKind::InvalidInput)?;
        let mut scan = Scan::default();
        let grant_hash = Sha256::digest(
            self.config
                .file_name()
                .ok_or(ErrorKind::InvalidInput)?
                .as_encoded_bytes(),
        );
        let grants = format!("state/management-grants/{grant_hash:x}.json");
        let mut files = Vec::new();
        let mut record = |path: &Path, metadata: &fs::Metadata| {
            if path == self.config
                || strip(path, root)
                    .is_some_and(|relative| known_state_file(&relative, path, &grants))
            {
                files.push((path.to_owned(), metadata.len()));
            }
        };
        scan.visit(&self.config, 0, &mut record);
        for directory in [
            "state/accounts",
            "state/secrets",
            "state/logs",
            "state/hot-adapter/guide",
            "state/modules",
            "state/feedback",
            "state/app-icons",
            "state/update-partials",
        ] {
            if safe_path(&root.join(directory).join(".emp-storage-probe")).is_ok() {
                scan.visit(&root.join(directory), 0, &mut record);
            }
        }
        for file in STATE_FILES
            .iter()
            .copied()
            .chain(std::iter::once(grants.as_str()))
        {
            let path = root.join(file);
            if safe_path(&path).is_ok() {
                scan.visit(&path, 0, &mut record);
            }
        }
        for database in DATABASES {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let path = root.join(format!("{database}{suffix}"));
                if safe_path(&path).is_ok() {
                    scan.visit(&path, 0, &mut record);
                }
            }
        }
        crate::skill::visit_owned_files(&self.config, &mut |path, metadata| {
            files.push((path.to_owned(), metadata.len()));
        })?;
        if integration_owned {
            let integration = self.home_integration();
            for name in [
                "catalog.json",
                "native-catalog.json",
                "integration/lease.json",
                "integration/runtime.json",
                "integration/history-restore.json",
                "integration/search.json",
                "integration/compaction.json",
                "integration/memory-model.json",
                CODEX_OWNER,
            ] {
                let path = integration.join(name);
                safe_path(&path)?;
                scan.visit(&path, 0, &mut |path, metadata| {
                    files.push((path.to_owned(), metadata.len()));
                });
            }
        }
        files.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        files.dedup_by(|left, right| left.0 == right.0);
        if scan.partial {
            return Err(io::Error::other(
                "EMP could not complete its local file inventory; no files were selected for removal",
            ));
        }
        Ok(files)
    }
}

const STATE_FILES: &[&str] = &[
    BINDING,
    "state/gateway-key",
    "state/master.key",
    "state/web-session.json",
    "state/team-profile.json",
    "state/gateway-clients.json",
    "state/local-key-subscription.json",
    "state/history-checkpoints.enc",
    "state/api_prices.json",
    "state/appearance.json",
    "state/startup-failure.json",
    "state/update-last-error.json",
    "state/update-release.json",
    "state/modules/modules.json",
    "state/modules/rejected-api3.json",
    "state/team-device-id",
    "state/team-budget-notices.json",
];

const DATABASES: &[&str] = &[
    USAGE_DB,
    "state/quota_history.sqlite3",
    "state/claude_quota_history.sqlite3",
    "state/gemini-signatures.sqlite3",
    "state/feedback/local.sqlite3",
    "aero/sessions.sqlite3",
];

fn sqlite_family(path: &str, database: &str) -> bool {
    path.strip_prefix(database)
        .is_some_and(|suffix| matches!(suffix, "" | "-wal" | "-shm" | "-journal"))
}

fn known_state_file(relative: &str, path: &Path, grants: &str) -> bool {
    if relative == grants || cleanup_category(relative, path, false).is_some() {
        return true;
    }
    if DATABASES
        .iter()
        .any(|database| sqlite_family(relative, database))
        || STATE_FILES.contains(&relative)
    {
        return true;
    }
    if let Some(name) = relative.strip_prefix("state/modules/")
        && let Some((module, digest)) = name.rsplit_once('-')
    {
        let digest = digest
            .strip_suffix(std::env::consts::EXE_SUFFIX)
            .unwrap_or_default();
        return matches!(
            module,
            "aero" | "aggregate" | "decision" | "gateway" | "team"
        ) && digest.len() == 64
            && digest.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    if let Some(icon) = relative.strip_prefix("state/app-icons/")
        && let Some((version, extension)) = icon.rsplit_once('.')
    {
        return version.len() == 64
            && version.bytes().all(|byte| byte.is_ascii_hexdigit())
            && matches!(extension, "png" | "ico");
    }
    if let Some(download) = relative.strip_prefix("state/update-partials/") {
        return matches!(
            download,
            "EMP.exe.part"
                | "EMP-linux-x86_64.tar.gz.part"
                | "EMP-linux-arm64.tar.gz.part"
                | "EMP-macos-x86_64.dmg.part"
                | "EMP-macos-arm64.dmg.part"
        );
    }
    if let Some(account) = relative.strip_prefix("state/accounts/") {
        return account.split_once('/').is_some_and(|(id, name)| {
            !id.is_empty() && name == "auth.json.enc" && encrypted_file(path)
        });
    }
    if let Some(name) = relative.strip_prefix("state/secrets/") {
        return !name.contains('/') && name.ends_with(".key.enc") && encrypted_file(path);
    }
    false
}

fn encrypted_file(path: &Path) -> bool {
    emp_state::filesystem::open_regular(path).is_ok_and(|opened| {
        opened.is_some_and(|(file, _)| emp_state::vault::has_vault_header(file).unwrap_or(false))
    })
}

pub(super) fn remove_file(path: &Path) -> io::Result<Option<u64>> {
    safe_path(path)?;
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {
            fs::remove_file(path)?;
            Ok(Some(metadata.len()))
        }
        Ok(_) => Err(io::Error::other("An EMP file changed before removal")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
