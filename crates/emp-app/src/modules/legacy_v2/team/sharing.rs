use super::*;
use crate::modules::team::remove_team_entries;
use emp_modules::{
    team::{ShareMetadata, SyncPlan},
    workspace::{NATIVE_SHARE, Publish, SharedService},
};
use std::collections::BTreeSet;

impl TeamState {
    pub(super) fn publish(
        &self,
        (state, worker): (&ServerState, &V2Handle),
        session: &Session,
        native_source: bool,
        account_id: Result<Option<String>>,
    ) -> Result<Value> {
        if !native_source {
            return Err(Failure(400, "workspace_only_native_subscription".into()));
        }
        let token = Some(session.token.as_str());
        let version = request(
            (state, worker),
            &session.base,
            token,
            Operation::PublishVersion,
            None,
        )?;
        let publish = Publish {
            source: NATIVE_SHARE.into(),
            expected_version: version["version"].as_i64().ok_or_else(Failure::invalid)?,
            payload: super::subscriptions::publish(state, account_id, None)?,
        };
        request(
            (state, worker),
            &session.base,
            token,
            Operation::Publish,
            Some(&json!(publish)),
        )
    }

    pub(super) fn sync(
        &self,
        (state, worker): (&ServerState, &V2Handle),
        mut store: Store,
    ) -> Result<Value> {
        let session = store.session.as_mut().ok_or_else(Failure::signed_out)?;
        let workspace = session.workspace().to_owned();
        let (identity, permissions) = remote_identity((state, worker), session)?;
        let access_changed = session.identity != identity;
        session.identity = identity;
        if !permissions.sync_allowed {
            self.save_store(state, store)?;
            after_commit(state, CommittedChange::Team).map_err(|_| Failure::unavailable())?;
            return Err(Failure(403, "workspace_permission_required".into()));
        }
        let snapshot = request(
            (state, worker),
            &session.base,
            Some(&session.token),
            Operation::Shares,
            None,
        )?;
        if snapshot["workspace_id"] != workspace {
            return Err(Failure(409, "workspace_identity_changed".into()));
        }
        let shares: Vec<SharedService> = serde_json::from_value(snapshot["shares"].clone())
            .map_err(|_| Failure(502, "invalid_workspace_reply".into()))?;
        let native =
            crate::services::accounts::native_auth_document(&state.backend.codex.auth_path);
        let metadata: Vec<_> = shares
            .iter()
            .map(|share| {
                let valid_payload = share.payload.valid();
                let duplicates_native = valid_payload
                    && valid_identifier(&share.id)
                    && share.version > 0
                    && share.payload.subscription.as_ref().is_some_and(|auth| {
                        native.as_ref().is_some_and(|native| {
                            emp_state::same_account_auth(native, &auth.auth_document())
                        })
                    });
                ShareMetadata {
                    id: share.id.clone(),
                    version: share.version,
                    valid_payload,
                    duplicates_native,
                }
            })
            .collect();
        let native_duplicates = metadata
            .iter()
            .enumerate()
            .filter(|(_, share)| share.duplicates_native)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let plan: SyncPlan = policy_v2(worker, Request::SyncShares { shares: metadata })?;
        let syncable = plan.selected.len();
        let selected = plan
            .selected
            .into_iter()
            .map(|index| (index, true))
            .chain(native_duplicates.into_iter().map(|index| (index, false)))
            .map(|(index, install)| {
                shares
                    .get(index)
                    .map(|share| (share, install))
                    .ok_or_else(|| Failure(400, "invalid_module_reply".into()))
            })
            .collect::<Result<Vec<_>>>()?;
        let available: BTreeSet<_> = selected
            .iter()
            .map(|(share, _)| share.id.as_str())
            .collect();
        let mut access_changed = access_changed;
        for record in store
            .imported
            .values_mut()
            .filter(|record| record.workspace == workspace)
        {
            let current = available.contains(record.share.as_str());
            access_changed |= current != record.available;
            record.available = current;
        }
        let settings = &state.backend.configuration;
        let mut config = settings.edit().map_err(|_| Failure::unavailable())?;
        let mut updated = config.clone();
        let legacy_paths =
            remove_team_entries(&settings.config_path, &mut updated, &store.imported, false)?;
        store
            .imported
            .retain(|_, record| record.expires_at.is_some());
        let mut credentials = Vec::new();
        let mut changed = 0;
        for (share, install) in selected {
            let local_id = format!("team-{}", share.id);
            let metadata = store.imported.get(&local_id);
            if install
                && super::subscriptions::stage(
                    state,
                    &mut updated,
                    session,
                    &local_id,
                    metadata,
                    share,
                    &mut credentials,
                )?
            {
                changed += 1;
            }
            let next = subscriptions::imported(&workspace, share)?;
            access_changed |= metadata.is_none_or(|record| {
                record.account_identity != next.account_identity
                    || record.version != next.version
                    || record.expires_at != next.expires_at
            });
            store.imported.insert(local_id, next);
        }
        super::subscriptions::mark_expired_private(
            &settings.vault,
            &mut updated,
            &workspace,
            &store.imported,
        );
        if changed > 0 || access_changed || !legacy_paths.is_empty() || *config != updated {
            emp_state::config::preserve_service_route_names(&config, &mut updated);
            emp_state::config::validate_service_names(&config, &updated)
                .map_err(|_| Failure(409, "workspace_service_name_conflict".into()))?;
            self.profile.apply_sync(
                &mut config,
                &updated,
                &legacy_paths,
                credentials,
                store,
                &state.backend.modules.registry.probes,
            )?;
            drop(config);
            after_commit(state, CommittedChange::Team).map_err(|_| Failure::unavailable())?;
        }
        Ok(json!({
            "synced": changed,
            "unchanged": syncable - changed,
            "skipped_native": plan.skipped_native,
        }))
    }

    pub(in crate::modules::legacy_v2) fn purge_local(&self, state: &ServerState) -> Result<()> {
        self.profile
            .purge_local(&state.backend.configuration, None)?;
        self.discovery.stop();
        let _ = after_commit(state, CommittedChange::Team);
        Ok(())
    }
}
