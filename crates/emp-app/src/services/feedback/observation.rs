use super::Feedback;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Cause {
    Network,
    SignInRequired,
    QuotaExhausted,
    Expected,
    Unexpected,
    Unclassified,
}

impl Cause {
    pub(crate) fn request(origin: &Value, class: &Value, status: Option<u16>) -> Option<Self> {
        match class.as_str().unwrap_or_default() {
            "client_cancelled" | "client_disconnect" | "server_draining" => None,
            "network"
            | "network_error"
            | "timeout"
            | "connect_timeout"
            | "dns_failure"
            | "upstream_timeout"
            | "connection_error"
            | "tls_failure"
            | "proxy_unavailable"
            | "upstream_504"
            | "first_event_timeout"
            | "first_output_timeout"
            | "idle_after_output"
            | "local_deadline"
            | "proxy_reset" => Some(Self::Network),
            "auth" | "authentication" | "authentication_error" | "unauthorized" => {
                Some(Self::SignInRequired)
            }
            "quota" | "quota_exhausted" | "insufficient_quota" | "rate_limit"
            | "payment_required" => Some(Self::QuotaExhausted),
            "output_limit"
            | "content_filter"
            | "context_length_exceeded"
            | "request_too_large"
            | "protocol_rejection" => Some(Self::Expected),
            "stream_error" | "stream_incomplete" if origin == "transport" => Some(Self::Network),
            "upstream_5xx"
            | "router_error"
            | "protocol_error"
            | "stream_error"
            | "stream_incomplete"
            | "malformed_terminal"
            | "history_reconstruction_failed"
            | "external_compaction_failed"
            | "upstream_capacity" => Some(Self::Unexpected),
            _ if origin == "transport" => Some(Self::Network),
            _ => Some(Self::status(status)),
        }
    }

