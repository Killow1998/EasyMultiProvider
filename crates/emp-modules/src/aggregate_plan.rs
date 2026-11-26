use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const PLAN: &str = "module.aggregate.plan";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    Priority,
    Balanced,
    RoundRobin,
}

impl Policy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "priority" => Some(Self::Priority),
            "balanced" => Some(Self::Balanced),
            "round_robin" => Some(Self::RoundRobin),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Subscription,
    Provider,
    NativeApiKey,
    LocalNativeApiKey,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Candidate<Id = String> {
    pub id: Id,
    pub owner_id: Id,
    pub source: Source,
    pub cooling_down: bool,
    pub headroom: Option<f64>,
    pub subscription_plan: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Request<Id = String> {
    pub policy: Policy,
    pub candidates: Vec<Candidate<Id>>,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct BindingPlan<Id = String> {
    pub candidate_ids: Vec<Id>,
    pub rotate: bool,
}

impl Request {
    pub fn into_indexed(self) -> (Request<usize>, Vec<String>) {
        let mut owners = BTreeMap::new();
        let (candidates, ids) = self
            .candidates
            .into_iter()
            .enumerate()
            .map(|(id, candidate)| {
                let next_owner = owners.len();
                let owner_id = *owners.entry(candidate.owner_id).or_insert(next_owner);
                (
                    Candidate {
                        id,
                        owner_id,
                        source: candidate.source,
                        cooling_down: candidate.cooling_down,
                        headroom: candidate.headroom,
                        subscription_plan: candidate.subscription_plan,
                    },
                    candidate.id,
                )
            })
            .unzip();
        (
            Request {
                policy: self.policy,
                candidates,
            },
            ids,
        )
    }
}

impl BindingPlan<usize> {
    pub fn resolve_ids(self, ids: &[String]) -> Option<BindingPlan> {
        self.map_ids(|id| ids.get(id).cloned())
    }

    pub fn take_ids(self, ids: &mut [Option<String>]) -> Option<BindingPlan> {
        self.map_ids(|id| ids.get_mut(id)?.take())
    }

    fn map_ids(self, resolve: impl FnMut(usize) -> Option<String>) -> Option<BindingPlan> {
        Some(BindingPlan {
            candidate_ids: self
                .candidate_ids
                .into_iter()
                .map(resolve)
                .collect::<Option<_>>()?,
            rotate: self.rotate,
        })
    }
}
