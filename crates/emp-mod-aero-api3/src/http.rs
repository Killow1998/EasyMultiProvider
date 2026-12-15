mod callback;

use crate::{
    engine::{self, Event},
    profiles::Profile,
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header, request::Parts},
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use callback::Callback;
use emp_mod_aero_api3::store::{Store, StoreError, digest, session_key};
use serde::Deserialize;
use serde_json::{Value, json, value::to_raw_value};
use std::{
    collections::BTreeMap,
    num::NonZeroU16,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const RESPONSES: &str = "/v1/responses";
pub const COMPACT: &str = "/v1/responses/compact";
const BODY_LIMIT: usize = 64 * 1024 * 1024;

pub struct Error(StatusCode, Value);

impl Error {
    fn coded(status: u16, code: &str, message: &str) -> Self {
        Self(
            StatusCode::from_u16(status).unwrap(),
            json!({"error":{"type":"aero_error","code":code,"message":message}}),
        )
    }

    pub fn aero(status: u16, message: &str) -> Self {
        Self::coded(status, "aero_error", message)
    }

    fn unavailable() -> Self {
        Self::coded(
            503,
            "aero_runtime_unavailable",
            "The Aero module could not start or connect.",
        )
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let error = &self.1["error"];
        let extra = match error["code"].as_str() {
            Some("aero_session_required") => Some((
                "x-aero-error",
                HeaderValue::from_static("aero_session_required"),
            )),
            Some("history_reconstruction_failed") => error["reason"]
                .as_str()
                .and_then(|reason| HeaderValue::from_str(reason).ok())
                .map(|reason| ("x-aero-history", reason)),
            _ => None,
        };
        let mut response = (self.0, Json(self.1)).into_response();
        if let Some((name, value)) = extra {
            response.headers_mut().insert(name, value);
        }
        response
    }
}

impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::aero(500, "Internal error")
    }
}

impl From<StoreError> for Error {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Cancelled => Self::aero(499, "request cancelled"),
            _ => Self::aero(500, "Aero state unavailable"),
        }
    }
}

#[derive(Deserialize)]
struct Envelope {
    body: Value,
    headers: BTreeMap<String, String>,
    request_id: Option<String>,
    caller_id: String,
    thread_id: Option<String>,
    #[serde(rename = "route_id")]
    _route_id: String,
    settings: Vec<Profile>,
}

impl Envelope {
    fn session(&self) -> Result<String, Error> {
        let cache_key = self.body["prompt_cache_key"].as_str();
        let first = self
            .thread_id
            .as_deref()
            .or_else(|| {
                ["session-id", "session_id", "x-session-id"]
                    .iter()
                    .find_map(|name| self.headers.get(*name).map(String::as_str))
            })
            .or(cache_key);
        let session = first
            .map(|value| value.trim_start_matches([' ', '\t']))
            .and_then(|value| {
                if value.is_empty() {
                    cache_key.map(str::to_owned)
                } else {
                    Some(value.bytes().map(char::from).collect())
                }
            });
        session.filter(|value| !value.is_empty()).ok_or_else(|| {
            Error::coded(
                400,
                "aero_session_required",
                "Aero requires a stable session-id header or prompt_cache_key.",
            )
        })
    }
}

struct Http {
    store: Store,
    bearer: String,
    callback: Option<Callback>,
}

pub fn router(
    store: Store,
    port: Option<NonZeroU16>,
    bearer: String,
    core_bearer: String,
) -> Router {
    Router::new()
        .route(RESPONSES, post(respond))
        .route(COMPACT, post(respond))
        .method_not_allowed_fallback(|| async { StatusCode::NOT_FOUND })
        .layer(middleware::map_response(async |mut response: Response| {
            response
                .headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("close"));
            response
        }))
        .with_state(Arc::new(Http {
            store,
            bearer: format!("Bearer {bearer}"),
            callback: port.map(|port| Callback::new(port, &core_bearer)),
        }))
}

async fn respond(State(http): State<Arc<Http>>, request: Request) -> Result<Json<Value>, Error> {
    let (parts, body) = request.into_parts();
    let bytes = |name| {
        parts
            .headers
            .get(name)
            .map(HeaderValue::as_bytes)
            .unwrap_or_default()
    };
    let origin = bytes(header::ORIGIN);
    if (!origin.is_empty() && origin.strip_prefix(b"http://") != Some(bytes(header::HOST)))
        || !bool::from(http.bearer.as_bytes().ct_eq(bytes(header::AUTHORIZATION)))
    {
        return Err(Error(
            StatusCode::UNAUTHORIZED,
            json!({"error":{"message":"local Codex caller authentication is required"}}),
        ));
    }
    let result = respond_authorized(&http, parts, body).await;
    if let Err(Error(status, error)) = &result {
        let _ = http
            .store
            .record_event(&json!({
                "kind":"request_failed","status":status.as_u16(),"error":error["error"]["message"]
            }))
            .await;
    }
    result
}

