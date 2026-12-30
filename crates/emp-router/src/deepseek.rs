use crate::{Dialect, Protocol, ResolvedRoute};
use emp_protocol::DEEPSEEK_REASONING_TOKEN_PREFIX;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use url::Url;

fn model_supported(route: &ResolvedRoute) -> bool {
    matches!(
        route.upstream_model.rsplit('/').next(),
        Some("deepseek-v4-pro" | "deepseek-flash" | "deepseek-v4-flash")
    )
}

fn api_key_provider(provider: &Map<String, Value>) -> bool {
    matches!(
        provider.get("auth_mode").and_then(Value::as_str),
        None | Some("api_key")
    ) && !provider.contains_key("vertex")
        && !provider.contains_key("cpa")
}

pub fn preserves_deepseek_reasoning(route: &ResolvedRoute) -> bool {
    model_supported(route)
        && matches!(
            route.dialect,
            Dialect::ChatCompletions | Dialect::PortableResponses
        )
        && api_key_provider(route.provider.value())
}

pub(super) fn official_auto_protocol(route: &ResolvedRoute) -> Option<Protocol> {
    official_base(route).map(|(_, protocol)| protocol)
}

pub(super) fn official_endpoint(route: &ResolvedRoute) -> Option<String> {
    let (base, _) = official_base(route)?;
    let suffix = match route.protocol {
        Protocol::Responses => "/responses",
        Protocol::ChatCompletions => "/chat/completions",
        _ => return None,
    };
    Some(format!("{base}{suffix}"))
}

fn official_base(route: &ResolvedRoute) -> Option<(&'static str, Protocol)> {
    if !matches!(
        route.upstream_model.as_str(),
        "deepseek-v4-pro" | "deepseek-flash"
    ) {
        return None;
    }
    let provider = route.provider.value();
    let url = Url::parse(provider.get("base_url")?.as_str()?.trim()).ok()?;
    if !api_key_provider(provider)
        || url.scheme() != "https"
        || url.host_str() != Some("api.deepseek.com")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let root = "https://api.deepseek.com";
    let v1 = "https://api.deepseek.com/v1";
    match url.path().trim_end_matches('/') {
        "" | "/responses" => Some((root, Protocol::Responses)),
        "/v1" | "/v1/responses" => Some((v1, Protocol::Responses)),
        "/chat/completions" => Some((root, Protocol::ChatCompletions)),
        "/v1/chat/completions" => Some((v1, Protocol::ChatCompletions)),
        _ => None,
    }
}

pub(super) struct ReasoningContext {
    scope: String,
    codec: Arc<dyn DeepSeekReasoningCodec>,
    sealed_output: BTreeMap<String, String>,
}

pub trait DeepSeekReasoningCodec: Send + Sync {
    fn seal(&self, state: &Value) -> String;
    fn open(&self, token: &str) -> Option<Value>;
}

impl fmt::Debug for ReasoningContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReasoningContext")
            .finish_non_exhaustive()
    }
}

impl ReasoningContext {
    pub(super) fn for_route(
        route: &ResolvedRoute,
        endpoint: &str,
        body: &Value,
        incoming: &BTreeMap<String, String>,
        codec: Option<&Arc<dyn DeepSeekReasoningCodec>>,
    ) -> Option<Self> {
        let provider = route.provider.value();
        if !preserves_deepseek_reasoning(route) {
            return None;
        }
        let header = |name: &str| {
            incoming
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        let session = ["session-id", "x-session-id", "session_id"]
            .into_iter()
            .find_map(header)
            .or_else(|| body["metadata"]["session_id"].as_str());
        let thread = header("thread-id").or_else(|| body["metadata"]["thread_id"].as_str());
        let scope = json!([
            route.provider_id,
            endpoint,
            route.deployment_identity,
            route.upstream_model,
            route.protocol.as_config_str(),
            provider["api_key"],
            header("authorization"),
            header("x-emp-caller-id"),
            session,
            thread
        ]);
        Some(Self {
            scope: format!(
                "deepseek1:{:x}",
                Sha256::digest(scope.to_string().as_bytes())
            ),
            codec: codec?.clone(),
            sealed_output: BTreeMap::new(),
        })
    }

    pub(super) fn restore(&self, body: &Value) -> BTreeMap<usize, Value> {
        let items = match body.get("input") {
            Some(Value::Array(items)) => items.as_slice(),
            Some(item @ Value::Object(_)) => std::slice::from_ref(item),
            _ => return BTreeMap::new(),
        };
        let mut restored = BTreeMap::new();
        for (index, item) in items.iter().enumerate() {
            if item["type"] != "reasoning" {
                continue;
            }
            let Some(token) = item["encrypted_content"]
                .as_str()
                .and_then(|state| state.strip_prefix(DEEPSEEK_REASONING_TOKEN_PREFIX))
            else {
                continue;
            };
            if let Some(mut state) = self.codec.open(token)
                && state["scope"] == self.scope
                && state["content"].is_array()
            {
                restored.insert(index, state["content"].take());
            }
        }
        restored
    }

    pub(super) fn protect_item(&mut self, item: &mut Value, completed: bool) {
        if item["type"] != "reasoning" {
            return;
        }
        item.as_object_mut()
            .expect("reasoning object")
            .remove("encrypted_content");
        if !completed {
            return;
        }
        let Some(id) = item["id"].as_str() else {
            return;
        };
        let token = if let Some(token) = self.sealed_output.get(id) {
            token.clone()
        } else {
            let Some(content) = item["content"].as_array().filter(|parts| {
                !parts.is_empty()
                    && parts
                        .iter()
                        .all(|part| part["type"] == "reasoning_text" && part["text"].is_string())
            }) else {
                return;
            };
            let token = self
                .codec
                .seal(&json!({"scope": self.scope, "content": content}));
            self.sealed_output.insert(id.to_owned(), token.clone());
            token
        };
        item["encrypted_content"] = json!(format!("{DEEPSEEK_REASONING_TOKEN_PREFIX}{token}"));
    }

    pub(super) fn protect_response(&mut self, response: &mut Value, completed: bool) {
        if let Some(items) = response.get_mut("output").and_then(Value::as_array_mut) {
            for item in items {
                self.protect_item(item, completed);
            }
        }
    }
}

pub(super) fn chat_reasoning(content: BTreeMap<usize, Value>) -> BTreeMap<usize, String> {
    content
        .into_iter()
        .filter_map(|(index, content)| {
            let content = content.as_array()?;
            Some((
                index,
                content
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect(),
            ))
        })
        .collect()
}
