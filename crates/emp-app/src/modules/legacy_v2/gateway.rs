//! Named API callers with retrievable vault-encrypted credentials.
use super::runtime::V2Handle;
use emp_modules::gateway::{CreatePlan, RemovePlan, ReplacePlan, Request};
use emp_modules::{Command, GatewayIdentity};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{io, path::PathBuf, sync::Mutex};

use crate::modules::identity::Caller;

#[derive(Serialize)]
struct ListedClient {
    id: String,
    name: String,
    created_at: f64,
    api_key: Option<String>,
}

#[derive(Serialize)]
struct IssuedClient {
    id: String,
    name: String,
    api_key: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Client {
    id: String,
    name: String,
    digest: String,
    created_at: f64,
    #[serde(default)]
    api_key: Option<String>,
}

#[cfg(all(test, unix))]
type SaveGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

#[cfg(all(test, unix))]
type IdentifyGate = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

#[cfg(all(test, unix))]
#[derive(Default)]
struct GatewayClientHooks {
    save_gate: Mutex<Option<SaveGate>>,
    identify_gate: Mutex<Option<IdentifyGate>>,
}

#[cfg(all(test, unix))]
impl GatewayClientHooks {
    fn before_identify(&self) {
        let gate = self.identify_gate.lock().unwrap().take();
        if let Some((reached, released)) = gate {
            let _ = reached.send(());
            let _ = released.recv();
        }
    }

    fn before_save(&self) {
        if let Some((reached, released)) = self.save_gate.lock().unwrap().take() {
            let _ = reached.send(());
            let _ = released.blocking_recv();
        }
    }
}

#[cfg(not(all(test, unix)))]
#[derive(Default)]
struct GatewayClientHooks {}

#[cfg(not(all(test, unix)))]
impl GatewayClientHooks {
    fn before_identify(&self) {}

    fn before_save(&self) {}
}

pub(super) struct GatewayClients {
    path: PathBuf,
    load_error: Option<&'static str>,
    clients: Mutex<Vec<Client>>,
    hooks: GatewayClientHooks,
}

impl super::GatewayClientsHandle {
    pub(crate) fn load_error(&self) -> Option<&'static str> {
        self.0.load_error
    }

    pub(crate) fn open(
        path: PathBuf,
        vault: &emp_state::VaultStore,
    ) -> Result<(Self, Option<bool>), crate::error::AppError> {
        fn load(
            path: &std::path::Path,
            vault: &emp_state::VaultStore,
        ) -> Result<Vec<Client>, crate::error::AppError> {
            let raw = match std::fs::read(path) {
                Ok(raw) => raw,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(error.into()),
            };
            let value = if raw.starts_with(emp_state::vault::VAULT_MAGIC) {
                vault.read_encrypted_json(path)?
            } else {
                serde_json::from_slice(&raw).map_err(|_| emp_state::FilesystemError::InvalidJson)?
            };
            serde_json::from_value(value)
                .map_err(|_| emp_state::FilesystemError::InvalidJson.into())
        }

        let (clients, load_error) = match load(&path, vault) {
            Ok(clients) => (clients, None),
            Err(crate::error::AppError::Filesystem(emp_state::FilesystemError::InvalidJson)) => {
                (Vec::new(), Some("invalid_gateway_clients"))
            }
            Err(error) => return Err(error),
        };
        let has_devices = load_error.is_none().then_some(!clients.is_empty());
        Ok((
            Self(GatewayClients {
                path,
                load_error,
                clients: Mutex::new(clients),
                hooks: GatewayClientHooks::default(),
            }),
            has_devices,
        ))
    }
}

impl GatewayClients {
    pub(super) fn identify(&self, key: &str, worker: &V2Handle) -> Option<Caller> {
        self.hooks.before_identify();
        let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
        let clients = self.clients.lock().ok()?;
        let candidates = clients
            .iter()
            .map(|client| GatewayIdentity {
                id: client.id.clone(),
                name: client.name.clone(),
                digest: client.digest.clone(),
            })
            .collect();
        worker
            .call_typed(Command::Gateway {
                request: Request::Identify { digest, candidates },
            })
            .ok()
            .flatten()
    }

    pub(super) fn list(&self) -> Vec<impl Serialize> {
        self.clients
            .lock()
            .expect("gateway clients")
            .iter()
            .map(|client| ListedClient {
                id: client.id.clone(),
                name: client.name.clone(),
                created_at: client.created_at,
                api_key: client.api_key.clone(),
            })
            .collect()
    }

    pub(super) fn devices(&self) -> Vec<Caller> {
        self.clients
            .lock()
            .expect("gateway clients")
            .iter()
            .map(|client| Caller {
                id: client.id.clone(),
                name: client.name.clone(),
            })
            .collect()
    }

