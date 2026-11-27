mod auth;
mod cancellation;
mod context;
mod local_query;
pub(crate) mod model_query;
pub(crate) mod quota;
pub(crate) mod quota_query;
use cancellation::Cancellation;
mod instructions;
#[cfg(test)]
mod instructions_tests;
mod media;
mod output_budget;
mod process;
mod projection;
pub(crate) mod tui;

use crate::app::ServerState;
use crate::services::request_outcome::RequestGuard;
use crate::{modules::callbacks::CallbackCancel, services::disconnect::UpstreamCancel};
use emp_domain::ResolvedRoute;
use emp_router::CompleteResponse;
use process::CancellationReason;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

mod error;
pub(crate) use error::{ClaudeCliError, failure_details, failure_stage};

pub(crate) struct ClaudeCliCompletion {
    pub(crate) response: CompleteResponse,
    pub(crate) route: ResolvedRoute,
}

pub(crate) fn selected(route: &ResolvedRoute) -> bool {
    route
        .provider
        .value()
        .get("execution_backend")
        .and_then(Value::as_str)
        == Some("claude_cli")
}

pub(crate) fn preflight_input(body: &Value) -> Result<(), ClaudeCliError> {
    media::preflight(body).map_err(ClaudeCliError::Failure)
}

pub(crate) use context::{assess_context, context_estimation_payload};

pub(crate) fn execute_complete<'request, Output: AsMut<RequestGuard<'request>>>(
    state: &ServerState,
    route: &ResolvedRoute,
    body: &Value,
    incoming: &BTreeMap<String, String>,
    monitor: Option<&mut UpstreamCancel<'_>>,
    output: &mut Output,
    text: impl FnMut(&mut Output, &str, &str) -> std::io::Result<()>,
) -> Result<ClaudeCliCompletion, ClaudeCliError> {
    let started = Instant::now();
    let result = (|| {
        if let Some(reason) = stop_reason(
            &state.lifecycle.shutdown,
            monitor.as_deref().and_then(UpstreamCancel::callback),
        ) {
            return Err(reason.into());
        }
        preflight_input(body)?;
        let executable = emp_codex::installed_cli::resolve_claude_cli()
            .ok_or(ClaudeCliError::Failure("claude_cli_unavailable"))?;
        tui::execute(
            state,
            route,
            body,
            incoming,
            &executable,
            monitor,
            output,
            text,
        )
    })();
    if let Err(error) = &result {
        let (status, code) = match error {
            ClaudeCliError::Failure(code) => (failure_details(code).0, *code),
            ClaudeCliError::Router(error) => (error.status(), error.error_class().as_str()),
            ClaudeCliError::Disconnected => (499, "client_disconnected"),
            ClaudeCliError::ShuttingDown => (503, "server_shutting_down"),
        };
        output.as_mut().claude_error(error);
        state.backend.diagnostics.journal.event(
            "warning",
            "claude_cli_request_failed",
            &json!({"request_id":crate::services::observation::request::request_id(incoming),"status":status,"error_code":code,
                "stage":failure_stage(error), "error_origin":crate::services::error_origin::claude(error),
                "provider_id":route.provider_id,
                "model_id":route.requested_model,
                "upstream_model":route.upstream_model,
                "reasoning_effort":projection::effort_diagnostic(body),
                "duration_ms":started.elapsed().as_millis() as u64}),
        );
    }
    result
}

fn stop_reason(
    shutdown: &AtomicBool,
    callback: Option<&CallbackCancel>,
) -> Option<CancellationReason> {
    match callback {
        Some(callback) => callback
            .is_cancelled()
            .then_some(CancellationReason::DownstreamDisconnected),
        None => shutdown
            .load(Ordering::Acquire)
            .then_some(CancellationReason::ServerShutdown),
    }
}

impl From<CancellationReason> for ClaudeCliError {
    fn from(reason: CancellationReason) -> Self {
        match reason {
            CancellationReason::ServerShutdown => Self::ShuttingDown,
            CancellationReason::Steering => Self::Failure("claude_cli_interrupted"),
            CancellationReason::DownstreamDisconnected => Self::Disconnected,
        }
    }
}

fn verify_local_subscription(
    config: process::LocalCommandConfig<'_>,
    cancelled: &Cancellation,
    stop: impl FnMut() -> Option<CancellationReason>,
) -> Result<Option<String>, ClaudeCliError> {
    let command = process::auth_status_command(config);
    let stdout = process::run_auth_status(command, cancelled, stop).map_err(|code| match code {
        "claude_cli_shutdown" => ClaudeCliError::ShuttingDown,
        "claude_cli_disconnected" => ClaudeCliError::Disconnected,
        "claude_cli_capacity_unavailable" => ClaudeCliError::Failure(code),
        "claude_cli_timeout" => ClaudeCliError::Failure("claude_cli_auth_status_timeout"),
        _ => ClaudeCliError::Failure("claude_cli_auth_status_unavailable"),
    })?;
    let status = auth::parse_status(&stdout);
    match status {
        auth::LoginStatus::SubscriptionOAuth => Ok(quota::identity(&stdout)),
        auth::LoginStatus::Missing => Err(ClaudeCliError::Failure("claude_cli_login_required")),
        auth::LoginStatus::ApiKey => {
            Err(ClaudeCliError::Failure("claude_cli_subscription_required"))
        }
        auth::LoginStatus::Unknown => {
            Err(ClaudeCliError::Failure("claude_cli_auth_status_unknown"))
        }
    }
}
