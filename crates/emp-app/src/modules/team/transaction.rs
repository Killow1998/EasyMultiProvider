use super::{Failure, Imported, Profile, Result, Session, Store, subscriptions, valid_identifier};
use crate::{
    app::ServerState,
    services::{
        catalog,
        configuration::{CommittedChange, after_commit},
    },
};
use emp_modules::team_host::{
    ClearSession, CommitReceipt, LoginState, ProfileUpdate, SaveState, SharedCredentialChange,
    SharedCredentialsChange, SharedService, SyncCounts, VersionedProfile, joined_status,
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

impl Store {
    fn revoked_shares(&self, session: &Session) -> Vec<String> {
        let Some(grants) = session.identity["native_usage"]
            .as_array()
            .filter(|grants| {
                session.identity["member"]["sync"] == true
                    && grants.iter().all(|grant| {
                        grant["share"].as_str().is_some_and(valid_identifier)
                            && (grant["account_identity"].is_null()
                                || grant["account_identity"].is_string())
                    })
            })
        else {
            return Vec::new();
        };
        self.imported
            .iter()
            .filter(|(_, record)| {
                record.workspace == session.workspace()
                    && record.expires_at.is_some()
                    && (record.available || record.local_account.is_some())
                    && !grants.iter().any(|grant| {
                        grant["share"] == record.share
                            && (grant["account_identity"].is_null()
                                || grant["account_identity"].as_str()
                                    == record.account_identity.as_deref())
                    })
            })
            .map(|(source, _)| source.clone())
            .collect()
    }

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

    pub(in crate::modules) fn revision(&self) -> String {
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

fn service_revision(config: &Value) -> String {
    let accounts = config["accounts"].as_array().expect("normalized accounts");
    let providers = config["providers"]
        .as_array()
        .expect("normalized providers");
    let accounts: Vec<_> = accounts
        .iter()
        .map(|row| {
            [
                &row["id"],
                &row["name"],
                &row["prefix"],
                &row["auth_file"],
                &row["credential_source"],
                &row["workspace_shared"],
            ]
        })
        .collect();
    let providers: Vec<_> = providers
        .iter()
        .map(|row| [&row["id"], &row["name"], &row["api_key_file"]])
        .collect();
    revision((&config["account_store_path"], accounts, providers))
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
            supports_expire: true,
            english: config["language"] == "en",
            config_revision: service_revision(&config),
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
            || next
                .session
                .as_ref()
                .is_some_and(|session| !old.revoked_shares(session).is_empty())
        {
            return Err(Failure(
                409,
                "workspace_shared_credentials_require_apply".into(),
            ));
        }
        next.sign_in_required = old.sign_in_required;
        next.deferred_native.clone_from(&old.deferred_native);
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
        store.start_login(session);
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
        } else if store.session.is_some() {
            store.expire_login(state);
            store.sequence += 1;
            store.invalidated_revision = Some(request.expected_revision);
            self.commit_session(state, store)?;
            self.notify_expiry(state);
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
        self.commit_changes(state, request, defer_publication, false)
    }

    pub(in crate::modules) fn apply_legacy(
        &self,
        state: &ServerState,
        old: &Store,
        session: Session,
        changes: Vec<SharedCredentialChange>,
        synchronize: bool,
    ) -> Result<CommitReceipt> {
        let expected_config = service_revision(
            &*state
                .backend
                .configuration
                .read()
                .map_err(|_| Failure::unavailable())?,
        );
        self.commit_changes(
            state,
            SharedCredentialsChange {
                expected_config,
                expected_profile: old.revision(),
                profile_update: ProfileUpdate {
                    session: json!(session),
                },
                changes,
                synchronize,
                classified_sync: true,
            },
            false,
            true,
        )
    }

    fn commit_changes(
        &self,
        state: &ServerState,
        request: SharedCredentialsChange,
        defer_publication: bool,
        legacy_client: bool,
    ) -> Result<CommitReceipt> {
        let settings = &state.backend.configuration;
        let next_session: Option<Session> = serde_json::from_value(request.profile_update.session)
            .map_err(|_| Failure::invalid())?;
        let withdrawn = if !request.synchronize
            && request.changes.is_empty()
            && let Some(session) = &next_session
        {
            let stored = self.store.lock().map_err(|_| Failure::unavailable())?;
            let old = stored.as_ref().ok_or_else(Failure::unavailable)?;
            old.check_revision(&request.expected_profile)?;
            old.check_session(Some(session))?;
            old.revoked_shares(session)
        } else {
            Vec::new()
        };
        let edits_accounts = !withdrawn.is_empty()
            || request.changes.iter().any(|change| {
                matches!(change, SharedCredentialChange::Upsert { .. })
                    || (request.classified_sync
                        && matches!(change, SharedCredentialChange::Revoke { .. }))
            });
        let commit = |config: &mut super::ConfigurationEdit<'_>| {
            if service_revision(config) != request.expected_config {
                return Err(Failure(409, "workspace_config_revision_conflict".into()));
            }
            let mut stored = self.store.lock().map_err(|_| Failure::unavailable())?;
            let old = stored.as_ref().ok_or_else(Failure::unavailable)?;
            old.check_revision(&request.expected_profile)?;
            let mut next = old.clone();
            next.session = next_session;
            old.check_session(next.session.as_ref())?;
            let session = old.session.as_ref().ok_or_else(Failure::signed_out)?;
            let workspace = session.workspace();
            let mut updated = config.clone();
            let cleanup_legacy = request.synchronize || !request.changes.is_empty();
            let legacy: BTreeMap<_, _> = old
                .imported
                .iter()
                .filter(|(_, record)| {
                    cleanup_legacy
                        && record.expires_at.is_none()
                        && (record.workspace == workspace || legacy_client)
                })
                .map(|(id, record)| (id.clone(), record.clone()))
                .collect();
            let mut removed_paths =
                super::remove_team_entries(&settings.config_path, &mut updated, &legacy, false)?;
            let imported = &mut next.imported;
            let native =
                crate::services::accounts::native_auth_document(&state.backend.codex.auth_path);
            let mut credentials = Vec::new();
            let mut seen = BTreeSet::new();
            let mut identities = BTreeSet::new();
            let mut retired = BTreeSet::new();
            for id in withdrawn {
                revoke(
                    &mut retired,
                    &id,
                    imported.get_mut(&id).expect("shared record"),
                );
            }
            let mut counts = SyncCounts {
                installed: 0,
                skipped_native: 0,
                conflicts: 0,
                invalid: 0,
            };
            let mut changes = request.changes;
            changes.sort_by_key(|change| {
                let expires = match change {
                    SharedCredentialChange::Upsert { payload, .. } => {
                        payload.subscription.as_ref().map(|auth| auth.expires_at)
                    }
                    _ => None,
                };
                (std::cmp::Reverse(expires), change.share_ref().to_owned())
            });
            for change in changes {
                let share_ref = change.share_ref();
                if !valid_identifier(share_ref) || !seen.insert(share_ref.to_ascii_lowercase()) {
                    return Err(Failure::invalid());
                }
                let id = format!("team-{share_ref}");
                let previous = old.imported.get(&id);
                subscriptions::check_share(previous, workspace, share_ref, None)?;
                match change {
                    SharedCredentialChange::Revoke { .. }
                    | SharedCredentialChange::Expire { .. } => {
                        let record = imported.get_mut(&id).ok_or_else(Failure::invalid)?;
                        if matches!(change, SharedCredentialChange::Expire { .. }) {
                            record.expired = true;
                        } else if request.classified_sync {
                            revoke(&mut retired, &id, record);
                        } else {
                            record.available = false;
                        }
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
                        let previous = previous.filter(|record| record.expires_at.is_some());
                        let conflict = subscriptions::check_share(
                            previous,
                            workspace,
                            &share_ref,
                            Some(version),
                        )
                        .err()
                        .or_else(|| {
                            updated["accounts"]
                                .as_array()
                                .expect("normalized accounts")
                                .iter()
                                .any(|account| {
                                    account["id"].as_str().is_some_and(|account_id| {
                                        account_id.eq_ignore_ascii_case(&id)
                                            && (account_id != id
                                                || account["workspace_shared"] != true
                                                || (previous.is_none() && !legacy_client))
                                    })
                                })
                                .then(|| Failure(409, "workspace_share_collision".into()))
                        });
                        if let Some(error) = conflict {
                            if !request.classified_sync {
                                return Err(error);
                            }
                            counts.conflicts += 1;
                            continue;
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
                        if subscriptions::subscription(&document)
                            .is_none_or(|local| local.expires_at != auth.expires_at)
                        {
                            if !request.classified_sync {
                                return Err(Failure(502, "invalid_workspace_share".into()));
                            }
                            counts.invalid += 1;
                            continue;
                        }
                        let mut record = subscriptions::imported(workspace, &share)?;
                        let identity = record
                            .account_identity
                            .as_deref()
                            .expect("subscription identity");
                        let duplicates_native = native
                            .as_ref()
                            .is_some_and(|native| emp_state::same_account_auth(native, &document));
                        let install = !duplicates_native
                            && (!request.classified_sync || identities.insert(identity.to_owned()));
                        let mut written = false;
                        if install {
                            let retained = (request.classified_sync
                                || previous.is_some_and(|record| record.local_account.is_some()))
                            .then(|| {
                                crate::services::accounts::matching_account(
                                    &updated,
                                    &settings.vault,
                                    &document,
                                )
                            })
                            .flatten()
                            .and_then(|account| account["id"].as_str())
                            .map(str::to_owned);
                            written = match subscriptions::stage(
                                state,
                                &mut updated,
                                session,
                                retained.as_deref(),
                                previous,
                                &share,
                                &mut credentials,
                            ) {
                                Err(Failure(409, _)) if request.classified_sync => {
                                    identities.remove(identity);
                                    counts.conflicts += 1;
                                    continue;
                                }
                                result => result?,
                            };
                            if let Some(local) = retained {
                                if updated["accounts"]
                                    .as_array()
                                    .expect("normalized accounts")
                                    .iter()
                                    .any(|account| {
                                        account["id"] == local
                                            && account["workspace_shared"] == true
                                    })
                                {
                                    record.local_account = Some(local.clone());
                                }
                                if local != id {
                                    written |= merge_subscription_routes(&mut updated, &id, &local);
                                    retired.insert(id.clone());
                                }
                            }
                        } else {
                            retired.insert(id.clone());
                            counts.skipped_native += usize::from(duplicates_native);
                        }
                        if let Some(previous_local) =
                            previous.and_then(|record| record.local_account.as_ref())
                            && record.local_account.as_ref() != Some(previous_local)
                        {
                            retired.insert(previous_local.clone());
                        }
                        if install && (written || previous != Some(&record)) {
                            counts.installed += 1;
                        }
                        imported.insert(id, record);
                    }
                }
            }
            imported.retain(|id, record| record.expires_at.is_some() || !legacy.contains_key(id));
            if next.session.is_none()
                && imported.values().any(|record| {
                    record.available
                        && !(record.expires_at.is_none() && record.workspace != workspace)
                })
            {
                return Err(Failure(409, "workspace_profile_shares_mismatch".into()));
            }
            retired.retain(|id| {
                !imported
                    .values()
                    .any(|record| record.local_account.as_ref() == Some(id))
            });
            removed_paths.extend(super::retire_subscriptions(
                &settings.config_path,
                &mut updated,
                Some(&retired),
            )?);
            emp_state::config::preserve_service_route_names(config, &mut updated);
            emp_state::config::validate_service_names(config, &updated)
                .map_err(|_| Failure(409, "workspace_service_name_conflict".into()))?;
            let changed = *old != next
                || **config != updated
                || !removed_paths.is_empty()
                || !credentials.is_empty();
            if changed {
                next.sequence += 1;
                next.invalidated_revision = None;
            }
            let profile_revision = next.revision();
            if changed {
                next.check_size()?;
                self.apply_sync(
                    config,
                    &updated,
                    &removed_paths,
                    credentials,
                    &next,
                    &state.backend.modules.registry.probes,
                )?;
                *stored = Some(next);
            }
            Ok((
                (changed, counts),
                service_revision(config),
                profile_revision,
            ))
        };
        let ((changed, sync), config_revision, profile_revision) = if edits_accounts {
            crate::services::accounts::edit_account_credentials(state, commit, |result| {
                matches!(result, Ok(((true, _), _, _)))
            })
            .ok_or_else(Failure::unavailable)??
        } else {
            commit(&mut settings.edit().map_err(|_| Failure::unavailable())?)?
        };
        if changed && self.migration_restricted() {
            state.backend.lan_migration.cancel();
        }
        Ok(CommitReceipt {
            sync: request.synchronize.then_some(sync),
            config_revision,
            profile_revision,
            catalog_published: if defer_publication {
                catalog::request_publication(state);
                false
            } else if changed && legacy_client {
                after_commit(state, CommittedChange::Team)
                    .map_err(|_| Failure::unavailable())?
                    .is_some()
            } else if changed {
                after_commit(state, CommittedChange::Team).is_ok_and(|path| path.is_some())
            } else {
                crate::services::catalog::retry_catalog_publication(state).is_ok()
            },
        })
    }
}

fn revoke(retired: &mut BTreeSet<String>, id: &str, record: &mut Imported) {
    retired.insert(id.to_owned());
    if let Some(local) = record.local_account.take() {
        retired.insert(local);
    }
    record.available = false;
    record.expired = false;
}

fn merge_subscription_routes(config: &mut Value, previous: &str, current: &str) -> bool {
    let accounts = config["accounts"]
        .as_array_mut()
        .expect("normalized accounts");
    let Some(old) = accounts
        .iter()
        .find(|account| account["id"] == previous && account["workspace_shared"] == true)
    else {
        return false;
    };
    let aliases = old["route_names"]
        .as_array()
        .into_iter()
        .flatten()
        .chain([&old["name"], &old["prefix"]])
        .cloned()
        .collect::<Vec<_>>();
    let account = accounts
        .iter_mut()
        .find(|account| account["id"] == current)
        .expect("matched account");
    let mut names = account["route_names"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for alias in aliases {
        if alias != account["name"] && alias != account["prefix"] && !names.contains(&alias) {
            names.push(alias);
        }
    }
    account["route_names"] = Value::Array(names);
    if config["subscription_search"]["account_id"] == previous {
        config["subscription_search"]["account_id"] = json!(current);
    }
    true
}
