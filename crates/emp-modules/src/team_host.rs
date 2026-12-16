use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub const ACTIVITY_HEADER: &str = "X-EMP-Team-Activity";

#[derive(Default)]
pub struct SessionActivity(std::sync::Mutex<Option<String>>);

impl SessionActivity {
    pub fn mark(&self, token: &str) {
        *self.0.lock().expect("team activity") = Some(token.to_owned());
    }

    pub fn attach(
        &self,
        token: &str,
        headers: &mut std::collections::BTreeMap<String, String>,
    ) -> bool {
        if self.0.lock().expect("team activity").as_deref() != Some(token) {
            return false;
        }
        headers.insert(ACTIVITY_HEADER.into(), "1".into());
        true
    }

    pub fn acknowledge(&self, token: &str) {
        self.0
            .lock()
            .expect("team activity")
            .take_if(|pending| pending == token);
    }
}

pub const NATIVE_SHARE: &str = "subscription:@native";
pub const WRITER_PROBE: &str = "team.writer_probe";
pub const ACTIVATE: &str = "team.activate";
pub const DRAIN: &str = "team.drain";
pub const BEGIN_OPERATION: &str = "host.team.begin_operation";
pub const END_OPERATION: &str = "host.team.end_operation";
pub const COMPLETE_OPERATION: &str = "host.team.complete_operation";

#[derive(Serialize, Deserialize)]
pub struct LeasedCall {
    pub lease: String,
    pub params: Value,
}

#[derive(Serialize, Deserialize)]
pub struct ManagementClaim {
    pub key: String,
    pub command: String,
}

/// What a background or hook lease was granted for; the host admits only these callbacks.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum CallbackScope {
    Read,
    /// Usage backfill and foreground access checks.
    Usage,
    /// Identity and budget polling.
    Poll,
}

