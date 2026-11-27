use crate::workspace::{Role, UsageEvent};
use serde::{Deserialize, Serialize};

pub use crate::team_host::{
    BudgetKind, BudgetNotice, BudgetOccurrence, BudgetStatus, BudgetStatuses, DiscoveredWorkspace,
    Endpoint, MAX_BACKUP_WIRE_BYTES, Method, Operation,
};

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Request {
    Endpoint {
        base: String,
        operation: Operation,
    },
    Identity {
        current: Option<IdentityKey>,
        received: IdentityKey,
        role: Option<Role>,
        sync: bool,
    },
    SyncShares {
        shares: Vec<ShareMetadata>,
    },
    Report {
        base: String,
        events: Vec<UsageEvent>,
    },
    BudgetNotice {
        status: BudgetStatus,
        previous: Vec<BudgetOccurrence>,
        english: bool,
    },
    Discovery {
        candidates: Vec<DiscoveredWorkspace>,
    },
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
pub struct IdentityKey {
    pub workspace: Option<String>,
    pub member: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct IdentityPlan {
    pub migration_allowed: bool,
    pub sync_allowed: bool,
}

#[derive(Deserialize, Serialize)]
pub struct ShareMetadata {
    pub id: String,
    pub version: i64,
    pub valid_payload: bool,
    pub duplicates_native: bool,
}

#[derive(Deserialize, Serialize)]
pub struct SyncPlan {
    pub selected: Vec<usize>,
    pub skipped_native: usize,
}

#[derive(Deserialize, Serialize)]
pub struct UsageReport {
    pub events: Vec<UsageEvent>,
}

#[derive(Deserialize, Serialize)]
pub struct ReportPlan {
    pub endpoint: Endpoint,
    pub report: UsageReport,
}
