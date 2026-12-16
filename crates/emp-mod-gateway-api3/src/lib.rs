use emp_modules::{
    gateway_plan::{Caller, Candidate, CreatePlan, PLAN, RemovePlan, ReplacePlan, Reply, Request},
    handshake::{INITIALIZE, Initialize, Initialized},
    manifest::panel::{Panel, PanelRequest},
    manifest::{ApiRequirement, Contribution, ModuleManifest, PanelRead, READ_PANEL},
    peer::{ErrorCode, Handlers, ResponseError},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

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
                id: "gateway".into(),
                module_version: VERSION.into(),
                host_api: API,
                contributions: vec![
                    Contribution::GatewayPlan {},
                    Contribution::EsmPanel(Panel::settings(
                        PANEL_ENTRY,
                        VERSION,
                        ["connection", "clients", "usage"]
                            .map(|operation| PanelRequest::ManagementRead {
                                operation: format!("gateway.{operation}"),
                            })
                            .into_iter()
                            .chain(["create_client", "rotate_client", "revoke_client"].map(
                                |operation| PanelRequest::ManagementWrite {
                                    operation: format!("gateway.{operation}"),
                                },
                            ))
                            .chain([PanelRequest::NotificationShow])
                            .collect(),
                    )),
                ],
            },
            data_port: None,
        }
        .with_capabilities(&[(emp_modules::handshake::LIFECYCLE, 1)]))
    });
    register(&mut handlers, PLAN, |input: Request| {
        let reply: Reply<Value> = plan(input).map_err(str::to_owned);
        Ok(reply)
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

pub fn plan(request: Request) -> Result<Value, &'static str> {
    match request {
        Request::Identify { digest, candidates } => {
            serde_json::to_value(identify(&digest, candidates))
        }
        Request::Create { name } => {
            let trimmed = name.trim();
            if trimmed.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control)
            {
                return Err("invalid_device_name");
            }
            serde_json::to_value(CreatePlan {
                name: trimmed.into(),
            })
        }
        Request::Replace { id, device_ids } => {
            if id.is_empty() {
                return Err("missing_device_id");
            }
            let index = device_ids
                .iter()
                .position(|candidate| candidate == &id)
                .ok_or("device_key_not_found")?;
            serde_json::to_value(ReplacePlan { index })
        }
        Request::Remove { id, device_ids } => {
            if id.is_empty() {
                return Err("missing_device_id");
            }
            let keep = device_ids
                .iter()
                .enumerate()
                .filter_map(|(index, candidate)| (candidate != &id).then_some(index))
                .collect();
            serde_json::to_value(RemovePlan { keep })
        }
    }
    .map_err(|_| "invalid_gateway_response")
}

fn identify(digest: &str, candidates: Vec<Candidate>) -> Option<Caller> {
    candidates
        .into_iter()
        .find(|candidate| candidate.digest == digest)
        .map(|candidate| Caller {
            id: candidate.id,
            name: candidate.name,
        })
}
