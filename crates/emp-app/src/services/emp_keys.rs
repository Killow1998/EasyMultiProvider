use crate::{http::auth::constant_time_eq, modules::identity::Caller};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};
use uuid::Uuid;

pub(crate) const KEY_PREFIX: &str = "emp_key_";
pub(crate) const LEGACY_KEY_PREFIX: &str = "emp_mgmt_";

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) enum Scope {
    #[serde(rename = "services.read")]
    ServicesRead,
    #[serde(rename = "models.read")]
    ModelsRead,
    #[serde(rename = "external_services.write")]
    ExternalServicesWrite,
}

impl Scope {
    pub(crate) const ALL: [Self; 3] = [
        Self::ServicesRead,
        Self::ModelsRead,
        Self::ExternalServicesWrite,
    ];
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Permission {
    Model,
    ManagementAndModel,
    #[default]
    LegacyManagement,
}

#[derive(Clone, Deserialize, Serialize)]
struct Key {
    id: Uuid,
    name: Option<String>,
    #[serde(default)]
    permission: Permission,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    scopes: BTreeSet<Scope>,
}

#[derive(Clone, Deserialize, Serialize)]
struct StoredKey {
    #[serde(rename = "grant", serialize_with = "persist_grant")]
    key: Key,
    digest: [u8; 32],
}

fn persist_grant<S: serde::Serializer>(key: &Key, serializer: S) -> Result<S::Ok, S::Error> {
    if !matches!(key.permission, Permission::LegacyManagement) {
        return key.serialize(serializer);
    }
    #[derive(Serialize)]
    struct LegacyGrant<'a> {
        id: Uuid,
        name: Option<&'a str>,
        scopes: &'a BTreeSet<Scope>,
    }
    LegacyGrant {
        id: key.id,
        name: key.name.as_deref(),
        scopes: &key.scopes,
    }
    .serialize(serializer)
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum UnavailableStore {
    Keys,
    Legacy,
}

#[derive(Serialize)]
pub(crate) struct KeyList {
    keys: Vec<Key>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable_store: Option<UnavailableStore>,
}

#[derive(Serialize)]
pub(crate) struct IssuedKey {
    key: Key,
    api_key: String,
}

#[derive(Debug)]
pub(crate) enum KeyError {
    Invalid,
    NotFound,
    Unauthorized,
    Forbidden,
    Unavailable,
}

pub(crate) struct EmpKeys {
    keys: KeyStore,
    legacy: KeyStore,
}

struct KeyStore {
    path: PathBuf,
    writer: Mutex<()>,
    records: Mutex<Option<Vec<StoredKey>>>,
}

const MAX_STORE_BYTES: usize = 1024 * 1024;

pub(crate) fn state_paths(config: &Path) -> [String; 2] {
    let config_name = config.file_name().unwrap_or_default();
    let identity = Sha256::digest(config_name.as_encoded_bytes());
    [
        format!("emp-keys/{identity:x}.json"),
        format!("management-grants/{identity:x}.json"),
    ]
}

impl EmpKeys {
    pub(crate) fn open(config: &Path, state_root: &Path) -> Self {
        let [keys, legacy] = state_paths(config);
        Self {
            keys: KeyStore::open(state_root.join(keys)),
            legacy: KeyStore::open(state_root.join(legacy)),
        }
    }

    pub(crate) fn list(&self) -> Result<KeyList, KeyError> {
        let (keys, unavailable_store) = match (self.legacy.list(), self.keys.list()) {
            (Ok(mut legacy), Ok(keys)) => {
                legacy.extend(keys);
                (legacy, None)
            }
            (Ok(legacy), Err(_)) => (legacy, Some(UnavailableStore::Keys)),
            (Err(_), Ok(keys)) => (keys, Some(UnavailableStore::Legacy)),
            (Err(_), Err(_)) => return Err(KeyError::Unavailable),
        };
        Ok(KeyList {
            keys,
            unavailable_store,
        })
    }

    pub(crate) fn issue(
        &self,
        name: Option<&str>,
        permission: Permission,
    ) -> Result<IssuedKey, KeyError> {
        let name = name.map(str::trim).filter(|name| !name.is_empty());
        if matches!(permission, Permission::LegacyManagement)
            || name
                .is_some_and(|name| name.chars().count() > 80 || name.chars().any(char::is_control))
        {
            return Err(KeyError::Invalid);
        }
        let mut secret = [0_u8; 32];
        getrandom::getrandom(&mut secret).map_err(|_| KeyError::Unavailable)?;
        let api_key = format!("{KEY_PREFIX}{}", URL_SAFE_NO_PAD.encode(secret));
        let key = Key {
            id: Uuid::new_v4(),
            name: name.map(str::to_owned),
            permission,
            scopes: BTreeSet::new(),
        };
        self.keys.update(|records| {
            records.push(StoredKey {
                key: key.clone(),
                digest: Sha256::digest(api_key.as_bytes()).into(),
            });
            Ok(())
        })?;
        Ok(IssuedKey { key, api_key })
    }

    pub(crate) fn revoke(&self, id: Uuid) -> Result<(), KeyError> {
        let Err(error) = self.keys.revoke(id) else {
            return Ok(());
        };
        match self.legacy.revoke(id) {
            Err(KeyError::NotFound) => Err(error),
            result => result,
        }
    }

    fn authenticate(&self, token: &str) -> Result<Key, KeyError> {
        if token.starts_with(KEY_PREFIX) {
            return self.keys.authenticate(token);
        }
        if token.starts_with(LEGACY_KEY_PREFIX) {
            return self.legacy.authenticate(token);
        }
        Err(KeyError::Unauthorized)
    }

