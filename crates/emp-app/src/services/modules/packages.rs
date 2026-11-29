use crate::modules::{legacy_runtime, registry::Protocol};
use emp_modules::Module;
use emp_updater::{manager::UpdateManager, release::module_version as module_version_rank};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[derive(Clone, PartialEq, Default, Deserialize, Serialize)]
pub(crate) struct Install {
    versions: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    module_versions: BTreeMap<String, Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) artifact: Option<Artifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) previous: Option<Artifact>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    by_host_api: BTreeMap<String, Artifacts>,
    pub(crate) enabled: bool,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
pub(super) struct Artifacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) artifact: Option<Artifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) previous: Option<Artifact>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
pub(crate) struct Artifact {
    pub(crate) digest: String,
    pub(crate) version: String,
}

#[derive(Clone, Copy)]
pub(super) struct Candidate<'a> {
    pub(super) protocol: Protocol,
    pub(super) digest: &'a str,
    pub(super) version: &'a str,
    pub(super) previous: bool,
}

impl Install {
    pub(super) fn enabled() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    pub(super) fn version<'a>(&'a self, active: Option<&'a Artifact>) -> Option<&'a str> {
        active
            .or(self.artifact.as_ref())
            .map(|artifact| artifact.version.as_str())
            .or_else(|| {
                let (version, _) = self
                    .versions
                    .get_key_value(crate::VERSION)
                    .or_else(|| self.versions.last_key_value())?;
                Some(
                    self.module_versions
                        .get(version)
                        .and_then(Option::as_deref)
                        .unwrap_or(version),
                )
            })
    }

    pub(super) fn selected_version(&self) -> Option<&str> {
        self.artifact
            .as_ref()
            .map(|artifact| artifact.version.as_str())
            .or_else(|| {
                self.module_versions
                    .get(crate::VERSION)
                    .and_then(Option::as_deref)
            })
    }

    pub(super) fn selected_digest(&self) -> Option<&str> {
        self.artifact
            .as_ref()
            .map(|artifact| artifact.digest.as_str())
            .or_else(|| self.versions.get(crate::VERSION).map(String::as_str))
    }

    pub(super) fn set_v3(&mut self, artifact: Artifact, serving: Option<Artifact>) {
        let slot = self.by_host_api.entry("3".into()).or_insert(Artifacts {
            artifact: None,
            previous: None,
        });
        if slot.artifact.as_ref() != Some(&artifact) {
            slot.previous = serving.or_else(|| slot.artifact.take());
            slot.artifact = Some(artifact);
        }
    }

    pub(crate) fn has_v3(&self) -> bool {
        !self.candidates(true, false, false).is_empty()
    }

    pub(super) fn candidates(
        &self,
        api3: bool,
        api2: bool,
        previous_api2: bool,
    ) -> Vec<Candidate<'_>> {
        let mut candidates = Vec::<Candidate<'_>>::new();
        let mut add = |protocol, digest, version, previous| {
            if !candidates
                .iter()
                .any(|candidate| candidate.digest == digest)
            {
                candidates.push(Candidate {
                    protocol,
                    digest,
                    version,
                    previous,
                });
            }
        };
        if api3 && let Some(artifacts) = self.by_host_api.get("3") {
            for (artifact, previous) in [(&artifacts.artifact, false), (&artifacts.previous, true)]
            {
                if let Some(artifact) = artifact {
                    add(Protocol::V3, &artifact.digest, &artifact.version, previous);
                }
            }
        }
        if api2 {
            if let Some(digest) = self.selected_digest() {
                add(
                    Protocol::V2,
                    digest,
                    self.selected_version().unwrap_or(crate::VERSION),
                    false,
                );
            }
            if previous_api2 && let Some(artifact) = &self.previous {
                add(Protocol::V2, &artifact.digest, &artifact.version, true);
            }
        }
        candidates
    }

    fn retains(&self, digest: &str) -> bool {
        self.candidates(false, true, true)
            .iter()
            .any(|candidate| candidate.digest == digest)
            || self.versions.values().any(|value| value == digest)
            || self.by_host_api.values().any(|artifacts| {
                [&artifacts.artifact, &artifacts.previous]
                    .into_iter()
                    .flatten()
                    .any(|artifact| artifact.digest == digest)
            })
    }
}

