use crate::{Dialect, Protocol, ResolvedRoute, RouteSource, ValidationError};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fmt;
use url::{Host, Url};

const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteResolutionError {
    AutoReviewUnavailable,
    ProviderUnavailable(String),
    UnknownModel(String),
    UnsupportedProtocol,
    InvalidRoute(ValidationError),
}

impl RouteResolutionError {
    pub const fn status(&self) -> u16 {
        match self {
            Self::UnknownModel(_) => 404,
            Self::AutoReviewUnavailable => 403,
            Self::ProviderUnavailable(_) | Self::UnsupportedProtocol | Self::InvalidRoute(_) => 503,
        }
    }
}

impl fmt::Display for RouteResolutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProviderUnavailable(model) => write!(
                formatter,
                "provider for model is missing or disabled: {model}"
            ),
            Self::AutoReviewUnavailable => formatter.write_str("This source does not support Auto Review. Switch to manual approval in Codex permissions. 当前服务不支持自动审查，请在 Codex 权限设置中切换为手动审批。"),
            Self::UnknownModel(model) => write!(formatter, "unknown model: {model}"),
            Self::UnsupportedProtocol => formatter.write_str("provider protocol is unsupported"),
            Self::InvalidRoute(error) => write!(formatter, "invalid resolved route: {error}"),
        }
    }
}

impl std::error::Error for RouteResolutionError {}

impl From<ValidationError> for RouteResolutionError {
    fn from(value: ValidationError) -> Self {
        Self::InvalidRoute(value)
    }
}

/// Strip credentials, query and fragments, preserving raw Unicode path bytes
/// under lexical normalization so endpoint fingerprints remain compatible.
pub fn normalize_endpoint(endpoint: Option<&str>) -> String {
    let Some(input) = endpoint.map(str::trim).filter(|value| !value.is_empty()) else {
        return String::new();
    };
    let Ok(parsed) = Url::parse(input) else {
        return String::new();
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return String::new();
    }
    let Some(host) = parsed.host() else {
        return String::new();
    };
    let host = match host {
        Host::Domain(domain) => domain.to_ascii_lowercase(),
        Host::Ipv4(address) => address.to_string(),
        Host::Ipv6(address) => format!("[{address}]"),
    };
    let default_port = if scheme == "http" { 80 } else { 443 };
    let port = parsed
        .port()
        .filter(|port| *port != default_port)
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let path = normalize_posix_path(raw_path(input).unwrap_or("/"));
    format!("{scheme}://{host}{port}{path}")
}

fn raw_path(input: &str) -> Option<&str> {
    let (_, rest) = input.split_once("://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if rest.as_bytes().get(authority_end) != Some(&b'/') {
        return Some("/");
    }
    let path_and_tail = &rest[authority_end..];
    let path_end = path_and_tail
        .find(['?', '#'])
        .unwrap_or(path_and_tail.len());
    Some(&path_and_tail[..path_end])
}

fn normalize_posix_path(path: &str) -> String {
    let mut segments = Vec::new();
    for segment in path.trim_start_matches('/').split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            value => segments.push(value),
        }
    }
    if segments.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", segments.join("/"))
    }
}

/// Hash only the canonical public endpoint identity.
pub fn endpoint_fingerprint(endpoint: Option<&str>) -> String {
    let canonical = normalize_endpoint(endpoint);
    let canonical = if canonical.is_empty() {
        "invalid-endpoint"
    } else {
        &canonical
    };
    format!("sha256:{:x}", Sha256::digest(canonical.as_bytes()))
}

/// Select the first safe deployment identity, preferring model metadata.
pub fn deployment_identity(provider: &Map<String, Value>, model: &Map<String, Value>) -> String {
    for source in [model, provider] {
        for field in ["deployment_identity", "deployment_id", "deployment"] {
            let Some(value) = source.get(field).and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if !value.is_empty()
                && value.len() <= 256
                && value.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b':' | b'-')
                })
            {
                return value.to_owned();
            }
        }
    }
    "default".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolObservationKey {
    endpoint_fingerprint: String,
    deployment_identity: String,
    upstream_model: String,
}

fn encode_upstream_model(provider: &Map<String, Value>, upstream_model: &str) -> String {
    let has_provider_prefix = provider
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| upstream_model.strip_prefix(id))
        .is_some_and(|suffix| suffix.starts_with('/'));
    if upstream_model.len() <= 256
        && upstream_model.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b':' | b'-' | b'@')
        })
        && !has_provider_prefix
        && !upstream_model.starts_with("@sha256:")
    {
        upstream_model.to_owned()
    } else {
        format!("@sha256:{:x}", Sha256::digest(upstream_model.as_bytes()))
    }
}

