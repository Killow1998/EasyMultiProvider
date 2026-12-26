//! Official provider balances. Reads never run on the inference or startup path.
mod adapters;
use crate::{
    app::ServerState,
    services::feedback::{Cause, ServiceRead},
};
use adapters::{Balance, official};
use emp_state::provider_api_key;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Clone, Serialize)]
struct Observation {
    #[serde(skip)]
    started: Instant,
    observed_at: f64,
    balance: Option<Balance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    balance_at: Option<f64>,
    error_code: Option<&'static str>,
}

#[derive(Default)]
pub(crate) struct Balances(Mutex<BTreeMap<String, Observation>>);

fn identity(provider: &Value, key: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(&provider["id"], &provider["base_url"], key,))
                .expect("balance identity JSON")
        )
    )
}

pub(crate) fn snapshot(state: &ServerState, config: &Value) -> Value {
    let cache = state
        .backend
        .provider_balances
        .0
        .lock()
        .expect("balance cache");
    let mut results = serde_json::Map::new();
    for provider in config["providers"]
        .as_array()
        .expect("normalized providers")
    {
        if provider["execution_backend"] == "claude_cli" {
            continue;
        }
        let Some(service) = official(provider["base_url"].as_str().expect("provider URL")) else {
            continue;
        };
        let key = provider_api_key(provider, &state.backend.configuration.vault);
        let identity = identity(provider, &key);
        results.insert(
            provider["id"].as_str().expect("provider ID").into(),
            json!({
                "identity":identity,
                "billing_url":service.billing_url,
                "refreshable":provider["enabled"] != false && !key.is_empty(),
                "observation":cache.get(&identity),
            }),
        );
    }
    Value::Object(results)
}

pub(crate) fn refresh(
    state: &ServerState,
    id: &str,
    force: bool,
    request_id: Option<&str>,
) -> Option<Value> {
    let feedback = &state.backend.diagnostics.feedback;
    let epoch = feedback.epoch();
    let started = Instant::now();
    let provider = {
        let config = state.backend.configuration.read().ok()?;
        config["providers"]
            .as_array()?
            .iter()
            .find(|provider| provider["id"] == id && provider["enabled"] != false)?
            .clone()
    };
    if provider["execution_backend"] == "claude_cli" {
        return None;
    }
    let service = official(provider["base_url"].as_str().expect("provider URL"))?;
    let key = provider_api_key(&provider, &state.backend.configuration.vault);
    let identity = identity(&provider, &key);
    let now = crate::util::system_now();
    if !force {
        let cache = state
            .backend
            .provider_balances
            .0
            .lock()
            .expect("balance cache");
        if let Some(cached) = cache
            .get(&identity)
            .filter(|cached| now - cached.observed_at < 60.0)
        {
            return Some(json!({"identity":identity,"observation":cached}));
        }
    }
    let result = if key.is_empty() {
        Err("balance_key_missing")
    } else {
        state.backend.transport.runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                service.query(&state.backend.transport.client, &key),
            )
            .await
            .unwrap_or(Err("balance_timeout"))
        })
    };
    let writer = super::accounts::quota_refresh_lock(state, &format!("balance:{identity}"))?;
    let _commit = writer.lock().ok()?;
    let observation = {
        let observed_at = crate::util::system_now();
        let mut cache = state
            .backend
            .provider_balances
            .0
            .lock()
            .expect("balance cache");
        if let Some(newer) = cache.get(&identity)
            && newer.started > started
        {
            return Some(json!({"identity":identity,"observation":newer}));
        }
        let previous = cache.get(&identity);
        let (balance, balance_at, error_code) = match result {
            Ok(balance) => (Some(balance), None, None),
            Err(code) => (
                previous.and_then(|entry| entry.balance.clone()),
                previous.and_then(|entry| {
                    entry
                        .balance
                        .as_ref()
                        .map(|_| entry.balance_at.unwrap_or(entry.observed_at))
                }),
                Some(code),
            ),
        };
        let observation = Observation {
            started,
            observed_at,
            balance,
            balance_at,
            error_code,
        };
        cache.insert(identity.clone(), observation.clone());
        observation
    };
    state.backend.diagnostics.journal.event(
        if observation.error_code.is_some() {
            "warning"
        } else {
            "info"
        },
        "provider_balance_refresh",
        &json!({"provider_id":id,"error_code":observation.error_code}),
    );
    if let Some(epoch) = epoch {
        let cause = observation.error_code.map(|code| match code {
            "balance_timeout" | "balance_connection_failed" => Cause::Network,
            "balance_key_missing" => Cause::Expected,
            "balance_access_denied" => Cause::SignInRequired,
            "balance_rate_limited" => Cause::QuotaExhausted,
            _ => Cause::Unexpected,
        });
        let subject = state.backend.diagnostics.journal.pseudonym(&identity);
        feedback.observe_service_read(
            epoch,
            request_id,
            &subject,
            ServiceRead::ProviderBalance,
            cause.map(|cause| (cause, None)),
            started.elapsed().as_millis() as u64,
        );
    }
    Some(json!({"identity":identity,"observation":observation}))
}