const BUNDLED_ARTIFACTS: &[(Module, &[u8], &str)] =
    include!(concat!(env!("OUT_DIR"), "/module-transition.rs"));

pub(super) fn bundled_intact() -> Result<(), &'static str> {
    if BUNDLED_ARTIFACTS.len() != 3
        || BUNDLED_ARTIFACTS
            .iter()
            .any(|&(_, bytes, digest)| format!("{:x}", Sha256::digest(bytes)) != digest)
    {
        return Err("legacy_module_transition_missing");
    }
    Ok(())
}

pub(crate) type Installs = BTreeMap<Module, Install>;

impl Artifact {
    pub(super) fn verified_version(
        mut self,
        version: String,
        minimum: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let rank = module_version_rank(&version).ok_or("incompatible_module")?;
        if !self.version.is_empty() && module_version_rank(&self.version) != Some(rank) {
            return Err("incompatible_module".into());
        }
        if minimum
            .and_then(module_version_rank)
            .is_some_and(|installed| installed > rank)
        {
            return Ok(None);
        }
        self.version = version;
        Ok(Some(self))
    }
}

fn is_artifact_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) struct Packages {
    root: PathBuf,
}

impl Packages {
    pub(super) fn settings_path(&self) -> PathBuf {
        self.root.join("modules.json")
    }

    pub(super) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub(super) fn v3_state_dir(&self, id: &str) -> Result<PathBuf, &'static str> {
        let directory = if id == Module::Aero.id() {
            self.root
                .ancestors()
                .nth(2)
                .ok_or("module_directory_unavailable")?
                .join("aero")
        } else {
            self.root.join("api3").join(id)
        };
        for path in directory
            .ancestors()
            .take(if id == Module::Aero.id() { 1 } else { 2 })
            .chain(std::iter::once(self.root.as_path()))
        {
            match path.symlink_metadata() {
                Ok(metadata) if metadata.is_dir() =>
                {
                    #[cfg(windows)]
                    if std::os::windows::fs::MetadataExt::file_attributes(&metadata) & 0x400 != 0 {
                        return Err("module_directory_unavailable");
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                _ => return Err("module_directory_unavailable"),
            }
        }
        Ok(directory)
    }

    pub(super) fn activate_state_dir(&self, path: &Path) -> Result<(), &'static str> {
        let relative = path.strip_prefix(&self.root).unwrap_or(Path::new(""));
        emp_state::filesystem::create_private_subdirectories(&self.root, relative)
            .and_then(|directory| {
                if directory != path {
                    emp_state::filesystem::create_private_directory(path)?;
                }
                Ok(())
            })
            .map_err(|_| "module_directory_unavailable")
    }

    pub(super) fn load(&self) -> Result<Option<Installs>, &'static str> {
        match fs::read(self.settings_path()) {
            Ok(raw) => serde_json::from_slice(&raw)
                .map(Some)
                .map_err(|_| "invalid_module_settings"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err("module_directory_unavailable"),
        }
    }

    pub(super) fn bundled_transition(
        &self,
        config: &serde_json::Value,
        has_gateway_devices: Option<bool>,
        saved: &mut Installs,
    ) -> Result<(), String> {
        bundled_intact()?;
        emp_state::filesystem::create_private_directory(&self.root)
            .map_err(|_| "module_directory_unavailable")?;
        for &(module, _, _) in BUNDLED_ARTIFACTS {
            let configured = match module {
                Module::Decision => {
                    config["decision_provider"]
                        .as_str()
                        .is_some_and(|provider| !provider.is_empty())
                        || config["providers"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|provider| provider.get("decision_api").is_some())
                }
                Module::Gateway => has_gateway_devices.unwrap_or(true),
                Module::Aggregate => config["model_groups"]
                    .as_array()
                    .is_some_and(|groups| !groups.is_empty()),
                Module::Team | Module::Aero => false,
            };
            if configured && !saved.get(&module).is_some_and(Install::has_v3) {
                saved.entry(module).or_default().enabled = true;
            }
        }
        Ok(())
    }

