use super::*;
use emp_modules::{
    team::{ShareMetadata, SyncPlan},
    team_host::SharedSnapshot,
    workspace::{NATIVE_SHARE, Publish},
};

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
        store: Store,
    ) -> Result<Value> {
        let mut session = store.session.clone().ok_or_else(Failure::signed_out)?;
        let workspace = session.workspace().to_owned();
        let (identity, permissions) = remote_identity((state, worker), &session)?;
        session.identity = identity;
        if !permissions.sync_allowed {
            self.profile
                .apply_legacy(state, &store, session, Vec::new(), false)?;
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
        let list = SharedSnapshot::parse(&snapshot, crate::util::system_now() as i64)
            .map_err(|code| Failure(502, code.into()))?;
        let native =
            crate::services::accounts::native_auth_document(&state.backend.codex.auth_path);
        let metadata: Vec<_> = list
            .shares
            .iter()
            .map(|share| ShareMetadata {
                id: share.id.clone(),
                version: share.version,
                valid_payload: true,
                duplicates_native: share.payload.subscription.as_ref().is_some_and(|auth| {
                    native.as_ref().is_some_and(|native| {
                        emp_state::same_account_auth(native, &auth.auth_document())
                    })
                }),
            })
            .collect();
        let native_duplicates = metadata
            .iter()
            .enumerate()
            .filter(|(_, share)| share.duplicates_native)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let plan: SyncPlan = policy_v2(worker, Request::SyncShares { shares: metadata })?;
        let imported = store
            .imported
            .values()
            .filter(|record| record.workspace == workspace && record.expires_at.is_some())
            .map(|record| (record.share.as_str(), record.available));
        let (mut changes, expired, removed) =
            list.inactive_changes(imported, &session.identity["native_usage"], true);
        let mut shares: Vec<_> = list.shares.into_iter().map(Some).collect();
        let valid = plan.selected.len() + native_duplicates.len();
        for index in plan.selected.into_iter().chain(native_duplicates) {
            let share = shares
                .get_mut(index)
                .and_then(Option::take)
                .ok_or_else(|| Failure(400, "invalid_module_reply".into()))?;
            changes.push(share.into());
        }
        let receipt = self
            .profile
            .apply_legacy(state, &store, session, changes, true)?;
        Ok(receipt
            .sync
            .expect("synchronized")
            .result(valid, expired, removed, list.invalid))
    }

    pub(in crate::modules::legacy_v2) fn purge_local(&self, state: &ServerState) -> Result<()> {
        self.profile
            .purge_local(&state.backend.configuration, None)?;
        self.discovery.stop();
        let _ = after_commit(state, CommittedChange::Team);
        Ok(())
    }
}