impl ProtocolObservationKey {
    pub fn from_route(route: &ResolvedRoute) -> Self {
        Self::new(
            route.provider.value(),
            route.model.value(),
            &route.upstream_model,
        )
    }

    pub fn from_model(provider: &Map<String, Value>, model: &Map<String, Value>) -> Self {
        let model_id = model.get("id").and_then(Value::as_str).unwrap_or_default();
        let upstream_model = resolved_upstream_model(provider, model, model_id);
        Self::new(provider, model, &upstream_model)
    }

    fn new(
        provider: &Map<String, Value>,
        model: &Map<String, Value>,
        upstream_model: &str,
    ) -> Self {
        let endpoint_fingerprint = if let Some(vertex) = provider.get("vertex") {
            let project = &vertex["project"];
            let api_key =
                provider.get("auth_mode").and_then(Value::as_str) == Some("vertex_api_key");
            let location = if api_key && project == "" {
                "global"
            } else {
                vertex["location"].as_str().unwrap_or_default()
            };
            let endpoint = json!(["vertex", project, location, api_key]).to_string();
            format!("sha256:{:x}", Sha256::digest(endpoint.as_bytes()))
        } else {
            endpoint_fingerprint(provider.get("base_url").and_then(Value::as_str))
        };
        Self {
            endpoint_fingerprint,
            deployment_identity: deployment_identity(provider, model),
            upstream_model: encode_upstream_model(provider, upstream_model),
        }
    }

    fn fields(&self) -> [(&'static str, &str); 3] {
        [
            ("endpoint_fingerprint", &self.endpoint_fingerprint),
            ("deployment_identity", &self.deployment_identity),
            ("upstream_model", &self.upstream_model),
        ]
    }

    pub fn matches_observation(&self, observation: &Value) -> bool {
        self.fields()
            .into_iter()
            .all(|(field, expected)| observation[field].as_str() == Some(expected))
    }

    pub(crate) fn matches_partial_observation(&self, observation: &Value) -> bool {
        self.fields().into_iter().all(|(field, expected)| {
            observation[field]
                .as_str()
                .is_none_or(|value| value.is_empty() || value == expected)
        })
    }

    pub fn observation(&self, observed_at: &str) -> Value {
        let mut observation = json!({
            "source": "observed",
            "confidence": 1.0,
            "observed_at": observed_at,
        });
        for (field, value) in self.fields() {
            observation[field] = json!(value);
        }
        observation
    }
}

pub fn classify_dialect(provider: &Map<String, Value>) -> Dialect {
    match provider.get("protocol").and_then(Value::as_str) {
        Some("responses")
            if matches!(
                provider.get("auth_mode").and_then(Value::as_str),
                Some("account" | "forward")
            ) =>
        {
            Dialect::CodexNative
        }
        Some("responses") => Dialect::PortableResponses,
        Some("anthropic_messages") => Dialect::AnthropicMessages,
        _ => Dialect::ChatCompletions,
    }
}

fn protocol(provider: &Map<String, Value>) -> Result<Protocol, RouteResolutionError> {
    match provider.get("protocol").and_then(Value::as_str) {
        Some("auto") => Ok(Protocol::Auto),
        Some("responses") => Ok(Protocol::Responses),
        Some("chat_completions") => Ok(Protocol::ChatCompletions),
        Some("anthropic_messages") => Ok(Protocol::AnthropicMessages),
        _ => Err(RouteResolutionError::UnsupportedProtocol),
    }
}

pub fn resolved_upstream_model(
    provider: &Map<String, Value>,
    model: &Map<String, Value>,
    requested: &str,
) -> String {
    let prefix = provider
        .get("id")
        .and_then(Value::as_str)
        .map(|id| format!("{id}/"))
        .unwrap_or_else(|| "/".to_owned());
    if let Some(explicit) = model
        .get("upstream_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return explicit
            .strip_prefix(&prefix)
            .filter(|_| prefix != "/")
            .unwrap_or(explicit)
            .to_owned();
    }
    requested
        .strip_prefix(&prefix)
        .filter(|_| prefix != "/")
        .unwrap_or(requested)
        .to_owned()
}

pub fn resolved_route_from_parts(
    requested_model: &str,
    provider: Map<String, Value>,
    model: Map<String, Value>,
    source: RouteSource,
) -> Result<ResolvedRoute, RouteResolutionError> {
    let upstream_model = resolved_upstream_model(&provider, &model, requested_model);
    let protocol = protocol(&provider)?;
    let dialect = classify_dialect(&provider);
    let provider_id = provider
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let fingerprint = endpoint_fingerprint(provider.get("base_url").and_then(Value::as_str));
    let deployment = deployment_identity(&provider, &model);
    Ok(ResolvedRoute::new(
        requested_model,
        upstream_model,
        source,
        provider,
        model,
        protocol,
        dialect,
        provider_id,
        fingerprint,
        deployment,
    )?)
}

impl ResolvedRoute {
    pub fn is_official_codex_backend(&self) -> bool {
        self.dialect == Dialect::CodexNative
            && normalize_endpoint(
                self.provider
                    .value()
                    .get("base_url")
                    .and_then(Value::as_str),
            ) == DEFAULT_CODEX_BASE_URL
    }

