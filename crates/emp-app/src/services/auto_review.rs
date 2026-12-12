mod state;
pub(crate) use state::ReviewState;

use crate::app::ServerState;
use crate::services::accounts::{native_auth_document, native_subscription_headers};
use crate::services::subscription_quota::headroom as quota_headroom;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use emp_domain::{ResolvedRoute, RouteResolutionError, RouteSource, resolved_route_from_parts};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

const AUTO_REVIEW_MODEL_ID: &str = "codex-auto-review";
const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

#[derive(Clone)]
struct Candidate {
    id: String,
    native: bool,
    headroom: Option<f64>,
    order: usize,
    cooling: bool,
}

pub(crate) fn is_auto_review_model(model: &str) -> bool {
    model == AUTO_REVIEW_MODEL_ID || model.ends_with("/codex-auto-review")
}

pub(crate) fn is_guardian_request(incoming: &BTreeMap<String, String>) -> bool {
    incoming
        .get("x-openai-subagent")
        .is_some_and(|kind| kind == "guardian")
}

pub(crate) fn with_guardian_metadata(
    mut incoming: BTreeMap<String, String>,
    body: &Value,
) -> BTreeMap<String, String> {
    let metadata = &body["client_metadata"];
    if metadata["x-openai-subagent"] == "guardian" || is_guardian_request(&incoming) {
        for name in ["x-openai-subagent", "x-codex-parent-thread-id"] {
            if let Some(value) = metadata[name].as_str() {
                incoming.entry(name.into()).or_insert_with(|| value.into());
            }
        }
    }
    incoming
}

pub(crate) fn conversation_route(
    state: &ServerState,
    incoming: &BTreeMap<String, String>,
) -> Result<Value, RouteResolutionError> {
    let unavailable = || {
        RouteResolutionError::ProviderUnavailable(
        "Auto Review could not confirm the conversation's source. Refresh the Codex model list and retry the approval. 自动审查无法确认当前对话的来源，请刷新 Codex 模型列表后重试审批。".into(),
    )
    };
    let parent = incoming
        .get("x-codex-parent-thread-id")
        .ok_or_else(unavailable)?;
    let caller = incoming
        .get("x-emp-caller-id")
        .map_or("local", String::as_str);
    state
        .backend
        .usage
        .ledger
        .latest_conversation_call_for(parent, Some(caller))
        .map_err(|_| unavailable())?
        .filter(|prior| prior["route_model"].is_string())
        .ok_or_else(unavailable)
}

pub(crate) fn resolve_auto_review_route(
    state: &ServerState,
    config: &Value,
    requested_model: &str,
) -> Option<Result<ResolvedRoute, RouteResolutionError>> {
    review_route(state, config, requested_model, |_| true).or_else(|| {
        is_auto_review_model(requested_model).then(|| {
            Err(RouteResolutionError::ProviderUnavailable(
                "Auto Review requires an eligible subscription; Free and Go are excluded"
                    .to_owned(),
            ))
        })
    })
}

pub(super) fn review_route(
    state: &ServerState,
    config: &Value,
    requested_model: &str,
    accept: impl FnMut(&ResolvedRoute) -> bool,
) -> Option<Result<ResolvedRoute, RouteResolutionError>> {
    if !is_auto_review_model(requested_model) {
        return None;
    }
    let config_object = config.as_object()?;
    let native_available = native_subscription_headers(&state.backend.codex.auth_path).is_some();
    let native_quota = state.backend.quota.with_native_quota(Value::clone);
    let cooling = state.backend.auto_review.cooling();
    let candidates = automatic_review_candidates(
        config_object,
        native_quota.as_ref(),
        native_available,
        &cooling,
        |id| {
            let auth = if id == "@native" {
                native_auth_document(&state.backend.codex.auth_path)
            } else {
                let account = config_object
                    .get("accounts")?
                    .as_array()?
                    .iter()
                    .find(|account| account["id"] == id)?;
                state
                    .backend
                    .configuration
                    .vault
                    .read_encrypted_json(std::path::Path::new(account["auth_file"].as_str()?))
                    .ok()
            }?;
            let auth = auth.as_object()?;
            let tokens = auth
                .get("tokens")
                .and_then(Value::as_object)
                .unwrap_or(auth);
            ["id_token", "access_token"].into_iter().find_map(|key| {
                let payload = tokens.get(key)?.as_str()?.split('.').nth(1)?;
                let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
                let claims: Value = serde_json::from_slice(&bytes).ok()?;
                claims["https://api.openai.com/auth"]["chatgpt_plan_type"]
                    .as_str()
                    .map(str::to_owned)
            })
        },
    );
    route_from_candidates(state, config_object, requested_model, &candidates, accept)
}

