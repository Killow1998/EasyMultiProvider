use super::{
    legacy_v2::V2Handle,
    registry::{Protocol as HostProtocol, Runtime},
};
use crate::app::ServerState;
use crate::http::request::Request;
use crate::server::http::error::{EntryError, HttpReply, JsonReply};
use crate::services::{
    catalog::DiscoveryError,
    disconnect::{DisconnectMonitor, DisconnectRace, raced},
};
use emp_modules::{
    Module,
    decision_plan::{
        ContextHeader, DISCOVERY_PLAN, DiscoveryPlan, DiscoveryRequest, ModelChoice, ModelInput,
        PLAN, PlanError, PlanReply, PlanRequest, Protocol, ProtocolPreference, Service,
        ServiceAccess,
    },
    peer::{CallError, PeerHandle},
    reply_object,
};
use emp_router::discovery::discover_decision_models_with_plan;
use emp_transport::HttpMethod;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use url::Url;

enum Planner {
    V2(V2Handle),
    V3(PeerHandle),
}

impl Planner {
    fn active(state: &ServerState, connection_only: bool) -> Option<Self> {
        let modules = &state.backend.modules;
        let slot = modules.registry.running(Module::Decision);
        if slot.protocol == Some(HostProtocol::V3) {
            let Some(Runtime::V3(active)) = slot.runtime else {
                return None;
            };
            return (active.decision_plan || connection_only)
                .then(|| Self::V3(active.connection.clone()));
        }
        modules.v2_in(Module::Decision, slot).map(Self::V2)
    }
}

const PLAN_TIMEOUT: Duration = Duration::from_secs(5);

fn call<T: DeserializeOwned>(
    peer: &PeerHandle,
    method: &str,
    input: impl Serialize,
) -> Result<T, CallError> {
    let params = serde_json::to_value(input).expect("Decision plan input");
    let reply = reply_object(peer.call(method, params, PLAN_TIMEOUT)?)
        .map_err(|_| CallError::InvalidFrame)?;
    serde_json::from_value(Value::Object(reply)).map_err(|_| CallError::InvalidFrame)
}

pub(super) fn probe(peer: &PeerHandle) -> Result<(), CallError> {
    let id = "decision-probe";
    let base = "https://api.openai.com/v1";
    let model = "decision-probe-model";
    let reply: PlanReply = call(
        peer,
        PLAN,
        PlanRequest {
            default_service: Some(Service {
                id: id.into(),
                access: ServiceAccess::ApiKey {
                    base: base.into(),
                    protocol: ProtocolPreference::Explicit(Protocol::OpenAi),
                    default_model: Some(model.into()),
                },
            }),
            override_service: None,
            model: ModelInput::Omitted,
            context: Vec::new(),
        },
    )?;
    let plan = reply.map_err(|_| CallError::InvalidFrame)?;
    if plan.request.provider != id
        || plan.request.model != ModelChoice::Default(model.into())
        || plan.endpoint.trim().is_empty()
        || decision_endpoint(base, &plan.endpoint).is_none()
    {
        return Err(CallError::InvalidFrame);
    }
    let _: DiscoveryPlan = call(
        peer,
        DISCOVERY_PLAN,
        DiscoveryRequest {
            base: base.into(),
            protocol: Protocol::OpenAi,
        },
    )?;
    Ok(())
}

pub(crate) fn proxy_path(path: &str) -> bool {
    matches!(path, "/v1/decisions" | "/v1/systemone")
}

pub(crate) fn owns_path(path: &str) -> bool {
    proxy_path(path) || matches!(path, "/api/decisions/models" | "/api/decisions/connection")
}

pub(crate) fn require_active(state: &ServerState, path: &str) -> Result<(), EntryError> {
    Planner::active(state, path == "/api/decisions/connection")
        .map(drop)
        .ok_or(EntryError::MODULE_DISABLED)
}

pub(crate) fn validate_headers(state: &ServerState, request: Request<'_>) -> Result<(), HttpReply> {
    require_active(state, request.raw_path()).map_err(EntryError::reply)?;
    if request.header_count("X-EMP-Provider") > 1 || request.header("X-EMP-Provider") == Some("") {
        return Err(HttpReply::error(
            400,
            "X-EMP-Provider must name one configured API service",
            None,
        ));
    }
    Ok(())
}

