use crate::{
    app::ServerState,
    services::{
        feedback::{Cause, ServiceRead},
        quota::QUOTA_QUERY_TIMEOUT,
    },
};
use emp_state::provider_api_key;
use emp_transport::{HttpClient, HttpMethod, HttpTransportErrorKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Mutex, time::Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

mod history;

const REFRESH_INTERVAL_SECONDS: i64 = 300;

#[derive(Clone, Deserialize, Serialize)]
struct Window {
    remaining_percent: Option<f64>,
    resets_at: Option<String>,
    #[serde(skip)]
    reset_timestamp: Option<i64>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
enum RetryAt {
    Text(String),
    UnixSeconds(i64),
}

#[derive(Clone, Deserialize, Serialize)]
struct Account {
    id: String,
    enabled: bool,
    stale: bool,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_auth_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_at: Option<RetryAt>,
    windows: BTreeMap<String, Window>,
}

#[derive(Deserialize)]
struct Reply {
    scope: String,
    provider: String,
    checked_at: Option<String>,
    accounts: Vec<Account>,
}

struct QueryError {
    code: &'static str,
    cause: Option<Cause>,
    status: Option<u16>,
}

impl QueryError {
    fn invalid_response(status: Option<u16>) -> Self {
        Self {
            code: "cpa_quota_invalid_response",
            cause: Some(Cause::Unexpected),
            status,
        }
    }

    fn transport(kind: HttpTransportErrorKind, status: Option<u16>) -> Self {
        let code = match kind {
            HttpTransportErrorKind::ConnectTimeout | HttpTransportErrorKind::ReadTimeout => {
                "cpa_quota_timeout"
            }
            _ => "cpa_quota_connection_failed",
        };
        let cause = match kind {
            HttpTransportErrorKind::InvalidRequest
            | HttpTransportErrorKind::ClientBuild
            | HttpTransportErrorKind::ResponseTooLarge
            | HttpTransportErrorKind::RedirectDisabled => Cause::Unexpected,
            _ => Cause::Network,
        };
        Self {
            code,
            cause: Some(cause),
            status,
        }
    }
}

#[derive(Clone, Serialize)]
struct Quota {
    checked_at: Option<String>,
    accounts: Vec<Account>,
    rate_limits_by_limit_id: BTreeMap<&'static str, Value>,
}

#[derive(Clone, Serialize)]
struct Observation {
    #[serde(skip)]
    started: Instant,
    observed_at: f64,
    quota: Option<Quota>,
    error_code: Option<&'static str>,
}

#[derive(Default)]
pub(crate) struct PoolQuotas(Mutex<BTreeMap<String, Observation>>);

fn pool_provider(provider: &Value) -> Option<&'static str> {
    if provider["cpa"] == "codex" {
        Some("codex")
    } else if provider["execution_backend"] == "claude_cli"
        && provider["auth_mode"] != "claude_login"
    {
        Some("claude")
    } else {
        None
    }
}

fn identity(provider: &Value, key: &str, family: &str) -> String {
    let mut hash = Sha256::new();
    if family == "codex" {
        hash.update(b"codex:");
    }
    hash.update(
        serde_json::to_vec(&(&provider["id"], &provider["base_url"], key))
            .expect("CPA quota identity"),
    );
    format!("{:x}", hash.finalize())
}

pub(crate) fn snapshot(state: &ServerState, config: &Value) -> Value {
    let cache = state
        .backend
        .provider_quotas
        .0
        .lock()
        .expect("CPA quota cache");
    Value::Object(config["providers"].as_array().expect("normalized providers").iter()
        .filter_map(|provider| {
            let family = pool_provider(provider)?;
            let key = provider_api_key(provider, &state.backend.configuration.vault);
            let identity = identity(provider, &key, family);
            Some((provider["id"].as_str().expect("provider ID").into(), json!({
                "identity":identity,"refreshable":provider["enabled"] != false && !key.is_empty(),
                "observation":cache.get(&identity),
            })))
        }).collect())
}

async fn query(
    client: &HttpClient,
    base: &str,
    key: &str,
    family: &'static str,
) -> Result<Quota, QueryError> {
    let base = base.trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    let url =
        Url::parse(&format!("{base}/v1/quota")).map_err(|_| QueryError::invalid_response(None))?;
    let response = client
        .open(
            HttpMethod::Get,
            url.as_str(),
            BTreeMap::from([
                ("Authorization".into(), format!("Bearer {key}")),
                ("Accept".into(), "application/json".into()),
            ]),
            None,
            false,
        )
        .await
        .map_err(|error| QueryError::transport(error.kind(), None))?;
    let status = response.status();
    if status != 200 {
        let (code, cause) = match status {
            401 | 403 => ("cpa_quota_access_denied", Some(Cause::SignInRequired)),
            404 | 405 => ("cpa_quota_unsupported", None),
            429 => ("cpa_quota_rate_limited", Some(Cause::QuotaExhausted)),
            408 | 504 => ("cpa_quota_unavailable", Some(Cause::Network)),
            _ => ("cpa_quota_unavailable", Some(Cause::Unexpected)),
        };
        return Err(QueryError {
            code,
            cause,
            status: Some(status),
        });
    }
    let invalid_response = || QueryError::invalid_response(Some(status));
    let bytes = response
        .read_limited(2 * 1024 * 1024)
        .await
        .map_err(|error| QueryError::transport(error.kind(), Some(status)))?;
    let mut reply: Reply = serde_json::from_slice(&bytes).map_err(|_| invalid_response())?;
    if reply.scope != "shared_pool" || reply.provider != family {
        return Err(invalid_response());
    }
    for window in reply
        .accounts
        .iter_mut()
        .flat_map(|account| account.windows.values_mut())
    {
        if window
            .remaining_percent
            .is_some_and(|value| !(0.0..=100.0).contains(&value))
        {
            return Err(invalid_response());
        }
        window.reset_timestamp = window
            .resets_at
            .as_deref()
            .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok())
            .map(|value| value.unix_timestamp());
    }
    let now = crate::util::system_now();
    let mut limits = serde_json::Map::new();
    for (name, kind, minutes) in [
        ("five_hour", "primary", 300),
        ("seven_day", "secondary", 10080),
    ] {
        let windows = reply
            .accounts
            .iter()
            .filter(|account| account.enabled && !account.stale)
            .filter_map(|account| {
                let window = account.windows.get(name)?;
                let weekly_block = account
                    .windows
                    .get("seven_day")
                    .filter(|weekly| name == "five_hour" && weekly.remaining_percent == Some(0.0));
                Some((window, weekly_block))
            })
            .filter(|(window, _)| window.remaining_percent.is_some())
            .collect::<Vec<_>>();
        let remaining = (!windows.is_empty()).then(|| {
            windows
                .iter()
                .map(|(window, weekly_block)| {
                    if weekly_block.is_some() {
                        0.0
                    } else {
                        window.remaining_percent.expect("known quota")
                    }
                })
                .sum::<f64>()
                / windows.len() as f64
        });
        let reset = windows
            .iter()
            .filter_map(|(window, _)| window.reset_timestamp)
            .filter(|timestamp| *timestamp as f64 > now)
            .min();
        limits.insert(
            kind.into(),
            json!({"used_percent":remaining.map(|value|100.0-value),
            "window_minutes":minutes,"resets_at":reset}),
        );
    }
    Ok(Quota {
        checked_at: reply.checked_at,
        accounts: reply.accounts,
        rate_limits_by_limit_id: BTreeMap::from([(family, Value::Object(limits))]),
    })
}

