use super::*;
use google_cloud_auth::credentials::{self, AccessTokenCredentials};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use url::Url;

#[cfg(test)]
mod tests;
#[cfg(target_os = "linux")]
mod user_adc;

#[derive(Clone)]
enum VertexCredential {
    Google(AccessTokenCredentials),
    #[cfg(target_os = "linux")]
    User(std::sync::Arc<user_adc::UserCredential>),
}

type CredentialCache = HashMap<String, ([u8; 32], VertexCredential)>;
static CREDENTIALS: OnceLock<Mutex<CredentialCache>> = OnceLock::new();
const CLOUD_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

pub(super) struct GeminiContext {
    scope: String,
    store: std::sync::Arc<dyn emp_domain::SignatureStore>,
}

impl std::fmt::Debug for GeminiContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiContext").finish_non_exhaustive()
    }
}

impl GeminiContext {
    pub(super) fn for_route(
        route: &ResolvedRoute,
        store: Option<&std::sync::Arc<dyn emp_domain::SignatureStore>>,
    ) -> Result<Option<Self>, RouterError> {
        let provider = route.provider.value();
        let Some(vertex) = provider.get("vertex") else {
            return Ok(None);
        };
        let model = route
            .upstream_model
            .strip_prefix("google/")
            .unwrap_or(&route.upstream_model);
        if !model.starts_with("gemini-") {
            return Ok(None);
        }
        let store = store.ok_or_else(|| auth_error("Gemini signature storage is unavailable"))?;
        Ok(Some(Self {
            scope: serde_json::json!([provider["id"], vertex["project"], model]).to_string(),
            store: store.clone(),
        }))
    }

    pub(super) fn remember(&self, item: &Value) -> Result<(), RouterError> {
        let Some(signature) = item
            .pointer("/extra_content/google/thought_signature")
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        let Some(id) = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        self.store
            .put(&self.scope, id, signature)
            .map_err(|_| auth_error("Unable to save Gemini tool signature"))
    }

    pub(super) fn restore(&self, payload: &mut Value) -> Result<(), RouterError> {
        let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        for message in messages {
            let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) else {
                continue;
            };
            for (index, call) in calls.iter_mut().enumerate() {
                let Some(id) = call.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let signature = self
                    .store
                    .get(&self.scope, id)
                    .map_err(|_| auth_error("Unable to read Gemini tool signature"))?;
                if let Some(signature) = signature {
                    call["extra_content"]["google"]["thought_signature"] = Value::String(signature);
                } else if index == 0
                    && call
                        .pointer("/extra_content/google/thought_signature")
                        .is_none()
                {
                    call["extra_content"]["google"]["thought_signature"] =
                        Value::String("skip_thought_signature_validator".to_owned());
                }
            }
        }
        Ok(())
    }
}

pub(super) fn endpoint(route: &ResolvedRoute, stream: bool) -> Result<String, RouterError> {
    let provider = route.provider.value();
    let vertex = provider["vertex"]
        .as_object()
        .expect("normalized Vertex provider");
    let location = vertex["location"].as_str().expect("normalized location");
    let project = vertex["project"].as_str().expect("normalized project");
    let api_key = provider["auth_mode"] == "vertex_api_key";
    let express = api_key && project.is_empty();
    if api_key
        && !route
            .upstream_model
            .strip_prefix("google/")
            .unwrap_or(&route.upstream_model)
            .starts_with("gemini-")
    {
        return Err(invalid_request(
            "Vertex API Key supports Gemini models; other models require Google Cloud credentials",
        ));
    }
    let host = match if express { "global" } else { location } {
        "global" => "aiplatform.googleapis.com".to_owned(),
        "us" | "eu" => format!("aiplatform.{location}.rep.googleapis.com"),
        _ => format!("{location}-aiplatform.googleapis.com"),
    };
    let mut url = Url::parse(&format!("https://{host}/v1")).expect("valid Google URL");
    {
        let mut path = url
            .path_segments_mut()
            .expect("Google URL has path segments");
        path.pop_if_empty();
        if !express {
            path.extend(["projects", project, "locations", location]);
        }
        if route.protocol == Protocol::AnthropicMessages {
            if api_key {
                return Err(invalid_request(
                    "Vertex API Key supports Gemini models; Claude requires Google Cloud credentials",
                ));
            }
            let model = route
                .upstream_model
                .strip_prefix("anthropic/")
                .unwrap_or(&route.upstream_model);
            path.extend(["publishers", "anthropic", "models"]);
            path.push(&format!(
                "{model}:{}",
                if stream {
                    "streamRawPredict"
                } else {
                    "rawPredict"
                }
            ));
        } else if api_key {
            let model = route
                .upstream_model
                .strip_prefix("google/")
                .unwrap_or(&route.upstream_model);
            path.extend(["publishers", "google", "models"]);
            path.push(&format!(
                "{model}:{}",
                if stream {
                    "streamGenerateContent"
                } else {
                    "generateContent"
                }
            ));
        } else {
            path.extend(["endpoints", "openapi", "chat", "completions"]);
        }
    }
    if api_key && stream {
        url.query_pairs_mut().append_pair("alt", "sse");
    }
    Ok(url.into())
}

