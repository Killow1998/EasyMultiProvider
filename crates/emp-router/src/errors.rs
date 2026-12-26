use crate::{RouterError, RouterErrorKind};
use emp_protocol::ProtocolError;
use emp_protocol::anthropic_projection::AnthropicError;
use emp_protocol::portable_responses::{PortableProjectionError, ResponsesValidationError};
use emp_transport::{
    FailureClass, HttpFailureInput, HttpTransportError, HttpTransportErrorKind, http_failure,
};
use serde_json::Value;

pub fn reported_error_status(outer: &Value, inner: &Value) -> Option<u16> {
    [outer, inner].into_iter().find_map(|source| {
        ["status", "status_code"].into_iter().find_map(|key| {
            let status = u16::try_from(source[key].as_u64()?).ok()?;
            (400..600).contains(&status).then_some(status)
        })
    })
}

pub fn stream_error_code(error: &Value) -> &Value {
    if error["code"].as_str().is_some_and(|s| !s.is_empty()) {
        &error["code"]
    } else {
        &error["type"]
    }
}

fn limit_error(code: &str) -> bool {
    matches!(code, "rate_limit_exceeded" | "rate_limit_error")
        || emp_transport::is_quota_exhausted_code(code)
}

pub(crate) fn check_chat_error(value: &Value) -> Result<(), RouterError> {
    let error = &value["error"];
    if !emp_domain::json_truthy(error) {
        return Ok(());
    }
    let reported = reported_error_status(error, value);
    let code = error["code"].as_str();
    let kind = error["type"].as_str();
    let status = reported.or_else(|| {
        [code, kind]
            .into_iter()
            .flatten()
            .find_map(|field| match field {
                "model_not_found" => Some(404),
                field if limit_error(field) => Some(429),
                "invalid_request_error"
                | "invalid_parameter"
                | "unsupported_parameter"
                | "unsupported_value"
                | "context_length_exceeded" => Some(400),
                _ => None,
            })
    });
    let message = error["message"]
        .as_str()
        .or_else(|| error.as_str())
        .unwrap_or("");
    let failure = http_failure(HttpFailureInput {
        status: status.unwrap_or(502),
        detail: message,
        upstream_code: code.or(kind),
        proxy_evidence: false,
        retry_after_seconds: error["retry_after_seconds"].as_u64(),
    });
    let mut fields = serde_json::Map::new();
    if let Some(status) = reported {
        fields.insert("upstream_status".into(), status.into());
    }
    let mut detail = match reported {
        Some(status) => format!("Chat Completions reported status {status}"),
        None => "Chat Completions error (no upstream status reported)".to_owned(),
    };
    for (name, field) in [
        ("upstream_code", code),
        ("upstream_type", kind),
        ("param", error["param"].as_str()),
    ] {
        if let Some(text) = field.filter(|s| {
            s.len() <= 96
                && !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-[]".contains(&b))
        }) {
            let text = emp_domain::redaction::redact_sensitive_text(text);
            detail.push_str(&format!("; {name}: {text}"));
            fields.insert(name.into(), text.into());
        }
    }
    if !message.is_empty() {
        detail.push_str(": ");
        detail.push_str(message);
    }
    let class = match failure.error_class {
        FailureClass::RouterError if (400..500).contains(&failure.status) => {
            FailureClass::ProtocolRejection
        }
        FailureClass::Upstream5xx if status.is_none() => FailureClass::ProtocolError,
        class => class,
    };
    let mut rejection = RouterError::new(
        RouterErrorKind::Upstream,
        failure.status,
        class,
        if class == FailureClass::ProtocolError {
            Some("upstream_error".to_owned())
        } else {
            failure.failure_reason
        },
        failure.retry_after_seconds,
        crate::upstream_rejection::bounded_detail(&detail),
    );
    rejection.upstream_fields = Some(Box::new(fields));
    Err(rejection)
}

pub fn upstream_retry_advice(event: &Value) -> Option<RouterError> {
    let failure = event_failure(event)?;
    let delay = failure.retry_after_seconds.filter(|delay| *delay > 0)?;
    Some(RouterError::new(
        RouterErrorKind::Upstream,
        failure.status,
        failure.error_class,
        failure.failure_reason,
        Some(delay),
        "The upstream requested a delay.",
    ))
}

fn event_failure(event: &Value) -> Option<emp_transport::UpstreamFailure> {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    if !matches!(kind, "" | "error" | "response.failed") {
        return None;
    }
    let error = if kind == "response.failed" {
        event.get("response")?.get("error")?
    } else {
        event.get("error")?
    };
    error.is_object().then(|| stream_failure(event, error))
}

pub fn stream_failure(event: &Value, error: &Value) -> emp_transport::UpstreamFailure {
    let code = stream_error_code(error).as_str();
    let status = reported_error_status(event, error).unwrap_or_else(|| {
        if code.is_some_and(limit_error) {
            429
        } else {
            502
        }
    });
    http_failure(HttpFailureInput {
        status,
        detail: error["message"].as_str().unwrap_or(""),
        upstream_code: code,
        proxy_evidence: false,
        retry_after_seconds: error
            .get("retry_after_seconds")
            .and_then(Value::as_u64)
            .or_else(|| {
                let headers = error
                    .get("headers")
                    .or_else(|| event.get("headers"))?
                    .as_object()?;
                let (_, value) = headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))?;
                crate::parse_retry_after(value.as_str())
            }),
    })
}

