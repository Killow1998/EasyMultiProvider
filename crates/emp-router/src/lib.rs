use emp_domain::{Dialect, Protocol, ResolvedRoute};
use emp_protocol::anthropic_projection::{
    AnthropicIds, AnthropicStream, response_from_anthropic, responses_to_anthropic,
};
use emp_protocol::portable_responses::{
    PortableStreamProjector, custom_tool_names as portable_custom_tool_names,
    project_request_with_reasoning as project_portable_request,
    project_response as project_portable_response, validate_responses_body,
};
use emp_protocol::tool_bridge::ExternalTools;
use emp_protocol::{
    ChatFrame, ChatIds, ChatStream, StreamEvent, response_from_chat,
    responses_to_chat_with_reasoning,
};
use emp_transport::{
    FailureClass, HttpClient, HttpMethod, HttpResponse, SseFrame, SseJsonParser, TransportError,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;

mod deepseek;
pub use deepseek::{DeepSeekReasoningCodec, preserves_deepseek_reasoning};
pub mod discovery;
pub mod failure_policy;
pub mod model_observation;
pub mod native_http;
pub mod native_metadata;
pub mod native_request;
mod retry_after;
pub use retry_after::parse as parse_retry_after;
pub mod subscription_catalog;
mod upstream_rejection;
mod vertex;

pub const MAX_UPSTREAM_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_UPSTREAM_ERROR_BYTES: usize = 4096;
const EMP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouterErrorKind {
    InvalidRequest,
    MissingCredential,
    UnsupportedProtocol,
    Transport,
    Upstream,
    Protocol,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterError {
    upstream_fields: Option<Box<Map<String, Value>>>,
    kind: RouterErrorKind,
    status: u16,
    error_class: FailureClass,
    failure_reason: Option<String>,
    retry_after_seconds: Option<u64>,
    message: String,
}

impl RouterError {
    fn new(
        kind: RouterErrorKind,
        status: u16,
        error_class: FailureClass,
        failure_reason: Option<String>,
        retry_after_seconds: Option<u64>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            upstream_fields: None,
            kind,
            status,
            error_class,
            failure_reason,
            retry_after_seconds,
            message: message.into(),
        }
    }

    pub const fn kind(&self) -> RouterErrorKind {
        self.kind
    }

    pub fn upstream_fields(&self) -> Option<&Map<String, Value>> {
        self.upstream_fields.as_deref()
    }

    pub const fn status(&self) -> u16 {
        self.status
    }

    pub const fn error_class(&self) -> FailureClass {
        self.error_class
    }

    pub fn failure_reason(&self) -> Option<&str> {
        self.failure_reason.as_deref()
    }

    pub fn deferred(&self, remaining: u64) -> Self {
        Self::new(
            self.kind,
            self.status,
            self.error_class,
            self.failure_reason.clone(),
            Some(remaining),
            "The upstream requested a delay. EMP did not resend this request.",
        )
    }

    pub const fn retry_after_seconds(&self) -> Option<u64> {
        self.retry_after_seconds
    }
}

impl fmt::Display for RouterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RouterError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionIds {
    response: String,
    message: String,
    reasoning: String,
    late_reasoning: String,
}

impl ProjectionIds {
    pub fn response_id(&self) -> &str {
        &self.response
    }
    pub fn message_id(&self) -> &str {
        &self.message
    }

    pub fn new(
        response: impl Into<String>,
        message: impl Into<String>,
        reasoning: impl Into<String>,
        late_reasoning: impl Into<String>,
    ) -> Self {
        Self {
            response: response.into(),
            message: message.into(),
            reasoning: reasoning.into(),
            late_reasoning: late_reasoning.into(),
        }
    }

    fn chat(&self) -> Result<ChatIds, RouterError> {
        ChatIds::new(
            self.response.clone(),
            self.message.clone(),
            self.reasoning.clone(),
            self.late_reasoning.clone(),
        )
        .map_err(protocol_error)
    }

    fn anthropic(&self) -> AnthropicIds {
        AnthropicIds::new(self.response.clone(), self.message.clone())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompleteResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Value,
    pub observation: model_observation::ModelObservation,
}

/// An upstream response forwarded without decoding or protocol projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassthroughResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamResponseEvent {
    pub event: String,
    pub body: Value,
}

impl From<StreamEvent> for StreamResponseEvent {
    fn from(value: StreamEvent) -> Self {
        Self {
            event: value.event.to_owned(),
            body: value.value,
        }
    }
}

#[derive(Debug)]
enum StreamProjection {
    Chat(ChatStream),
    Gemini {
        source: emp_protocol::gemini::Stream,
        chat: ChatStream,
    },
    Anthropic(AnthropicStream),
    Responses {
        saw_terminal: bool,
    },
}

#[derive(Debug)]
pub struct ExternalStream {
    pub request_started: std::time::Instant,
    pub observation: model_observation::ModelObservation,
    response: Option<HttpResponse>,
    parser: Option<SseJsonParser>,
    projection: StreamProjection,
    output: PortableStreamProjector,
    tools: ExternalTools,
    pending: VecDeque<StreamResponseEvent>,
    generated: Option<ResponseEvents>,
    raw_body: Vec<u8>,
    stream_bytes: usize,
    saw_sse: bool,
    declared_sse: bool,
    finished: bool,
    failure: Option<RouterError>,
    ids: ProjectionIds,
    gemini: Option<vertex::GeminiContext>,
    deepseek_reasoning: Option<deepseek::ReasoningContext>,
}

pub struct ExternalRouter<'a> {
    cancelled: Option<&'a (dyn Fn() -> bool + Sync)>,
    load_official_models: fn() -> emp_domain::official_models::OfficialModels,
    client: &'a HttpClient,
    gemini_signatures: Option<std::sync::Arc<dyn emp_domain::SignatureStore>>,
    deepseek_reasoning: Option<std::sync::Arc<dyn DeepSeekReasoningCodec>>,
}

