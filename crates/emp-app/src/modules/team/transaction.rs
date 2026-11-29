use super::{Failure, Imported, Profile, Result, Session, Store, subscriptions, valid_identifier};
use crate::{
    app::ServerState,
    services::{
        catalog,
        configuration::{CommittedChange, after_commit},
    },
};
use emp_modules::team_host::{
    ClearSession, CommitReceipt, LoginState, SaveState, SharedCredentialChange,
    SharedCredentialsChange, SharedService, SyncCounts, VersionedProfile, joined_status,
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

impl Store {
    fn shared_authorization(&self) -> Option<[&Value; 6]> {
        let identity = &self.session.as_ref()?.identity;
        let member = &identity["member"];
        Some([
            &identity["native_usage"],
            &member["sync"],
            &member["publish"],
            &member["fast"],
            &member["ultrafast"],
            &member["role"],
        ])
    }

    fn revision(&self) -> String {
        revision((self, &self.device, self.recovery_required, self.sequence))
    }

    fn check_revision(&self, expected: &str) -> Result<()> {
        if self.revision() != expected {
            return Err(Failure(409, "workspace_profile_revision_conflict".into()));
        }
        Ok(())
    }

    fn check_session(&self, session: Option<&Session>) -> Result<()> {
        if self.recovery_required
            || session.is_some_and(|session| {
                self.session.as_ref().is_none_or(|current| {
                    session.identity["workspace"]["id"] != current.workspace()
                        || session.identity["member"]["id"] != current.member()
                        || session.base != current.base
                })
            })
        {
            return Err(Failure(403, "workspace_profile_scope_forbidden".into()));
        }
        Ok(())
    }

    fn check_size(&self) -> Result<()> {
        let bytes = serde_json::to_vec(self).expect("serializable Team profile");
        if !emp_state::VaultStore::encrypted_bytes_fit(bytes.len()) {
            return Err(Failure::unavailable());
        }
        Ok(())
    }

    pub(in crate::modules) fn scope(&self) -> Option<String> {
        self.session
            .as_ref()
            .filter(|_| !self.device.is_empty())
            .map(|session| session.scope(&self.device))
    }
}

fn revision(value: impl Serialize) -> String {
    let bytes = serde_json::to_vec(&value).expect("serializable Team state");
    format!("{:x}", Sha256::digest(bytes))
}

impl Profile {
    pub(in crate::modules) fn revision(&self) -> Option<String> {
        self.store.lock().ok()?.as_ref().map(Store::revision)
    }

    pub(in crate::modules) fn versioned(
        &self,
        state: &ServerState,
        scope_ref: impl FnOnce(Option<String>) -> Option<String>,
        device: &str,
    ) -> Result<VersionedProfile> {
        let config = state
            .backend
            .configuration
            .read()
            .map_err(|_| Failure::unavailable())?;
        let store = self.snapshot()?;
        Ok(VersionedProfile {
            revision: store.revision(),
            english: config["language"] == "en",
            config_revision: revision(&*config),
            profile: serde_json::to_value(&store).expect("serializable Team profile"),
            scope_ref: scope_ref(store.scope()),
            device: if store.device.is_empty() {
                device.into()
            } else {
                store.device
            },
            recovery_required: store.recovery_required,
        })
    }

    pub(in crate::modules) fn save(
        &self,
        state: &ServerState,
        request: SaveState,
        defer_publication: bool,
    ) -> Result<String> {
        let old = self.snapshot()?;
        old.check_revision(&request.expected_revision)?;
        let mut next: Store =
            serde_json::from_value(request.profile).map_err(|_| Failure::invalid())?;
        old.check_session(next.session.as_ref())?;
        next.device.clone_from(&old.device);
        if old.imported != next.imported
            || old.shared_authorization() != next.shared_authorization()
        {
            return Err(Failure(
                409,
                "workspace_shared_credentials_require_apply".into(),
            ));
        }
        next.sequence = old.sequence;
        next.invalidated_revision
            .clone_from(&old.invalidated_revision);
        if old != next {
            let publish =
                old.session
                    .as_ref()
                    .map(|session| (&session.identity["workspace"], &session.identity["member"]))
                    != next.session.as_ref().map(|session| {
                        (&session.identity["workspace"], &session.identity["member"])
                    });
            next.sequence += 1;
            next.invalidated_revision = None;
            let revision = next.revision();
            self.commit_session(state, next)?;
            if publish {
                if defer_publication {
                    catalog::request_publication(state);
                } else {
                    after_commit(state, CommittedChange::Team)
                        .map_err(|_| Failure::unavailable())?;
                }
            }
            return Ok(revision);
        }
        Ok(old.revision())
    }

    pub(in crate::modules) fn login(
        &self,
        state: &ServerState,
        request: LoginState,
        device: &str,
    ) -> Result<Value> {
        let mut store = self.snapshot()?;
        if store.invalidated_revision.as_deref() != Some(&request.expected_revision) {
            store.check_revision(&request.expected_revision)?;
        }
        let session: Session =
            serde_json::from_value(request.session).map_err(|_| Failure::invalid())?;
        if ![
            &session.identity["workspace"]["id"],
            &session.identity["member"]["id"],
        ]
        .into_iter()
        .all(|id| id.as_str().is_some_and(valid_identifier))
        {
            return Err(Failure(502, "invalid_workspace_identity".into()));
        }
        if store.device.is_empty() {
            store.device = device.into();
        }
        let receipt = joined_status(&session.base, session.identity.clone());
        store.recovery_required = false;
        store.session = Some(session);
        store.sequence += 1;
        store.invalidated_revision = None;
        self.commit_session(state, store)?;
        catalog::request_publication(state);
        Ok(receipt)
    }

    pub(in crate::modules) fn clear_session(
        &self,
        state: &ServerState,
        request: ClearSession,
        logout: bool,
    ) -> Result<Value> {
        let mut store = self.snapshot()?;
        if let Some(session) = store
            .session
            .as_ref()
            .filter(|session| session.token != request.token)
        {
            return Ok(if logout {
                joined_status(&session.base, session.identity.clone())
            } else {
                Value::Null
            });
        }
        if !logout && store.check_revision(&request.expected_revision).is_err() {
            return Ok(Value::Null);
        }
        if logout {
            store.check_revision(&request.expected_revision)?;
            self.purge_local(&state.backend.configuration, None)?;
        } else if store.session.take().is_some() {
            store.sequence += 1;
            store.invalidated_revision = Some(request.expected_revision);
            self.commit_session(state, store)?;
        } else {
            return Ok(Value::Null);
        }
        catalog::request_publication(state);
        Ok(if logout {
            json!({"joined":false,"recovery_required":false})
        } else {
            Value::Null
        })
    }

    fn commit_session(&self, state: &ServerState, store: Store) -> Result<()> {
        store.check_size()?;
        emp_state::with_file_transaction(|files| {
            self.write_transactional(&state.backend.configuration.vault, files, &store)
        })?;
        *self.store.lock().map_err(|_| Failure::unavailable())? = Some(store);
        if self.migration_restricted() {
            state.backend.lan_migration.cancel();
        }
        Ok(())
    }

    pub(in crate::modules) fn apply(
        &self,
        state: &ServerState,
        request: SharedCredentialsChange,
        defer_publication: bool,
    ) -> Result<CommitReceipt> {
        let settings = &state.backend.configuration;
        let mut config = settings.edit().map_err(|_| Failure::unavailable())?;
        if revision(&*config) != request.expected_config {
            return Err(Failure(409, "workspace_config_revision_conflict".into()));
        }
        let old = self.snapshot()?;
        old.check_revision(&request.expected_profile)?;
        let mut next = old.clone();
        next.session = serde_json::from_value(request.profile_update.session)
            .map_err(|_| Failure::invalid())?;
        old.check_session(next.session.as_ref())?;
        let session = old.session.as_ref().ok_or_else(Failure::signed_out)?;
        let workspace = session.workspace();
        let mut updated = config.clone();
        let cleanup_legacy = request.synchronize || !request.changes.is_empty();
        let legacy: BTreeMap<_, _> = old
            .imported
            .iter()
            .filter(|(_, record)| {
                cleanup_legacy && record.expires_at.is_none() && record.workspace == workspace
            })
            .map(|(id, record)| (id.clone(), record.clone()))
            .collect();
        let legacy_paths =
            super::remove_team_entries(&settings.config_path, &mut updated, &legacy, false)?;
        let imported = &mut next.imported;
        let native =
            crate::services::accounts::native_auth_document(&state.backend.codex.auth_path);
        let mut credentials = Vec::new();
        let mut seen = BTreeSet::new();
        let mut installed = 0;
        let mut skipped_native = 0;
        for change in request.changes {
            let share_ref = match &change {
                SharedCredentialChange::Upsert { share_ref, .. }
                | SharedCredentialChange::Revoke { share_ref } => share_ref,
            };
            if !valid_identifier(share_ref) || !seen.insert(share_ref.to_ascii_lowercase()) {
                return Err(Failure::invalid());
            }
            let id = format!("team-{share_ref}");
            let previous = old.imported.get(&id);
            match change {
                SharedCredentialChange::Revoke { .. } => {
                    subscriptions::check_share(
                        Some(previous.ok_or_else(Failure::invalid)?),
                        workspace,
                        share_ref,
                        None,
                    )?;
                    imported
                        .get_mut(&id)
                        .expect("record from original profile")
                        .available = false;
                }
                SharedCredentialChange::Upsert {
                    share_ref,
                    version,
                    owner,
                    payload,
                } => {
                    if version <= 0 || !payload.valid() {
                        return Err(Failure(502, "invalid_workspace_share".into()));
                    }
                    subscriptions::check_share(previous, workspace, &share_ref, None)?;
                    let previous = previous.filter(|record| record.expires_at.is_some());
                    subscriptions::check_share(previous, workspace, &share_ref, Some(version))?;
                    if updated["accounts"]
                        .as_array()
                        .expect("normalized accounts")
                        .iter()
                        .any(|account| {
                            account["id"].as_str().is_some_and(|account_id| {
                                account_id.eq_ignore_ascii_case(&id)
                                    && (account_id != id
                                        || account["workspace_shared"] != true
                                        || previous.is_none())
                            })
                        })
                    {
                        return Err(Failure(409, "workspace_share_collision".into()));
                    }
                    let share = SharedService {
                        id: share_ref,
                        version,
                        owner,
                        payload,
                    };
                    let auth = share
                        .payload
                        .subscription
                        .as_ref()
                        .expect("validated share");
                    let document = auth.auth_document();
                    let duplicates_native = native
                        .as_ref()
                        .is_some_and(|native| emp_state::same_account_auth(native, &document));
                    if duplicates_native {
                        skipped_native += 1;
                    } else if subscriptions::stage(
                        state,
                        &mut updated,
                        session,
                        &id,
                        previous,
                        &share,
                        &mut credentials,
                    )? {
                        installed += 1;
                    }
                    imported.insert(id, subscriptions::imported(workspace, &share)?);
                }
            }
        }
        imported.retain(|id, record| record.expires_at.is_some() || !legacy.contains_key(id));
        let retained_elsewhere =
            |record: &Imported| record.expires_at.is_none() && record.workspace != workspace;
        if next.session.is_none()
            && imported
                .values()
                .any(|record| record.available && !retained_elsewhere(record))
        {
            return Err(Failure(409, "workspace_profile_shares_mismatch".into()));
        }
        subscriptions::mark_expired_private(&settings.vault, &mut updated, workspace, imported);
        emp_state::config::preserve_service_route_names(&config, &mut updated);
        emp_state::config::validate_service_names(&config, &updated)
            .map_err(|_| Failure(409, "workspace_service_name_conflict".into()))?;
        let changed = old != next
            || *config != updated
            || !legacy_paths.is_empty()
            || !credentials.is_empty();
        if changed {
            next.sequence += 1;
            next.invalidated_revision = None;
        }
        let profile_revision = next.revision();
        if changed {
            next.check_size()?;
            self.apply_sync(
                &mut config,
                &updated,
                &legacy_paths,
                credentials,
                next,
                &state.backend.modules.registry.probes,
            )?;
        }
        let config_revision = revision(&*config);
        drop(config);
        if changed && self.migration_restricted() {
            state.backend.lan_migration.cancel();
        }
        Ok(CommitReceipt {
            sync: request.synchronize.then_some(SyncCounts {
                installed,
                skipped_native,
            }),
            config_revision,
            profile_revision,
            catalog_published: if defer_publication {
                catalog::request_publication(state);
                false
            } else if changed {
                after_commit(state, CommittedChange::Team).is_ok_and(|path| path.is_some())
            } else {
                crate::services::catalog::retry_catalog_publication(state).is_ok()
            },
        })
    }
}