    pub(super) fn issue(
        &self,
        name: &str,
        replace: Option<&str>,
        vault: &emp_state::VaultStore,
        worker: &V2Handle,
    ) -> io::Result<impl Serialize + use<>> {
        if let Some(error) = self.load_error {
            return Err(io::Error::other(error));
        }
        let mut clients = self
            .clients
            .lock()
            .map_err(|_| io::Error::other("gateway clients"))?;
        let mut updated = clients.clone();
        let index = if let Some(id) = replace {
            let plan: ReplacePlan = call(
                worker,
                Request::Replace {
                    id: id.into(),
                    device_ids: device_ids(&clients),
                },
            )?;
            plan.index
        } else {
            let plan: CreatePlan = call(worker, Request::Create { name: name.into() })?;
            updated.push(Client {
                id: crate::util::random_hex(16).map_err(io::Error::other)?,
                name: plan.name,
                digest: String::new(),
                created_at: crate::util::system_now(),
                api_key: None,
            });
            updated.len() - 1
        };
        let key = format!(
            "emp-client-{}",
            crate::util::random_hex(32).map_err(io::Error::other)?
        );
        let client = updated
            .get_mut(index)
            .ok_or_else(|| io::Error::other("invalid_gateway_plan"))?;
        client.digest = format!("{:x}", Sha256::digest(key.as_bytes()));
        client.api_key = Some(key.clone());
        let result = IssuedClient {
            id: client.id.clone(),
            name: client.name.clone(),
            api_key: key,
        };
        self.save(vault, &mut clients, updated)?;
        Ok(result)
    }

    pub(super) fn remove(
        &self,
        id: &str,
        vault: &emp_state::VaultStore,
        worker: &V2Handle,
    ) -> io::Result<()> {
        if let Some(error) = self.load_error {
            return Err(io::Error::other(error));
        }
        let mut clients = self
            .clients
            .lock()
            .map_err(|_| io::Error::other("gateway clients"))?;
        let plan: RemovePlan = call(
            worker,
            Request::Remove {
                id: id.into(),
                device_ids: device_ids(&clients),
            },
        )?;
        let updated = plan
            .keep
            .into_iter()
            .map(|index| {
                clients
                    .get(index)
                    .cloned()
                    .ok_or_else(|| io::Error::other("invalid_gateway_plan"))
            })
            .collect::<io::Result<_>>()?;
        self.save(vault, &mut clients, updated)
    }

    #[cfg(all(test, unix))]
    pub(super) fn gate_next_identify_for_test(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (reached, ready) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        *self.hooks.identify_gate.lock().unwrap() = Some((reached, released));
        (ready, release)
    }

    #[cfg(all(test, unix))]
    pub(super) fn gate_next_save_for_test(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached, ready) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        *self.hooks.save_gate.lock().unwrap() = Some((reached, released));
        (ready, release)
    }

    fn save(
        &self,
        vault: &emp_state::VaultStore,
        clients: &mut Vec<Client>,
        updated: Vec<Client>,
    ) -> io::Result<()> {
        self.hooks.before_save();
        vault
            .write_encrypted_json(&self.path, &serde_json::to_value(&updated)?)
            .map_err(io::Error::other)?;
        *clients = updated;
        Ok(())
    }
}

fn device_ids(clients: &[Client]) -> Vec<String> {
    clients.iter().map(|client| client.id.clone()).collect()
}

fn call<T: DeserializeOwned>(worker: &V2Handle, request: Request) -> io::Result<T> {
    worker
        .call_typed(Command::Gateway { request })
        .map_err(|error| {
            let message = match error.as_str() {
                "invalid_device_name" => "Caller name must contain 1–64 characters",
                "missing_device_id" => "A device key ID is required",
                "device_key_not_found" => "Device key was not found",
                _ => return io::Error::other(error),
            };
            io::Error::new(io::ErrorKind::InvalidInput, message)
        })
}

#[cfg(test)]
mod tests {
    use crate::{
        error::AppError,
        startup_recovery::{open_vault, recoverable},
    };
    use emp_state::{FilesystemError, VaultStore, filesystem::create_private_directory};
    use serde_json::json;
    use std::fs;

    #[test]
    fn saved_device_keys_use_credential_recovery_without_rotating_the_master_key() {
        let dir = emp_test_support::fixture_dir().unwrap();
        let state = dir.path().join("state");
        create_private_directory(&state).unwrap();
        let path = state.join("gateway-clients.json");
        fs::write(&path, b"[]").unwrap();
        let config = json!({"providers": [], "accounts": []});
        let vault = open_vault(&config, &state, false).unwrap();
        let (clients, _) = super::super::GatewayClientsHandle::open(path.clone(), &vault).unwrap();
        use crate::services::modules::{Modules, Startup};
        let modules = Modules::open(state.join("modules"))
            .activate(
                Startup::Normal,
                &config,
                super::super::GatewayClientsHandle::open(path.clone(), &vault),
                None,
            )
            .unwrap();
        let saved = serde_json::to_value(
            clients
                .0
                .issue(
                    "Test PC",
                    None,
                    &vault,
                    &modules.v2(emp_modules::Module::Gateway).unwrap(),
                )
                .unwrap(),
        )
        .unwrap();
        fs::remove_file(state.join("master.key")).unwrap();
        assert!(matches!(
            open_vault(&config, &state, false),
            Err(AppError::CredentialKeyMissing)
        ));
        assert!(!state.join("master.key").exists());
        let wrong = VaultStore::from_sources(None, &state.join("master.key")).unwrap();
        assert!(matches!(
            open_vault(&config, &state, false),
            Err(AppError::Filesystem(
                FilesystemError::CredentialDecryptFailed
            ))
        ));
        let error = super::super::GatewayClientsHandle::open(path.clone(), &wrong)
            .err()
            .unwrap();
        assert!(recoverable(&error));
        let (restored, _) = super::super::GatewayClientsHandle::open(path, &vault).unwrap();
        assert_eq!(
            serde_json::to_value(restored.0.list()).unwrap()[0]["api_key"],
            saved["api_key"]
        );
    }
}
