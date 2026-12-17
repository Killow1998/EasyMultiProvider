//! Public explanation for a failed request using its immutable selected route.

use emp_domain::ResolvedRoute;
use emp_router::native_http::NativeHttpError;
use emp_transport::{
    FailureClass, normalize_error_class, public_failure_message, status_error_class,
};

fn label(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(96)
        .collect()
}

pub(crate) fn message(
    route: &ResolvedRoute,
    class: FailureClass,
    reason: Option<&str>,
    status: u16,
    output_started: bool,
    local_detail: Option<&str>,
) -> String {
    let source = route
        .provider
        .value()
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(&route.provider_id);
    let cause = local_detail
        .map(str::to_owned)
        .unwrap_or_else(|| public_failure_message(class, reason, status));
    let progress = if output_started {
        "Some output was delivered, but this turn did not complete."
    } else {
        "No output was delivered."
    };
    let action = match (class, reason) {
        _ if route.upstream_model == "codex-auto-review"
            && (matches!(status, 403 | 404) || reason == Some("model_not_found")) =>
        {
            "Switch to manual approval in Codex permissions. 当前来源无法使用自动审查，请在 Codex 权限设置中切换为手动审批。"
        }
        (_, Some("model_not_found")) => {
            "Refresh this source's model list or choose an available model."
        }
        (FailureClass::RateLimit, Some("quota_exhausted")) => {
            "Check this account's quota, wait for recovery, or manually choose another source. Recovery time is unknown unless the upstream provides it."
        }
        (FailureClass::RateLimit, _) => "Wait and retry, or manually choose another source.",
        (FailureClass::UpstreamCapacity, _) => "Wait briefly; you can retry your request.",
        (FailureClass::Auth, _) => "Check this source's credentials in EMP, then retry.",
        (FailureClass::ContextLengthExceeded, _) => {
            "Reduce the input or choose a model with a larger context window."
        }
        (FailureClass::RequestTooLarge, _) => {
            "Reduce image or file sizes to fit the upstream byte-size limit."
        }
        (
            FailureClass::Network
            | FailureClass::DnsFailure
            | FailureClass::TlsFailure
            | FailureClass::ProxyUnavailable
            | FailureClass::ProxyReset
            | FailureClass::ConnectTimeout
            | FailureClass::FirstEventTimeout
            | FailureClass::FirstOutputTimeout
            | FailureClass::IdleAfterOutput
            | FailureClass::Timeout
            | FailureClass::LocalDeadline,
            _,
        ) => "Check the connection, then retry if appropriate.",
        _ if local_detail.is_some() => "",
        _ => "Inspect EMP diagnostics, then retry or manually choose another source.",
    };
    format!(
        "Selected source '{}' and model '{}': {cause} {progress} {action}",
        label(source),
        label(&route.upstream_model),
    )
}

pub(crate) fn annotate_native(error: &mut NativeHttpError, route: &ResolvedRoute) {
    let Some(reason) = error.body["error"]["failure_reason"].as_str() else {
        return;
    };
    let class = normalize_error_class(
        error.body["error"]["type"].as_str(),
        status_error_class(Some(error.status)),
    );
    let original = error.body["error"]["message"].as_str();
    let original = original.map(|value| value.strip_prefix("[Upstream service] ").unwrap_or(value));
    let detail = message(route, class, Some(reason), error.status, false, original);
    error.body["error"]["message"] = crate::services::error_origin::message(
        error.body["error"]["origin"].as_str().unwrap_or("unknown"),
        &detail,
    )
    .into();
}

pub(crate) fn claude_message(route: &ResolvedRoute, cause: &str, stage: &str) -> String {
    let source = route
        .provider
        .value()
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(&route.provider_id);
    let (boundary, progress) = match stage {
        "input_validation" => (
            "while EMP validated the request before starting Claude Code CLI",
            "No request was sent upstream.",
        ),
        "relay_validation" | "relay_request" => (
            "before EMP forwarded the request",
            "No assistant output was delivered.",
        ),
        "cli_process" => (
            "while running Claude Code CLI",
            "No assistant output was delivered; upstream execution and billing are unknown.",
        ),
        "cli_result" | "cli_output" => (
            "while reading the Claude Code result",
            "No assistant output was delivered; upstream execution and billing are unknown.",
        ),
        "upstream_request" => (
            "while contacting the selected service",
            "No assistant output was delivered; upstream execution and billing are unknown.",
        ),
        "output_budget" => (
            "when the upstream response reached its output limit",
            "Reported upstream usage is retained in statistics.",
        ),
        _ => (
            "at an unknown stage",
            "No assistant output was delivered; upstream execution and billing are unknown.",
        ),
    };
    format!(
        "Selected source '{}' and model '{}' (CLI model '{}'): {cause}. Failure occurred {boundary}. {progress}",
        label(source),
        label(&route.requested_model),
        label(&route.upstream_model),
    )
}
