use serde::{Deserialize, Serialize};

pub use crate::decision_plan::{
    ContextHeader, DiscoveryPlan, ModelChoice, ModelInput, PlanError, Protocol, ProtocolPreference,
    RequestPlan, Service, ServiceAccess,
};

impl Protocol {
    pub const fn endpoint_path(self) -> &'static str {
        match self {
            Self::OpenAi => "decisions",
            Self::OpenRouter => "../alpha/decisions",
            Self::SystemOne => "systemone",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Request {
    Plan {
        default_service: Option<Service>,
        override_service: Option<Service>,
        model: ModelInput,
        context: Vec<ContextHeader>,
    },
    Discover {
        base: String,
        protocol: Protocol,
    },
}

pub type PlanReply = Result<RequestPlan, PlanError>;