pub fn normalize_upstream_error_event(event: &mut Value) -> Option<emp_transport::UpstreamFailure> {
    let mut failure = event_failure(event)?;
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        failure.error_class,
        FailureClass::UpstreamCapacity | FailureClass::RequestTooLarge
    ) {
        return None;
    }
    failure.terminal_event = true;
    let error = if kind == "response.failed" {
        &mut event["response"]["error"]
    } else {
        &mut event["error"]
    };
    error["code"] = failure.failure_reason.clone().into();
    error["error_class"] = failure.error_class.as_str().into();
    error["failure_reason"] = failure.failure_reason.clone().into();
    error["status"] = failure.status.into();
    error["origin"] = "upstream".into();
    error["message"] = emp_transport::public_failure_message(
        failure.error_class,
        failure.failure_reason.as_deref(),
        failure.status,
    )
    .into();
    if event.get("type").is_none() {
        event["type"] = "error".into();
    }
    Some(failure)
}

pub fn upstream_error(status: u16, raw: &[u8], retry_after_seconds: Option<u64>) -> RouterError {
    let rejection = crate::upstream_rejection::details(status, "", raw);
    let failure = http_failure(HttpFailureInput {
        status,
        detail: &String::from_utf8_lossy(raw),
        upstream_code: rejection.classifier(),
        proxy_evidence: false,
        retry_after_seconds,
    });
    RouterError::new(
        RouterErrorKind::Upstream,
        failure.status,
        failure.error_class,
        failure.failure_reason,
        failure.retry_after_seconds,
        rejection.detail,
    )
}

impl From<ResponsesValidationError> for RouterError {
    fn from(error: ResponsesValidationError) -> Self {
        responses_validation_error(error)
    }
}

pub(super) fn invalid_request(message: &'static str) -> RouterError {
    RouterError::new(
        RouterErrorKind::InvalidRequest,
        422,
        FailureClass::RouterError,
        Some("invalid_request".to_owned()),
        None,
        message,
    )
}

pub(super) fn gemini_error(error: ProtocolError) -> RouterError {
    invalid_request(error.message())
}

pub(super) fn unresolved_protocol() -> RouterError {
    RouterError::new(
        RouterErrorKind::UnsupportedProtocol,
        501,
        FailureClass::ProtocolRejection,
        Some("protocol_not_negotiated".to_owned()),
        None,
        "automatic protocol must be negotiated before external routing",
    )
}

pub(super) fn protocol_error(error: ProtocolError) -> RouterError {
    RouterError::new(
        RouterErrorKind::Protocol,
        error.status(),
        match error.error_class() {
            "invalid_request" => FailureClass::RouterError,
            "stream_incomplete" => FailureClass::StreamIncomplete,
            _ => FailureClass::ProtocolError,
        },
        Some(error.error_class().to_owned()),
        None,
        error.message(),
    )
}

pub(super) fn anthropic_error(error: AnthropicError) -> RouterError {
    RouterError::new(
        RouterErrorKind::Protocol,
        error.status(),
        match error.error_class() {
            "invalid_request" => FailureClass::RouterError,
            "stream_incomplete" => FailureClass::StreamIncomplete,
            _ => FailureClass::ProtocolError,
        },
        Some(error.error_class().to_owned()),
        None,
        error.message,
    )
}

pub(super) fn portable_request_error(error: PortableProjectionError) -> RouterError {
    RouterError::new(
        RouterErrorKind::InvalidRequest,
        422,
        FailureClass::RouterError,
        Some(error.failure_class().to_owned()),
        None,
        "portable Responses request projection failed",
    )
}

pub(super) fn portable_response_error(_error: PortableProjectionError) -> RouterError {
    RouterError::new(
        RouterErrorKind::Protocol,
        502,
        FailureClass::ProtocolError,
        None,
        None,
        "external Responses response projection failed",
    )
}

pub(super) fn responses_validation_error(error: ResponsesValidationError) -> RouterError {
    RouterError::new(
        RouterErrorKind::Protocol,
        502,
        FailureClass::ProtocolError,
        None,
        None,
        error.message(),
    )
}

pub(super) fn transport_error(error: HttpTransportError) -> RouterError {
    let (status, error_class, reason) = match error.kind() {
        HttpTransportErrorKind::InvalidRequest => {
            (422, FailureClass::RouterError, "invalid_request")
        }
        HttpTransportErrorKind::ClientBuild => (503, FailureClass::Network, "client_build_failed"),
        HttpTransportErrorKind::ConnectTimeout => {
            (504, FailureClass::ConnectTimeout, "connect_timeout")
        }
        HttpTransportErrorKind::ReadTimeout => (504, FailureClass::Timeout, "read_timeout"),
        HttpTransportErrorKind::ResponseTooLarge => {
            (502, FailureClass::ProtocolError, "upstream_body_too_large")
        }
        HttpTransportErrorKind::Network => (503, FailureClass::Network, "network"),
        HttpTransportErrorKind::DnsFailure => (503, FailureClass::DnsFailure, "dns_failure"),
        HttpTransportErrorKind::TlsFailure => (502, FailureClass::TlsFailure, "tls_failure"),
        HttpTransportErrorKind::ProxyUnavailable => {
            (503, FailureClass::ProxyUnavailable, "proxy_unavailable")
        }
        HttpTransportErrorKind::RedirectDisabled => {
            (502, FailureClass::ProtocolError, "redirect_disabled")
        }
    };
    RouterError::new(
        RouterErrorKind::Transport,
        status,
        error_class,
        Some(reason.to_owned()),
        None,
        "upstream transport failed",
    )
}

pub(super) fn tool_request_error(message: &'static str) -> RouterError {
    RouterError::new(
        RouterErrorKind::InvalidRequest,
        422,
        FailureClass::RouterError,
        None,
        None,
        message,
    )
}
pub(super) fn tool_response_error(message: &'static str) -> RouterError {
    RouterError::new(
        RouterErrorKind::Protocol,
        502,
        FailureClass::ProtocolError,
        None,
        None,
        message,
    )
}
