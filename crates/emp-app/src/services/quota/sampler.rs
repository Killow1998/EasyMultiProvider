//! Quota sampling deadlines and the shutdown wake share one wait lock.

use super::{QuotaSampleCounts, QuotaState};
use crate::app::ServerState;
use crate::services::{
    accounts::{
        AccountCredentials, account_allows_refresh, duplicate_accounts, flush_pending_rotations,
        regular_file,
    },
    cpa_quota,
};
use emp_codex::quota::{QuotaError, read_native_quota_auth};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(not(test))]
const QUOTA_SAMPLE_INTERVAL: Duration = Duration::from_secs(44);
/// Tests drive quota checks explicitly rather than invoking a background helper.
#[cfg(test)]
const QUOTA_SAMPLE_INTERVAL: Duration = Duration::from_secs(60 * 60);

pub(super) fn credential_fingerprint(auth: &Value, allow_refresh: bool) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update([u8::from(allow_refresh)]);
    serde_json::to_writer(&mut hash, auth).expect("JSON credential fingerprint");
    hash.finalize().into()
}

pub(super) fn paused(state: &ServerState, account: &str) -> bool {
    let Some(previous) = state
        .backend
        .quota
        .invalid_credentials
        .lock()
        .unwrap()
        .get(account)
        .copied()
    else {
        return false;
    };
    let (current, allow_refresh) = if account == "@native" {
        (
            read_native_quota_auth(&state.backend.codex.auth_path),
            false,
        )
    } else {
        (
            AccountCredentials::for_account(state, account)
                .and_then(|credentials| credentials.read()),
            account_allows_refresh(state, account),
        )
    };
    current.is_ok_and(|auth| credential_fingerprint(&auth, allow_refresh) == previous)
}

impl QuotaState {
    pub(crate) fn credentials_changed(&self, account: &str) {
        self.invalid_credentials.lock().unwrap().remove(account);
    }

    pub(super) fn observe_credential(
        &self,
        account: &str,
        result: &Result<Value, QuotaError>,
        fingerprint: impl FnOnce() -> [u8; 32],
    ) {
        if result
            .as_ref()
            .is_err_and(|error| error.code() == "quota_auth_required")
        {
            self.invalid_credentials
                .lock()
                .unwrap()
                .insert(account.to_owned(), fingerprint());
        } else {
            self.credentials_changed(account);
        }
    }

    pub(crate) fn wake_sampler(&self) {
        if let Ok(_wait) = self.sampler_wait.lock() {
            self.sampler_condition.notify_all();
        }
    }

    fn wait_for_sample(&self, deadline: Instant, shutdown: &AtomicBool) -> bool {
        let Ok(mut wait) = self.sampler_wait.lock() else {
            return false;
        };
        while !shutdown.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            let Ok((next, _)) = self
                .sampler_condition
                .wait_timeout(wait, deadline.saturating_duration_since(now))
            else {
                return false;
            };
            wait = next;
        }
        false
    }
}

pub(crate) fn run(state: &Arc<ServerState>) {
    super::migrate_legacy_quota_history(state);
    let mut deadline = if cfg!(test) {
        Instant::now() + QUOTA_SAMPLE_INTERVAL
    } else {
        Instant::now()
    };
    let shutdown = &state.lifecycle.shutdown;
    while !shutdown.load(Ordering::Acquire)
        && state.backend.quota.wait_for_sample(deadline, shutdown)
    {
        deadline = Instant::now() + QUOTA_SAMPLE_INTERVAL;
        if !shutdown.load(Ordering::Acquire) {
            super::sample_quotas_once(state);
            flush_pending_rotations(state);
        }
    }
}

fn quota_sample_targets(state: &ServerState) -> Vec<String> {
    let mut targets = Vec::new();
    if regular_file(&state.backend.codex.auth_path)
        && !matches!(
            emp_codex::configuration::local_auth::mode(&state.backend.codex.auth_path),
            "local_key" | "api_key"
        )
    {
        targets.push("@native".to_owned());
    }
    let Some(config) = state
        .backend
        .configuration
        .read()
        .ok()
        .map(|config| config.clone())
    else {
        return targets;
    };
    let duplicates = duplicate_accounts(
        &config,
        &state.backend.configuration.vault,
        &state.backend.codex.auth_path,
    );
    let accounts = config
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for account in accounts {
        let Some(account_id) = account.get("id").and_then(Value::as_str) else {
            continue;
        };
        if account
            .get("auth_file")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            continue;
        }
        if !duplicates.contains_key(account_id) {
            targets.push(account_id.to_owned());
        }
    }
    targets
}

enum SampleTarget<'a> {
    Account(&'a str),
    Pool(&'a str),
}

pub(crate) fn sample_quotas_once(state: &ServerState) -> QuotaSampleCounts {
    let accounts = quota_sample_targets(state);
    let pools = cpa_quota::sample_targets(state);
    let worker_count = 4.min(accounts.len() + pools.len());
    let targets = Mutex::new(
        accounts
            .iter()
            .map(|id| SampleTarget::Account(id))
            .chain(pools.iter().map(|id| SampleTarget::Pool(id))),
    );
    let mut counts = vec![QuotaSampleCounts::default(); worker_count];
    std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(worker_count);
        for count in &mut counts {
            let targets = &targets;
            if let Ok(worker) = std::thread::Builder::new()
                .name("emp-quota-refresh".to_owned())
                .spawn_scoped(scope, move || {
                    while !state.lifecycle.shutdown.load(Ordering::Acquire) {
                        let target = targets.lock().unwrap().next();
                        match target {
                            Some(SampleTarget::Account(account)) => {
                                match super::refresh_account(state, account, true) {
                                    Some(Ok(_)) => count.sampled += 1,
                                    Some(Err(_)) => count.failed += 1,
                                    None => {}
                                }
                            }
                            Some(SampleTarget::Pool(pool)) => {
                                let _ = cpa_quota::refresh(state, pool, false, None);
                            }
                            None => return,
                        }
                    }
                })
            {
                workers.push(worker);
            }
        }
        for worker in workers {
            let _ = worker.join();
        }
    });
    counts
        .into_iter()
        .fold(QuotaSampleCounts::default(), |mut total, count| {
            total.sampled += count.sampled;
            total.failed += count.failed;
            total
        })
}
