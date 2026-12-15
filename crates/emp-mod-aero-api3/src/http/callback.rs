use super::{Error, RESPONSES};
use crate::engine::Role;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use emp_mod_aero_api3::store::digest;
use emp_transport::SseJsonParser;
use serde_json::{Value, value::to_raw_value};
use std::{collections::BTreeMap, num::NonZeroU16, time::Duration};

pub struct Callback {
    url: String,
    bearer: HeaderValue,
    client: reqwest::Client,
}

impl Callback {
    pub fn new(port: NonZeroU16, bearer: &str) -> Self {
        Self {
            url: format!("http://127.0.0.1:{port}{RESPONSES}"),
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
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(header::AUTHORIZATION, self.bearer.clone());
        Ok(headers)
    }

    pub async fn respond(
        &self,
        headers: &HeaderMap,
        session: &str,
        key: &str,
        role: Role,
        body: Value,
    ) -> Result<Value, Error> {
        let model_hash = digest(&to_raw_value(&body["model"])?)?;
        let role_session = digest(&to_raw_value(&(key, role))?)?;
        let mut response = self
            .client
            .post(&self.url)
            .headers(headers.clone())
            .header(
                "session-id",
                latin1(&format!("{session}:{}", &model_hash[..12]))?,
            )
            .header("x-emp-aero-role-session", role_session)
            .body(serde_json::to_vec(&body)?)
            .send()
            .await
            .map_err(upstream_error)?;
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
                    "EMP returned HTTP {status}: {}",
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
            let mut final_response = None;
            while let Some(chunk) = response.chunk().await.map_err(upstream_error)? {
                accept_events(
                    parser.push(&chunk).map_err(upstream_error)?,
                    &mut final_response,
                )?;
            }
            accept_events(
                parser.finish().map_err(upstream_error)?,
                &mut final_response,
            )?;
            final_response
                .ok_or_else(|| Error::aero(502, "EMP stream ended without a completed response"))?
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

fn accept_events(
    events: Vec<serde_json::Map<String, Value>>,
    final_response: &mut Option<Value>,
) -> Result<(), Error> {
    for mut event in events {
        match event.get("type").and_then(Value::as_str) {
            Some("response.completed") => *final_response = event.remove("response"),
            Some("error" | "response.failed" | "response.incomplete") => {
                return Err(Error::aero(502, "upstream did not complete"));
            }
            _ => {}
        }
    }
    Ok(())
}
