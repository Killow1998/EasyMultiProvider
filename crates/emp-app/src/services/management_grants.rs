use crate::http::auth::constant_time_eq;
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

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Grant {
    id: Uuid,
    name: String,
    scopes: BTreeSet<Scope>,
}

#[derive(Clone, Deserialize, Serialize)]
struct StoredGrant {
    grant: Grant,
    digest: [u8; 32],
}

#[derive(Serialize)]
pub(crate) struct IssuedGrant {
    pub(crate) grant: Grant,
    pub(crate) token: String,
}

#[derive(Debug)]
pub(crate) enum GrantError {
    Invalid,
    NotFound,
    Unauthorized,
    Forbidden,
    Unavailable,
}

pub(crate) struct ManagementGrants {
    path: PathBuf,
    records: Mutex<Option<Vec<StoredGrant>>>,
}

const MAX_STORE_BYTES: usize = 1024 * 1024;

impl ManagementGrants {
    pub(crate) fn open(config: &Path, state_root: &Path) -> Self {
        let config_name = config.file_name().unwrap_or_default();
        let identity = Sha256::digest(config_name.as_encoded_bytes());
        let path = state_root
            .join("management-grants")
            .join(format!("{identity:x}.json"));
        let records = match emp_state::read_file_limited(&path, MAX_STORE_BYTES) {
            Ok(bytes) => serde_json::from_slice(&bytes).ok(),
            Err(error) if error.kind() == ErrorKind::NotFound => Some(Vec::new()),
            Err(_) => None,
        };
        Self {
            path,
            records: Mutex::new(records),
        }
    }

    pub(crate) fn list(&self) -> Result<Vec<Grant>, GrantError> {
        let records = self.records.lock().map_err(|_| GrantError::Unavailable)?;
        let records = records.as_ref().ok_or(GrantError::Unavailable)?;
        Ok(records.iter().map(|record| record.grant.clone()).collect())
    }

    pub(crate) fn issue(
        &self,
        name: &str,
        scopes: BTreeSet<Scope>,
    ) -> Result<IssuedGrant, GrantError> {
        let name = name.trim();
        if name.is_empty()
            || name.chars().count() > 80
            || name.chars().any(char::is_control)
            || scopes.is_empty()
        {
            return Err(GrantError::Invalid);
        }
        let mut secret = [0_u8; 32];
        getrandom::getrandom(&mut secret).map_err(|_| GrantError::Unavailable)?;
        let token = format!("emp_mgmt_{}", URL_SAFE_NO_PAD.encode(secret));
        let grant = Grant {
            id: Uuid::new_v4(),
            name: name.to_owned(),
            scopes,
        };
        self.update(|records| {
            records.push(StoredGrant {
                grant: grant.clone(),
                digest: Sha256::digest(token.as_bytes()).into(),
            });
            Ok(())
        })?;
        Ok(IssuedGrant { grant, token })
    }

    pub(crate) fn revoke(&self, id: Uuid) -> Result<(), GrantError> {
        self.update(|records| {
            let position = records
                .iter()
                .position(|record| record.grant.id == id)
                .ok_or(GrantError::NotFound)?;
            records.remove(position);
            Ok(())
        })
    }

    pub(crate) fn authorize(&self, token: &str, scope: Scope) -> Result<(), GrantError> {
        let digest = Sha256::digest(token.as_bytes());
        let records = self.records.lock().map_err(|_| GrantError::Unavailable)?;
        let records = records.as_ref().ok_or(GrantError::Unavailable)?;
        let record = records
            .iter()
            .find(|record| constant_time_eq(&digest, &record.digest))
            .ok_or(GrantError::Unauthorized)?;
        if !record.grant.scopes.contains(&scope) {
            return Err(GrantError::Forbidden);
        }
        Ok(())
    }

    fn update(
        &self,
        edit: impl FnOnce(&mut Vec<StoredGrant>) -> Result<(), GrantError>,
    ) -> Result<(), GrantError> {
        let mut records = self.records.lock().map_err(|_| GrantError::Unavailable)?;
        let mut updated = records.clone().ok_or(GrantError::Unavailable)?;
        edit(&mut updated)?;
        let bytes = serde_json::to_vec(&updated).map_err(|_| GrantError::Unavailable)?;
        if bytes.len() > MAX_STORE_BYTES {
            return Err(GrantError::Unavailable);
        }
        emp_state::atomic_write_private_state(&self.path, &bytes)
            .map_err(|_| GrantError::Unavailable)?;
        *records = Some(updated);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_do_not_cross_configuration_files_in_the_same_directory() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let state = root.join("state");
        let first = root.join("first.json");
        let second = root.join("second.json");
        let original = ManagementGrants::open(&first, &state);
        let issued = original
            .issue("Inventory", BTreeSet::from([Scope::ServicesRead]))
            .unwrap();
        let restarted = ManagementGrants::open(&first, &state);
        assert!(
            restarted
                .authorize(&issued.token, Scope::ServicesRead)
                .is_ok()
        );
        let sibling_config = ManagementGrants::open(&second, &state);
        assert!(matches!(
            sibling_config.authorize(&issued.token, Scope::ServicesRead),
            Err(GrantError::Unauthorized)
        ));
        restarted.revoke(issued.grant.id).unwrap();
        let restarted = ManagementGrants::open(&first, &state);
        assert!(matches!(
            restarted.authorize(&issued.token, Scope::ServicesRead),
            Err(GrantError::Unauthorized)
        ));
    }
}
