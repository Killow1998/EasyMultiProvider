use super::fields::{conflict_names, relation, set_states, states, validate_value};
use super::files::{absolute, atomic_write};
use super::storage::random_hex;
use super::{
    FieldState, IMAGE_MCP_FIELD, IntegrationError, IntegrationResult, IntegrationStatus,
    LeaseRecord, REALTIME_SIDEBAND_FIELD,
};
use emp_state::IntegrationFileLock;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone)]
pub struct IntegrationManager {
    pub(super) config_path: PathBuf,
    home_source: Option<PathBuf>,
    pub(super) lease_path: PathBuf,
    pub(super) lock_path: PathBuf,
    pub instance_id: String,
    pub(super) lock_timeout: Duration,
}

impl IntegrationManager {
    pub fn new(
        config_path: impl Into<PathBuf>,
        lease_path: impl Into<PathBuf>,
        instance_id: Option<String>,
    ) -> Result<Self, IntegrationError> {
        let config_path = config_path.into();
        let lease_path = lease_path.into();
        if absolute(&config_path)? == absolute(&lease_path)? {
            return Err(IntegrationError("config and lease paths must differ"));
        }
        Ok(Self {
            config_path,
            home_source: None,
            lock_path: PathBuf::from(format!("{}.lock", lease_path.display())),
            lease_path,
            instance_id: instance_id.unwrap_or_else(|| format!("instance-{}", random_hex(16))),
            lock_timeout: Duration::from_secs(5),
        })
    }

