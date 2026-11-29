//! Startup recovery is available without decrypting the normal application state.
pub(crate) mod reset;
#[cfg(test)]
mod tests;

use crate::error::AppError;
pub(crate) use crate::server::recovery::run;
use emp_state::{FilesystemError, VaultStore};
use serde_json::Value;
use std::{
    io::Read,
    path::{Path, PathBuf},
};

pub(crate) fn external_key() -> bool {
    [
        emp_state::filesystem::MASTER_KEY_ENV,
        emp_state::filesystem::MASTER_KEY_FILE_ENV,
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some_and(|v| !v.to_string_lossy().trim().is_empty()))
}

fn credential_paths(config: &Value) -> Vec<PathBuf> {
    [("providers", "api_key_file"), ("accounts", "auth_file")]
        .into_iter()
        .flat_map(|(group, field)| {
            config[group]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(move |item| {
                    item[field]
                        .as_str()
                        .filter(|path| !path.is_empty())
                        .map(PathBuf::from)
                })
        })
        .collect()
}

pub(crate) fn open_vault(
    config: &Value,
    state_root: &Path,
    external: bool,
) -> Result<VaultStore, AppError> {
    let paths = credential_paths(config);
    let clients = state_root.join("gateway-clients.json");
    let encrypted = |path: &Path| {
        let mut magic = [0; emp_state::vault::VAULT_MAGIC.len()];
        std::fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut magic))
            .is_ok_and(|()| magic == emp_state::vault::VAULT_MAGIC)
    };
    let encrypted_clients = encrypted(&clients);
    let key = state_root.join("master.key");
    let inline_key = external
        && std::env::var_os(emp_state::filesystem::MASTER_KEY_ENV)
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    let source = if external {
        std::env::var(emp_state::filesystem::MASTER_KEY_FILE_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| PathBuf::from(v.trim()))
            .unwrap_or_else(|| key.clone())
    } else {
        key.clone()
    };
    if !inline_key
        && (!paths.is_empty()
            || encrypted_clients
            || encrypted(&state_root.join("team-profile.json")))
        && !emp_state::config::resolve_user_path(&source).try_exists()?
    {
        return Err(AppError::CredentialKeyMissing);
    }
    let vault = if external {
        VaultStore::from_environment(&key)?
    } else {
        VaultStore::from_sources(None, &key)?
    };
    let mut mismatch = false;
    let verified = paths
        .iter()
        .any(|path| match vault.read_encrypted_bytes(path) {
            Ok(_) => true,
            Err(error) => {
                mismatch |= error == FilesystemError::CredentialDecryptFailed;
                false
            }
        });
    if !verified && mismatch {
        return Err(FilesystemError::CredentialDecryptFailed.into());
    }
    if !verified && encrypted_clients {
        vault.read_encrypted_bytes(&clients)?;
    }
    Ok(vault)
}

pub(crate) fn recoverable(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Config(_)
            | AppError::CredentialKeyMissing
            | AppError::RecoveryIncomplete
            | AppError::Filesystem(_)
    )
}

pub(crate) fn issue(error: &AppError) -> &'static str {
    match error {
        AppError::Config(_) => "config_invalid",
        AppError::CredentialKeyMissing => "key_missing",
        AppError::RecoveryIncomplete => "reset_incomplete",
        AppError::Filesystem(
            FilesystemError::KeyFileNotPrivate | FilesystemError::KeyFileNotOwned,
        ) => "key_permissions",
        AppError::Filesystem(FilesystemError::CredentialDecryptFailed) => "key_mismatch",
        AppError::Filesystem(
            FilesystemError::KeyFileInvalid | FilesystemError::EnvironmentKeyInvalid,
        ) => "key_invalid",
        _ => "state_unavailable",
    }
}

pub(crate) fn check_pending(config: &Path) -> Result<(), AppError> {
    if config
        .parent()
        .unwrap_or(Path::new("."))
        .join("state/recovery-reset.json")
        .try_exists()?
    {
        return Err(AppError::RecoveryIncomplete);
    }
    Ok(())
}