/// Order candidates using observations that match the resolved route identity.
pub fn protocol_candidates(route: &ResolvedRoute) -> Vec<Protocol> {
    if route.protocol != Protocol::Auto {
        return vec![route.protocol];
    }
    if let Some(protocol) = deepseek::official_auto_protocol(route) {
        return vec![protocol];
    }
    let provider = route.provider.value();
    if provider.contains_key("vertex") {
        let model = route.upstream_model.as_str();
        return vec![
            if model.starts_with("anthropic/") || model.starts_with("claude-") {
                Protocol::AnthropicMessages
            } else {
                Protocol::ChatCompletions
            },
        ];
    }
    if provider.get("execution_backend").and_then(Value::as_str) == Some("claude_cli") {
        return vec![Protocol::AnthropicMessages];
    }
    let normal = if provider.get("auth_mode").and_then(Value::as_str) == Some("anthropic_api_key") {
        vec![Protocol::AnthropicMessages]
    } else if provider
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_end_matches('/')
        .ends_with("/responses")
    {
        vec![Protocol::Responses, Protocol::ChatCompletions]
    } else {
        vec![Protocol::ChatCompletions, Protocol::Responses]
    };
    let Some(observed) = observed_protocol(route) else {
        return normal;
    };
    if !normal.contains(&observed) || normal.first() == Some(&observed) {
        return normal;
    }
    std::iter::once(observed)
        .chain(
            normal
                .into_iter()
                .filter(|candidate| *candidate != observed),
        )
        .collect()
}

pub fn observed_protocol(route: &ResolvedRoute) -> Option<Protocol> {
    let model = route.model.value();
    let provider = route.provider.value();
    let key = emp_domain::ProtocolObservationKey::from_route(route);
    [model, provider].into_iter().find_map(|entry| {
        if !key.matches_observation(entry.get("protocol_observation")?) {
            return None;
        }
        match entry.get("resolved_protocol").and_then(Value::as_str) {
            Some("responses") => Some(Protocol::Responses),
            Some("chat_completions") => Some(Protocol::ChatCompletions),
            Some("anthropic_messages") => Some(Protocol::AnthropicMessages),
            _ => None,
        }
    })
}

pub fn project_external_payload(route: &ResolvedRoute, body: &Value) -> Result<Value, RouterError> {
    let mut tools = external_tools(route);
    let prepared = tools.prepare_or_borrow(body).map_err(tool_request_error)?;
    project_prepared_external_payload(route, prepared.as_ref(), BTreeMap::new())
}

fn external_tools(route: &ResolvedRoute) -> ExternalTools {
    ExternalTools::with_in_place_loading(
        route.protocol == Protocol::Responses
            && emp_protocol::portable_responses::supports_in_place_tools(route.provider.value()),
    )
}

fn project_prepared_external_payload(
    route: &ResolvedRoute,
    body: &Value,
    retained_reasoning: BTreeMap<usize, Value>,
) -> Result<Value, RouterError> {
    let provider = route.provider.value();
    let portable_body = body_with_supported_effort(route, body);
    let mut projected = match route.protocol {
        Protocol::Auto => Err(unresolved_protocol()),
        Protocol::ChatCompletions => responses_to_chat_with_reasoning(
            portable_body.as_ref(),
            &route.upstream_model,
            &deepseek::chat_reasoning(retained_reasoning),
        )
        .map_err(protocol_error),
        Protocol::AnthropicMessages => {
            responses_to_anthropic(portable_body.as_ref(), &route.upstream_model)
                .map_err(anthropic_error)
        }
        Protocol::Responses => {
            let preserve_state = route
                .model
                .value()
                .get("_emp_preserve_reasoning_state")
                .and_then(Value::as_bool)
                == Some(true);
            let mut payload = project_portable_request(
                provider,
                portable_body.as_ref(),
                preserve_state,
                &retained_reasoning,
            )
            .map_err(portable_request_error)?;
            payload["model"] = Value::String(route.upstream_model.clone());
            Ok(payload)
        }
    }?;
    if route.protocol == Protocol::ChatCompletions
        && provider.get("cpa").and_then(Value::as_str) == Some("codex")
        && let Some(tier) = body["service_tier"].as_str()
    {
        projected["service_tier"] = tier.into();
    }
    if provider.contains_key("vertex") {
        if route.protocol == Protocol::AnthropicMessages {
            projected
                .as_object_mut()
                .expect("projected object")
                .remove("model");
            projected["anthropic_version"] = Value::String("vertex-2023-10-16".to_owned());
        } else if route.upstream_model.starts_with("gemini-") {
            projected["model"] = Value::String(format!("google/{}", route.upstream_model));
        }
    }
    Ok(projected)
}

