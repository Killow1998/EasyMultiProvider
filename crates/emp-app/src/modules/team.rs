pub(super) mod access;
pub(super) mod subscriptions;
mod transaction;

use crate::services::{
    configuration::{ConfigurationEdit, ConfigurationState},
    modules::SaveUninstall,
};
use emp_state::{ConfigError, FileTransaction, FilesystemError, VaultStore};
use emp_state::{config::is_team_service_id, filesystem::open_regular};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub(super) struct Session {
    pub(super) base: String,
    pub(super) token: String,
    pub(super) identity: Value,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub(super) struct Imported {
    pub(super) workspace: String,
    pub(super) share: String,
    pub(super) version: i64,
    pub(super) available: bool,
    #[serde(default)]
    pub(super) expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) account_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) local_account: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) expired: bool,
}

#[derive(Clone, Deserialize, PartialEq, Serialize, Default)]
pub(super) struct Store {
    #[serde(default, skip_serializing)]
    pub(super) device: String,
    pub(super) session: Option<Session>,
    pub(super) imported: BTreeMap<String, Imported>,
    #[serde(default)]
    pub(super) sign_in_required: bool,
    #[serde(skip)]
    pub(super) recovery_required: bool,
    #[serde(skip)]
    pub(super) sequence: u64,
    #[serde(skip)]
    pub(super) invalidated_revision: Option<String>,
}

impl Session {
    pub(super) fn workspace(&self) -> &str {
        self.identity["workspace"]["id"]
            .as_str()
            .expect("workspace ID")
    }

    pub(super) fn member(&self) -> &str {
        self.identity["member"]["id"]
            .as_str()
            .expect("workspace member ID")
    }

    pub(super) fn scope(&self, device: &str) -> String {
        format!("{}:{}:{device}", self.workspace(), self.member())
    }
}

impl Imported {
    pub(super) fn usable(&self) -> bool {
        self.available
            && !self.expired
            && self
                .expires_at
                .is_none_or(|expiry| expiry > crate::util::system_now() as i64)
    }
}

pub(super) type Result<T> = std::result::Result<T, Failure>;

#[derive(Clone)]
pub(crate) struct Failure(pub(in crate::modules) u16, pub(in crate::modules) String);

impl Failure {
    pub(super) fn unavailable() -> Self {
        Self(503, "workspace_local_storage_unavailable".into())
    }

    pub(super) fn invalid() -> Self {
        Self(400, "invalid_workspace_request".into())
    }

    pub(super) fn signed_out() -> Self {
        Self(401, "workspace_login_required".into())
    }
}

pub(super) struct Profile {
    path: PathBuf,
    pub(super) load_error: Mutex<Option<FilesystemError>>,
    pub(super) desktop_notices: DesktopNotices,
    pub(super) store: Mutex<Option<Store>>,
    pub(super) configured_shares: std::collections::BTreeSet<String>,
}

