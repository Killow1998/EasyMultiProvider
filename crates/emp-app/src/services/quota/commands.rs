//! Explicit quota commands own serialization and reset/read ordering.
use super::{consume_quota_reset_for_account, refresh_locked_account, with_refresh_target};
use crate::services::observation::operation::{OperationObservation, observe};
use crate::{app::ServerState, services::feedback::Cause};
use emp_codex::quota::{QuotaError, validated_reset_credit_id, validated_reset_idempotency_key};
use serde_json::Value;

pub(crate) enum CommandError {
    Internal,
    UnknownAccount(String),
    InvalidCredit,
    ResetForbidden,
    Reset(QuotaError),
    Refresh(QuotaError),
}

pub(crate) enum QuotaCommand {
    Refresh,
    Reset(Result<(String, Option<String>), CommandError>),
}

impl QuotaCommand {
    pub(crate) fn reset(body: &Value) -> Self {
        let key = body
            .get("idempotency_key")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let credit = match body.get("credit_id") {
            None => None,
            Some(Value::String(value)) => Some(value.as_str()),
            _ => return Self::Reset(Err(CommandError::InvalidCredit)),
        };
        Self::Reset(
            validated_reset_idempotency_key(key)
                .and_then(|key| {
                    validated_reset_credit_id(credit).map(|credit| (key, credit.map(str::to_owned)))
                })
                .map_err(CommandError::Reset),
        )
    }
}

pub(crate) fn execute(
    request_id: Option<&str>,
    state: &ServerState,
    account: &str,
    command: QuotaCommand,
) -> Result<Value, CommandError> {
    observe(
        &state.backend.diagnostics,
        request_id,
        match command {
            QuotaCommand::Reset(_) => "quota_reset",
            QuotaCommand::Refresh => "quota_read",
        },
        |receipt| {
            receipt.subject(account);
            let result = execute_inner(state, account, command, receipt);
            match &result {
                Err(CommandError::Reset(error) | CommandError::Refresh(error)) => {
                    observe_quota_error(receipt, error, false);
                }
                Err(CommandError::Internal) => receipt.feedback(Cause::Unexpected, None, false),
                Err(_) => receipt.suppress_feedback(),
                Ok(_) => {}
            }
            result
        },
    )
}

fn execute_inner(
    state: &ServerState,
    account: &str,
    command: QuotaCommand,
    receipt: &mut OperationObservation,
) -> Result<Value, CommandError> {
    let known_account = account == "@native"
        || state.backend.configuration.read().is_ok_and(|config| {
            config
                .get("accounts")
                .and_then(Value::as_array)
                .is_some_and(|accounts| {
                    accounts.iter().any(|candidate| {
                        candidate.get("id").and_then(Value::as_str) == Some(account)
                    })
                })
        });
    if !known_account {
        return Err(CommandError::UnknownAccount(account.to_owned()));
    }
    let reset = match command {
        QuotaCommand::Refresh => None,
        QuotaCommand::Reset(input) => Some(input?),
    };
    if reset.is_some() && !crate::modules::module_policy(state).shared_subscription_reset(account) {
        return Err(CommandError::ResetForbidden);
    }
    let (outcome, refreshed) = with_refresh_target(state, account, |replacement, authorized| {
        let outcome = if let Some((key, credit)) = reset {
            Some(consume_reset(
                state,
                account,
                &key,
                credit.as_deref(),
                receipt,
            )?)
        } else {
            None
        };
        let step = if outcome.is_some() {
            "refresh_after_reset"
        } else {
            "refresh_quota"
        };
        let refreshed = receipt.step(step, || {
            authorized?;
            refresh_locked_account(state, account, replacement)
        });
        Ok((outcome, refreshed))
    })
    .ok_or(CommandError::Internal)??;
    let refreshed = refreshed.and_then(|snapshot| snapshot.public(state, account));
    if let Some(outcome) = outcome {
        let (account_snapshot, refresh_error) = match refreshed {
            Ok((account, _)) => (account, Value::Null),
            Err(error) => {
                if matches!(outcome.as_str(), "reset" | "alreadyRedeemed") {
                    observe_quota_error(receipt, &error, true);
                } else {
                    receipt.suppress_feedback();
                }
                (
                    Value::Null,
                    serde_json::json!({"code":error.code(), "message": error.to_string()}),
                )
            }
        };
        receipt.check("quota_refreshed", Some(refresh_error.is_null()));
        return Ok(serde_json::json!({
            "outcome": outcome,
            "account": account_snapshot,
            "refresh_error": refresh_error,
        }));
    }
    let (account, snapshot) = refreshed.map_err(CommandError::Refresh)?;
    receipt.check("quota_refreshed", Some(true));
    Ok(snapshot.stamp(serde_json::json!({"account":account})))
}

fn consume_reset(
    state: &ServerState,
    account: &str,
    key: &str,
    credit_id: Option<&str>,
    receipt: &mut OperationObservation,
) -> Result<String, CommandError> {
    let consumed = receipt.step("consume_reset", || {
        consume_quota_reset_for_account(state, account, key, credit_id)
    });
    let journal = &state.backend.diagnostics.journal;
    journal.event(
        if consumed.is_ok() { "info" } else { "warning" },
        "quota_reset",
        &serde_json::json!({
            "account": journal.pseudonym(account),
            "success": consumed.is_ok(),
            "error_class": consumed.as_ref().err().map(|error| error.code()),
        }),
    );
    let outcome = consumed.map_err(CommandError::Reset)?;
    receipt.fact(
        "reset_outcome",
        match outcome.as_str() {
            "reset" => "reset",
            "nothingToReset" => "nothing_to_reset",
            "noCredit" => "no_credit",
            "alreadyRedeemed" => "already_redeemed",
            _ => "unknown",
        },
    );
    Ok(outcome)
}

pub(super) fn observe_quota_error(
    receipt: &mut OperationObservation,
    error: &QuotaError,
    partial: bool,
) {
    let cause = match error.code() {
        "quota_cancelled" => {
            receipt.suppress_feedback();
            return;
        }
        "quota_transport_error" | "quota_timeout" => Cause::Network,
        "quota_auth_required" | "quota_access_denied" => Cause::SignInRequired,
        "quota_rate_limited" => Cause::QuotaExhausted,
        "quota_reset_invalid_request"
        | "quota_runtime_missing"
        | "quota_runtime_untrusted"
        | "quota_operation_unavailable" => Cause::Expected,
        _ => Cause::Unexpected,
    };
    let status = error.diagnostics()["http_status"]
        .as_u64()
        .and_then(|status| u16::try_from(status).ok());
    receipt.feedback(cause, status, partial);
}
