//! Readers cannot publish edits; serialize writes and publish only after durable transactions and reloads succeed.

use emp_state::{
    ConfigError, ConfigurationSnapshot, FileTransaction, VaultStore,
    config::{load_configuration_with_registry, save_configuration_in_transaction_with_registry},
    official_registry::RegistrySource,
    with_file_transaction,
};
use serde_json::Value;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

mod publication;
pub(crate) mod settings;

pub(crate) use publication::{CommittedChange, after_commit};

pub(crate) fn load_server_configuration(
    path: &Path,
    registry: RegistrySource,
) -> Result<Value, ConfigError> {
    fixture_configuration(
        load_configuration_with_registry(Some(path), registry),
        path,
        registry,
    )
}

#[cfg(test)]
fn fixture_configuration(
    config: Result<Value, ConfigError>,
    path: &Path,
    registry: RegistrySource,
) -> Result<Value, ConfigError> {
    let mut config = config?;
    let defaults = emp_state::config::normalize_configuration_with_registry(None, registry)?;
    if config["native_catalog_path"] == defaults["native_catalog_path"]
        || config["native_catalog_path"] == ""
    {
        config["native_catalog_path"] = serde_json::json!(fixture_native_catalog_path(path));
    }
    Ok(config)
}

#[cfg(not(test))]
fn fixture_configuration(
    config: Result<Value, ConfigError>,
    _: &Path,
    _: RegistrySource,
) -> Result<Value, ConfigError> {
    config
}

#[cfg(test)]
pub(crate) fn fixture_native_catalog_path(config: &Path) -> PathBuf {
    config.with_file_name("codex").join("models_cache.json")
}

pub(crate) enum ChangeError {
    Invalid(String),
    Conflict(String),
    Unavailable,
}

impl ChangeError {
    pub(super) fn invalid(error: impl std::fmt::Display) -> Self {
        Self::Invalid(error.to_string())
    }
}

pub(crate) struct ConfigurationState {
    config: Mutex<ConfigurationSnapshot>,
    pub(crate) discovery_lock: Mutex<()>,
    pub(crate) config_path: PathBuf,
    pub(crate) vault: VaultStore,
    pub(crate) official_models: RegistrySource,
}

pub(crate) struct ConfigurationRead<'a>(MutexGuard<'a, ConfigurationSnapshot>);

impl Deref for ConfigurationRead<'_> {
    type Target = Value;
    fn deref(&self) -> &Value {
        self.published()
    }
}

impl ConfigurationRead<'_> {
    pub(crate) fn published(&self) -> &Arc<Value> {
        &self.0.config
    }
}

pub(crate) struct ConfigurationEdit<'a> {
    current: ConfigurationRead<'a>,
    store: &'a ConfigurationState,
}

impl Deref for ConfigurationEdit<'_> {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.current
    }
}

impl ConfigurationState {
    pub(crate) fn new(
        config: ConfigurationSnapshot,
        config_path: PathBuf,
        vault: VaultStore,
        official_models: RegistrySource,
    ) -> Self {
        Self {
            config: Mutex::new(config),
            discovery_lock: Mutex::new(()),
            config_path,
            vault,
            official_models,
        }
    }

    pub(crate) fn read(&self) -> Result<ConfigurationRead<'_>, ()> {
        self.config.lock().map(ConfigurationRead).map_err(|_| ())
    }

    pub(crate) fn snapshot(&self) -> Result<Value, ()> {
        self.read().map(|config| config.clone())
    }

    pub(crate) fn versioned(&self) -> Result<ConfigurationSnapshot, ()> {
        self.read().map(|config| (*config.0).clone())
    }

    pub(crate) fn published(&self) -> Result<Arc<Value>, ()> {
        self.read().map(|config| config.published().clone())
    }

    pub(crate) fn edit(&self) -> Result<ConfigurationEdit<'_>, ()> {
        Ok(ConfigurationEdit {
            current: self.read()?,
            store: self,
        })
    }
}

#[cfg(test)]
mod test_access {
    use super::{Arc, ConfigurationRead, ConfigurationState, Value};

    impl ConfigurationState {
        pub(crate) fn test_config(&self) -> &Self {
            self
        }

        pub(crate) fn lock(&self) -> Result<ConfigurationRead<'_>, ()> {
            self.read()
        }

        #[cfg(unix)]
        pub(crate) fn try_lock(&self) -> Result<ConfigurationRead<'_>, ()> {
            self.config
                .try_lock()
                .map(ConfigurationRead)
                .map_err(|_| ())
        }
    }

    impl std::ops::DerefMut for ConfigurationRead<'_> {
        fn deref_mut(&mut self) -> &mut Value {
            Arc::make_mut(&mut self.0.config)
        }
    }
}

