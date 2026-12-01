use crate::services::team::{Failure, Result, subscriptions, valid_identifier};
use emp_modules::workspace::SharedService;
use serde_json::Value;
use std::collections::BTreeSet;

pub(super) struct SharedSnapshot<'a> {
    pub(super) shares: Vec<SharedService>,
    pub(super) expired: BTreeSet<&'a str>,
    pub(super) present: BTreeSet<&'a str>,
    pub(super) complete: bool,
    pub(super) reports_expiration: bool,
    pub(super) invalid: usize,
}

impl<'a> SharedSnapshot<'a> {
    pub(super) fn parse(snapshot: &'a Value, now: i64) -> Result<Self> {
        let rows = snapshot["shares"]
            .as_array()
            .ok_or_else(|| Failure(502, "invalid_workspace_reply".into()))?;
        let mut expired = snapshot_ids(snapshot, "expired")?;
        let invalid = snapshot_ids(snapshot, "invalid")?;
        let mut complete = true;
        let mut present = invalid.clone();
        let mut shares = Vec::new();
        let mut failed = invalid.len();
        for row in rows {
            let Some(id) = row["id"].as_str().filter(|id| valid_identifier(id)) else {
                complete = false;
                failed += 1;
                continue;
            };
            if !present.insert(id) {
                return Err(Failure(502, "invalid_workspace_reply".into()));
            }
            let Ok(share) = serde_json::from_value::<SharedService>(row.clone()) else {
                failed += 1;
                continue;
            };
            if share.version <= 0 || !share.payload.valid() {
                failed += 1;
                continue;
            }
            let auth = share
                .payload
                .subscription
                .as_ref()
                .expect("valid subscription");
            if subscriptions::subscription(&auth.auth_document())
                .is_none_or(|parsed| parsed.expires_at != auth.expires_at)
            {
                failed += 1;
                continue;
            }
            if auth.expires_at <= now {
                expired.insert(id);
            } else if expired.contains(id) {
                return Err(Failure(502, "invalid_workspace_reply".into()));
            } else {
                shares.push(share);
            }
        }
        Ok(Self {
            shares,
            expired,
            present,
            complete,
            reports_expiration: snapshot.get("expired").is_some(),
            invalid: failed,
        })
    }
}

fn snapshot_ids<'a>(snapshot: &'a Value, field: &str) -> Result<BTreeSet<&'a str>> {
    let Some(ids) = snapshot.get(field) else {
        return Ok(BTreeSet::new());
    };
    ids.as_array()
        .ok_or_else(|| Failure(502, "invalid_workspace_reply".into()))?
        .iter()
        .map(|id| {
            id.as_str()
                .filter(|id| valid_identifier(id))
                .ok_or_else(|| Failure(502, "invalid_workspace_reply".into()))
        })
        .collect()
}
