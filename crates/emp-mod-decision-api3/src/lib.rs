use emp_modules::{
    decision_plan::{
        ContextHeader, DISCOVERY_PLAN, DiscoveryPlan, DiscoveryRequest, ModelChoice, ModelInput,
        PLAN, Plan, PlanError, PlanRequest, Protocol, ProtocolPreference, RequestPlan, Service,
        ServiceAccess,
    },
    handshake::{INITIALIZE, Initialize, Initialized},
    manifest::panel::{Panel, PanelRequest},
    manifest::{ApiRequirement, Contribution, ModuleManifest, PanelRead, READ_PANEL},
    peer::{ErrorCode, Handlers, ResponseError},
};
use serde::{Serialize, de::DeserializeOwned};
use url::Url;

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
                id: "decision".into(),
                module_version: VERSION.into(),
                host_api: API,
                contributions: vec![
                    Contribution::DecisionPlan {},
                    Contribution::EsmPanel(Panel::settings(
                        PANEL_ENTRY,
                        VERSION,
                        vec![
                            PanelRequest::SettingsRead,
                            PanelRequest::SettingsWrite,
                            PanelRequest::ManagementRead {
                                operation: "decision.models".into(),
                            },
                            PanelRequest::NavigationOpen,
                        ],
                    )),
                ],
            },
            data_port: None,
        }
        .with_capabilities(&[(emp_modules::handshake::LIFECYCLE, 1)]))
    });
    register(&mut handlers, PLAN, |input: PlanRequest| {
        let plan = plan_request(
            input.override_service.or(input.default_service),
            input.model,
            &input.context,
        );
        Ok(plan.map(|request| Plan {
            endpoint: request.protocol.endpoint_path().into(),
            request,
        }))
    });
    register(&mut handlers, DISCOVERY_PLAN, |input: DiscoveryRequest| {
        Ok(plan_discovery(&input.base, input.protocol))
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

pub fn plan_request(
    service: Option<Service>,
    model: ModelInput,
    context: &[ContextHeader],
) -> Result<RequestPlan, PlanError> {
    let Service { id, access } = service.ok_or(PlanError::ProviderRequired)?;
    let (base, protocol, default_model) = match access {
        ServiceAccess::Workspace => return Err(PlanError::WorkspaceProvider),
        ServiceAccess::Disabled => return Err(PlanError::ProviderDisabled),
        ServiceAccess::Unsupported => return Err(PlanError::ApiServiceRequired),
        ServiceAccess::ApiKey {
            base,
            protocol,
            default_model,
        } => (base, protocol, default_model),
    };
    let model = match model {
        ModelInput::Explicit => ModelChoice::Explicit,
        ModelInput::Invalid => return Err(PlanError::ModelRequired),
        ModelInput::Omitted => ModelChoice::Default(
            default_model
                .filter(|model| !model.trim().is_empty())
                .ok_or(PlanError::ModelRequired)?,
        ),
    };
    let (protocol, _) = decision_endpoint(&base, protocol)?;
    let headers = ContextHeader::ALL
        .into_iter()
        .filter(|header| context.contains(header))
        .collect();
    Ok(RequestPlan {
        provider: id,
        protocol,
        model,
        headers,
    })
}

fn decision_endpoint(
    base: &str,
    protocol: ProtocolPreference,
) -> Result<(Protocol, Url), PlanError> {
    let base = Url::parse(&format!("{}/", base.trim_end_matches('/')))
        .map_err(|_| PlanError::InvalidUrl)?;
    let protocol = match protocol {
        ProtocolPreference::Explicit(protocol) => protocol,
        ProtocolPreference::Invalid => return Err(PlanError::InvalidProtocol),
        ProtocolPreference::Infer => match base.host_str() {
            Some("api.openai.com") => Protocol::OpenAi,
            Some("api.typesafe.ai") => Protocol::SystemOne,
            _ => Protocol::OpenRouter,
        },
    };
    let endpoint = base
        .join(protocol.endpoint_path())
        .map_err(|_| PlanError::InvalidUrl)?;
    Ok((protocol, endpoint))
}

pub fn plan_discovery(base: &str, protocol: Protocol) -> DiscoveryPlan {
    let check_key = Url::parse(base.trim_end_matches('/'))
        .ok()
        .is_some_and(|url| url.host_str() == Some("openrouter.ai"));
    DiscoveryPlan {
        check_key,
        filter_decisions: protocol == Protocol::OpenRouter || check_key,
    }
}
