use super::{
    identity::Caller,
    legacy_v2::V2Handle,
    planner::{self, Planner},
};
use crate::{app::ServerState, http::auth::constant_time_eq, services::modules::Modules};
use emp_modules::{
    Module,
    gateway_plan::{self, Candidate, CreatePlan, PLAN, RemovePlan, ReplacePlan, Reply, Request},
    peer::{CallError, PeerHandle},
};
use emp_state::FilesystemError;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const DEVICE_KEY_PREFIX: &str = "emp-client-";
const DEVICE_KEY_BYTES: usize = 32;

pub(super) fn probe(peer: &PeerHandle) -> Result<(), CallError> {
    planner::probe(
        peer,
        PLAN,
        Request::Identify {
            digest: "gateway-probe".into(),
            candidates: vec![Candidate {
                id: "probe-device".into(),
                name: "Probe device".into(),
                digest: "gateway-probe".into(),
            }],
        },
        |reply: Reply<Option<gateway_plan::Caller>>| matches!(reply, Ok(Some(caller)) if caller.id == "probe-device" && caller.name == "Probe device"),
    )
}

pub(super) fn active(modules: &Modules) -> Option<Planner> {
    if modules.gateway_clients.load_error().is_some() {
        return None;
    }
    Planner::active(modules, Module::Gateway, false)
}

pub(crate) fn is_local_key(state: &ServerState, token: &str) -> bool {
    constant_time_eq(token.as_bytes(), state.backend.gateway_key.as_bytes())
}

pub(crate) fn owns_device_key(state: &ServerState, token: &str) -> bool {
    !is_local_key(state, token) && state.backend.modules.gateway_clients.holds(token)
}

pub(crate) fn identity(state: &ServerState, token: &str) -> Option<Caller> {
    let modules = &state.backend.modules;
    let planner = active(modules)?;
    if is_local_key(state, token) {
        Some(Caller {
            id: "shared".into(),
            name: String::new(),
            used_device_key: false,
        })
    } else {
        modules.gateway_clients.identify(token, &planner)
    }
}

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

pub(crate) struct GatewayClientsHandle {
    path: PathBuf,
    load_error: Option<FilesystemError>,
    clients: Mutex<Arc<Vec<Client>>>,
    writes: Mutex<()>,
    hooks: GatewayClientHooks,
}

