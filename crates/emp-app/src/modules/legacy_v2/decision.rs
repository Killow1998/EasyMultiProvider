use super::runtime::V2Handle;
use emp_modules::{
    Command,
    decision::{PlanReply, Request},
    decision_plan::{DiscoveryPlan, DiscoveryRequest, Plan, PlanRequest},
};

impl V2Handle {
    pub(in crate::modules) fn plan_decision(
        &self,
        input: PlanRequest,
    ) -> Result<Result<Plan, emp_modules::decision_plan::PlanError>, String> {
        self.call_typed::<PlanReply>(Command::Decision {
            request: Request::Plan {
                default_service: input.default_service,
                override_service: input.override_service,
                model: input.model,
                context: input.context,
            },
        })
        .map(|reply| {
            reply.map(|request| Plan {
                endpoint: request.protocol.endpoint_path().into(),
                request,
            })
        })
    }

    pub(in crate::modules) fn discover_decision(
        &self,
        input: DiscoveryRequest,
    ) -> Result<DiscoveryPlan, String> {
        self.call_typed(Command::Decision {
            request: Request::Discover {
                base: input.base,
                protocol: input.protocol,
            },
        })
    }
}