mod errors;
pub use errors::upstream_error;
pub use errors::{
    normalize_upstream_error_event, reported_error_status, stream_error_code, stream_failure,
    upstream_retry_advice,
};
mod external_route;
mod external_stream;
mod request_encoding;
mod request_policy;
use errors::*;
use request_policy::body_with_supported_effort;
mod response_events;
pub use response_events::{ResponseEvents, response_json_stream_events};

fn upstream_body_too_large() -> RouterError {
    RouterError::new(
        RouterErrorKind::Protocol,
        502,
        FailureClass::ProtocolError,
        Some("upstream_body_too_large".to_owned()),
        None,
        "upstream stream is too large",
    )
}

fn sse_transport_error(error: TransportError) -> RouterError {
    RouterError::new(
        RouterErrorKind::Protocol,
        502,
        FailureClass::ProtocolError,
        Some(error.failure_reason().to_owned()),
        None,
        "upstream SSE framing failed",
    )
}

fn endpoint(provider: &Map<String, Value>, protocol: Protocol) -> Result<String, RouterError> {
    let base = provider
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_request("provider base URL is missing"))?
        .trim_end_matches('/');
    let suffix = match protocol {
        Protocol::Auto => return Err(unresolved_protocol()),
        Protocol::Responses => "/responses",
        Protocol::ChatCompletions => "/chat/completions",
        Protocol::AnthropicMessages => "/messages",
    };
    Ok(if base.ends_with(suffix) {
        base.to_owned()
    } else {
        format!("{base}{suffix}")
    })
}

fn external_endpoint(route: &ResolvedRoute) -> Result<String, RouterError> {
    if let Some(endpoint) = deepseek::official_endpoint(route) {
        return Ok(endpoint);
    }
    endpoint(route.provider.value(), route.protocol)
}

/// Build provider authentication without forwarding the gateway caller credential.
pub fn upstream_headers(
    provider: &Map<String, Value>,
    protocol: Protocol,
) -> Result<BTreeMap<String, String>, RouterError> {
    let mut headers = base_headers();
    let auth_mode = provider
        .get("auth_mode")
        .and_then(Value::as_str)
        .unwrap_or("api_key");
    let api_key = provider
        .get("api_key")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            RouterError::new(
                RouterErrorKind::MissingCredential,
                503,
                FailureClass::RouterError,
                Some("missing_api_key".to_owned()),
                None,
                "provider API key is not configured",
            )
        })?;
    match (protocol, auth_mode) {
        (Protocol::AnthropicMessages, "anthropic_api_key") => {
            headers.insert("x-api-key".to_owned(), api_key.to_owned());
            headers.insert(
                "anthropic-version".to_owned(),
                provider
                    .get("anthropic_version")
                    .and_then(Value::as_str)
                    .unwrap_or("2023-06-01")
                    .to_owned(),
            );
        }
        (_, "api_key") => {
            headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
        }
        _ => {
            return Err(invalid_request(
                "provider authentication does not match protocol",
            ));
        }
    }
    Ok(headers)
}

fn base_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("Accept".to_owned(), "application/json".to_owned()),
        ("User-Agent".to_owned(), format!("EMP/{EMP_VERSION}")),
    ])
}

fn custom_tool_names(body: &Value) -> Vec<String> {
    fn collect(value: Option<&Value>, names: &mut Vec<String>) {
        let Some(items) = value.and_then(Value::as_array) else {
            return;
        };
        for item in items {
            let Some(item) = item.as_object() else {
                continue;
            };
            if item.get("type").and_then(Value::as_str) == Some("namespace") {
                collect(item.get("tools"), names);
            } else if item.get("type").and_then(Value::as_str) == Some("custom")
                && let Some(name) = item.get("name").and_then(Value::as_str)
                && !name.is_empty()
                && !names.iter().any(|existing| existing == name)
            {
                names.push(name.to_owned());
            }
        }
    }
    let mut names = Vec::new();
    collect(body.get("tools"), &mut names);
    if let Some(input) = body.get("input").and_then(Value::as_array) {
        for item in input {
            if item.get("type").and_then(Value::as_str) == Some("additional_tools") {
                collect(item.get("tools"), &mut names);
            }
        }
    }
    names
}

pub use emp_protocol::context_error::is_explicit_context_error;