impl Profile {
    pub(super) fn open(path: PathBuf, vault: &VaultStore, config: &Value) -> Self {
        let configured_shares: std::collections::BTreeSet<String> = config["accounts"]
            .as_array()
            .expect("normalized accounts")
            .iter()
            .filter(|entry| entry["workspace_shared"] == true)
            .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
            .collect();
        let loaded = match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Store {
                recovery_required: !configured_shares.is_empty(),
                ..Store::default()
            }),
            Err(_) => Err(FilesystemError::ManagedFileUnavailable),
            Ok(metadata)
                if !metadata.is_file()
                    || emp_state::filesystem::metadata_is_link_or_reparse(&metadata) =>
            {
                Err(FilesystemError::ManagedFileNotRegular)
            }
            Ok(_) => vault.read_encrypted_json(&path).and_then(|raw| {
                serde_json::from_value(raw).map_err(|_| FilesystemError::InvalidJson)
            }),
        };
        let (mut store, mut load_error) = match loaded {
            Ok(store) => (Some(store), None),
            Err(error) => (None, Some(error)),
        };
        if let Some(store) = &mut store
            && store.device.is_empty()
            && let Ok(Some(device)) = read_device_id(&path)
        {
            store.device = device;
        }
        if let Some(loaded) = &store
            && loaded.session.as_ref().is_some_and(|session| {
                [
                    &session.identity["workspace"]["id"],
                    &session.identity["member"]["id"],
                ]
                .into_iter()
                .any(|id| !id.as_str().is_some_and(valid_identifier))
            })
        {
            store = None;
            load_error = Some(FilesystemError::InvalidJson);
        }
        if let Some(store) = &mut store {
            for account in config["accounts"].as_array().expect("normalized accounts") {
                if account["workspace_shared"] == true
                    && let Some(id) = account["id"].as_str()
                    && let Some(record) = store.imported.get_mut(id)
                    && record.account_identity.is_none()
                    && record.expires_at.is_some()
                {
                    record.account_identity = stored_identity(vault, account);
                }
            }
        }
        Self {
            desktop_notices: Default::default(),
            path,
            load_error: Mutex::new(load_error),
            store: Mutex::new(store),
            configured_shares,
        }
    }

    pub(super) fn snapshot(&self) -> Result<Store> {
        self.store
            .lock()
            .map_err(|_| Failure::unavailable())?
            .clone()
            .ok_or_else(Failure::unavailable)
    }

    pub(super) fn write(
        &self,
        vault: &VaultStore,
        store: &Store,
    ) -> std::result::Result<(), emp_state::FilesystemError> {
        if let Some(error) = *self.load_error.lock().unwrap() {
            return Err(error);
        }
        self.persist_device(&store.device)?;
        vault.write_encrypted_json(
            &self.path,
            &serde_json::to_value(store).expect("workspace profile is serializable"),
        )
    }

    fn write_transactional(
        &self,
        vault: &VaultStore,
        files: &mut FileTransaction,
        store: &Store,
    ) -> std::result::Result<(), FilesystemError> {
        files.remember(&self.path)?;
        if !store.device.is_empty() {
            files.remember(&self.device_path())?;
        }
        self.write(vault, store)
    }

    fn persist_device(&self, device: &str) -> std::result::Result<(), emp_state::FilesystemError> {
        if device.is_empty() {
            return Ok(());
        }
        emp_state::atomic_write_private_state(&self.device_path(), device.as_bytes())
    }

    fn device_path(&self) -> PathBuf {
        self.path.with_file_name("team-device-id")
    }

    pub(super) fn usage_path(&self) -> PathBuf {
        self.path.with_file_name("usage.sqlite3")
    }

    pub(super) fn budget_notices_path(&self) -> PathBuf {
        self.path.with_file_name("team-budget-notices.json")
    }

    pub(super) fn migration_restricted(&self) -> bool {
        self.store.lock().map_or(true, |store| {
            store.as_ref().is_none_or(|store| {
                store.session.as_ref().map_or(
                    store.recovery_required || !store.imported.is_empty(),
                    |session| !can_migrate(&session.identity),
                )
            })
        })
    }

    pub(super) fn shared_subscription(&self, id: &str) -> bool {
        self.store.lock().map_or_else(
            |_| self.configured_shares.contains(id) || is_team_service_id(id),
            |store| {
                store.as_ref().map_or_else(
                    || self.configured_shares.contains(id) || is_team_service_id(id),
                    |store| {
                        store.grant(id).is_some()
                            || (store.recovery_required && self.configured_shares.contains(id))
                    },
                )
            },
        )
    }

    pub(super) fn apply_sync(
        &self,
        config: &mut ConfigurationEdit<'_>,
        updated: &Value,
        legacy_paths: &[PathBuf],
        credentials: Vec<(PathBuf, Value)>,
        store: &Store,
        probes: &crate::server::ModuleHooks,
    ) -> Result<()> {
        let vault = config.vault();
        config
            .commit_with(updated, |_, files| {
                for path in legacy_paths {
                    remove_private_file(files, path)?;
                }
                persist(vault, files, credentials)?;
                self.write_transactional(vault, files, store)?;
                if probes.team_commit_fails() {
                    return Err(FilesystemError::ManagedFileUnavailable.into());
                }
                Ok::<_, ConfigError>(())
            })
            .map_err(|_| Failure::unavailable())
    }

    pub(super) fn purge_local(
        &self,
        settings: &ConfigurationState,
        finish_uninstall: Option<SaveUninstall<'_>>,
    ) -> Result<()> {
        let device = if finish_uninstall.is_some() && self.load_error.lock().unwrap().is_some() {
            Some(
                read_device_id(&self.path)
                    .map_err(|_| Failure::unavailable())?
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        let mut config = settings.edit().map_err(|_| Failure::unavailable())?;
        let mut updated = config.clone();
        let old = match device {
            Some(device) => Store {
                device,
                ..Store::default()
            },
            None => self.snapshot()?,
        };
        let paths = remove_team_entries(&settings.config_path, &mut updated, &old.imported, true)?;
        let store = Store {
            device: old.device,
            sequence: old.sequence + 1,
            ..Store::default()
        };
        config.commit_with(&updated, |_, files| {
            for path in &paths {
                remove_private_file(files, path)?;
            }
            files.remember(&self.device_path())?;
            self.persist_device(&store.device)?;
            remove_private_file(files, &self.path)?;
            if let Some(save) = finish_uninstall {
                save(files).map_err(|error| Failure(409, error.into()))?;
            }
            Ok::<_, Failure>(())
        })?;
        *self.store.lock().map_err(|_| Failure::unavailable())? = Some(store);
        *self.load_error.lock().unwrap() = None;
        drop(config);
        Ok(())
    }
}

impl From<ConfigError> for Failure {
    fn from(_: ConfigError) -> Self {
        Self::unavailable()
    }
}

impl From<FilesystemError> for Failure {
    fn from(_: FilesystemError) -> Self {
        Self::unavailable()
    }
}

pub(super) fn remove_team_entries(
    config_path: &Path,
    config: &mut Value,
    imported: &BTreeMap<String, Imported>,
    subscriptions: bool,
) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut removed = BTreeSet::new();
    config["providers"]
        .as_array_mut()
        .expect("normalized providers")
        .retain(|entry| {
            let Some(id) = entry["id"].as_str().filter(|id| {
                imported
                    .get(*id)
                    .is_some_and(|record| record.expires_at.is_none())
            }) else {
                return true;
            };
            if let Some(path) = entry["api_key_file"]
                .as_str()
                .filter(|path| !path.is_empty())
            {
                paths.push(PathBuf::from(path));
            }
            removed.insert(id.to_owned());
            false
        });
    config["models"]
        .as_array_mut()
        .expect("normalized models")
        .retain(|model| {
            !model["provider"]
                .as_str()
                .is_some_and(|id| removed.contains(id))
        });
    if subscriptions {
        paths.extend(retire_subscriptions(config_path, config, None)?);
    }
    if config["decision_provider"]
        .as_str()
        .is_some_and(|id| removed.contains(id))
    {
        config["decision_provider"] = json!("");
    }
    Ok(unreferenced_files(config, paths))
}

