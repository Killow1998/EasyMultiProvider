use emp_modules::team_hooks::{
    AccessDecision, AccessFacts, AccessOperation, AccountPermissions, AccountProjection,
    AccountsSnapshot, CatalogProjection, CatalogSnapshot, CatalogSource, PublicError, RouteSource,
    UsageAttachment,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize, Serialize)]
pub(super) struct Session {
    pub base: String,
    pub token: String,
    pub identity: Value,
    #[serde(skip)]
    pub revision: String,
}

#[derive(Deserialize)]
pub(super) struct Imported {
    pub workspace: String,
    pub share: String,
    pub version: i64,
    pub(super) available: bool,
    pub(super) expires_at: Option<i64>,
    account_identity: Option<String>,
    #[serde(default)]
    local_account: Option<String>,
    #[serde(default)]
    expired: bool,
}

#[derive(Deserialize)]
pub(super) struct Profile {
    pub session: Option<Session>,
    pub imported: BTreeMap<String, Imported>,
    #[serde(default)]
    pub sign_in_required: bool,
    #[serde(skip)]
    pub device: String,
    #[serde(skip)]
    pub scope_ref: Option<String>,
    #[serde(skip)]
    pub recovery_required: bool,
}

impl Profile {
    fn grant(&self, id: &str) -> Option<&Imported> {
        self.imported.get(id).or_else(|| {
            self.imported
                .values()
                .filter(|record| record.local_account.as_deref() == Some(id))
                .max_by_key(|record| {
                    let current = self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.workspace() == record.workspace);
                    (current, record.usable(), record.expires_at)
                })
        })
    }
}

impl Session {
    pub fn workspace(&self) -> &str {
        self.identity["workspace"]["id"]
            .as_str()
            .expect("validated workspace")
    }

    fn syncs(&self, record: &Imported) -> bool {
        self.workspace() == record.workspace && self.identity["member"]["sync"] == true
    }
}

impl Imported {
    fn usable(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        self.available && !self.expired && self.expires_at.is_none_or(|expiry| expiry > now)
    }
}

fn available(profile: &Profile, record: &Imported) -> bool {
    record.expires_at.is_some()
        && record.usable()
        && profile
            .session
            .as_ref()
            .is_some_and(|session| session.syncs(record))
}

pub(super) fn project_catalog(profile: &Profile, snapshot: CatalogSnapshot) -> CatalogProjection {
    let hide = snapshot
        .entries
        .into_iter()
        .filter_map(|entry| {
            if entry.owner.as_deref() != Some("team") {
                return None;
            }
            let id = match entry.source {
                CatalogSource::Account(id) | CatalogSource::Provider(id) => id,
                _ => return None,
            };
            (!profile
                .grant(&id)
                .is_some_and(|record| available(profile, record)))
            .then_some(entry.id)
        })
        .collect();
    CatalogProjection {
        hide,
        add: Vec::new(),
    }
}

pub(super) fn administrator(identity: &Value) -> bool {
    matches!(
        identity["member"]["role"].as_str(),
        Some("team_admin" | "vps_admin")
    )
}

