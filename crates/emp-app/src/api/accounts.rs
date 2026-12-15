use crate::app::ServerState;
use crate::http::request::Request;
use crate::http::request::{percent_decode, query_values};
use crate::server::http::error::{EntryError, JsonReply};
use crate::services::accounts::{
    AccountImport, delete_account_state, import_parsed_account, native_account_snapshot,
    project_public_accounts,
};
use crate::services::catalog::{CatalogRefreshError, refresh_subscription};
use crate::services::configuration::{ChangeError, settings};
use crate::services::cpa_quota;
use crate::services::quota::commands::{self, CommandError, QuotaCommand};
use crate::services::quota::{QuotaHistoryResponseError, quota_history_response};
use serde_json::{Map, Value, json};

pub(super) fn accounts_snapshot(state: &ServerState) -> Option<Value> {
    let snapshot = state.backend.configuration.versioned().ok()?;
    let mut config = (*snapshot.config).clone();
    let accounts = project_public_accounts(state, &mut config);
    let errors = state.backend.accounts.refresh_errors(&config)?;
    Some(snapshot.stamp(json!({
        "native_account": native_account_snapshot(state, &config),
        "accounts": Value::Array(accounts),
        "refresh_errors": errors,
        "claude_quota": state.backend.claude_quota.snapshot(crate::util::system_now()),
        "provider_quotas": cpa_quota::snapshot(state, &config),
        "memory_routing_status": state.backend.memory_status.snapshot(),
    })))
}

pub(crate) fn read(
    request: Request<'_>,
    state: &ServerState,
    now: f64,
) -> Result<JsonReply, EntryError> {
    let path = request.raw_path();
    if path == "/api/accounts" {
        let payload = accounts_snapshot(state).ok_or_else(EntryError::internal)?;
        return Ok(JsonReply::ok_json(&payload));
    }
    let path = path
        .strip_prefix("/api/accounts/")
        .ok_or(EntryError::NotFound)?;
    if let Some(id) = path
        .strip_suffix("/models")
        .or_else(|| (path == "models").then_some(""))
    {
        let config = state
            .backend
            .configuration
            .read()
            .map_err(|_| EntryError::internal())?
            .clone();
        let models = crate::services::catalog::subscription_options(
            state,
            &config,
            &percent_decode(id, false),
        )
        .map_err(|message| EntryError::Json(400, message, None))?;
        return Ok(JsonReply::ok_json(&json!({"models":models})));
    }
    let id = path
        .strip_suffix("/quota-history")
        .filter(|id| !id.is_empty())
        .ok_or(EntryError::NotFound)?;
    let range = query_values(request.target, "range")
        .into_iter()
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| "1d".to_owned());
    let bound = |name| {
        query_values(request.target, name)
            .into_iter()
            .find_map(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .map(|value| value.trunc() as i64)
    };
    Ok(
        match quota_history_response(
            state,
            &percent_decode(id, false),
            &range,
            bound("start").zip(bound("end")),
            now.trunc() as i64,
        ) {
            Ok(payload) => JsonReply::ok_json(&payload),
            Err(QuotaHistoryResponseError::History(error)) => {
                JsonReply::error(400, &error.to_string(), None)
            }
            Err(QuotaHistoryResponseError::Account(error)) => {
                JsonReply::error(404, &error.to_string(), None)
            }
        },
    )
}

pub(crate) enum AccountWrite {
    Import(Result<AccountImport, String>),
    Delete(String),
    EditConfiguration(Map<String, Value>),
    RefreshModels(String),
    Quota(String, QuotaCommand),
}

impl AccountWrite {
    pub(crate) fn execute(self, state: &ServerState, id: Option<&str>) -> JsonReply {
        if let Self::RefreshModels(account) | Self::Quota(account, QuotaCommand::Refresh) = &self
            && let Ok(snapshot) = state.backend.configuration.versioned()
            && let Some(code) =
                crate::modules::legacy_policy(state).expired_team_login(&snapshot.config, account)
        {
            return JsonReply::error(403, "Shared subscription login expired", Some(code));
        }
        let payload = match self {
            Self::Import(input) => import_parsed_account(id, state, input)
                .map(|account| json!({"account":account}))
                .map_err(|error| JsonReply::error(400, &error, None)),
            Self::Delete(account) => delete_account_state(id, state, &account)
                .map(|()| json!({"status":"ok"}))
                .map_err(|error| JsonReply::error(400, &error, None)),
            Self::EditConfiguration(body) => {
                let body = Value::Object(body);
                return match settings::update(id, state, true, |current| {
                    if !current.matches(&body) {
                        return Err(ChangeError::Conflict(settings::REVISION_CONFLICT.into()));
                    }
                    Ok((body, None))
                }) {
                    Ok(saved) => super::catalog::configuration_reply(state, saved),
                    Err(ChangeError::Invalid(message)) => JsonReply::error(400, &message, None),
                    Err(ChangeError::Conflict(message)) => {
                        let code = (message == settings::REVISION_CONFLICT)
                            .then_some(settings::REVISION_CONFLICT);
                        JsonReply::error(409, &message, code)
                    }
                    Err(ChangeError::Unavailable) => EntryError::internal().reply(),
                };
            }
            Self::RefreshModels(account) => {
                refresh_subscription(id, state, &account).map_err(|error| match error {
                    CatalogRefreshError::Upstream(error) => {
                        super::failure_response::router_error_reply(error)
                    }
                    CatalogRefreshError::Invalid(message) => JsonReply::error(400, message, None),
                    CatalogRefreshError::Internal => EntryError::internal().reply(),
                })
            }
            Self::Quota(account, command) => {
                commands::execute(id, state, &account, command).map_err(quota_error)
            }
        };
        match payload {
            Ok(payload) => JsonReply::ok_json(&payload),
            Err(reply) => reply,
        }
    }
}

fn quota_error(error: CommandError) -> JsonReply {
    match error {
        CommandError::Internal => EntryError::internal().reply(),
        CommandError::UnknownAccount(account) => JsonReply::error(
            503,
            &format!("unknown account: {account}"),
            Some("quota_error"),
        ),
        CommandError::InvalidCredit => JsonReply::error(
            400,
            "reset credit id is invalid",
            Some("quota_reset_invalid_request"),
        ),
        CommandError::ResetForbidden => JsonReply::error(
            403,
            "A workspace administrator must reset this shared subscription",
            Some("workspace_reset_forbidden"),
        ),
        CommandError::Reset(error) => {
            let status = if error.code() == "quota_reset_invalid_request" {
                400
            } else {
                503
            };
            JsonReply::error(status, &error.to_string(), Some(error.code()))
        }
        CommandError::Refresh(error) => {
            JsonReply::error(503, &error.to_string(), Some(error.code()))
        }
    }
}