pub(crate) fn automatic_review_candidates(
    config: &Map<String, Value>,
    native_quota: Option<&Value>,
    native_available: bool,
    cooling: &BTreeSet<String>,
    auth_plan: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let mut candidates = Vec::new();
    if native_available && !excluded_review_plan(native_quota, || auth_plan("@native")) {
        candidates.push(Candidate {
            id: "@native".to_owned(),
            native: true,
            headroom: quota_headroom(native_quota),
            order: 0,
            cooling: cooling.contains("@native"),
        });
    }
    if let Some(accounts) = config
        .get("accounts")
        .filter(|_| config.get("auto_review_fallback") != Some(&Value::Bool(false)))
        .and_then(Value::as_array)
    {
        for (order, account) in accounts.iter().enumerate() {
            let Some(account) = account.as_object() else {
                continue;
            };
            let Some(id) = account.get("id").and_then(Value::as_str) else {
                continue;
            };
            if id.is_empty()
                || account.get("enabled") == Some(&Value::Bool(false))
                || account
                    .get("auth_file")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                || account.get("credential_status").and_then(Value::as_str) == Some("invalid")
                || excluded_review_plan(account.get("quota"), || auth_plan(id))
            {
                continue;
            }
            candidates.push(Candidate {
                id: id.to_owned(),
                native: false,
                headroom: quota_headroom(account.get("quota")),
                order,
                cooling: cooling.contains(id),
            });
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }

    let mut healthy = candidates
        .iter()
        .filter(|candidate| {
            !candidate.cooling && candidate.headroom.is_none_or(|headroom| headroom > 0.0)
        })
        .cloned()
        .collect::<Vec<_>>();
    if healthy.is_empty() {
        healthy = candidates
            .iter()
            .filter(|candidate| candidate.headroom.is_none_or(|headroom| headroom > 0.0))
            .cloned()
            .collect();
    }
    if healthy.is_empty() {
        healthy = candidates;
    }

    let mut native = healthy
        .iter()
        .filter(|candidate| candidate.native)
        .cloned()
        .collect::<Vec<_>>();
    let mut imported = healthy
        .into_iter()
        .filter(|candidate| !candidate.native)
        .collect::<Vec<_>>();
    imported.sort_by(|left, right| {
        match (left.headroom, right.headroom) {
            (Some(left), Some(right)) => right.total_cmp(&left),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| left.order.cmp(&right.order))
    });
    native.append(&mut imported);
    native.into_iter().map(|candidate| candidate.id).collect()
}

fn excluded_review_plan(quota: Option<&Value>, auth_plan: impl FnOnce() -> Option<String>) -> bool {
    quota
        .and_then(|quota| quota["plan_type"].as_str())
        .map(str::to_owned)
        .or_else(auth_plan)
        .is_some_and(|plan| matches!(plan.trim().to_ascii_lowercase().as_str(), "free" | "go"))
}

fn route_from_candidates(
    state: &ServerState,
    config: &Map<String, Value>,
    requested_model: &str,
    order: &[String],
    mut accept: impl FnMut(&ResolvedRoute) -> bool,
) -> Option<Result<ResolvedRoute, RouteResolutionError>> {
    let accounts = config.get("accounts").and_then(Value::as_array);
    for account_id in order.iter().map(String::as_str) {
        let account = if account_id == "@native" {
            None
        } else {
            let Some(account) = accounts
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .find(|account| account.get("id").and_then(Value::as_str) == Some(account_id))
            else {
                continue;
            };
            if account.get("enabled") == Some(&Value::Bool(false))
                || account
                    .get("auth_file")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                || account.get("credential_status").and_then(Value::as_str) == Some("invalid")
            {
                continue;
            }
            Some(account)
        };
        let Some(mut model) = crate::services::catalog::subscription_model(
            state,
            config,
            AUTO_REVIEW_MODEL_ID,
            account,
        ) else {
            continue;
        };
        let mut provider = Map::from_iter([
            (
                "base_url".to_owned(),
                config
                    .get("codex_base_url")
                    .cloned()
                    .unwrap_or_else(|| Value::String(DEFAULT_CODEX_BASE_URL.to_owned())),
            ),
            ("protocol".to_owned(), Value::String("responses".to_owned())),
        ]);
        let source = if let Some(account) = account {
            provider.extend([
                ("id".to_owned(), Value::String(account_id.to_owned())),
                (
                    "name".to_owned(),
                    account
                        .get("name")
                        .cloned()
                        .unwrap_or_else(|| Value::String(account_id.to_owned())),
                ),
                ("auth_mode".to_owned(), Value::String("account".to_owned())),
                ("account".to_owned(), Value::Object(account.clone())),
            ]);
            RouteSource::SubscriptionAccount
        } else {
            provider.extend([
                ("id".to_owned(), Value::String("codex-native".to_owned())),
                ("name".to_owned(), Value::String("Native Codex".to_owned())),
                ("auth_mode".to_owned(), Value::String("forward".to_owned())),
                ("implicit_native".to_owned(), Value::Bool(true)),
            ]);
            if let Some(path) = config
                .get("_native_auth_path")
                .filter(|path| path.as_str().is_some_and(|path| !path.is_empty()))
            {
                provider.insert("_native_auth_path".to_owned(), path.clone());
            }
            RouteSource::ImplicitNative
        };
        set_review_route_model(&mut model, requested_model);
        match resolved_route_from_parts(requested_model, provider, model, source) {
            Ok(route) if !accept(&route) => continue,
            route => return Some(route),
        }
    }
    None
}

fn set_review_route_model(model: &mut Map<String, Value>, requested_model: &str) {
    model.insert("id".to_owned(), Value::String(requested_model.to_owned()));
    model.insert(
        "upstream_id".to_owned(),
        Value::String(AUTO_REVIEW_MODEL_ID.to_owned()),
    );
    let context_window = model
        .get("context_window")
        .and_then(|value| match value {
            Value::Number(number) => number.as_i64(),
            Value::String(value) => value.parse::<i64>().ok(),
            Value::Bool(value) => Some(i64::from(*value)),
            _ => None,
        })
        .unwrap_or(0);
    if context_window > 0 {
        let mut sources = model
            .get("capability_sources")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if !sources.get("context_window").is_some_and(Value::is_object) {
            sources.insert(
                "context_window".to_owned(),
                json!({"source":"official","confidence":0.95,"observed_at":null}),
            );
        }
        model.insert("capability_sources".to_owned(), Value::Object(sources));
    }
}