impl CallbackScope {
    #[must_use]
    pub fn allows(self, method: &str) -> bool {
        let allowed: &[&str] = match self {
            Self::Read => &[STATE_READ],
            Self::Usage => &[
                STATE_READ,
                STATE_CLEAR,
                DISPLAY_NOTICE,
                USAGE_TAIL,
                USAGE_PENDING,
                USAGE_ACK,
            ],
            Self::Poll => &[
                STATE_READ,
                STATE_CLEAR,
                DISPLAY_NOTICE,
                STATE_SAVE,
                CREDENTIALS_APPLY,
            ],
        };
        allowed.contains(&method)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationClaim {
    Callback(CallbackScope),
    Management(ManagementClaim),
    Inherited(String),
}

#[derive(Serialize, Deserialize)]
pub struct OperationId {
    pub generation: u64,
    pub operation_id: String,
}

#[derive(Serialize, Deserialize)]
pub struct CompletionReceipt {
    pub id: OperationId,
    pub result: OperationResult,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OperationResult {
    Hook,
    Inline { status: u16, body: Value },
    Data { status: u16 },
}
pub const STATUS_ROUTE: &str = "team-status";
pub const NOTICES_ROUTE: &str = "team-notices";
pub const COMMAND_ROUTE: &str = "team-command";
pub const MANAGEMENT_ROUTES: [(&str, &str, &str); 3] = [
    ("/status", "GET", STATUS_ROUTE),
    ("/notices", "GET", NOTICES_ROUTE),
    ("/command", "POST", COMMAND_ROUTE),
];
pub const MANAGEMENT_HOOKS: [crate::manifest::HookPhase; 3] = {
    use crate::manifest::HookPhase::*;
    [ProjectAccounts, CheckAccess, ProjectCatalog]
};

#[must_use]
pub fn supports_team_management<T: PartialEq<str>>(
    contributions: &[crate::manifest::Contribution<T>],
) -> bool {
    use crate::manifest::{Contribution, RouteAuth};
    MANAGEMENT_HOOKS.into_iter().all(|required| contributions.iter().any(|contribution| {
        matches!(contribution, Contribution::Hook { phase } if *phase == required)
    })) && MANAGEMENT_ROUTES.into_iter().all(|(route, verb, name)| contributions.iter().any(|contribution| {
        matches!(contribution, Contribution::HttpRoute {id, method, path, auth: RouteAuth::Management}
            if id == name && method == verb && path == route)
    }))
}

#[must_use]
pub fn management_result_limit(backup: bool) -> usize {
    if backup {
        MAX_BACKUP_WIRE_BYTES
    } else {
        16 * 1024 * 1024
    }
}

#[derive(Serialize, Deserialize)]
pub struct ManagementCommand {
    pub command: String,
    pub body: Value,
}

#[must_use]
pub fn joined_status(base: &str, mut identity: Value) -> Value {
    identity
        .as_object_mut()
        .expect("validated identity")
        .remove("native_usage");
    serde_json::json!({"joined":true,"base":base,"identity":identity})
}
#[must_use]
pub fn signed_out_status(recovery_required: bool, sign_in_required: bool) -> Value {
    let mut status = json!({"joined":false,"recovery_required":recovery_required});
    if sign_in_required && !recovery_required {
        status["sign_in_required"] = Value::Bool(true);
    }
    status
}

pub const STATE_LOGIN: &str = "host.state.login";
pub const STATE_CLEAR: &str = "host.state.clear";
pub const STATE_LOGOUT: &str = "host.state.logout";
pub const DISPLAY_NOTICE: &str = "host.team.display_notice";
pub const USAGE_TAIL: &str = "host.usage.tail";
pub const STATE_READ: &str = "host.state.read";
pub const STATE_SAVE: &str = "host.state.save";
pub const CREDENTIALS_APPLY: &str = "host.shared_credentials.apply";
pub const CREDENTIALS_EXPORT: &str = "host.shared_credentials.export";
pub const USAGE_PENDING: &str = "host.usage.pending";
pub const USAGE_ACK: &str = "host.usage.ack";
pub const USAGE_READY: &str = "host.usage.ready";

#[derive(Serialize, Deserialize)]
pub struct VersionedProfile {
    #[serde(default)]
    pub english: bool,
    #[serde(default)]
    pub supports_expire: bool,
    pub revision: String,
    pub config_revision: String,
    pub profile: Value,
    pub device: String,
    pub recovery_required: bool,
    pub scope_ref: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginState {
    pub authorized_operation: String,
    pub expected_revision: String,
    pub session: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClearSession {
    #[serde(default)]
    pub authorized_operation: Option<String>,
    pub expected_revision: String,
    pub token: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveState {
    pub expected_revision: String,
    pub profile: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedCredentialsChange {
    pub expected_config: String,
    pub expected_profile: String,
    pub changes: Vec<SharedCredentialChange>,
    #[serde(default)]
    pub synchronize: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub classified_sync: bool,
    pub profile_update: ProfileUpdate,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileUpdate {
    pub session: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case", deny_unknown_fields)]
pub enum SharedCredentialChange {
    Upsert {
        share_ref: String,
        version: i64,
        #[serde(default)]
        owner: Option<String>,
        payload: SharePayload,
    },
    Revoke {
        share_ref: String,
    },
    Expire {
        share_ref: String,
    },
}

impl SharedCredentialChange {
    pub fn share_ref(&self) -> &str {
        match self {
            Self::Upsert { share_ref, .. }
            | Self::Revoke { share_ref }
            | Self::Expire { share_ref } => share_ref,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct CommitReceipt {
    pub config_revision: String,
    pub profile_revision: String,
    pub catalog_published: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<SyncCounts>,
}

#[derive(Serialize, Deserialize)]
pub struct SyncCounts {
    pub installed: usize,
    pub skipped_native: usize,
    #[serde(default)]
    pub conflicts: usize,
    #[serde(default)]
    pub invalid: usize,
}

impl SyncCounts {
    pub fn result(self, valid: usize, expired: usize, removed: usize, invalid: usize) -> Value {
        let invalid = invalid + self.invalid;
        let mut result = json!({
            "synced": self.installed,
            "unchanged": valid - self.installed - self.skipped_native - self.conflicts - self.invalid,
            "skipped_native": self.skipped_native,
        });
        for (key, count) in [
            ("expired", expired),
            ("removed", removed),
            ("invalid", invalid),
            ("conflicts", self.conflicts),
        ] {
            if count > 0 {
                result[key] = json!(count);
            }
        }
        result
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportRequest {
    pub authorized_operation: String,
    pub selection: ExportSelection,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExportSelection {
    Describe,
    Select { account_ref: Option<String> },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ExportResult {
    Description { details: Value },
    Selected { payload: SharePayload },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingUsage {
    pub scope_ref: String,
    #[serde(default)]
    pub through: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AckUsage {
    pub scope_ref: String,
    pub event_ids: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct PendingBatch {
    pub events: Vec<Value>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SharePayload {
    pub provider: Value,
    pub models: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<SubscriptionSnapshot>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SubscriptionSnapshot {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    pub account_id: String,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn notice_trimming_caps_displayed_history_and_keeps_every_pending_entry() {
        let displayed: Vec<_> = std::iter::once(false)
            .chain(std::iter::repeat_n(true, 60))
            .chain(std::iter::once(false))
            .collect();
        let keep = super::retained_notices(&displayed);
        let kept: Vec<_> = (0..displayed.len()).filter(|index| keep[*index]).collect();
        assert_eq!(kept.len(), 52);
        assert_eq!(kept[0], 0);
        assert_eq!(kept[1], 11);
        assert_eq!(kept[51], 61);
    }
}

impl SubscriptionSnapshot {
    pub fn auth_document(&self) -> Value {
        serde_json::json!({"auth_mode":"chatgptAuthTokens","tokens":{
            "access_token":self.access_token,"account_id":self.account_id,
            "id_token":self.id_token.as_deref().unwrap_or(&self.access_token),"refresh_token":""
        }})
    }
}

impl SharePayload {
    pub fn valid(&self) -> bool {
        self.subscription.as_ref().is_some_and(|auth| {
            self.provider["auth_mode"] == "codex_subscription"
                && self.provider["id"] == NATIVE_SHARE
                && self.provider["name"] == "Native"
                && self
                    .provider
                    .as_object()
                    .is_some_and(|fields| fields.len() == 3)
                && self.models.is_empty()
                && !auth.access_token.is_empty()
                && auth.access_token.len() <= 32_768
                && auth
                    .access_token
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
                && auth
                    .id_token
                    .as_ref()
                    .is_none_or(|token| token.len() <= 32_768)
                && !auth.account_id.is_empty()
                && auth.account_id.len() <= 128
                && auth.expires_at > 0
                && auth.plan.as_deref().is_none_or(|plan| {
                    matches!(
                        plan,
                        "free" | "go" | "plus" | "pro" | "prolite" | "promax" | "business"
                    )
                })
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct SharedService {
    pub id: String,
    pub version: i64,
    pub payload: SharePayload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

pub struct SharedSnapshot<'a> {
    pub shares: Vec<SharedService>,
    pub invalid: usize,
    expired: BTreeSet<&'a str>,
    present: BTreeSet<&'a str>,
    complete: bool,
    reports_expiration: bool,
}

impl<'a> SharedSnapshot<'a> {
    pub fn parse(snapshot: &'a Value, now: i64) -> Result<Self, &'static str> {
        fn ids<'a>(
            snapshot: &'a Value,
            field: &str,
            seen: &mut BTreeSet<String>,
        ) -> Option<BTreeSet<&'a str>> {
            let Some(values) = snapshot.get(field) else {
                return Some(BTreeSet::new());
            };
            values
                .as_array()?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|id| share_identifier(id) && seen.insert(id.to_ascii_lowercase()))
                })
                .collect()
        }

        let mut seen = BTreeSet::new();
        let invalid_reply = "invalid_workspace_reply";
        let mut expired = ids(snapshot, "expired", &mut seen).ok_or(invalid_reply)?;
        let mut present = ids(snapshot, "invalid", &mut seen).ok_or(invalid_reply)?;
        let mut complete = true;
        let mut shares = Vec::new();
        let mut invalid = present.len();
        for row in snapshot["shares"].as_array().ok_or(invalid_reply)? {
            let Some(id) = row["id"].as_str().filter(|id| share_identifier(id)) else {
                complete = false;
                invalid += 1;
                continue;
            };
            if !seen.insert(id.to_ascii_lowercase()) {
                return Err(invalid_reply);
            }
            present.insert(id);
            if let Ok(share) = serde_json::from_value::<SharedService>(row.clone())
                && share.version > 0
                && share.payload.valid()
            {
                if share
                    .payload
                    .subscription
                    .as_ref()
                    .expect("validated share")
                    .expires_at
                    <= now
                {
                    expired.insert(id);
                } else {
                    shares.push(share);
                }
            } else {
                invalid += 1;
            }
        }
        if !complete
            && present.is_empty()
            && snapshot.get("expired").is_none()
            && snapshot.get("invalid").is_none()
        {
            return Err("invalid_workspace_share");
        }
        Ok(Self {
            shares,
            invalid,
            expired,
            present,
            complete,
            reports_expiration: snapshot.get("expired").is_some(),
        })
    }

    pub fn inactive_changes<'b>(
        &self,
        shares: impl Iterator<Item = (&'b str, bool)>,
        grants: &Value,
        supports_expire: bool,
    ) -> (Vec<SharedCredentialChange>, usize, usize) {
        let mut changes = Vec::new();
        let mut expired = self.expired.len();
        let mut removed = 0;
        for (share, was_available) in shares {
            match self.inactive_change(share, grants) {
                Some(change @ SharedCredentialChange::Expire { .. }) => {
                    expired += usize::from(!self.expired.contains(share));
                    if supports_expire && was_available {
                        changes.push(change);
                    }
                }
                Some(change @ SharedCredentialChange::Revoke { .. }) => {
                    removed += usize::from(was_available);
                    if supports_expire || was_available {
                        changes.push(change);
                    }
                }
                _ => {}
            }
        }
        (changes, expired, removed)
    }

    fn inactive_change(&self, share: &str, grants: &Value) -> Option<SharedCredentialChange> {
        if self.expired.contains(share) {
            return Some(SharedCredentialChange::Expire {
                share_ref: share.into(),
            });
        }
        if self.complete && !self.present.contains(share) {
            let grants = grants.as_array()?;
            if !grants
                .iter()
                .all(|grant| grant["share"].as_str().is_some_and(share_identifier))
            {
                return None;
            }
            let granted = grants.iter().any(|grant| grant["share"] == share);
            if !granted {
                return Some(SharedCredentialChange::Revoke {
                    share_ref: share.into(),
                });
            }
            if !self.reports_expiration {
                return Some(SharedCredentialChange::Expire {
                    share_ref: share.into(),
                });
            }
        }
        None
    }
}

fn share_identifier(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl From<SharedService> for SharedCredentialChange {
    fn from(share: SharedService) -> Self {
        Self::Upsert {
            share_ref: share.id,
            version: share.version,
            owner: share.owner,
            payload: share.payload,
        }
    }
}

pub const MAX_BACKUP_WIRE_BYTES: usize = 96 * 1024 * 1024;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Login,
    Join,
    JoinCode,
    IssueInvite,
    Status,
    Members,
    ListMembers,
    MemberAccess,
    RejectMember,
    RemoveMember,
    MemberTiers,
    Budget,
    WeeklyBudget,
    BudgetStatus,
    Profiles,
    Profile,
    ProfileVisibility,
    Heartbeat,
    Subscriptions,
    SubscriptionReminder,
    Shares,
    Publish,
    PublishVersion,
    SharedServices,
    ReviewService,
    RemoveService,
    ResetAuthority,
    Usage,
    UsageFiltered,
    Report,
    Overview,
    Audit,
    Handover,
    Backup,
    Logout,
}

#[derive(Deserialize, Serialize)]
pub struct Endpoint {
    pub url: String,
    pub method: Method,
    pub announcement_origin: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    Get,
    Post,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetKind {
    #[default]
    DailyUsd,
    WeeklyUsd,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct BudgetStatus {
    pub day: i64,
    pub used: Option<i64>,
    pub limit: Option<i64>,
    #[serde(default)]
    pub kind: BudgetKind,
}

#[derive(Deserialize, Serialize)]
pub struct BudgetStatuses {
    #[serde(flatten)]
    pub daily: BudgetStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly: Option<BudgetStatus>,
}

#[derive(Deserialize, Serialize)]
pub struct BudgetOccurrence {
    pub day: i64,
    pub reached: bool,
}

/// Which budget-notice history entries survive a rewrite, given each entry's displayed flag in
/// file order. Both Team protocols share the history file: only displayed entries are capped at
/// 50, oldest first, and an entry Core has not accepted yet is kept until it is displayed.
#[must_use]
pub fn retained_notices(displayed: &[bool]) -> Vec<bool> {
    let mut excess = displayed
        .iter()
        .filter(|shown| **shown)
        .count()
        .saturating_sub(50);
    displayed
        .iter()
        .map(|shown| {
            let discard = *shown && excess > 0;
            excess -= usize::from(discard);
            !discard
        })
        .collect()
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayNotice {
    pub id: String,
    pub workspace: String,
    pub member: String,
    pub title: String,
    pub message: String,
}

#[derive(Deserialize, Serialize)]
pub struct BudgetNotice {
    pub day: i64,
    pub reached: bool,
    pub used: i64,
    pub limit: i64,
    pub title: String,
    pub message: String,
}

#[derive(Deserialize, Serialize)]
pub struct DiscoveredWorkspace {
    pub base: String,
    pub name: String,
}