pub(super) async fn headers(
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            unused_variables,
            reason = "only Linux uses the transport for user ADC"
        )
    )]
    client: &HttpClient,
    provider: &Map<String, Value>,
    incoming: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, RouterError> {
    let mut headers = base_headers(incoming);
    let mode = provider["auth_mode"]
        .as_str()
        .expect("normalized Vertex authentication");
    let secret = provider["api_key"].as_str().unwrap_or_default();
    if mode == "vertex_api_key" {
        if secret.is_empty() {
            return Err(auth_error("Vertex API Key is not configured"));
        }
        headers.insert("x-goog-api-key".to_owned(), secret.to_owned());
        return Ok(headers);
    }
    let mut digest = Sha256::new();
    digest.update(mode.as_bytes());
    digest.update([0]);
    digest.update(secret.as_bytes());
    let fingerprint: [u8; 32] = digest.finalize().into();
    let id = provider["id"].as_str().expect("normalized provider ID");
    let credential = {
        let mut cache = CREDENTIALS
            .get_or_init(Default::default)
            .lock()
            .expect("credential cache lock");
        if let Some((_, credential)) = cache.get(id).filter(|(old, _)| *old == fingerprint) {
            credential.clone()
        } else {
            let credential = load_credential(mode, secret)?;
            cache.insert(id.to_owned(), (fingerprint, credential.clone()));
            credential
        }
    };
    let token = match credential {
        VertexCredential::Google(credential) => {
            credential
                .access_token()
                .await
                .map_err(|_| auth_error("Unable to refresh Google Cloud credentials"))?
                .token
        }
        #[cfg(target_os = "linux")]
        VertexCredential::User(user) => user.access_token(client).await?,
    };
    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    Ok(headers)
}

fn load_credential(mode: &str, secret: &str) -> Result<VertexCredential, RouterError> {
    let credential = if mode == "vertex_adc" {
        #[cfg(target_os = "linux")]
        if let Some(user) = user_adc::UserCredential::load()? {
            return Ok(VertexCredential::User(std::sync::Arc::new(user)));
        }
        credentials::Builder::default()
            .with_scopes([CLOUD_SCOPE])
            .build_access_token_credentials()
    } else {
        let key = serde_json::from_str(secret)
            .map_err(|_| auth_error("Vertex service account JSON is invalid"))?;
        credentials::service_account::Builder::new(key)
            .with_access_specifier(credentials::service_account::AccessSpecifier::from_scopes(
                [CLOUD_SCOPE],
            ))
            .build_access_token_credentials()
    };
    credential
        .map(VertexCredential::Google)
        .map_err(|_| auth_error("Unable to load Google Cloud credentials"))
}

fn auth_error(message: &'static str) -> RouterError {
    RouterError::new(
        RouterErrorKind::MissingCredential,
        503,
        FailureClass::RouterError,
        Some("vertex_credentials_unavailable".to_owned()),
        None,
        message,
    )
}

pub(super) fn gemini_request(
    chat: &Value,
    capabilities: Option<&Map<String, Value>>,
    load_official_models: fn() -> emp_domain::official_models::OfficialModels,
) -> Result<Value, RouterError> {
    let declared = capabilities
        .and_then(|model| model.get("reasoning_levels"))
        .and_then(Value::as_array)
        .filter(|levels| !levels.is_empty());
    let official_levels = if chat["reasoning_effort"].as_str().is_some() && declared.is_none() {
        let model = chat["model"].as_str().unwrap_or_default();
        let model = model.strip_prefix("google/").unwrap_or(model);
        load_official_models().published_reasoning_levels("google_gemini", model)
    } else {
        None
    };
    emp_protocol::gemini::request_for_model(chat, capabilities, official_levels.as_ref())
        .map_err(gemini_error)
}
