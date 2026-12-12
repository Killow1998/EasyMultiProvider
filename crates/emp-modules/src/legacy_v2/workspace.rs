pub use emp_domain::MAX_USAGE_MODEL_BYTES;
use serde::{Deserialize, Serialize};

pub use crate::team_host::{NATIVE_SHARE, SharePayload, SharedService, SubscriptionSnapshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    VpsAdmin,
    TeamAdmin,
    Member,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VpsAdmin => "vps_admin",
            Self::TeamAdmin => "team_admin",
            Self::Member => "member",
        }
    }

    pub fn can_manage(self) -> bool {
        self != Self::Member
    }

    pub fn manages(self, target: Self) -> bool {
        match self {
            Self::VpsAdmin => target != Self::VpsAdmin,
            Self::TeamAdmin => target == Self::Member,
            Self::Member => false,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Publish {
    pub source: String,
    pub expected_version: i64,
    pub payload: SharePayload,
}

#[derive(Serialize, Deserialize)]
pub struct UsageEvent {
    pub id: String,
    pub share: String,
    pub model: String,
    pub finished_at: i64,
    pub input_tokens: Option<i64>,
    pub cached_input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub estimated_usd_nanos: Option<i64>,
    pub actual_usd_nanos: Option<i64>,
}