    pub(super) fn bundled_fallback(
        &self,
        module: Module,
        install: &Install,
    ) -> Result<Option<Install>, &'static str> {
        let Some(&(_, bytes, digest)) = BUNDLED_ARTIFACTS.iter().find(|&&(id, _, _)| id == module)
        else {
            return Ok(None);
        };
        if self.verified_path(module.id(), digest).is_err() {
            let path = self.root.join(Self::filename(module.id(), digest));
            emp_state::filesystem::atomic_write_private_state(&path, bytes)
                .map_err(|_| "module_directory_unavailable")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                    .map_err(|_| "module_directory_unavailable")?;
            }
        }
        let mut install = install.clone();
        install
            .versions
            .insert(crate::VERSION.into(), digest.into());
        install.artifact = Some(Artifact {
            digest: digest.into(),
            version: module.version().into(),
        });
        Ok(Some(install))
    }

    pub(super) fn remove_unused(
        &self,
        module: Module,
        install: Option<&Install>,
    ) -> Result<(), &'static str> {
        let prefix = format!("{}-", module.id());
        let entries = fs::read_dir(&self.root).map_err(|_| "module_directory_unavailable")?;
        for entry in entries {
            let entry = entry.map_err(|_| "module_directory_unavailable")?;
            if entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .and_then(|name| name.strip_suffix(std::env::consts::EXE_SUFFIX))
                .is_some_and(|digest| {
                    is_artifact_digest(digest)
                        && !install.is_some_and(|policy| policy.retains(digest))
                })
            {
                fs::remove_file(entry.path()).map_err(|_| "module_directory_unavailable")?;
            }
        }
        Ok(())
    }

    pub(super) fn save(&self, installs: &Installs) -> Result<(), &'static str> {
        let raw = serde_json::to_vec(installs).expect("module settings serialize");
        emp_state::filesystem::atomic_write_private_state(&self.settings_path(), &raw)
            .map_err(|_| "module_directory_unavailable")
    }

    pub(super) fn download(
        &self,
        module: Module,
        version: &str,
        updater: &UpdateManager,
        minimum: Option<&str>,
        expected_revision: Option<&str>,
    ) -> Result<Option<Artifact>, String> {
        let artifact = self.stage(module, version, updater, expected_revision)?;
        let path = self.verified_path(module.id(), &artifact.digest)?;
        let reported = legacy_runtime(module.id()).probe_version(&path)?;
        artifact.verified_version(reported, minimum)
    }

    pub(super) fn stage(
        &self,
        module: Module,
        version: &str,
        updater: &UpdateManager,
        expected_revision: Option<&str>,
    ) -> Result<Artifact, String> {
        emp_state::filesystem::create_private_directory(&self.root)
            .map_err(|_| "module_directory_unavailable")?;
        let temporary =
            tempfile::tempdir_in(&self.root).map_err(|_| "module_directory_unavailable")?;
        let downloaded = temporary
            .path()
            .join(format!("module{}", std::env::consts::EXE_SUFFIX));
        let (digest, release_version) = updater
            .download_official_module(
                &legacy_runtime(module.id()).release_channel(),
                version,
                &module.asset(),
                &downloaded,
                expected_revision,
            )
            .map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&downloaded, fs::Permissions::from_mode(0o700))
                .map_err(|_| "module_directory_unavailable")?;
        }
        if self.verified_path(module.id(), &digest).is_err() {
            let path = self.root.join(Self::filename(module.id(), &digest));
            if path.exists() {
                fs::remove_file(&path).map_err(|_| "module_directory_unavailable")?;
            }
            fs::rename(downloaded, path).map_err(|_| "module_directory_unavailable")?;
        }
        Ok(Artifact {
            digest,
            version: release_version.unwrap_or_default(),
        })
    }

    fn filename(id: &str, digest: &str) -> String {
        format!("{id}-{digest}{}", std::env::consts::EXE_SUFFIX)
    }

    pub(super) fn verified_path(&self, id: &str, digest: &str) -> Result<PathBuf, &'static str> {
        if !is_artifact_digest(digest) {
            return Err("module_checksum_failed");
        }
        let path = self.root.join(Self::filename(id, digest));
        let metadata = path
            .symlink_metadata()
            .map_err(|_| "module_not_installed")?;
        if !metadata.is_file() {
            return Err("module_not_installed");
        }
        let mut hash = Sha256::new();
        let mut file = File::open(&path).map_err(|_| "module_not_installed")?;
        std::io::copy(&mut file, &mut hash).map_err(|_| "module_checksum_failed")?;
        if format!("{:x}", hash.finalize()) != digest {
            return Err("module_checksum_failed");
        }
        Ok(path)
    }
}