    pub fn with_lock_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.lock_path = path.into();
        self
    }

    pub fn with_home_source(mut self, home: &Path) -> Self {
        self.home_source = Some(home.to_owned());
        self
    }

    pub fn home_is_current(&self) -> bool {
        self.home_source.as_deref().is_none_or(|source| {
            source.is_dir()
                && self.config_path.parent()
                    == Some(emp_state::config::resolve_user_path(source).as_path())
        })
    }

    pub fn pinned_home_available(&self) -> bool {
        self.home_source.is_none()
            || self.config_path.parent().is_some_and(|home| {
                home.is_dir() && emp_state::config::resolve_user_path(home) == home
            })
    }

    /// Set the lock-acquisition wait timeout without changing lock ownership.
    pub fn with_lock_timeout(mut self, timeout: Duration) -> Self {
        self.lock_timeout = timeout;
        self
    }

    pub fn operation_lock(&self) -> Result<IntegrationFileLock, IntegrationError> {
        if !self.home_is_current() {
            return Err(IntegrationError("Codex home changed; restart EMP"));
        }
        self.restore_lock()
    }

    pub fn restore_lock(&self) -> Result<IntegrationFileLock, IntegrationError> {
        if !self.pinned_home_available() {
            return Err(IntegrationError("Codex home is unavailable"));
        }
        IntegrationFileLock::acquire(
            &self.lease_path.with_file_name("operation.lock"),
            self.lock_timeout,
            Duration::from_millis(20),
        )
        .map_err(|_| IntegrationError("unable to acquire integration operation lock"))
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn uses_file_credentials(&self) -> Result<bool, IntegrationError> {
        let (source, _) = self.read_config()?;
        let document = source
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| IntegrationError("Codex configuration is invalid"))?;
        Ok(document
            .get("cli_auth_credentials_store")
            .is_none_or(|store| store.as_str() == Some("file")))
    }

    pub fn lease_path(&self) -> &Path {
        &self.lease_path
    }

    pub fn status(&self) -> Result<IntegrationStatus, IntegrationError> {
        self.assert_safe_paths()?;
        let _lock = self.lock()?;
        let (document, exists) = self.read_config()?;
        let fields = states(&document)?;
        let lease = self.read_lease(&fields)?;
        let Some(lease) = lease else {
            return Ok(IntegrationStatus {
                state: "native".to_owned(),
                relation: "unleased".to_owned(),
                config_path: self.config_path.clone(),
                config_exists: exists,
                fields,
                lease: None,
                same_instance: false,
                conflicts: Vec::new(),
            });
        };
        let relation = relation(&fields, &lease);
        let mut conflicts = Vec::new();
        if relation == "other" {
            conflicts.push("lease_state_mismatch".to_owned());
            conflicts.extend(conflict_names(&fields, &lease));
            conflicts.sort();
            conflicts.dedup();
        }
        Ok(IntegrationStatus {
            state: if conflicts.is_empty() {
                lease.status.clone()
            } else {
                "conflict".to_owned()
            },
            relation,
            config_path: self.config_path.clone(),
            config_exists: exists,
            same_instance: lease.instance_id == self.instance_id,
            fields,
            lease: Some(lease),
            conflicts,
        })
    }

    pub fn enable(
        &self,
        base_url: &str,
        catalog: Option<&str>,
        service_ready: bool,
    ) -> Result<IntegrationResult, IntegrationError> {
        self.enable_with_options(base_url, catalog, service_ready, None, None)
    }

    pub fn enable_with_options(
        &self,
        base_url: &str,
        catalog: Option<&str>,
        service_ready: bool,
        realtime_sideband_base_url: Option<&str>,
        image_mcp: Option<&super::ImageMcpConfig>,
    ) -> Result<IntegrationResult, IntegrationError> {
        if !service_ready {
            return Err(IntegrationError(
                "EMP service must be listening and accepting requests",
            ));
        }
        validate_value(base_url)?;
        if let Some(catalog) = catalog {
            validate_value(catalog)?;
        }
        if let Some(sideband_url) = realtime_sideband_base_url {
            validate_value(sideband_url)?;
        }
        self.assert_safe_paths()?;
        let _lock = self.lock()?;
        let (mut document, existed) = self.read_config()?;
        let current = states(&document)?;
        let pending = self.read_lease(&current)?;
        let original = match &pending {
            Some(lease) if lease.status != "restored" => lease
                .fields
                .iter()
                .map(|(name, field)| (name.clone(), field.original.clone()))
                .collect(),
            _ => current.clone(),
        };
        let desired = BTreeMap::from([
            ("openai_base_url".to_owned(), FieldState::value(base_url)),
            (
                "model_catalog_json".to_owned(),
                catalog.map_or_else(FieldState::absent, FieldState::value),
            ),
            (
                REALTIME_SIDEBAND_FIELD.to_owned(),
                realtime_sideband_base_url.map_or_else(
                    || current[REALTIME_SIDEBAND_FIELD].clone(),
                    FieldState::value,
                ),
            ),
            (
                IMAGE_MCP_FIELD.to_owned(),
                image_mcp.map_or_else(
                    || original[IMAGE_MCP_FIELD].clone(),
                    |settings| super::image_mcp::definition(base_url, settings),
                ),
            ),
        ]);
        document = set_states(document, &desired)?;
        let desired = states(&document)?;
        let mut config_existed = existed;
        if let Some(mut lease) = pending
            && lease.status != "restored"
        {
            let relation = relation(&current, &lease);
            if matches!(relation.as_str(), "other" | "mixed") {
                let conflicts = conflict_names(&current, &lease);
                return Ok(result(
                    "conflict",
                    "conflict",
                    &relation,
                    current,
                    Some(lease),
                    conflicts,
                ));
            }
            if relation == "applied" {
                if desired
                    .iter()
                    .any(|(name, value)| name != IMAGE_MCP_FIELD && value != &current[name])
                {
                    return Ok(result(
                        "conflict",
                        "conflict",
                        &relation,
                        current,
                        Some(lease),
                        vec!["active_lease".to_owned()],
                    ));
                }
                if desired == current {
                    lease = self.transition(lease, "active", true)?;
                    self.write_lease(&lease)?;
                    return Ok(result(
                        "re_adopted",
                        "active",
                        "applied",
                        desired,
                        Some(lease),
                        Vec::new(),
                    ));
                }
                config_existed = lease.config_existed;
            } else {
                lease = self.transition(lease, "restored", false)?;
                self.write_lease(&lease)?;
            }
        }
        let mut lease = self.make_lease(&original, &desired, config_existed, "prepared")?;
        self.write_lease(&lease)?;
        atomic_write(&self.config_path, document.as_bytes())?;
        let (verified, _) = self.read_config()?;
        let verified = states(&verified)?;
        if verified != desired {
            return Ok(result(
                "conflict",
                "conflict",
                &relation(&verified, &lease),
                verified.clone(),
                Some(lease.clone()),
                conflict_names(&verified, &lease),
            ));
        }
        lease = self.transition(lease, "active", false)?;
        self.write_lease(&lease)?;
        Ok(result(
            "enabled",
            "active",
            "applied",
            desired,
            Some(lease),
            Vec::new(),
        ))
    }

    pub fn restore(&self) -> Result<IntegrationResult, IntegrationError> {
        self.restore_inner(false)
    }

    /// Restore only unchanged overrides owned by this instance;
    /// retain and report externally edited fields as conflicts.
    pub fn restore_owned_fields(&self) -> Result<IntegrationResult, IntegrationError> {
        self.restore_inner(true)
    }

    fn restore_inner(
        &self,
        owned_fields_only: bool,
    ) -> Result<IntegrationResult, IntegrationError> {
        self.assert_safe_paths()?;
        let _lock = self.lock()?;
        let (mut document, exists) = self.read_config()?;
        let current = states(&document)?;
        let Some(mut lease) = self.read_lease(&current)? else {
            return Ok(result(
                "noop",
                "native",
                "unleased",
                current,
                None,
                Vec::new(),
            ));
        };
        if owned_fields_only && lease.instance_id != self.instance_id {
            return Err(IntegrationError(
                "integration lease belongs to another instance",
            ));
        }
        let current_relation = relation(&current, &lease);
        if lease.status == "restored" {
            return Ok(result(
                "noop",
                "restored",
                &current_relation,
                current,
                Some(lease),
                Vec::new(),
            ));
        }
        if current_relation == "other" && !owned_fields_only {
            let conflicts = conflict_names(&current, &lease);
            return Ok(result(
                "conflict",
                "conflict",
                &current_relation,
                current,
                Some(lease),
                conflicts,
            ));
        }
        lease = self.transition(lease, "restoring", false)?;
        self.write_lease(&lease)?;
        let original = lease
            .fields
            .iter()
            .map(|(name, recovery)| (name.clone(), recovery.original.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut desired = original.clone();
        if owned_fields_only {
            for (name, field) in &current {
                if *field != lease.fields[name].applied && *field != lease.fields[name].original {
                    desired.insert(name.clone(), field.clone());
                }
            }
        }
        document = set_states(document, &desired)?;
        if !lease.config_existed && document.trim().is_empty() {
            match fs::remove_file(&self.config_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(IntegrationError("unable to restore Codex TOML config")),
            }
        } else if exists || !document.is_empty() {
            atomic_write(&self.config_path, document.as_bytes())?;
        }
        let verified = self.read_config()?.0;
        let verified = states(&verified)?;
        if verified != original {
            let conflicts = conflict_names(&verified, &lease);
            return Ok(result(
                "conflict",
                "conflict",
                &relation(&verified, &lease),
                verified,
                Some(lease),
                conflicts,
            ));
        }
        lease = self.transition(lease, "restored", false)?;
        self.write_lease(&lease)?;
        Ok(result(
            "restored",
            "restored",
            "original",
            original,
            Some(lease),
            Vec::new(),
        ))
    }

    pub fn recover(
        &self,
        re_adopt: bool,
        service_ready: bool,
    ) -> Result<IntegrationResult, IntegrationError> {
        if !re_adopt {
            return self.restore();
        }
        if !service_ready {
            return Err(IntegrationError(
                "EMP service must be listening and accepting requests",
            ));
        }
        let status = self.status()?;
        let Some(lease) = status.lease else {
            return Ok(result(
                "noop",
                "native",
                "unleased",
                status.fields,
                None,
                Vec::new(),
            ));
        };
        if status.state == "conflict" || status.relation == "mixed" {
            return Ok(result(
                "conflict",
                "conflict",
                &status.relation,
                status.fields,
                Some(lease),
                status.conflicts,
            ));
        }
        if status.relation == "original" {
            return self.restore();
        }
        let _lock = self.lock()?;
        let adopted = self.transition(lease, "active", true)?;
        self.write_lease(&adopted)?;
        Ok(result(
            "re_adopted",
            "active",
            "applied",
            status.fields,
            Some(adopted),
            Vec::new(),
        ))
    }
}

fn result(
    action: &str,
    state: &str,
    relation: &str,
    fields: BTreeMap<String, FieldState>,
    lease: Option<LeaseRecord>,
    conflicts: Vec<String>,
) -> IntegrationResult {
    IntegrationResult {
        action: action.to_owned(),
        state: state.to_owned(),
        relation: relation.to_owned(),
        fields,
        lease,
        conflicts,
    }
}
