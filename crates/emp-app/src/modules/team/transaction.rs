use super::{Failure, Imported, Profile, Result, Session, Store, subscriptions, valid_identifier};
use crate::{
    app::ServerState,
    services::configuration::{CommittedChange, after_commit},
};
use emp_modules::team_host::{
    CommitReceipt, SaveState, SharedCredentialChange, SharedCredentialsChange, SharedService,
    VersionedProfile,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

fn revision(value: impl Serialize) -> String {
    let bytes = serde_json::to_vec(&value).expect("serializable Team state");
    format!("{:x}", Sha256::digest(bytes))
}

impl Store {
    fn revision(&self) -> String {
        revision((self, &self.device, self.recovery_required))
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

    pub(in crate::modules) fn scope(&self) -> Option<String> {
        self.session
            .as_ref()
            .filter(|_| !self.device.is_empty())
            .map(|session| session.scope(&self.device))
    }
}

impl Profile {
    pub(in crate::modules) fn versioned(
        &self,
        state: &ServerState,
        scope_ref: Option<String>,
    ) -> Result<VersionedProfile> {
        let config = state
            .backend
            .configuration
            .read()
            .map_err(|_| Failure::unavailable())?;
        let store = self.snapshot()?;
        Ok(VersionedProfile {
            revision: store.revision(),
            config_revision: revision(&*config),
            profile: serde_json::to_value(&store).expect("serializable Team profile"),
            device: store.device,
            recovery_required: store.recovery_required,
            scope_ref,
        })
    }

    pub(in crate::modules) fn save(
        &self,
        state: &ServerState,
        request: SaveState,
    ) -> Result<String> {
        let old = self.snapshot()?;
        old.check_revision(&request.expected_revision)?;
        let mut next: Store =
            serde_json::from_value(request.profile).map_err(|_| Failure::invalid())?;
        old.check_session(next.session.as_ref())?;
        next.device.clone_from(&old.device);
        if old.imported != next.imported
            || (old.session != next.session
                && (!old.imported.is_empty() || !self.configured_shares.is_empty()))
        {
            return Err(Failure(
                409,
                "workspace_shared_credentials_require_apply".into(),
            ));
        }
        let revision = next.revision();
        if old != next {
            emp_state::with_file_transaction(|files| {
                self.write_transactional(&state.backend.configuration.vault, files, &next)
            })?;
            *self.store.lock().map_err(|_| Failure::unavailable())? = Some(next);
            if self.migration_restricted() {
                state.backend.lan_migration.cancel();
            }
        }
        Ok(revision)
    }

    pub(in crate::modules) fn apply(
        &self,
        state: &ServerState,
        request: SharedCredentialsChange,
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
        let legacy_paths = super::remove_team_entries(state, &mut updated, &old.imported, false)?;
        let imported = &mut next.imported;
        imported.retain(|_, record| record.expires_at.is_some());
        let native =
            crate::services::accounts::native_auth_document(&state.backend.codex.auth_path);
        let mut credentials = Vec::new();
        let mut seen = BTreeSet::new();
        for change in request.changes {
            let share_ref = match &change {
                SharedCredentialChange::Upsert { share_ref, .. }
                | SharedCredentialChange::Revoke { share_ref } => share_ref,
            };
            if !valid_identifier(share_ref) || !seen.insert(share_ref.to_ascii_lowercase()) {
                return Err(Failure::invalid());
            }
            let id = format!("team-{share_ref}");
            let previous = imported.get(&id);
            if previous
                .is_some_and(|record| record.workspace != workspace || record.share != *share_ref)
            {
                return Err(Failure(409, "workspace_share_collision".into()));
            }
            match change {
                SharedCredentialChange::Revoke { .. } => {
                    imported
                        .get_mut(&id)
                        .ok_or_else(Failure::invalid)?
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
                    if previous.is_some_and(|record| record.version > version) {
                        return Err(Failure(409, "workspace_share_version_conflict".into()));
                    }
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
                    if !duplicates_native {
                        subscriptions::stage(
                            state,
                            &mut updated,
                            session,
                            &id,
                            previous,
                            &share,
                            &mut credentials,
                        )?;
                    }
                    imported.insert(
                        id,
                        Imported {
                            workspace: workspace.to_owned(),
                            share: share.id,
                            version,
                            available: true,
                            expires_at: Some(auth.expires_at),
                            account_identity: Some(emp_state::accounts::account_auth_identity(
                                &document,
                            )),
                        },
                    );
                }
            }
        }
        if next.session.is_none() && imported.values().any(|record| record.available) {
            return Err(Failure(409, "workspace_profile_shares_mismatch".into()));
        }
        let active_identities = imported
            .values()
            .filter(|record| {
                record.workspace == workspace
                    && record.available
                    && record
                        .expires_at
                        .is_some_and(|expiry| expiry > crate::util::system_now() as i64)
            })
            .filter_map(|record| record.account_identity.as_deref())
            .collect();
        subscriptions::mark_expired_private(&settings.vault, &mut updated, &active_identities);
        emp_state::config::preserve_service_route_names(&config, &mut updated);
        emp_state::config::validate_service_names(&config, &updated)
            .map_err(|_| Failure(409, "workspace_service_name_conflict".into()))?;
        let profile_revision = next.revision();
        let changed = old != next
            || *config != updated
            || !legacy_paths.is_empty()
            || !credentials.is_empty();
        if changed {
            self.apply_sync(
                &mut config,
                &updated,
                &legacy_paths,
                credentials,
                &settings.vault,
                next,
            )?;
        }
        let config_revision = revision(&*config);
        drop(config);
        if changed && self.migration_restricted() {
            state.backend.lan_migration.cancel();
        }
        Ok(CommitReceipt {
            config_revision,
            profile_revision,
            catalog_published: !changed || after_commit(state, CommittedChange::Team).is_ok(),
        })
    }
}