pub(crate) fn refresh(
    state: &ServerState,
    id: &str,
    force: bool,
    request_id: Option<&str>,
) -> Option<Value> {
    let diagnostics = &state.backend.diagnostics;
    let feedback_epoch = diagnostics.feedback.epoch();
    let started = Instant::now();
    let provider = state.backend.configuration.read().ok()?["providers"]
        .as_array()?
        .iter()
        .find(|provider| provider["id"] == id && provider["enabled"] != false)?
        .clone();
    let family = pool_provider(&provider)?;
    let key = provider_api_key(&provider, &state.backend.configuration.vault);
    let identity = identity(&provider, &key, family);
    let now = crate::util::system_now();
    if !force
        && let Some(cached) = state
            .backend
            .provider_quotas
            .0
            .lock()
            .expect("CPA quota cache")
            .get(&identity)
            .filter(|cached| now - cached.observed_at < REFRESH_INTERVAL_SECONDS as f64)
    {
        return Some(json!({"identity":identity,"observation":cached}));
    }
    let result = if key.is_empty() {
        Err(QueryError {
            code: "cpa_quota_key_missing",
            cause: None,
            status: None,
        })
    } else {
        state.backend.transport.runtime.block_on(async {
            let read = query(
                &state.backend.transport.client,
                provider["base_url"].as_str().expect("provider URL"),
                &key,
                family,
            );
            tokio::select! {
                result = tokio::time::timeout(QUOTA_QUERY_TIMEOUT, read) => {
                    Some(result.unwrap_or(Err(QueryError {
                        code: "cpa_quota_timeout",
                        cause: Some(Cause::Network),
                        status: None,
                    })))
                }
                () = state.wait_for_shutdown() => None,
            }
        })?
    };
    let writer = super::accounts::quota_refresh_lock(state, &format!("cpa:{identity}"))?;
    let _commit = writer.lock().ok()?;
    let cache = &state.backend.provider_quotas.0;
    if let Some(newer) = cache.lock().expect("CPA quota cache").get(&identity)
        && newer.started > started
    {
        return Some(json!({"identity":identity,"observation":newer}));
    }
    let observed_at = crate::util::system_now();
    let history_saved = result.as_ref().is_ok_and(|quota| {
        history::record(&state.backend.quota, &identity, quota, observed_at as i64).is_ok()
    });
    let error = result.as_ref().err();
    let observation = Observation {
        started,
        observed_at,
        quota: result.as_ref().ok().cloned(),
        error_code: error.map(|error| error.code),
    };
    diagnostics.journal.event(
        if observation.error_code.is_some() {
            "warning"
        } else {
            "info"
        },
        "cpa_quota_refresh",
        &json!({"provider_id":id,"error_code":observation.error_code,
            "http_status":error.and_then(|error| error.status),"history_saved":history_saved}),
    );
    if let Some(epoch) = feedback_epoch {
        let failure = error.and_then(|error| Some((error.cause?, error.status)));
        if result.is_ok() || failure.is_some() {
            let subject = diagnostics.journal.pseudonym(&identity);
            let read = if family == "claude" {
                ServiceRead::ClaudePoolQuota
            } else {
                ServiceRead::CodexPoolQuota
            };
            diagnostics.feedback.observe_service_read(
                epoch,
                request_id,
                &subject,
                read,
                failure,
                started.elapsed().as_millis() as u64,
            );
        }
    }
    cache
        .lock()
        .expect("CPA quota cache")
        .insert(identity.clone(), observation.clone());
    state
        .backend
        .management_events
        .publish(super::management_events::Change::Quota);
    Some(json!({"identity":identity,"observation":observation}))
}

