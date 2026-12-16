use super::{Modules, Probe, StartError, install_bytes};
use crate::services::configuration::ConfigurationState;
use emp_modules::{
    handshake::{AERO_LEGACY_PAIRS, LegacyAeroPair},
    peer::PeerHandle,
};
use emp_state::{
    ConfigError, FileTransaction, FilesystemError, filesystem::atomic_write_private_state,
};
use serde_json::{Value, json};
use std::{collections::HashMap, io, path::PathBuf, sync::Arc, time::Duration};

impl Modules {
    fn aero_pair_record(&self) -> PathBuf {
        self.packages
            .settings_path()
            .with_file_name("aero-legacy-pairs.json")
    }

    pub(crate) fn aero_pair_notice(
        &self,
        configuration: &ConfigurationState,
        dismiss: bool,
    ) -> io::Result<Vec<String>> {
        let _config = configuration
            .read()
            .map_err(|()| io::Error::other("configuration unavailable"))?;
        let path = self.aero_pair_record();
        let Some(bytes) = install_bytes(&path)? else {
            return Ok(Vec::new());
        };
        let names: Vec<String> = serde_json::from_slice(&bytes)?;
        if dismiss && !names.is_empty() {
            atomic_write_private_state(&path, b"[]").map_err(io::Error::other)?;
            return Ok(Vec::new());
        }
        Ok(names)
    }
}

impl Probe<'_> {
    pub(super) fn aero_migration_snapshot(&self) -> Option<Arc<Value>> {
        self.modules
            .registry
            .host_state
            .get()?
            .upgrade()?
            .backend
            .configuration
            .published()
            .ok()
    }

    pub(super) fn migrate_aero_pairs<T>(
        &self,
        snapshot: Option<Arc<Value>>,
        connection: &PeerHandle,
        publish: impl FnOnce(&mut dyn FnMut()) -> Result<T, StartError>,
    ) -> Result<T, StartError> {
        let unchanged = |error| StartError::InstallUnchanged(io::Error::other(error));
        let path = self.modules.aero_pair_record();
        if install_bytes(&path).map_err(unchanged)?.is_some() {
            return publish(&mut || {});
        }
        let state = self
            .modules
            .registry
            .host_state
            .get()
            .and_then(std::sync::Weak::upgrade)
            .expect("ready Aero host");
        let configuration = &state.backend.configuration;
        let unavailable = || unchanged(io::Error::other("configuration unavailable"));
        let snapshot = snapshot.ok_or_else(unavailable)?;
        let find = |config: &Value| {
            let params = config["aero_profiles"]
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            let reply = connection
                .call(AERO_LEGACY_PAIRS, json!(params), Duration::from_secs(5))
                .map_err(|_| StartError::Candidate("incompatible_module"))?;
            serde_json::from_value::<Vec<LegacyAeroPair>>(reply)
                .map_err(|_| StartError::Candidate("incompatible_module"))
        };
        let mut pairs = find(&snapshot)?;
        let mut edit = configuration.edit().map_err(|()| unavailable())?;
        if !Arc::ptr_eq(&snapshot, edit.published()) {
            pairs = find(&edit)?;
        }
        let mut candidate = (*edit).clone();
        let mut ids: HashMap<_, _> = pairs
            .iter()
            .map(|pair| (pair.id.as_str(), pair.name.as_str()))
            .collect();
        let mut names = Vec::new();
        if let Some(profiles) = candidate
            .get_mut("aero_profiles")
            .and_then(Value::as_array_mut)
        {
            profiles.retain(|pair| {
                let id = pair["id"].as_str().expect("normalized Aero pairing");
                let name = pair["name"].as_str().expect("normalized Aero pairing");
                if ids.get(id) == Some(&name) {
                    ids.remove(id);
                    names.push(name.to_owned());
                    false
                } else {
                    true
                }
            });
        }
        if !ids.is_empty() || names.len() != pairs.len() {
            return Err(StartError::Candidate("incompatible_module"));
        }
        let stage_record = |files: &mut FileTransaction| {
            files.remember(&path)?;
            atomic_write_private_state(&path, json!(names).to_string().as_bytes())?;
            Ok(())
        };
        edit.commit_activation(
            (!names.is_empty()).then_some(&candidate),
            stage_record,
            publish,
        )
    }
}

impl From<ConfigError> for StartError {
    fn from(error: ConfigError) -> Self {
        Self::InstallUnchanged(io::Error::other(error))
    }
}

impl From<FilesystemError> for StartError {
    fn from(error: FilesystemError) -> Self {
        match error {
            FilesystemError::ManagedFileRollbackFailed => Self::Host(io::Error::other(error)),
            _ => Self::InstallUnchanged(io::Error::other(error)),
        }
    }
}
