//! Decode and redact untrusted upstream HTTP rejection bodies.
use emp_domain::json_truthy;
use serde_json::Value;

pub(crate) struct Rejection {
    pub code: Option<String>,
    kind: Option<String>,
    pub detail: String,
}

impl Rejection {
    pub fn classifier(&self) -> Option<&str> {
        self.code.as_deref().or(self.kind.as_deref())
    }
}

pub(crate) fn details(status: u16, content_type: &str, raw: &[u8]) -> Rejection {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let decoded = String::from_utf8_lossy(raw);
    let stripped = decoded.trim_start().to_lowercase();
    if matches!(media.as_str(), "text/html" | "application/xhtml+xml")
        || stripped.starts_with("<html")
        || stripped.starts_with("<!doctype html")
    {
        return Rejection {
            code: None,
            kind: None,
            detail: format!("HTTP {status}: upstream returned an HTML error page."),
        };
    }
    let mut detail = decoded.to_string();
    let mut code = None;
    let mut kind = None;
    let mut parameter = None;
    if (media.contains("json") || stripped.starts_with(['{', '[']))
        && let Ok(value) = serde_json::from_str::<Value>(&decoded)
    {
        let nested = if value.is_object() {
            value
                .get("error")
                .filter(|value| json_truthy(value))
                .or_else(|| value.get("message").filter(|value| json_truthy(value)))
                .or_else(|| value.get("detail").filter(|value| json_truthy(value)))
                .unwrap_or(&value)
        } else {
            &value
        };
        code = nested
            .get("code")
            .and_then(Value::as_str)
            .filter(|code| !code.is_empty())
            .map(emp_domain::redaction::redact_sensitive_text);
        kind = nested
            .get("type")
            .and_then(Value::as_str)
            .map(emp_domain::redaction::redact_sensitive_text);
        parameter = nested
            .get("param")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let nested = if nested.is_object() {
            ["message", "type", "code"]
                .iter()
                .find_map(|key| nested.get(key).filter(|value| json_truthy(value)))
                .unwrap_or(nested)
        } else {
            nested
        };
        detail = nested
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| "Upstream returned an error without a readable message.".to_owned());
    }
    let mut metadata = Vec::new();
    if let Some(code) = &code {
        metadata.push(format!("code: {code}"));
    } else if let Some(kind) = &kind {
        metadata.push(format!("type: {kind}"));
    }
    if let Some(parameter) = parameter {
        metadata.push(format!("parameter: {parameter}"));
    }
    let metadata = if metadata.is_empty() {
        String::new()
    } else {
        format!(" [{}]", metadata.join("; "))
    };
    if detail.trim().is_empty() {
        detail = "Upstream returned an empty error response.".to_owned();
    }
    Rejection {
        code,
        kind,
        detail: bounded_detail(&format!("HTTP {status}{metadata}: {detail}")),
    }
}

pub(crate) fn bounded_detail(raw: &str) -> String {
    let mut detail = emp_domain::redaction::redact_sensitive_text(raw);
    detail = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    if detail.chars().count() > 512 {
        detail = detail
            .chars()
            .take(509)
            .collect::<String>()
            .trim_end()
            .to_owned()
            + "...";
    }
    detail
}