pub(crate) fn sample_targets(state: &ServerState) -> Vec<String> {
    match state.backend.configuration.read() {
        Ok(config) => config["providers"]
            .as_array()
            .expect("normalized providers")
            .iter()
            .filter(|provider| provider["enabled"] != false && pool_provider(provider).is_some())
            .map(|provider| provider["id"].as_str().expect("provider ID").to_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

pub(crate) fn history(
    state: &ServerState,
    id: &str,
    start: i64,
    end: i64,
) -> Option<Result<Value, &'static str>> {
    let provider = state.backend.configuration.read().ok()?["providers"]
        .as_array()
        .expect("normalized providers")
        .iter()
        .find(|provider| provider["id"] == id)?
        .clone();
    let family = pool_provider(&provider)?;
    let key = provider_api_key(&provider, &state.backend.configuration.vault);
    let identity = identity(&provider, &key, family);
    let mut result = history::query(&state.backend.quota, &identity, start, end);
    if let Ok(payload) = &mut result {
        let cache = state
            .backend
            .provider_quotas
            .0
            .lock()
            .expect("CPA quota cache");
        let accounts = cache
            .get(&identity)
            .and_then(|item| item.quota.as_ref())
            .map(|quota| {
                quota
                    .accounts
                    .iter()
                    .map(|account| account.id.as_str())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        payload["account_ids"] = json!(accounts);
        payload["pool_limit_id"] = json!(family);
    }
    Some(result)
}
