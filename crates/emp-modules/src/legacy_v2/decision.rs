use serde::{Deserialize, Serialize};

use super::Command;
use crate::decision_plan::{DiscoveryRequest, PlanRequest};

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

impl From<PlanRequest> for Command {
    fn from(input: PlanRequest) -> Self {
        Self::Decision {
            request: Request::Plan {
                default_service: input.default_service,
                override_service: input.override_service,
                model: input.model,
                context: input.context,
            },
        }
    }
}

impl From<DiscoveryRequest> for Command {
    fn from(input: DiscoveryRequest) -> Self {
        Self::Decision {
            request: Request::Discover {
                base: input.base,
                protocol: input.protocol,
            },
        }
    }
}