    pub(crate) fn management_identity(&self, token: &str) -> Result<Uuid, KeyError> {
        let key = self.authenticate(token)?;
        match key.permission {
            Permission::ManagementAndModel => Ok(key.id),
            _ => Err(KeyError::Forbidden),
        }
    }

    pub(crate) fn has_management_identity(&self, id: Uuid) -> bool {
        self.has_identity(id, |p| matches!(p, Permission::ManagementAndModel))
    }

    pub(crate) fn has_model_identity(&self, id: Uuid) -> bool {
        self.has_identity(id, |p| {
            matches!(p, Permission::Model | Permission::ManagementAndModel)
        })
    }

    fn has_identity(&self, id: Uuid, allows: impl Fn(Permission) -> bool) -> bool {
        self.keys.records.lock().is_ok_and(|records| {
            records.as_ref().is_some_and(|records| {
                records
                    .iter()
                    .any(|record| record.key.id == id && allows(record.key.permission))
            })
        })
    }

    pub(crate) fn model_identity(&self, token: &str) -> Option<Caller> {
        let key = self.authenticate(token).ok()?;
        match key.permission {
            Permission::ManagementAndModel | Permission::Model => Some(Caller {
                id: key.id.to_string(),
                name: key.name.unwrap_or_default(),
                uses_caller_key: true,
            }),
            Permission::LegacyManagement => None,
        }
    }

    pub(crate) fn authorize_scope(&self, token: &str, scope: Scope) -> Result<(), KeyError> {
        let key = self.authenticate(token)?;
        match key.permission {
            Permission::ManagementAndModel => Ok(()),
            Permission::LegacyManagement if key.scopes.contains(&scope) => Ok(()),
            _ => Err(KeyError::Forbidden),
        }
    }
}

impl KeyStore {
    fn open(path: PathBuf) -> Self {
        let records = match emp_state::read_file_limited(&path, MAX_STORE_BYTES) {
            Ok(bytes) => serde_json::from_slice(&bytes).ok(),
            Err(error) if error.kind() == ErrorKind::NotFound => Some(Vec::new()),
            Err(_) => None,
        };
        Self {
            path,
            writer: Mutex::default(),
            records: Mutex::new(records),
        }
    }

    fn list(&self) -> Result<Vec<Key>, KeyError> {
        let records = self.records.lock().map_err(|_| KeyError::Unavailable)?;
        let records = records.as_ref().ok_or(KeyError::Unavailable)?;
        Ok(records.iter().map(|record| record.key.clone()).collect())
    }

    fn authenticate(&self, token: &str) -> Result<Key, KeyError> {
        let digest = Sha256::digest(token.as_bytes());
        let records = self.records.lock().map_err(|_| KeyError::Unavailable)?;
        let records = records.as_ref().ok_or(KeyError::Unavailable)?;
        records
            .iter()
            .find(|record| constant_time_eq(&digest, &record.digest))
            .map(|record| record.key.clone())
            .ok_or(KeyError::Unauthorized)
    }

    fn revoke(&self, id: Uuid) -> Result<(), KeyError> {
        self.update(|records| {
            let position = records
                .iter()
                .position(|record| record.key.id == id)
                .ok_or(KeyError::NotFound)?;
            records.remove(position);
            Ok(())
        })
    }

    fn update(
        &self,
        edit: impl FnOnce(&mut Vec<StoredKey>) -> Result<(), KeyError>,
    ) -> Result<(), KeyError> {
        let _writer = self.writer.lock().map_err(|_| KeyError::Unavailable)?;
        let mut updated = self
            .records
            .lock()
            .map_err(|_| KeyError::Unavailable)?
            .clone()
            .ok_or(KeyError::Unavailable)?;
        edit(&mut updated)?;
        let bytes = serde_json::to_vec(&updated).map_err(|_| KeyError::Unavailable)?;
        if bytes.len() > MAX_STORE_BYTES {
            return Err(KeyError::Unavailable);
        }
        emp_state::atomic_write_private_state(&self.path, &bytes)
            .map_err(|_| KeyError::Unavailable)?;
        *self.records.lock().map_err(|_| KeyError::Unavailable)? = Some(updated);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_readers_keep_the_last_committed_snapshot_during_updates_and_write_failures() {
        let root = emp_test_support::fixture_dir().unwrap();
        let config = root.path().join("config.json");
        let keys = EmpKeys::open(&config, root.path());
        let issued = keys.issue(None, Permission::Model).unwrap();
        let id = issued.key.id;
        keys.keys
            .update(|snapshot| {
                snapshot.clear();
                assert!(
                    keys.keys.records.try_lock().is_ok(),
                    "writer locked the read snapshot"
                );
                assert!(keys.has_model_identity(id));
                Ok(())
            })
            .unwrap();
        assert!(!keys.has_model_identity(id));
        assert!(!EmpKeys::open(&config, root.path()).has_model_identity(id));

        let issued = keys.issue(None, Permission::Model).unwrap();
        let id = issued.key.id;
        std::fs::remove_file(&keys.keys.path).unwrap();
        std::fs::create_dir(&keys.keys.path).unwrap();
        assert!(matches!(keys.revoke(id), Err(KeyError::Unavailable)));
        assert!(keys.has_model_identity(id));
        assert!(keys.model_identity(&issued.api_key).is_some());
    }
}