    pub(crate) fn status(status: Option<u16>) -> Self {
        match status {
            Some(401) => Self::SignInRequired,
            Some(402 | 429) => Self::QuotaExhausted,
            Some(400 | 403 | 404 | 405 | 409 | 413 | 422) => Self::Expected,
            Some(500..=599) => Self::Unexpected,
            _ => Self::Unclassified,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Failed,
    Partial,
    AutomaticRecovery,
    SucceededLater,
    Unknown,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Stage {
    name: String,
    failed: bool,
    duration_ms: u64,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Summary {
    pub operation: String,
    pub stage: String,
    pub outcome: Outcome,
    pub cause: Cause,
    pub status: Option<u16>,
    pub occurrences: u32,
    pub span_seconds: i64,
    pub duration_ms: u64,
    pub version: String,
    pub stages: Vec<Stage>,
}

impl Summary {
    pub fn public_markdown(&self, chinese: bool) -> String {
        let (operation, outcome) = if chinese {
            ("操作", "结果")
        } else {
            ("Operation", "Outcome")
        };
        let mut text = format!(
            "{operation}: `{}`\n\n{outcome}: `{}`\n",
            self.operation,
            serde_json::to_value(self.outcome)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default()
        );
        if let Some(status) = self.status {
            text.push_str(&format!("\nHTTP: {status}\n"));
        }
        text
    }

    pub(super) fn new(
        operation: &str,
        stage: &str,
        outcome: Outcome,
        cause: Cause,
        status: Option<u16>,
        duration_ms: u64,
        stages: Vec<Stage>,
    ) -> Self {
        Self {
            operation: operation.to_owned(),
            stage: stage.to_owned(),
            outcome,
            cause,
            status,
            occurrences: 1,
            span_seconds: 0,
            duration_ms,
            version: crate::VERSION.to_owned(),
            stages,
        }
    }

    pub(super) fn unread(&self) -> bool {
        self.cause == Cause::Unexpected
            && matches!(self.outcome, Outcome::Failed | Outcome::Partial)
    }

    pub(super) fn account_sign_in_notice(&self) -> bool {
        self.operation == "quota_read"
            && self.cause == Cause::SignInRequired
            && self.status != Some(403)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Issue {
    pub id: Uuid,
    pub first_at: i64,
    pub updated_at: i64,
    pub unread: bool,
    pub summary: Summary,
    #[serde(default)]
    pub continuation_required: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Continuation<'a> {
    Rejected,
    Completed(&'a str),
}

pub(super) struct Finished<'a> {
    pub group: Option<&'a str>,
    pub reference: Option<&'a str>,
    pub operation: &'a str,
    pub summary: Option<Summary>,
    pub heals: Option<&'a str>,
    pub continuation: Option<Continuation<'a>>,
    pub automatic: bool,
}

pub(crate) enum ServiceRead {
    ClaudePoolQuota,
    CodexPoolQuota,
    ProviderBalance,
}

impl Feedback {
    pub(crate) fn observe_operation(
        &self,
        epoch: u64,
        fields: &Value,
        classified: Option<(Cause, Option<u16>, bool)>,
        subject: Option<&str>,
        automatic: bool,
    ) {
        if !self.is_current(epoch) {
            return;
        }
        let Some(operation) = operation(fields["operation"].as_str().unwrap_or_default()) else {
            return;
        };
        let steps: Vec<_> = fields["stages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|step| {
                Some(Stage {
                    name: stage(step["stage"].as_str()?)?.into(),
                    failed: step["outcome"] == "failed",
                    duration_ms: step["duration_ms"].as_u64()?,
                })
            })
            .collect();
        let failed_stage = steps.iter().rev().find(|step| step.failed);
        let (cause, status, partial) = classified.unwrap_or((Cause::Unclassified, None, false));
        let outcome = match fields["outcome"].as_str() {
            Some("failed") if classified.is_some() || failed_stage.is_some() => {
                Some(Outcome::Failed)
            }
            Some("completed") if partial => Some(Outcome::Partial),
            Some("completed") => None,
            Some("interrupted") => Some(Outcome::Unknown),
            _ => return,
        };
        let stage = failed_stage
            .map(|step| step.name.as_str())
            .or_else(|| stage(fields["last_stage"].as_str()?))
            .unwrap_or("prepare");
        let summary = outcome.map(|outcome| {
            Summary::new(
                operation,
                stage,
                outcome,
                cause,
                status,
                fields["duration_ms"].as_u64().unwrap_or(0),
                steps.clone(),
            )
        });
        let group = subject.or_else(|| {
            matches!(
                operation,
                "quit"
                    | "integration_enable"
                    | "integration_restore"
                    | "integration_reload"
                    | "integration_verify"
                    | "configuration_update"
                    | "catalog_preference"
            )
            .then_some("core")
        });
        self.record(
            epoch,
            Finished {
                group,
                reference: fields["request_id"].as_str(),
                operation,
                summary,
                heals: (operation == "quota_read").then_some("quota_reset"),
                continuation: None,
                automatic,
            },
        );
    }

    pub(crate) fn observe_service_read(
        &self,
        epoch: u64,
        reference: Option<&str>,
        subject: &str,
        read: ServiceRead,
        failure: Option<(Cause, Option<u16>)>,
        duration_ms: u64,
    ) {
        let (operation, stage, automatic) = match read {
            ServiceRead::ClaudePoolQuota => {
                ("claude_pool_quota", "refresh_quota", reference.is_none())
            }
            ServiceRead::CodexPoolQuota => {
                ("codex_pool_quota", "refresh_quota", reference.is_none())
            }
            ServiceRead::ProviderBalance => ("provider_balance", "read_balance", false),
        };
        self.record(
            epoch,
            Finished {
                group: Some(subject),
                reference,
                operation,
                heals: None,
                continuation: None,
                automatic,
                summary: failure.map(|(cause, status)| {
                    Summary::new(
                        operation,
                        stage,
                        Outcome::Failed,
                        cause,
                        status,
                        duration_ms,
                        Vec::new(),
                    )
                }),
            },
        );
    }

    pub(crate) fn observe_call(&self, epoch: u64, event: &Value, group: Option<&str>) {
        if !self.is_current(epoch) {
            return;
        }
        let operation = match event["route"].as_str().unwrap_or_default() {
            "responses" => "responses",
            "compact" | "compaction" | "responses_compact" => "compaction",
            "chat_completions" => "chat_completions",
            "messages" => "messages",
            "image_generation" | "images" => "images",
            _ => return,
        };
        let status = event["status"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok())
            .filter(|status| (100..600).contains(status));
        let succeeded = event["success"] == true;
        let continuation = match (operation, emp_storage::usage::call_state(event)) {
            ("responses", "recovery_required") => Some(Continuation::Rejected),
            ("responses", "completed") => event["continuation_recovery_from"]
                .as_str()
                .map(Continuation::Completed),
            _ => None,
        };
        let operation = match event["session_kind"].as_str() {
            Some("composer_predictions") => "composer_predictions",
            Some("sidechat") => "sidechat",
            _ => operation,
        };
        let class = &event["error_class"];
        let cause = if event["failure_reason"] == "upstream_disconnected" {
            Some(Cause::Network)
        } else {
            Cause::request(&event["error_origin"], class, status)
        };
        if !succeeded && (cause.is_none() || event["error_origin"] == "client") {
            return;
        }
        let retries = event["retries"].as_array().into_iter().flatten();
        let automatic = if succeeded {
            retries.rev().find_map(|retry| {
                let status = retry["status"]
                    .as_u64()
                    .and_then(|value| u16::try_from(value).ok());
                Cause::request(&Value::Null, &retry["reason"], status)
                    .filter(|cause| *cause != Cause::Unclassified)
                    .map(|cause| (cause, status))
            })
        } else {
            None
        };
        let result = automatic
            .map(|(cause, status)| (Outcome::AutomaticRecovery, cause, status))
            .or_else(|| {
                (!succeeded).then_some((
                    Outcome::Failed,
                    cause.unwrap_or(Cause::Unclassified),
                    status,
                ))
            });
        self.record(
            epoch,
            Finished {
                group: if matches!(continuation, Some(Continuation::Rejected)) {
                    None
                } else {
                    group
                },
                reference: event["request_id"].as_str(),
                operation,
                heals: None,
                continuation,
                automatic: false,
                summary: result.map(|(outcome, cause, status)| {
                    Summary::new(
                        operation,
                        "execute",
                        outcome,
                        cause,
                        status,
                        event["duration_ms"].as_u64().unwrap_or(0),
                        Vec::new(),
                    )
                }),
            },
        );
    }
}

fn operation(value: &str) -> Option<&str> {
    [
        "account_delete",
        "account_import",
        "catalog_preference",
        "catalog_refresh",
        "configuration_update",
        "integration_enable",
        "integration_reload",
        "integration_restore",
        "integration_verify",
        "migration_export",
        "migration_import",
        "migration_preview",
        "model_discovery",
        "model_metadata",
        "quota_read",
        "quota_reset",
        "quit",
        "subscription_catalog_refresh",
        "module_enable",
        "module_install",
        "module_update",
        "module_uninstall",
        "module_disable",
        "provider_balance",
    ]
    .into_iter()
    .find(|candidate| *candidate == value)
}

fn stage(value: &str) -> Option<&str> {
    [
        "prepare",
        "quiesce",
        "operation_lock",
        "restore_owned_configuration",
        "verify_native_configuration",
        "restore",
        "consume_reset",
        "refresh_after_reset",
        "refresh_quota",
        "read_configuration",
        "commit_configuration",
        "resolve_preferences",
        "decrypt_bundle",
        "preserve_native",
        "persist",
        "apply",
        "verify",
        "refresh_models",
        "fetch",
        "download",
        "install",
        "execute",
        "read_balance",
        "dispatch",
        "apply_configuration",
        "restore_configuration",
        "build_preview",
        "commit_account_and_configuration",
        "commit_selection",
        "discover_models",
        "fetch_and_persist",
        "fetch_metadata",
        "observe_runtime",
        "publish_catalog",
        "queue_usage_scan",
        "read_account_result",
        "read_saved_models",
        "read_summary",
    ]
    .into_iter()
    .find(|candidate| *candidate == value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::feedback::{Error, store::Store};
    use serde_json::json;

    #[test]
    fn transport_interruption_is_distinct_from_upstream_protocol_failure() {
        assert_eq!(
            Cause::request(&json!("transport"), &json!("stream_incomplete"), Some(502)),
            Some(Cause::Network)
        );
        assert_eq!(
            Cause::request(&json!("upstream"), &json!("stream_incomplete"), Some(502)),
            Some(Cause::Unexpected)
        );
        assert_eq!(
            Cause::request(&json!("transport"), &json!("client_disconnect"), Some(502)),
            None
        );
    }

    #[test]
    fn unread_only_refers_to_problems_that_can_be_opened_from_the_list() -> Result<(), Error> {
        let root = emp_test_support::fixture_dir().map_err(|_| Error::Storage)?;
        let mut store = Store::new(root.path().join("feedback/local.sqlite3"));
        for now in 0..=100 {
            let cause = if now == 0 || now == 100 {
                Cause::Unexpected
            } else {
                Cause::Expected
            };
            store.record(
                Finished {
                    group: None,
                    reference: None,
                    operation: "responses",
                    summary: Some(Summary::new(
                        "responses",
                        "execute",
                        Outcome::Failed,
                        cause,
                        None,
                        1,
                        Vec::new(),
                    )),
                    heals: None,
                    continuation: None,
                    automatic: false,
                },
                now,
            )?;
        }
        let listed = store.problems(false)?;
        assert_eq!(listed.len(), 100);
        assert!(store.unread()?);
        store.view(listed[0].id)?;
        assert!(!store.unread()?);
        Ok(())
    }
}
