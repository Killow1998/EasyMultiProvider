use super::runtime::V2Handle;
use emp_modules::{
    decision::PlanReply,
    decision_plan::{DiscoveryPlan, DiscoveryRequest, Plan, PlanRequest},
};

impl V2Handle {
    pub(in crate::modules) fn plan_decision(
        &self,
        input: PlanRequest,
    ) -> Result<Result<Plan, emp_modules::decision_plan::PlanError>, String> {
        self.call_typed::<PlanReply>(input.into()).map(|reply| {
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
        self.call_typed(input.into())
    }
}
