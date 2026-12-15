pub(crate) mod callback;
pub(crate) mod events;

use crate::{engine, profiles::Profile, runtime::Connection};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header, request::Parts},
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use callback::{Callback, RoleCallback};
use emp_mod_aero_api3::store::{Store, StoreError, digest, session_key};
use events::{Frames, Output};
use serde::Deserialize;
use serde_json::{Value, json, value::to_raw_value};
use std::{collections::BTreeMap, num::NonZeroU16, sync::Arc};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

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

async fn respond(State(http): State<Arc<Http>>, request: Request) -> Result<Response, Error> {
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
    if let Err(error) = &result {
        record_failure(&http.store, error).await;
    }
    result
}

async fn record_failure(store: &Store, Error(status, error): &Error) {
    let _ = store
        .record_event(&json!({
            "kind":"request_failed","status":status.as_u16(),"error":error["error"]["message"]
        }))
        .await;
}

async fn respond_authorized(http: &Http, mut parts: Parts, body: Body) -> Result<Response, Error> {
    let callback = http.callback.clone().ok_or_else(Error::unavailable)?;
    let size_error = || Error::aero(400, "request body must be 1..67108864 bytes");
    let payload = to_bytes(body, usize::MAX).await.map_err(|_| size_error())?;
    if payload.is_empty() {
        return Err(size_error());
    }
    let context: Envelope = serde_json::from_slice(&payload)?;
    if payload.len() > BODY_LIMIT && to_raw_value(&context.body)?.get().len() > BODY_LIMIT {
        return Err(size_error());
    }
    drop(payload);
    let session = context.session()?;
    let body = &context.body;
    if parts.uri.path() == COMPACT
        || engine::items(&body["input"])
            .last()
            .is_some_and(|item| item["type"] == "compaction_trigger")
    {
        return Err(Error::unavailable());
    }
    let model = body["model"].as_str().unwrap_or_default().to_owned();
    let profile = context
        .settings
        .into_iter()
        .rev()
        .find(|profile| profile.matches(&model))
        .ok_or_else(|| Error::aero(404, &format!("unknown aero model {model:?}")))?;
    let stream = emp_domain::json_truthy(&body["stream"]);
    let key = session_key(&context.caller_id, &session, &model);
    let cancelled = CancellationToken::new();
    let cancel_on_drop = cancelled.clone().drop_guard();
    let row = http.store.session(key.clone(), &cancelled).await?;
    let previous = row.load().await?;
    let mut state: engine::State = previous
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    let Value::Object(mut fields) = context.body else {
        return Err(Error::aero(400, "request body must be an object"));
    };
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
    let fingerprint = digest(&to_raw_value(&fields)?)?;
    let store = http.store.clone();
    let session_tag = key[..12].to_owned();
    let observe = move |mut event: Value| {
        event["session"] = json!(session_tag);
        if let Some(id) = context.request_id.as_deref().filter(|id| !id.is_empty()) {
            event["request_id"] = json!(id);
        }
        let store = store.clone();
        async move {
            let _ = store.record_event(&event).await;
        }
    };
    if state.request.as_ref() == Some(&fingerprint) {
        observe(json!({"kind":"replay"})).await;
        return Ok(if stream {
            events::stream(|mut frames| async move {
                frames.replay(&state.response).await;
                frames.terminal(&Ok(state.response)).await;
            })
        } else {
            Json(state.response).into_response()
        });
    }
    if (previous.is_none() || !incoming.starts_with(&state.public))
        && incoming.iter().any(|item| item["type"] == "compaction")
    {
        return Err(Error::unavailable());
    }
    fields.remove("input");

    let headers = callback.headers(&parts.headers, context.headers)?;
    let connection = parts.extensions.remove::<Arc<Connection>>();
    let store = http.store.clone();
    let generate = move |frames: Option<Frames>| async move {
        let _cancel_on_drop = cancel_on_drop;
        let mut output = Output::new(&model, frames);
        let upstream = RoleCallback {
            callback,
            headers,
            session,
            key,
        };
        let result = async {
            engine::run(
                &mut state,
                fields,
                &incoming,
                &profile,
                &upstream,
                &mut output,
                observe,
            )
            .await?;
            state.public = incoming;
            state
                .public
                .extend(engine::normalize(output.response["output"].clone()));
            state.request = Some(fingerprint);
            state.response = output.response.clone();
            row.commit(serde_json::to_string(&state)?, connection)
                .await?;
            output.committed().await;
            Ok(())
        }
        .await
        .map(|()| output.response);
        if let Some(mut frames) = output.frames {
            if let Err(error) = &result {
                record_failure(&store, error).await;
            }
            frames.terminal(&result).await;
        }
        result
    };
    if stream {
        Ok(events::stream(|frames| async move {
            let _ = generate(Some(frames)).await;
        }))
    } else {
        generate(None)
            .await
            .map(|response| Json(response).into_response())
    }
}

#[cfg(test)]
mod tests;