fn replaced_keys(candidate: &Value) -> impl Iterator<Item = &str> {
    candidate["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|provider| {
            provider["api_key"]
                .as_str()
                .is_some_and(|key| !key.is_empty())
        })
        .filter_map(|provider| provider["id"].as_str())
}

impl<'a> ConfigurationEdit<'a> {
    pub(crate) fn published(&self) -> &Arc<Value> {
        self.current.published()
    }

    pub(crate) fn vault(&self) -> &'a VaultStore {
        &self.store.vault
    }

    fn persist(
        &self,
        candidate: &Value,
        files: &mut FileTransaction,
    ) -> Result<Value, ConfigError> {
        let mut candidate = candidate.clone();
        emp_state::config::preserve_service_route_names(&self.current, &mut candidate);
        save_configuration_in_transaction_with_registry(
            &candidate,
            Some(&self.store.config_path),
            &self.store.vault,
            files,
            self.store.official_models,
        )?;
        load_server_configuration(&self.store.config_path, self.store.official_models)
    }

    pub(super) fn commit(&mut self, candidate: &Value) -> Result<(), ConfigError> {
        self.commit_with(candidate, |_, _| Ok(()))
    }

    /// Include derived files in the same transaction, using normalized saved
    /// configuration. Failed persistence or derived writes leave memory intact.
    pub(crate) fn commit_with<T, E: From<ConfigError> + From<emp_state::FilesystemError>>(
        &mut self,
        candidate: &Value,
        derived: impl FnOnce(&Value, &mut FileTransaction) -> Result<T, E>,
    ) -> Result<T, E> {
        let (saved, result) = with_file_transaction(|files| {
            let saved = self.persist(candidate, files)?;
            let result = derived(&saved, files)?;
            Ok::<_, E>((saved, result))
        })?;
        self.current.0.publish(saved, replaced_keys(candidate));
        Ok(result)
    }

    pub(super) fn commit_activation<T, E: From<ConfigError> + From<emp_state::FilesystemError>>(
        &mut self,
        candidate: Option<&Value>,
        stage: impl FnOnce(&mut FileTransaction) -> Result<(), E>,
        activate: impl FnOnce(&mut dyn FnMut()) -> Result<T, E>,
    ) -> Result<T, E> {
        with_file_transaction(|files| {
            let mut saved = candidate
                .map(|value| self.persist(value, files))
                .transpose()?;
            stage(files)?;
            activate(&mut || {
                files.commit();
                if let Some(saved) = saved.take() {
                    self.current
                        .0
                        .publish(saved, candidate.into_iter().flat_map(replaced_keys));
                }
            })
        })
    }

    /// Account operations may already have staged credential files while
    /// holding their refresh lock. Finish those files and config atomically.
    pub(super) fn commit_files(
        &mut self,
        candidate: &Value,
        mut files: FileTransaction,
    ) -> Result<(), ConfigError> {
        match self.persist(candidate, &mut files) {
            Ok(saved) => {
                files.commit();
                self.current.0.publish(saved, replaced_keys(candidate));
                Ok(())
            }
            Err(error) => {
                files.rollback()?;
                Err(error)
            }
        }
    }

    pub(super) fn import_migration(
        &mut self,
        decrypted: emp_state::migration::DecryptedMigration,
    ) -> Result<emp_state::migration::MigrationImportSummary, emp_state::migration::MigrationError>
    {
        let (saved, summary) = emp_state::migration::apply_migration_import_with_registry(
            &self.current,
            decrypted,
            &self.store.config_path,
            &self.store.vault,
            self.store.official_models,
        )?;
        self.current.0.publish(
            saved,
            summary.overwritten_providers.iter().map(String::as_str),
        );
        Ok(summary)
    }

    pub(super) fn commit_migration(
        &mut self,
        target: &Value,
        auth: &std::collections::BTreeMap<String, Value>,
    ) -> Result<(), emp_state::migration::MigrationError> {
        let saved = emp_state::migration::persist_migration_import_with_registry(
            target,
            auth,
            &self.store.config_path,
            &self.store.vault,
            self.store.official_models,
        )?;
        self.current.0.publish(saved, replaced_keys(target));
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Language {
    English,
    SimplifiedChinese,
}

impl Language {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::SimplifiedChinese => "zh-CN",
        }
    }
}

/// A language change updates only its preference, without catalog or engine work.
pub(crate) fn update_language(
    state: &crate::app::ServerState,
    language: Language,
) -> Result<(), String> {
    let language = language.as_str();
    let mut edit = state
        .backend
        .configuration
        .edit()
        .map_err(|_| "internal server error")?;
    if edit["language"] == language {
        return Ok(());
    }
    let mut candidate = (*edit).clone();
    candidate["language"] = serde_json::Value::String(language.into());
    edit.commit(&candidate).map_err(|error| error.to_string())
}