async fn respond_authorized(http: &Http, parts: Parts, body: Body) -> Result<Json<Value>, Error> {
    let callback = http.callback.as_ref().ok_or_else(Error::unavailable)?;
    let size_error = || Error::aero(400, "request body must be 1..67108864 bytes");
    let payload = to_bytes(body, usize::MAX).await.map_err(|_| size_error())?;
    if payload.is_empty() {
        return Err(size_error());
    }
    let mut context: Envelope = serde_json::from_slice(&payload)?;
    if payload.len() > BODY_LIMIT && to_raw_value(&context.body)?.get().len() > BODY_LIMIT {
        return Err(size_error());
    }
    drop(payload);
    let session = context.session()?;
    let body = &mut context.body;
    if parts.uri.path() == COMPACT
        || emp_domain::json_truthy(&body["stream"])
        || engine::items(&body["input"])
            .last()
            .is_some_and(|item| item["type"] == "compaction_trigger")
    {
        return Err(Error::unavailable());
    }
    let model = body["model"].as_str().unwrap_or_default().to_owned();
    let profile = context
        .settings
        .iter()
        .rev()
        .find(|profile| profile.matches(&model))
        .ok_or_else(|| Error::aero(404, &format!("unknown aero model {model:?}")))?;
    let key = session_key(&context.caller_id, &session, &model);
    let request_id = context.request_id.as_deref().filter(|id| !id.is_empty());
    let session_tag = &key[..12];
    let store = &http.store;
    let observe = |mut event: Value| async move {
        event["session"] = json!(session_tag);
        if let Some(id) = request_id {
            event["request_id"] = json!(id);
        }
        let _ = store.record_event(&event).await;
    };
    let cancelled = CancellationToken::new();
    let _cancel_on_drop = cancelled.clone().drop_guard();
    let row = http.store.session(key.clone(), &cancelled).await?;
    let previous = row.load().await?;
    let mut state: engine::State = previous
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    let fields = body
        .as_object_mut()
        .ok_or_else(|| Error::aero(400, "request body must be an object"))?;
    let delta = fields.remove("input").unwrap_or_else(|| json!([]));
    let mut incoming = Vec::new();
    if let Some(id) = fields
        .remove("previous_response_id")
        .filter(|id| !id.is_null())
    {
        let latest = if state.request.is_some() {
            &state.response
        } else {
            &state.compact_response
        };
        if id.as_str().is_none_or(str::is_empty)
            || latest["status"] != "completed"
            || id != latest["id"]
        {
            return Err(Error::coded(
                400,
                "previous_response_not_found",
                "The previous response is not the latest completed response for this session and model",
            ));
        }
        if !delta.is_array() && !delta.is_string() {
            return Err(Error::aero(
                400,
                "Continuation input must be text or an array of input items",
            ));
        }
        incoming.clone_from(&state.public);
    }
    incoming.extend(engine::normalize(delta));
    fields.insert("input".into(), json!(incoming));
    let fingerprint = digest(&to_raw_value(fields)?)?;
    if state.request.as_ref() == Some(&fingerprint) {
        observe(json!({"kind":"replay"})).await;
        return Ok(Json(state.response));
    }
    if (previous.is_none() || !incoming.starts_with(&state.public))
        && incoming.iter().any(|item| item["type"] == "compaction")
    {
        return Err(Error::unavailable());
    }
    fields.remove("input");

    let headers = callback.headers(&parts.headers, context.headers)?;
    let mut output = Vec::new();
    let mut usage = Value::Null;
    engine::run(
        &mut state,
        std::mem::take(fields),
        &incoming,
        profile,
        |role, request| callback.respond(&headers, &session, &key, role, request),
        |event| match event {
            Event::Items(items, final_answer) => {
                output.extend(items.into_iter().map(|item| wire_item(item, final_answer)))
            }
            Event::Completed(total) => usage = total,
        },
        observe,
    )
    .await?;

    let response = json!({
        "id":format!("resp_aero_{}", Uuid::new_v4().simple()), "object":"response",
        "created_at":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
        "status":"completed", "model":model, "output":output, "usage":usage,
        "error":null, "incomplete_details":null, "parallel_tool_calls":false
    });
    state.public = incoming;
    state.public.extend(engine::normalize(Value::Array(output)));
    state.request = Some(fingerprint);
    state.response = response.clone();
    row.commit(serde_json::to_string(&state)?).await?;
    Ok(Json(response))
}

fn wire_item(mut item: Value, final_answer: bool) -> Value {
    item["id"] = json!(format!("item_aero_{}", Uuid::new_v4().simple()));
    item["status"] = json!("completed");
    if item["type"] == "message" {
        item["phase"] = json!(if final_answer {
            "final_answer"
        } else {
            "commentary"
        });
        if let Some(parts) = item["content"].as_array_mut() {
            for part in parts
                .iter_mut()
                .filter(|part| part["type"] == "output_text")
            {
                part["annotations"] = json!([]);
            }
        }
    }
    item
}

#[cfg(test)]
mod tests;