pub(super) fn project(profile: &Profile, snapshot: AccountsSnapshot) -> AccountProjection {
    let mut projection = AccountProjection::default();
    for (id, account) in &snapshot.accounts {
        if account.shared {
            let available = profile
                .grant(id)
                .is_some_and(|record| available(profile, record));
            projection.permissions.insert(
                id.clone(),
                AccountPermissions {
                    available,
                    reset_allowed: available
                        && profile
                            .session
                            .as_ref()
                            .is_some_and(|session| administrator(&session.identity)),
                },
            );
        } else if let Some((source, record)) = profile
            .session
            .as_ref()
            .zip(account.identity.as_deref())
            .and_then(|(session, identity)| {
                profile
                    .imported
                    .iter()
                    .filter(|(_, record)| {
                        session.workspace() == record.workspace
                            && record.account_identity.as_deref() == Some(identity)
                    })
                    .max_by_key(|(_, record)| (record.usable(), record.expires_at))
                    .filter(|(_, record)| {
                        record.expires_at.is_some() && record.usable() && session.syncs(record)
                    })
            })
            && (account.invalid
                || account
                    .expires_at
                    .zip(record.expires_at)
                    .is_some_and(|(personal, shared)| personal < shared))
            && snapshot
                .accounts
                .get(record.local_account.as_deref().unwrap_or(source))
                .is_some_and(|source| source.shared && source.enabled && !source.invalid)
        {
            projection.credentials.insert(
                id.clone(),
                record.local_account.as_ref().unwrap_or(source).clone(),
            );
        }
    }
    projection
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Denied {
    ShareUnavailable,
    Fast,
    Ultrafast,
    DailyBudgetReached,
    WeeklyBudgetReached,
    BudgetUnavailable,
    MigrationRequired,
    MigrationUnavailable(u16, String),
}

impl Denied {
    fn public(self, english: bool) -> PublicError {
        let (status, code, zh, en) = match self {
            Self::ShareUnavailable => (
                403,
                "workspace_permission_required",
                "此团队订阅目前未向你开放。",
                "This team subscription is not available to your account.",
            ),
            Self::Fast => (
                403,
                "workspace_fast_forbidden",
                "团队管理员尚未授予你 Fast（快速模式）权限。",
                "Your team administrator has not enabled Fast for you.",
            ),
            Self::Ultrafast => (
                403,
                "workspace_ultrafast_forbidden",
                "团队管理员尚未授予你 Ultrafast（极速模式）权限。",
                "Your team administrator has not enabled Ultrafast for you.",
            ),
            Self::DailyBudgetReached => (
                403,
                "workspace_budget_reached",
                "你已达到团队每日 USD 上限，团队调用已暂停。",
                "You have reached your daily team USD limit. Team requests are paused.",
            ),
            Self::WeeklyBudgetReached => (
                403,
                "workspace_budget_reached",
                "你已达到团队每周 USD 上限，团队调用已暂停。",
                "You have reached your weekly team USD limit. Team requests are paused.",
            ),
            Self::BudgetUnavailable => (
                503,
                "workspace_budget_unavailable",
                "暂时无法向团队 VPS 核对预算，团队调用已暂停。",
                "EMP could not confirm your budget with the team VPS. Team requests are paused.",
            ),
            Self::MigrationRequired => (
                403,
                "workspace_migration_permission_required",
                "Service migration requires a team administrator",
                "Service migration requires a team administrator",
            ),
            Self::MigrationUnavailable(status, code) => {
                return PublicError {
                    status,
                    code,
                    message: "Could not confirm team permissions for service migration".into(),
                };
            }
        };
        PublicError {
            status,
            code: code.into(),
            message: if english { en } else { zh }.into(),
        }
    }
}

pub(super) enum RemoteCheck<'a> {
    Reset(&'a Imported),
    Migration,
    Budget,
}

pub(super) fn access(
    profile: &Profile,
    facts: &AccessFacts,
    remote: impl FnOnce(RemoteCheck<'_>, &Session) -> Result<(), Denied>,
) -> AccessDecision {
    match decide(profile, facts, remote) {
        Ok(usage_attachment) => AccessDecision::Allow { usage_attachment },
        Err(denied) => AccessDecision::Deny {
            error: denied.public(facts.english),
        },
    }
}

fn decide(
    profile: &Profile,
    facts: &AccessFacts,
    remote: impl FnOnce(RemoteCheck<'_>, &Session) -> Result<(), Denied>,
) -> Result<Option<UsageAttachment>, Denied> {
    use AccessOperation::*;
    let operation = facts.operation;
    let source = &facts.credential_source;
    if operation == Migration {
        match &profile.session {
            Some(session) if administrator(&session.identity) => {
                remote(RemoteCheck::Migration, session)?;
            }
            None if !profile.recovery_required && profile.imported.is_empty() => {}
            _ => return Err(Denied::MigrationRequired),
        }
        return Ok(None);
    }
    let grant = if source.shared {
        let (session, record) = profile
            .session
            .as_ref()
            .zip(profile.grant(&source.id))
            .filter(|(_, record)| record.usable())
            .ok_or(Denied::ShareUnavailable)?;
        match operation {
            Reset
                if session.workspace() == record.workspace && administrator(&session.identity) =>
            {
                remote(RemoteCheck::Reset(record), session)?;
                return Ok(None);
            }
            Reset => return Err(Denied::ShareUnavailable),
            _ if record.expires_at.is_some() && session.syncs(record) => {
                Some((session, record.share.as_str()))
            }
            _ => return Err(Denied::ShareUnavailable),
        }
    } else if matches!(operation, Reset | Refresh) {
        None
    } else {
        source
            .identity
            .as_deref()
            .and_then(|identity| native_grant(profile, identity))
    };
    let Some((session, share)) = grant else {
        return Ok(None);
    };
    let member = &session.identity["member"];
    if matches!(
        operation,
        Responses | Compact | Websocket | Images | Candidate
    ) && facts.route_source != RouteSource::ImplicitNative
    {
        match facts.forwarded_tier.as_deref() {
            Some("ultrafast") if member["ultrafast"] != true => return Err(Denied::Ultrafast),
            Some("priority" | "fast") if member["fast"] != true => return Err(Denied::Fast),
            _ => {}
        }
    }
    if matches!(operation, Candidate | Refresh) {
        return Ok(None);
    }
    remote(RemoteCheck::Budget, session)?;
    Ok(Some(UsageAttachment {
        scope: format!(
            "{}:{}:{}",
            session.workspace(),
            session.identity["member"]["id"]
                .as_str()
                .expect("validated member"),
            profile.device
        ),
        share: share.to_owned(),
    }))
}

fn native_grant<'a>(profile: &'a Profile, identity: &str) -> Option<(&'a Session, &'a str)> {
    let session = profile
        .session
        .as_ref()
        .filter(|session| session.identity["member"]["sync"] == true)?;
    let share = if let Some(grants) = session.identity["native_usage"].as_array() {
        grants.iter().find_map(|grant| {
            let share = grant["share"]
                .as_str()
                .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
            (grant["account_identity"] == identity).then_some(share)
        })
    } else {
        profile
            .imported
            .values()
            .find(|source| {
                source.usable()
                    && session.syncs(source)
                    && source.account_identity.as_deref() == Some(identity)
            })
            .map(|source| source.share.as_str())
    }?;
    Some((session, share))
}

#[cfg(test)]
mod tests;
