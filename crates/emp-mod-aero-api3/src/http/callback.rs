use super::{Error, RESPONSES, events::Output};
use crate::engine::Role;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use emp_mod_aero_api3::store::digest;
use emp_transport::SseJsonParser;
use serde_json::{Value, value::to_raw_value};
use std::{collections::BTreeMap, num::NonZeroU16, time::Duration};

#[derive(Clone)]
pub struct Callback {
    url: String,
    bearer: HeaderValue,
    client: reqwest::Client,
}

impl Callback {
    pub fn new(port: NonZeroU16, bearer: &str) -> Self {
        Self {
            url: format!("http://127.0.0.1:{port}"),
            bearer: HeaderValue::from_str(&format!("Bearer {bearer}")).expect("Core bearer header"),
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(2))
                .build()
                .expect("loopback HTTP client"),
        }
    }

    pub fn headers(
        &self,
        inbound: &HeaderMap,
        metadata: BTreeMap<String, String>,
    ) -> Result<HeaderMap, Error> {
        let operation = inbound
            .get("x-emp-operation")
            .ok_or_else(Error::unavailable)?;
        let mut headers = HeaderMap::new();
        for name in [
            "x-codex-turn-metadata",
            "x-codex-thread-id",
            "x-codex-parent-thread-id",
            "originator",
            "version",
        ] {
            if let Some((_, value)) = metadata
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
            {
                headers.insert(name, latin1(value)?);
            }
        }
        headers.insert("x-emp-operation", operation.clone());
        headers.insert("x-emp-client", HeaderValue::from_static("aero"));
        headers.insert(header::USER_AGENT, HeaderValue::from_static("aero/0.1"));
        headers.insert(header::AUTHORIZATION, self.bearer.clone());
        Ok(headers)
    }
}

pub(crate) struct RoleCallback {
    pub(super) callback: Callback,
    pub(super) headers: HeaderMap,
    pub(super) session: String,
    pub(super) key: String,
}

impl RoleCallback {
    pub async fn respond(
        &self,
        role: Role,
        body: Value,
        output: &mut Output,
    ) -> Result<Value, Error> {
        self.request(RESPONSES, Some(body), Some(role), Some(output))
            .await
    }

    pub async fn request(
        &self,
        path: &str,
        body: Option<Value>,
        role: Option<Role>,
        mut events: Option<&mut Output>,
    ) -> Result<Value, Error> {
        let mut request = self
            .callback
            .client
            .post(format!("{}{path}", self.callback.url))
            .headers(self.headers.clone());
        if let Some(body) = body {
            let model_hash = digest(&to_raw_value(&body["model"])?)?;
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .header(
                    "session-id",
                    latin1(&format!("{}:{}", self.session, &model_hash[..12]))?,
                )
                .body(serde_json::to_vec(&body)?);
        }
        if let Some(role) = role {
            let role_session = digest(&to_raw_value(&(&self.key, role))?)?;
            request = request.header("x-emp-aero-role-session", role_session);
        }
        let mut response = request.send().await.map_err(upstream_error)?;
        if response.status() != StatusCode::OK {
            let status = response.status();
            let mut detail = Vec::new();
            while detail.len() < 4096
                && let Some(chunk) = response.chunk().await.map_err(upstream_error)?
            {
                detail.extend_from_slice(&chunk[..chunk.len().min(4096 - detail.len())]);
            }
            if let Ok(payload) = serde_json::from_slice::<Value>(&detail)
                && let Some(code) = payload["error"]["code"].as_str()
                && (code.starts_with("workspace_")
                    || matches!(
                        code,
                        "aero_recursive_route"
                            | "callback_backend_unsupported"
                            | "history_reconstruction_failed"
                    ))
            {
                return Err(Error(status, payload));
            }
            return Err(Error::aero(
                502,
                &format!(
                    "EMP returned HTTP {}: {}",
                    status.as_u16(),
                    String::from_utf8_lossy(&detail)
                ),
            ));
        }
        let result = if response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|kind| kind.as_bytes().starts_with(b"text/event-stream"))
        {
            let mut parser = SseJsonParser::new();
            loop {
                let Some(chunk) = response.chunk().await.map_err(upstream_error)? else {
                    let tail = parser.finish_frames().map_err(upstream_error)?;
                    break accept_events(tail.into_iter().map(Ok).collect(), events.as_deref_mut())
                        .await?
                        .ok_or_else(|| {
                            Error::aero(502, "EMP stream ended without a completed response")
                        })?;
                };
                if let Some(result) =
                    accept_events(parser.push_frame_results(&chunk), events.as_deref_mut()).await?
                {
                    break result;
                }
            }
        } else {
            serde_json::from_slice(&response.bytes().await.map_err(upstream_error)?)
                .map_err(upstream_error)?
        };
        if !result["status"].is_null() && result["status"] != "completed" {
            return Err(Error::aero(
                502,
                &format!("upstream did not complete: {}", result["status"]),
            ));
        }
        Ok(result)
    }
}

fn latin1(value: &str) -> Result<HeaderValue, Error> {
    let bytes: Result<Vec<_>, _> = value.chars().map(u8::try_from).collect();
    HeaderValue::from_bytes(&bytes.map_err(upstream_error)?).map_err(upstream_error)
}

fn upstream_error(error: impl std::fmt::Display) -> Error {
    Error::aero(502, &format!("EMP response failed: {error}"))
}

async fn accept_events(
    frames: Vec<Result<emp_transport::SseFrame, emp_transport::TransportError>>,
    mut output: Option<&mut Output>,
) -> Result<Option<Value>, Error> {
    for frame in frames {
        let emp_transport::SseFrame::Json(mut event) = frame.map_err(upstream_error)? else {
            continue;
        };
        match event.get("type").and_then(Value::as_str) {
            Some("response.completed") => {
                return event
                    .remove("response")
                    .filter(Value::is_object)
                    .map(Some)
                    .ok_or_else(|| {
                        Error::aero(502, "EMP stream ended without a completed response")
                    });
            }
            Some("error" | "response.failed" | "response.incomplete") => {
                return Err(Error::aero(502, "upstream did not complete"));
            }
            _ => {
                if let Some(output) = output.as_deref_mut() {
                    output.upstream(event).await;
                }
            }
        }
    }
    Ok(None)
}