pub(crate) fn execute(
    disconnect: impl FnOnce() -> Option<DisconnectMonitor>,
    request: Request<'_>,
    mut body: Value,
    state: &ServerState,
) -> Option<HttpReply> {
    let Some(planner) = Planner::active(state, false) else {
        return Some(EntryError::MODULE_DISABLED.reply());
    };
    let provider_override = request.header("X-EMP-Provider");
    let model_input = match body.get("model") {
        None => ModelInput::Omitted,
        Some(Value::String(model)) if !model.trim().is_empty() => ModelInput::Explicit,
        Some(_) => ModelInput::Invalid,
    };
    let context = ContextHeader::ALL
        .into_iter()
        .filter(|header| request.header(header.name()).is_some())
        .collect();
    let (input, provider) = {
        let Ok(config) = state.backend.configuration.read() else {
            return Some(HttpReply::error(500, "configuration is unavailable", None));
        };
        let default = config["decision_provider"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(|id| service_snapshot(state, &config, id));
        let override_service = provider_override.map(|id| service_snapshot(state, &config, id));
        let provider = override_service
            .as_ref()
            .or(default.as_ref())
            .and_then(|(_, provider)| *provider)
            .map(|provider| {
                let key = emp_state::provider_api_key(provider, &state.backend.configuration.vault);
                (
                    provider.as_object().expect("normalized provider").clone(),
                    key,
                )
            });
        let input = PlanRequest {
            default_service: default.map(|(service, _)| service),
            override_service: override_service.map(|(service, _)| service),
            model: model_input,
            context,
        };
        (input, provider)
    };
    let reply = match planner {
        Planner::V2(worker) => worker.plan_decision(input),
        Planner::V3(peer) => call::<PlanReply>(&peer, PLAN, input)
            .map_err(|error| super::call_error_code(error).into()),
    };
    let plan = match reply {
        Ok(Ok(plan)) => plan,
        Ok(Err(error)) => return Some(plan_error_response(error)),
        Err(error) => return Some(endpoint_error_response(503, &error)),
    };
    let Some((provider, key)) =
        provider.filter(|(provider, _)| provider["id"] == plan.request.provider)
    else {
        return Some(endpoint_error_response(503, "invalid_module_reply"));
    };
    match (model_input, plan.request.model) {
        (ModelInput::Explicit, ModelChoice::Explicit) => {}
        (ModelInput::Omitted, ModelChoice::Default(model))
            if provider["decision_api"]["model"] == model =>
        {
            body["model"] = Value::String(model);
        }
        _ => return Some(endpoint_error_response(503, "invalid_module_reply")),
    }
    let base = provider["base_url"]
        .as_str()
        .expect("normalized provider URL");
    let Some(endpoint) = decision_endpoint(base, &plan.endpoint) else {
        return Some(endpoint_error_response(400, "invalid_decision_url"));
    };
    if key.is_empty() {
        return Some(HttpReply::error(
            503,
            "Decision service API key is unavailable",
            None,
        ));
    }
    let model = body["model"].as_str().expect("validated model");
    let route = match emp_domain::resolved_route_from_parts(
        model,
        provider,
        serde_json::from_value(json!({"id":model,"upstream_id":model})).expect("model object"),
        emp_domain::RouteSource::ExplicitModel,
    ) {
        Ok(route) => route,
        Err(_) => return Some(HttpReply::error(503, "Decision route is unavailable", None)),
    };
    let mut incoming = request.incoming();
    if let Some(id) = request.observation_id {
        incoming.insert("X-EMP-Request-ID".into(), id.into());
    }
    let mut headers = BTreeMap::from([
        ("Authorization".to_owned(), format!("Bearer {key}")),
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("Accept".to_owned(), "application/json".to_owned()),
    ]);
    for header in plan.request.headers {
        let name = header.name();
        if let Some(value) = request.header(name) {
            headers.insert(name.to_owned(), value.to_owned());
        }
    }
    let transport = &state.backend.transport;
    let mut outcome = crate::services::request_outcome::RequestGuard::new(
        state,
        &route,
        &body,
        &incoming,
        None,
        "decisions",
    );
    let mut monitor = disconnect();
    let upstream = raced(&transport.runtime, monitor.as_mut(), async {
        outcome.dispatch();
        transport
            .client
            .open(
                HttpMethod::Post,
                endpoint.as_str(),
                headers,
                Some(serde_json::to_vec(&body).expect("JSON request")),
                false,
            )
            .await
    });
    let upstream = match upstream {
        DisconnectRace::Ready(Ok(upstream)) => upstream,
        DisconnectRace::Disconnected => {
            outcome.disconnected();
            return None;
        }
        DisconnectRace::Ready(Err(_)) => {
            outcome.status(503, "network_error");
            return Some(HttpReply::error(
                503,
                "Cannot connect to the decision service",
                Some("network_error"),
            ));
        }
    };
    let status = upstream.status();
    outcome.http_status(status);
    let content_type = upstream
        .header("content-type")
        .unwrap_or("application/json")
        .to_owned();
    let retry = upstream.header("retry-after").map(str::to_owned);
    let raw = match raced(
        &transport.runtime,
        monitor.as_mut(),
        upstream.read_limited(emp_transport::MAX_PROXY_REQUEST_BYTES),
    ) {
        DisconnectRace::Ready(Ok(raw)) => raw,
        DisconnectRace::Disconnected => {
            outcome.disconnected();
            return None;
        }
        DisconnectRace::Ready(Err(_)) => {
            outcome.status(502, "protocol_error");
            return Some(HttpReply::error(
                502,
                "Decisions response is incomplete or too large",
                Some("protocol_error"),
            ));
        }
    };
    if let Ok(mut reported) = serde_json::from_slice::<Value>(&raw) {
        if let Some(usage) = reported.get_mut("usage").and_then(Value::as_object_mut) {
            for (canonical, alternate) in [
                ("input_tokens", "prompt_tokens"),
                ("output_tokens", "completion_tokens"),
            ] {
                if !usage.contains_key(canonical)
                    && let Some(value) = usage.get(alternate).cloned()
                {
                    usage.insert(canonical.into(), value);
                }
            }
        }
        outcome.observe_upstream(&reported);
        outcome.http_status(status);
    }
    outcome.finish();
    let mut reply = HttpReply::new(status, raw).with_content_type(content_type);
    if let Some(retry) = retry {
        reply = reply.with_header("Retry-After", retry);
    }
    Some(reply)
}

fn decision_endpoint(base: &str, path: &str) -> Option<Url> {
    let base = Url::parse(&format!("{}/", base.trim_end_matches('/'))).ok()?;
    let endpoint = base.join(path).ok()?;
    (endpoint.origin() == base.origin() && Url::parse(path).is_err()).then_some(endpoint)
}

fn service_snapshot<'a>(
    state: &ServerState,
    config: &'a Value,
    id: &str,
) -> (Service, Option<&'a Value>) {
    if super::legacy_policy(state).shared_subscription(id) {
        return (
            Service {
                id: id.into(),
                access: ServiceAccess::Workspace,
            },
            None,
        );
    }
    let provider = config["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|provider| provider["id"] == id && provider["enabled"] != false);
    let (access, provider) = match provider {
        None => (ServiceAccess::Disabled, None),
        Some(provider)
            if provider["auth_mode"] != "api_key"
                || provider["execution_backend"] == "claude_cli" =>
        {
            (ServiceAccess::Unsupported, None)
        }
        Some(provider) => (
            ServiceAccess::ApiKey {
                base: provider["base_url"]
                    .as_str()
                    .expect("normalized provider URL")
                    .to_owned(),
                protocol: provider["decision_api"]["protocol"].as_str().into(),
                default_model: provider["decision_api"]["model"]
                    .as_str()
                    .map(str::to_owned),
            },
            Some(provider),
        ),
    };
    (
        Service {
            id: id.into(),
            access,
        },
        provider,
    )
}

fn plan_error_response(error: PlanError) -> HttpReply {
    let (status, message, code) = match error {
        PlanError::ProviderRequired => (
            400,
            "Choose a decision service in Settings or send X-EMP-Provider",
            None,
        ),
        PlanError::WorkspaceProvider => (
            403,
            "Decision requires a personal API service",
            Some("workspace_decision_provider_denied"),
        ),
        PlanError::ProviderDisabled => (404, "Decision service is not enabled", None),
        PlanError::ApiServiceRequired => (400, "Decisions requires an API key service", None),
        PlanError::ModelRequired => (
            400,
            "A decision model is required in the request or Settings",
            None,
        ),
        PlanError::InvalidUrl => return endpoint_error_response(400, "invalid_decision_url"),
        PlanError::InvalidProtocol => {
            return endpoint_error_response(503, "invalid_decision_protocol");
        }
    };
    HttpReply::error(status, message, code)
}

fn endpoint_error_response(status: u16, code: &str) -> HttpReply {
    HttpReply::error(status, "Decision endpoint is unavailable", Some(code))
}

fn discover(
    state: &ServerState,
    body: &Value,
    planner: Planner,
    monitor: Option<&mut DisconnectMonitor>,
) -> Result<Option<Value>, DiscoveryError> {
    let id = body["provider"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| DiscoveryError::Invalid("provider is required".into()))?;
    if super::legacy_policy(state).shared_subscription(id) {
        return Err(DiscoveryError::Invalid(
            "choose a personal HTTP API service".into(),
        ));
    }
    let protocol = body["protocol"]
        .as_str()
        .and_then(Protocol::parse)
        .ok_or_else(|| DiscoveryError::Invalid("decision API type is invalid".into()))?;
    let (base, key) = {
        let config = state
            .backend
            .configuration
            .read()
            .map_err(|_| DiscoveryError::Unavailable)?;
        let (service, provider) = service_snapshot(state, &config, id);
        let base = match service.access {
            ServiceAccess::ApiKey { base, .. } => base,
            ServiceAccess::Disabled => {
                return Err(DiscoveryError::Invalid(format!(
                    "provider is missing or disabled: {id}"
                )));
            }
            ServiceAccess::Unsupported => {
                return Err(DiscoveryError::Invalid("choose an HTTP API service".into()));
            }
            ServiceAccess::Workspace => {
                return Err(DiscoveryError::Invalid(
                    "choose a personal HTTP API service".into(),
                ));
            }
        };
        let provider = provider.expect("configured API service");
        let key = emp_state::provider_api_key(provider, &state.backend.configuration.vault);
        if key.is_empty() {
            return Err(DiscoveryError::Invalid(
                "provider API key is not configured".into(),
            ));
        }
        (base, key)
    };
    let input = DiscoveryRequest {
        base: base.clone(),
        protocol,
    };
    let plan = match planner {
        Planner::V2(worker) => worker
            .discover_decision(input)
            .map_err(|_| DiscoveryError::Unavailable),
        Planner::V3(peer) => {
            call(&peer, DISCOVERY_PLAN, input).map_err(|_| DiscoveryError::Unavailable)
        }
    }?;
    let transport = &state.backend.transport;
    match raced(
        &transport.runtime,
        monitor,
        discover_decision_models_with_plan(
            &transport.client,
            &base,
            &key,
            protocol.as_str(),
            plan.check_key,
            plan.filter_decisions,
        ),
    ) {
        DisconnectRace::Ready(models) => models
            .map(|models| Some(json!({"models":models})))
            .map_err(DiscoveryError::Upstream),
        DisconnectRace::Disconnected => Ok(None),
    }
}

pub(crate) fn models(
    state: &ServerState,
    body: &Value,
    monitor: Option<&mut DisconnectMonitor>,
) -> Option<JsonReply> {
    let Some(planner) = Planner::active(state, false) else {
        return Some(EntryError::MODULE_DISABLED.reply());
    };
    discover(state, body, planner, monitor)
        .transpose()
        .map(|result| crate::api::catalog::discovery_reply(result, crate::api::router_error_reply))
}