impl GatewayClientsHandle {
    pub(crate) fn load_error(&self) -> Option<&'static str> {
        self.load_error.map(|_| "invalid_gateway_clients")
    }

    fn read_clients(
        mut reader: impl Read + Seek,
        path: &Path,
        vault: &emp_state::VaultStore,
    ) -> Result<Vec<Client>, crate::error::AppError> {
        let value = if emp_state::vault::has_vault_header(&mut reader)? {
            vault.read_encrypted_json(path)?
        } else {
            reader.rewind()?;
            let mut raw = Vec::new();
            reader.read_to_end(&mut raw)?;
            serde_json::from_slice(&raw).map_err(|_| FilesystemError::InvalidJson)?
        };
        serde_json::from_value(value).map_err(|_| FilesystemError::InvalidJson.into())
    }

    pub(crate) fn open(
        path: PathBuf,
        vault: &emp_state::VaultStore,
    ) -> Result<(Self, Option<bool>), crate::error::AppError> {
        fn load(
            path: &Path,
            vault: &emp_state::VaultStore,
        ) -> Result<Vec<Client>, crate::error::AppError> {
            use emp_state::filesystem::{OpenRegularError, open_regular};

            match open_regular(path) {
                Ok(Some((file, _))) => GatewayClientsHandle::read_clients(file, path, vault),
                Ok(None) => Ok(Vec::new()),
                Err(OpenRegularError::NotRegular) => {
                    Err(FilesystemError::ManagedFileNotRegular.into())
                }
                Err(OpenRegularError::Io(error)) => Err(error.into()),
            }
        }

        let (clients, load_error) = match load(&path, vault) {
            Ok(clients) => (clients, None),
            Err(crate::error::AppError::Filesystem(
                error @ (FilesystemError::ManagedFileNotRegular
                | FilesystemError::InvalidJson
                | FilesystemError::CredentialDecryptFailed
                | FilesystemError::CredentialFileTooLarge),
            )) => (Vec::new(), Some(error)),
            Err(error) => return Err(error),
        };
        let has_devices = load_error.is_none().then_some(!clients.is_empty());
        Ok((
            Self {
                path,
                load_error,
                clients: Mutex::new(Arc::new(clients)),
                writes: Mutex::default(),
                hooks: GatewayClientHooks::default(),
            },
            has_devices,
        ))
    }

    /// Core-held ownership: a registered device key never leaves EMP, whatever
    /// the module answers. A poisoned table counts as holding the key.
    pub(crate) fn holds(&self, key: &str) -> bool {
        if self.load_error.is_some() {
            return key.strip_prefix(DEVICE_KEY_PREFIX).is_some_and(|suffix| {
                suffix.len() == 2 * DEVICE_KEY_BYTES
                    && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
        }
        let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
        self.clients.lock().map_or(true, |clients| {
            clients.iter().any(|client| client.digest == digest)
        })
    }

    fn identify(&self, key: &str, planner: &Planner) -> Option<Caller> {
        let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
        let candidates = self
            .clients
            .lock()
            .ok()?
            .iter()
            .map(|client| Candidate {
                id: client.id.clone(),
                name: client.name.clone(),
                digest: client.digest.clone(),
            })
            .collect();
        self.hooks.before_identify();
        let caller: gateway_plan::Caller = call::<Option<_>>(
            planner,
            Request::Identify {
                digest: digest.clone(),
                candidates,
            },
        )
        .ok()??;
        self.clients
            .lock()
            .ok()?
            .iter()
            .any(|client| client.id == caller.id && client.digest == digest)
            .then_some(Caller {
                id: caller.id,
                name: caller.name,
                used_device_key: true,
            })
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

    pub(super) fn devices(&self) -> Vec<gateway_plan::Caller> {
        self.clients
            .lock()
            .expect("gateway clients")
            .iter()
            .map(|client| gateway_plan::Caller {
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
        planner: &Planner,
    ) -> io::Result<impl Serialize + use<>> {
        self.update(vault, |clients| {
            let mut updated = clients.to_vec();
            let index = if let Some(id) = replace {
                let plan: ReplacePlan = call(
                    planner,
                    Request::Replace {
                        id: id.into(),
                        device_ids: device_ids(clients),
                    },
                )?;
                plan.index
            } else {
                let plan: CreatePlan = call(planner, Request::Create { name: name.into() })?;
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
                "{DEVICE_KEY_PREFIX}{}",
                crate::util::random_hex(DEVICE_KEY_BYTES).map_err(io::Error::other)?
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
            Ok((updated, result))
        })
    }

    pub(super) fn remove(
        &self,
        id: &str,
        vault: &emp_state::VaultStore,
        planner: &Planner,
    ) -> io::Result<()> {
        self.update(vault, |clients| {
            let plan: RemovePlan = call(
                planner,
                Request::Remove {
                    id: id.into(),
                    device_ids: device_ids(clients),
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
            Ok((updated, ()))
        })
    }

    fn update<T>(
        &self,
        vault: &emp_state::VaultStore,
        plan: impl FnOnce(&[Client]) -> io::Result<(Vec<Client>, T)>,
    ) -> io::Result<T> {
        if let Some(error) = self.load_error() {
            return Err(io::Error::other(error));
        }
        let _write = self
            .writes
            .lock()
            .map_err(|_| io::Error::other("gateway clients"))?;
        let unavailable = |_| io::Error::other("gateway clients");
        let snapshot = self.clients.lock().map_err(unavailable)?.clone();
        let (updated, result) = plan(&snapshot)?;
        let mut clients = self.clients.lock().map_err(unavailable)?;
        assert!(Arc::ptr_eq(&snapshot, &clients));
        self.hooks.before_save();
        vault
            .write_encrypted_json(&self.path, &serde_json::to_value(&updated)?)
            .map_err(io::Error::other)?;
        *clients = Arc::new(updated);
        Ok(result)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn gate_next_identify_for_test(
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
    pub(crate) fn gate_next_save_for_test(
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
}

fn device_ids(clients: &[Client]) -> Vec<String> {
    clients.iter().map(|client| client.id.clone()).collect()
}

fn call<T: DeserializeOwned>(planner: &Planner, request: Request) -> io::Result<T> {
    planner
        .call(PLAN, request, |worker, request| {
            Ok(V2Handle::plan_gateway(worker, request))
        })
        .and_then(|reply: Reply<T>| reply)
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
    use crate::error::AppError;
    use emp_state::{FilesystemError, VaultStore};
    use std::fs;

    #[test]
    fn oversized_gateway_ciphertext_is_rejected_after_reading_only_its_header() {
        use std::io::{self, Cursor, Read, Seek, SeekFrom};

        struct HeaderOnly(Cursor<&'static [u8]>);

        impl Read for HeaderOnly {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                assert!(bytes.len() <= self.0.get_ref().len() - self.0.position() as usize);
                self.0.read(bytes)
            }
        }

        impl Seek for HeaderOnly {
            fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
                panic!("encrypted vault must use the bounded reader")
            }
        }

        let dir = emp_test_support::fixture_dir().unwrap();
        let vault = VaultStore::from_sources(None, &dir.path().join("master.key")).unwrap();
        let path = dir.path().join("gateway-clients.json");
        let magic = emp_state::vault::VAULT_MAGIC;
        fs::write(&path, magic).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(emp_state::MAX_ENCRYPTED_FILE_BYTES as u64 + 1)
            .unwrap();
        let result = super::GatewayClientsHandle::read_clients(
            HeaderOnly(Cursor::new(magic)),
            &path,
            &vault,
        );
        assert!(matches!(
            result,
            Err(AppError::Filesystem(
                FilesystemError::CredentialFileTooLarge
            ))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn saved_device_keys_use_credential_recovery_without_rotating_the_master_key() {
        use crate::startup_recovery::open_vault;
        use emp_state::filesystem::create_private_directory;
        use serde_json::json;

        let dir = emp_test_support::fixture_dir().unwrap();
        crate::tests::install_legacy_planners(dir.path(), &["gateway"]);
        let state = dir.path().join("state");
        create_private_directory(&state).unwrap();
        let path = state.join("gateway-clients.json");
        fs::write(&path, b"[]").unwrap();
        let config = json!({"providers": [], "accounts": []});
        let vault = open_vault(&config, &state, false).unwrap();
        let (clients, _) = super::super::GatewayClientsHandle::open(path.clone(), &vault).unwrap();
        let server = crate::lifecycle::ServerHandle::start_with_config(
            std::net::Ipv4Addr::LOCALHOST.into(),
            0,
            &dir.path().join("config.json"),
        )
        .unwrap();
        let saved = serde_json::to_value(
            clients
                .issue(
                    "Test PC",
                    None,
                    &vault,
                    &super::active(&server.state.backend.modules).unwrap(),
                )
                .unwrap(),
        )
        .unwrap();
        server.shutdown().unwrap();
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
        let (isolated, _) = super::super::GatewayClientsHandle::open(path.clone(), &wrong).unwrap();
        assert_eq!(isolated.load_error(), Some("invalid_gateway_clients"));
        let (restored, _) = super::super::GatewayClientsHandle::open(path, &vault).unwrap();
        assert_eq!(
            serde_json::to_value(restored.list()).unwrap()[0]["api_key"],
            saved["api_key"]
        );
    }
}