fn retire_subscriptions(
    config_path: &Path,
    config: &mut Value,
    ids: Option<&BTreeSet<String>>,
) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut removed = BTreeSet::new();
    let mut retained = Vec::new();
    let accounts = config["accounts"].as_array().expect("normalized accounts");
    for (index, entry) in accounts.iter().enumerate() {
        let Some(id) = entry["id"].as_str().filter(|id| {
            entry["workspace_shared"] == true
                && ids.map_or_else(
                    || is_team_service_id(id) || entry["retained_identity"].is_string(),
                    |ids| ids.contains(*id),
                )
        }) else {
            continue;
        };
        let auth = emp_state::account_auth_path(config, id, config_path)
            .map_err(|_| Failure::unavailable())?;
        if !owns_credential(entry, &auth) {
            continue;
        }
        paths.push(auth.with_file_name("config.toml"));
        paths.push(auth);
        if entry["retained_identity"].is_string() {
            retained.push(index);
        } else {
            removed.insert(id.to_owned());
        }
    }
    for index in retained {
        let account = &mut config["accounts"][index];
        account["auth_file"] = json!("");
        account["credential_status"] = json!("invalid");
        account["quota"] = Value::Null;
        account
            .as_object_mut()
            .expect("account")
            .remove("workspace_shared");
    }
    config["accounts"]
        .as_array_mut()
        .expect("normalized accounts")
        .retain(|account| {
            !account["id"]
                .as_str()
                .is_some_and(|id| removed.contains(id))
        });
    if config["subscription_search"]["account_id"]
        .as_str()
        .is_some_and(|id| removed.contains(id))
    {
        config["subscription_search"]["enabled"] = json!(false);
        config["subscription_search"]["account_id"] = json!("");
    }
    if config["decision_provider"]
        .as_str()
        .is_some_and(|id| removed.contains(id))
    {
        config["decision_provider"] = json!("");
    }
    Ok(unreferenced_files(config, paths))
}

