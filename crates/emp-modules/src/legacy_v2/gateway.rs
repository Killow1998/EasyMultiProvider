pub use crate::gateway_plan::{Caller, CreatePlan, RemovePlan, ReplacePlan, Request};

impl From<Request> for super::Command {
    fn from(request: Request) -> Self {
        Self::Gateway { request }
    }
}