    pub fn can_try_cpa_websocket(&self) -> bool {
        let provider = self.provider.value();
        self.protocol == Protocol::Responses
            && self.dialect == Dialect::PortableResponses
            && provider.get("cpa").and_then(Value::as_str) == Some("codex")
            && provider.get("auth_mode").and_then(Value::as_str) == Some("api_key")
            && [provider, self.model.value()].into_iter().all(|source| {
                source
                    .get("websocket")
                    .or_else(|| source.get("capabilities")?.get("websocket"))
                    != Some(&Value::Bool(false))
            })
    }

    /// Return a new immutable route with a concrete negotiated protocol.
    pub fn with_protocol(&self, protocol: Protocol) -> Result<Self, RouteResolutionError> {
        if self.protocol == protocol {
            return Ok(self.clone());
        }
        let mut provider = self.provider.value().clone();
        provider.insert(
            "protocol".to_owned(),
            Value::String(protocol.as_config_str().to_owned()),
        );
        Ok(Self {
            dialect: classify_dialect(&provider),
            provider: crate::OpaqueJson::new(provider).map_err(ValidationError::from)?,
            protocol,
            ..self.clone()
        })
    }
}

/// Resolve an immutable route using injected native catalog access, without filesystem or credential ownership.
pub fn resolve_route<F>(
    config: &Value,
    model_id: &str,
    mut subscription_model: F,
) -> Result<ResolvedRoute, RouteResolutionError>
where
    F: FnMut(&Map<String, Value>, &str, Option<&Map<String, Value>>) -> Option<Map<String, Value>>,
{
    let empty = Map::new();
    let config = config.as_object().unwrap_or(&empty);
    let models = config
        .get("models")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let providers = config
        .get("providers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();

    for model in models.iter().filter_map(Value::as_object) {
        if enabled(model) && model.get("id").and_then(Value::as_str) == Some(model_id) {
            let selected = model.get("provider").and_then(Value::as_str);
            let provider = providers
                .iter()
                .filter_map(Value::as_object)
                .find(|provider| provider.get("id").and_then(Value::as_str) == selected);
            if let Some(provider) = provider.filter(|provider| enabled(provider)) {
                return resolved_route_from_parts(
                    model_id,
                    provider.clone(),
                    model.clone(),
                    RouteSource::ExplicitModel,
                );
            }
            return Err(RouteResolutionError::ProviderUnavailable(
                model_id.to_owned(),
            ));
        }
    }

    let accounts = config
        .get("accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for account in accounts.iter().filter_map(Value::as_object) {
        let prefix = account
            .get("prefix")
            .and_then(Value::as_str)
            .map(|prefix| format!("{prefix}/"))
            .unwrap_or_else(|| "/".to_owned());
        if prefix == "/" || !model_id.starts_with(&prefix) {
            continue;
        }
        if !enabled(account) {
            return Err(RouteResolutionError::ProviderUnavailable(
                model_id.to_owned(),
            ));
        }
        let upstream = &model_id[prefix.len()..];
        if upstream.is_empty() {
            return Err(RouteResolutionError::UnknownModel(model_id.to_owned()));
        }
        let account_id = account
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let provider = Map::from_iter([
            ("id".to_owned(), Value::String(account_id.to_owned())),
            (
                "name".to_owned(),
                Value::String(
                    account
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(account_id)
                        .to_owned(),
                ),
            ),
            (
                "base_url".to_owned(),
                Value::String(codex_base_url(config).to_owned()),
            ),
            ("protocol".to_owned(), Value::String("responses".to_owned())),
            ("auth_mode".to_owned(), Value::String("account".to_owned())),
            ("account".to_owned(), Value::Object(account.clone())),
        ]);
        let model = subscription_model(config, upstream, Some(account))
            .map(|model| native_route_model(model, model_id, upstream))
            .unwrap_or_else(|| route_model(model_id, upstream));
        return resolved_route_from_parts(
            model_id,
            provider,
            model,
            RouteSource::SubscriptionAccount,
        );
    }

    if model_id.contains('/') {
        return Err(RouteResolutionError::UnknownModel(model_id.to_owned()));
    }

    let forward = providers
        .iter()
        .filter_map(Value::as_object)
        .filter(|provider| {
            enabled(provider)
                && provider.get("auth_mode").and_then(Value::as_str) == Some("forward")
        })
        .collect::<Vec<_>>();
    if let [provider] = forward.as_slice() {
        let provider_base = provider
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim_end_matches('/');
        let native_base = codex_base_url(config).trim_end_matches('/');
        let model = if !provider_base.is_empty() && provider_base == native_base {
            subscription_model(config, model_id, None)
                .map(|model| native_route_model(model, model_id, model_id))
        } else {
            None
        }
        .unwrap_or_else(|| route_model(model_id, model_id));
        return resolved_route_from_parts(
            model_id,
            (*provider).clone(),
            model,
            RouteSource::ForwardProvider,
        );
    }

    if forward.is_empty()
        && !model_id.contains('/')
        && let Some(model) = subscription_model(config, model_id, None)
    {
        let mut provider = Map::from_iter([
            ("id".to_owned(), Value::String("codex-native".to_owned())),
            ("name".to_owned(), Value::String("Native Codex".to_owned())),
            (
                "base_url".to_owned(),
                Value::String(
                    config
                        .get("_native_base_url")
                        .and_then(Value::as_str)
                        .unwrap_or_else(|| codex_base_url(config))
                        .to_owned(),
                ),
            ),
            ("protocol".to_owned(), Value::String("responses".to_owned())),
            ("auth_mode".to_owned(), Value::String("forward".to_owned())),
            ("implicit_native".to_owned(), Value::Bool(true)),
        ]);
        if let Some(path) = config
            .get("_native_auth_path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
        {
            provider.insert(
                "_native_auth_path".to_owned(),
                Value::String(path.to_owned()),
            );
        }
        return resolved_route_from_parts(
            model_id,
            provider,
            native_route_model(model, model_id, model_id),
            RouteSource::ImplicitNative,
        );
    }

    Err(RouteResolutionError::UnknownModel(model_id.to_owned()))
}

pub fn resolve_route_without_catalog(
    config: &Value,
    model_id: &str,
) -> Result<ResolvedRoute, RouteResolutionError> {
    resolve_route(config, model_id, |_, _, _| None)
}

fn enabled(value: &Map<String, Value>) -> bool {
    value.get("enabled").and_then(Value::as_bool) != Some(false)
}

fn codex_base_url(config: &Map<String, Value>) -> &str {
    config
        .get("codex_base_url")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_CODEX_BASE_URL)
}

fn route_model(requested: &str, upstream: &str) -> Map<String, Value> {
    Map::from_iter([
        ("id".to_owned(), Value::String(requested.to_owned())),
        ("upstream_id".to_owned(), Value::String(upstream.to_owned())),
    ])
}

fn native_route_model(
    mut model: Map<String, Value>,
    requested: &str,
    upstream: &str,
) -> Map<String, Value> {
    model.insert("id".to_owned(), Value::String(requested.to_owned()));
    model.insert("upstream_id".to_owned(), Value::String(upstream.to_owned()));
    let context_window = model
        .get("context_window")
        .and_then(|value| match value {
            Value::Number(number) => number.as_i64(),
            Value::String(value) => value.parse::<i64>().ok(),
            Value::Bool(value) => Some(i64::from(*value)),
            _ => None,
        })
        .unwrap_or(0);
    if context_window > 0 {
        let mut sources = model
            .get("capability_sources")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if !sources.get("context_window").is_some_and(Value::is_object) {
            sources.insert(
                "context_window".to_owned(),
                serde_json::json!({
                    "source": "official",
                    "confidence": 0.95,
                    "observed_at": null
                }),
            );
        }
        model.insert("capability_sources".to_owned(), Value::Object(sources));
    }
    model
}
