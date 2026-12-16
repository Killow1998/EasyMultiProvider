use emp_modules::{
    aggregate_plan::{BindingPlan, PLAN, Policy, Request, Source},
    handshake::{INITIALIZE, Initialize, Initialized},
    manifest::panel::{Panel, PanelRequest, PanelUses, ToolbarSlot},
    manifest::{ApiRequirement, Contribution, ModuleManifest, PanelRead, READ_PANEL},
    peer::{ErrorCode, Handlers, ResponseError},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{cmp::Ordering, collections::BTreeSet};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const PANEL_ENTRY: &str = "panel.js";
const PANEL_SOURCE: &str = include_str!("../web/panel.js");
const API: ApiRequirement = ApiRequirement {
    major: 3,
    min_minor: 0,
};

/// The module's RPC handlers; `main` serves them over stdio.
pub fn handlers() -> Handlers {
    let mut handlers = Handlers::default();
    register(&mut handlers, INITIALIZE, |input: Initialize| {
        if !API.accepts(input.host_api) {
            return Err(rpc_error(ErrorCode::InvalidParams, "unsupported host API"));
        }
        Ok(Initialized {
            manifest: ModuleManifest {
                id: "aggregate".into(),
                module_version: VERSION.into(),
                host_api: API,
                contributions: vec![
                    Contribution::AggregatePlan {},
                    Contribution::EsmPanel(Panel {
                        uses: PanelUses {
                            settings: true,
                            toolbar: Some(ToolbarSlot::ModelRoutes),
                            ..PanelUses::default()
                        },
                        ..Panel::settings(
                            PANEL_ENTRY,
                            VERSION,
                            vec![
                                PanelRequest::SettingsRead,
                                PanelRequest::SettingsWrite,
                                PanelRequest::NotificationShow,
                            ],
                        )
                    }),
                ],
            },
            data_port: None,
        }
        .with_capabilities(&[(emp_modules::handshake::LIFECYCLE, 1)]))
    });
    register(&mut handlers, PLAN, |input: Request| {
        let (indexed, ids) = input.into_indexed();
        Ok(binding_plan(indexed).map(|plan| {
            plan.resolve_ids(&ids)
                .expect("plan indices come from this request")
        }))
    });
    register(&mut handlers, READ_PANEL, |PanelRead { entry }| {
        if entry == PANEL_ENTRY {
            Ok(PANEL_SOURCE)
        } else {
            Err(rpc_error(ErrorCode::InvalidParams, "unknown panel entry"))
        }
    });
    handlers
}

fn register<P: DeserializeOwned, R: Serialize>(
    handlers: &mut Handlers,
    method: &str,
    run: impl Fn(P) -> Result<R, ResponseError> + Send + Sync + 'static,
) {
    handlers.register(method, move |params, _, _| {
        let input = serde_json::from_value(params)
            .map_err(|error| rpc_error(ErrorCode::InvalidParams, error))?;
        serde_json::to_value(run(input)?)
            .map_err(|error| rpc_error(ErrorCode::InternalError, error))
    });
}

fn rpc_error(code: ErrorCode, message: impl ToString) -> ResponseError {
    ResponseError {
        code: code as i32,
        message: message.to_string(),
        data: None,
    }
}

pub fn binding_plan(request: Request<usize>) -> Result<BindingPlan<usize>, &'static str> {
    let mut owners = BTreeSet::new();
    let eligible = request.candidates.iter().filter(|candidate| {
        let excluded = candidate.cooling_down
            || candidate.headroom.is_some_and(|headroom| headroom <= 0.0)
            || candidate.source == Source::LocalNativeApiKey
            || (request.policy == Policy::Balanced && candidate.source == Source::NativeApiKey);
        !excluded && owners.insert(candidate.owner_id)
    });
    let candidate_ids = rank(
        request.policy,
        eligible.map(|candidate| {
            (
                candidate.id,
                candidate.headroom,
                candidate.subscription_plan.as_deref(),
            )
        }),
    )?;
    Ok(BindingPlan {
        candidate_ids,
        rotate: request.policy == Policy::RoundRobin,
    })
}

fn rank<'a>(
    policy: Policy,
    candidates: impl Iterator<Item = (usize, Option<f64>, Option<&'a str>)>,
) -> Result<Vec<usize>, &'static str> {
    if policy != Policy::Balanced {
        return Ok(candidates.map(|(id, _, _)| id).collect());
    }
    let mut order = Vec::new();
    let mut plans = BTreeSet::new();
    for (id, headroom, plan) in candidates {
        if let Some(plan) = plan {
            plans.insert(plan);
            if plans.len() > 1 {
                return Err("mixed_subscription_plans");
            }
        }
        order.push((id, headroom));
    }
    order.sort_by(|(_, left), (_, right)| right.partial_cmp(left).unwrap_or(Ordering::Equal));
    Ok(order.into_iter().map(|(id, _)| id).collect())
}