fn unreferenced_files(config: &Value, mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let retained: BTreeSet<_> = [("accounts", "auth_file"), ("providers", "api_key_file")]
        .into_iter()
        .flat_map(|(kind, field)| {
            config[kind]
                .as_array()
                .expect("normalized services")
                .iter()
                .filter_map(move |entry| entry[field].as_str().map(PathBuf::from))
        })
        .collect();
    paths.retain(|path| {
        !retained.contains(path)
            && (path.file_name().and_then(|name| name.to_str()) != Some("config.toml")
                || !retained.iter().any(|auth| auth.parent() == path.parent()))
    });
    paths
}

fn remove_private_file(
    files: &mut FileTransaction,
    path: &Path,
) -> std::result::Result<(), ConfigError> {
    files.remember(path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(emp_state::FilesystemError::ManagedFileUnavailable.into()),
    }
}

pub(super) fn replace_credential(account: &mut Value, source: &Value) {
    account["_emp_catalog_auth_file"] = account["auth_file"].clone();
    account["auth_file"] = source["auth_file"].clone();
    account["credential_status"] = source["credential_status"].clone();
    if !source["quota"].is_null() {
        account["quota"] = source["quota"].clone();
    }
    account["_emp_shared_source"] = source["id"].clone();
}

pub(super) fn stored_auth(vault: &VaultStore, account: &Value) -> Option<Value> {
    let path = std::path::Path::new(account["auth_file"].as_str()?);
    vault.read_encrypted_json(path).ok()
}

pub(super) fn stored_identity(vault: &VaultStore, account: &Value) -> Option<String> {
    let document = stored_auth(vault, account)?;
    emp_codex::account_auth_headers(&document)?;
    Some(emp_state::accounts::account_auth_identity(&document))
}

pub(super) fn owns_credential(account: &Value, path: &std::path::Path) -> bool {
    account["workspace_shared"] == true
        && account["auth_file"]
            .as_str()
            .is_some_and(|configured| std::path::Path::new(configured) == path)
}

fn persist(
    vault: &VaultStore,
    files: &mut FileTransaction,
    credentials: Vec<(PathBuf, Value)>,
) -> std::result::Result<(), ConfigError> {
    for (path, auth) in credentials {
        let config = path.with_file_name("config.toml");
        files.remember(&path)?;
        files.remember(&config)?;
        vault.write_encrypted_json(&path, &auth)?;
        emp_state::atomic_write_private_state(&config, b"cli_auth_credentials_store = \"file\"\n")?;
    }
    Ok(())
}

pub(super) fn can_migrate(identity: &Value) -> bool {
    matches!(
        identity["member"]["role"].as_str(),
        Some("team_admin" | "vps_admin")
    )
}

fn read_device_id(profile: &Path) -> io::Result<Option<String>> {
    let Some((file, _)) = open_regular(&profile.with_file_name("team-device-id"))? else {
        return Ok(None);
    };
    match io::read_to_string(file) {
        Ok(device) => Ok(valid_identifier(&device).then_some(device)),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn valid_identifier(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn read_budget_notices<T: DeserializeOwned>(path: &Path) -> io::Result<Vec<T>> {
    let Some((file, _)) = open_regular(path)? else {
        return Ok(Vec::new());
    };
    serde_json::from_reader(io::BufReader::new(file)).map_err(|error| {
        io::Error::new(
            error.io_error_kind().unwrap_or(io::ErrorKind::InvalidData),
            error,
        )
    })
}

pub(super) fn write_budget_notices<T: Serialize>(
    path: &Path,
    history: &[T],
) -> std::result::Result<(), FilesystemError> {
    let raw = serde_json::to_vec(history).expect("budget notices serialize");
    emp_state::filesystem::atomic_write_private_state(path, &raw)
}

#[derive(Default)]
pub(super) struct DesktopNotices {
    #[cfg(windows)]
    pending_desktop: Mutex<std::collections::VecDeque<(String, String)>>,
}

impl DesktopNotices {
    pub(in crate::modules) fn display(&self, title: String, message: String) {
        #[cfg(not(windows))]
        {
            let _ = self;
            crate::cli::desktop::notify_budget(&title, message);
        }
        #[cfg(windows)]
        if let Ok(mut pending) = self.pending_desktop.lock() {
            pending.push_back((title, message));
        }
    }

    #[cfg(windows)]
    pub(in crate::modules) fn take_desktop(&self) -> Option<(String, String)> {
        self.pending_desktop.lock().ok()?.pop_front()
    }
}
