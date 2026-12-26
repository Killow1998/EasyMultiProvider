pub(crate) mod commands;
#[cfg(all(test, unix))]
mod locks_tests;
mod sampler;

pub(crate) use sampler::{run as run_sampler, sample_quotas_once};

use crate::app::ServerState;
use crate::services::accounts::AccountCredentials;
use crate::services::accounts::account_allows_refresh;
use crate::services::accounts::native_account_snapshot;
use crate::services::accounts::native_auth_document;
use crate::services::accounts::project_public_accounts;
use crate::services::accounts::{
    notify_quota_update, quota_owner_key, quota_refresh_cancellation, quota_refresh_locks,
};
use crate::services::catalog;
use crate::util::system_now;
use emp_codex::quota::QuotaControl;
use emp_codex::quota::QuotaError;
use emp_codex::quota::access_token_snapshot;
use emp_codex::quota::consume_native_quota_reset;
use emp_codex::quota::read_native_quota_auth;
use emp_codex::quota::run_quota_query;
use emp_codex::quota::run_quota_query_persisting;
use emp_codex::quota::run_quota_reset;
use emp_codex::quota::run_quota_reset_persisting;
use emp_codex::quota_history::{QuotaHistoryError, QuotaHistoryStore};
use emp_state::ConfigurationSnapshot;
use emp_state::same_account_auth;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

pub(super) const QUOTA_QUERY_TIMEOUT: Duration = Duration::from_secs(45);

pub(crate) struct QuotaState {
    native: Mutex<(u64, Option<Value>)>,
    history: QuotaHistoryStore,
    invalid_credentials: Mutex<BTreeMap<String, [u8; 32]>>,
    sampler_wait: Mutex<()>,
    sampler_condition: Condvar,
}

impl QuotaState {
    pub(crate) fn new(state_root: &Path) -> Self {
        Self {
            native: Mutex::default(),
            history: QuotaHistoryStore::new(state_root.join("quota_history.sqlite3")),
            invalid_credentials: Mutex::default(),
            sampler_wait: Mutex::new(()),
            sampler_condition: Condvar::new(),
        }
    }

    pub(crate) fn with_native_quota<T>(&self, read: impl FnOnce(&Value) -> T) -> Option<T> {
        self.native.lock().ok()?.1.as_ref().map(read)
    }

    pub(crate) fn native_snapshot(&self) -> (u64, Option<Value>) {
        self.native
            .lock()
            .map(|current| current.clone())
            .unwrap_or_default()
    }

    pub(crate) fn set_native_quota(&self, quota: Option<Value>) -> Result<(), QuotaError> {
        let mut current = self
            .native
            .lock()
            .map_err(|_| QuotaError::new("Codex account quota check failed", "quota_error"))?;
        current.0 += 1;
        current.1 = quota;
        Ok(())
    }

    pub(crate) fn record_snapshot(
        &self,
        owner: &str,
        quota: &Value,
        observed_at: i64,
    ) -> Result<usize, QuotaHistoryError> {
        self.history.append_snapshot(owner, quota, observed_at)
    }

    pub(crate) fn history_for_period(
        &self,
        owner: &str,
        start: i64,
        end: i64,
    ) -> Result<Value, QuotaHistoryError> {
        self.history.query_period(owner, start, end)
    }

    pub(crate) fn history_for_range(
        &self,
        owner: &str,
        range_name: &str,
        now: i64,
    ) -> Result<Value, QuotaHistoryError> {
        self.history.query(owner, range_name, now)
    }
}

fn quota_control(state: &ServerState) -> QuotaControl<'_> {
    QuotaControl {
        timeout: QUOTA_QUERY_TIMEOUT,
        deadline: None,
        cancelled: Some(&state.lifecycle.shutdown),
        account_cancelled: None,
        start_cancelled: None,
    }
}

mod refresh_window {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[derive(Clone, Copy)]
    pub(super) struct RefreshWindow<'a>(QuotaControl<'a>);

    impl<'a> RefreshWindow<'a> {
        pub(super) fn new(mut control: QuotaControl<'a>) -> Self {
            control
                .deadline
                .get_or_insert_with(|| Instant::now() + control.timeout);
            Self(control)
        }

        pub(super) fn with_account_cancelled<'b>(
            self,
            cancelled: &'b AtomicBool,
        ) -> RefreshWindow<'b>
        where
            'a: 'b,
        {
            RefreshWindow(QuotaControl {
                account_cancelled: Some(cancelled),
                ..self.0
            })
        }

        /// The control for the refresh's next step; fails once the refresh is no longer wanted
        /// or its deadline has passed, before any credential read or helper lookup.
        pub(super) fn next_query(&self) -> Result<QuotaControl<'a>, QuotaError> {
            self.0.check_start().map(|()| self.0)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn refresh_steps_keep_the_original_deadline_and_stop_once_unwanted() {
            let budget = emp_test_support::test_timeout(Duration::from_secs(10)).duration();
            let deadline = Instant::now() + budget;
            let (wanted, account) = (AtomicBool::new(false), AtomicBool::new(false));
            let window = RefreshWindow::new(QuotaControl {
                deadline: Some(deadline),
                start_cancelled: Some(&wanted),
                ..QuotaControl::from(Duration::from_secs(1))
            })
            .with_account_cancelled(&account);
            assert_eq!(window.next_query().unwrap().deadline, Some(deadline));
            account.store(true, std::sync::atomic::Ordering::Release);
            assert_eq!(window.next_query().err().unwrap().code(), "quota_cancelled");
            account.store(false, std::sync::atomic::Ordering::Release);
            wanted.store(true, std::sync::atomic::Ordering::Release);
            assert_eq!(window.next_query().err().unwrap().code(), "quota_cancelled");
            let expired = RefreshWindow::new(QuotaControl {
                deadline: Some(Instant::now()),
                ..QuotaControl::from(Duration::from_secs(1))
            });
            assert_eq!(expired.next_query().err().unwrap().code(), "quota_timeout");
        }

        #[cfg(unix)]
        #[test]
        fn a_query_does_not_spawn_once_cancelled_or_past_its_deadline() {
            use std::{fs, os::unix::fs::PermissionsExt, sync::atomic::Ordering};

            let root = emp_test_support::fixture_dir().unwrap();
            let helper = root.path().join("codex");
            fs::write(&helper, "#!/bin/sh\nprintf started > \"$0.started\"\n").unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
            let auth =
                serde_json::json!({"tokens":{"access_token":"fixture","account_id":"fixture"}});
            let (wanted, account) = (AtomicBool::new(false), AtomicBool::new(false));
            let window = RefreshWindow::new(QuotaControl {
                start_cancelled: Some(&wanted),
                ..QuotaControl::from(Duration::from_secs(10))
            })
            .with_account_cancelled(&account);
            let run = |control| {
                run_quota_query(&auth, helper.to_str().unwrap(), control, true)
                    .err()
                    .unwrap()
                    .code()
                    .to_owned()
            };
            let control = window.next_query().unwrap();
            wanted.store(true, Ordering::Release);
            let start_cancelled = run(control);
            wanted.store(false, Ordering::Release);
            account.store(true, Ordering::Release);
            let account_cancelled = run(control);
            account.store(false, Ordering::Release);
            let expired = run(QuotaControl {
                deadline: Some(Instant::now()),
                ..control
            });
            assert_eq!(
                [start_cancelled, account_cancelled, expired],
                ["quota_cancelled", "quota_cancelled", "quota_timeout"]
            );
            assert!(!helper.with_extension("started").exists());
        }
    }
}
use refresh_window::RefreshWindow;

enum QuotaSnapshot {
    Public(Value, ConfigurationSnapshot),
    Configuration(ConfigurationSnapshot),
}

impl QuotaSnapshot {
    fn imported(state: &ServerState, account: &str) -> Result<Self, QuotaError> {
        let snapshot = state
            .backend
            .configuration
            .versioned()
            .map_err(|()| QuotaError::new("Codex account quota check failed", "quota_error"))?;
        crate::modules::module_policy(state).quota_snapshot(
            || Ok(Self::Configuration(snapshot.clone())),
            || {
                let (account, snapshot) =
                    Self::Configuration(snapshot.clone()).public(state, account)?;
                Ok(Self::Public(account, snapshot))
            },
        )
    }

    fn public(
        self,
        state: &ServerState,
        id: &str,
    ) -> Result<(Value, ConfigurationSnapshot), QuotaError> {
        match self {
            Self::Public(account, snapshot) => Ok((account, snapshot)),
            Self::Configuration(snapshot) => {
                project_public_accounts(state, &mut (*snapshot.config).clone())
                    .into_iter()
                    .find(|account| account["id"] == id)
                    .map(|account| (account, snapshot))
                    .ok_or_else(|| {
                        QuotaError::new("account changed during quota refresh", "quota_error")
                    })
            }
        }
    }
}

fn save_native_quota(state: &ServerState, quota: &Value) -> Result<(), QuotaError> {
    let previous = catalog::native_quota_plan(state);
    state.backend.quota.set_native_quota(Some(quota.clone()))?;
    if previous != catalog::subscription_plan(quota) {
        catalog::account_source_changed(state, "@native");
    }
    Ok(())
}

fn save_account_quota_state(
    state: &ServerState,
    account_id: &str,
    auth_file: &str,
    status: &str,
    quota: Option<&Value>,
) -> Result<QuotaSnapshot, QuotaError> {
    let mut config = state
        .backend
        .configuration
        .edit()
        .map_err(|_| QuotaError::new("Codex account quota check failed", "quota_error"))?;
    let mut updated = config.clone();
    let Some(account) = updated
        .get_mut("accounts")
        .and_then(Value::as_array_mut)
        .and_then(|accounts| {
            accounts.iter_mut().find(|account| {
                account.get("id").and_then(Value::as_str) == Some(account_id)
                    && account.get("auth_file").and_then(Value::as_str) == Some(auth_file)
            })
        })
    else {
        return Err(QuotaError::new(
            "account changed during quota refresh",
            "quota_error",
        ));
    };
    let unchanged = account.get("credential_status").and_then(Value::as_str) == Some(status)
        && quota.is_none_or(|quota| account.get("quota") == Some(quota));
    if unchanged {
        drop(config);
        return QuotaSnapshot::imported(state, account_id);
    }
    let plan_changed = quota.is_some_and(|quota| {
        catalog::subscription_plan(&account["quota"]) != catalog::subscription_plan(quota)
    });
    account["credential_status"] = Value::String(status.to_owned());
    if let Some(quota) = quota {
        account["quota"] = quota.clone();
    }
    config
        .commit(&updated)
        .map_err(|_| QuotaError::new("Codex account quota check failed", "quota_error"))?;
    drop(config);
    if plan_changed {
        catalog::account_source_changed(state, account_id);
    }
    QuotaSnapshot::imported(state, account_id)
}

/// Adopt an imported account's legacy rows into its credential identity; no rows is also success.
/// Excludes `@native`, whose current login cannot identify historical logins.
pub(crate) fn adopt_legacy_quota_history(state: &ServerState, account_id: &str) -> bool {
    if account_id == "@native" {
        return false;
    }
    adopt_owned_legacy_quota_history(state, account_id, quota_owner_key(state, account_id))
}

fn adopt_owned_legacy_quota_history(
    state: &ServerState,
    account_id: &str,
    owner: Result<String, QuotaError>,
) -> bool {
    owner.is_ok_and(|owner| {
        state
            .backend
            .quota
            .history
            .adopt_legacy_key(account_id, &owner)
            .is_ok()
    })
}

/// Adopt or delete legacy rows under the configuration lock before freeing or reassigning an account ID.
/// Final validation and commit must hold that lock; on error, the caller must not reassign the ID.
pub(crate) fn settle_legacy_quota_history(
    state: &ServerState,
    config: &Value,
    account_id: &str,
) -> Result<(), QuotaHistoryError> {
    if account_id == "@native"
        || adopt_owned_legacy_quota_history(
            state,
            account_id,
            crate::services::accounts::quota_owner_key_in(state, config, account_id),
        )
    {
        return Ok(());
    }
    state.backend.quota.history.delete_account(account_id)
}

/// Adopt every imported account's legacy rows, retaining rows with unknown identity
/// until attribution succeeds or [`settle_legacy_quota_history`] runs.
pub(crate) fn migrate_legacy_quota_history(state: &ServerState) {
    let accounts = state
        .backend
        .configuration
        .read()
        .ok()
        .and_then(|config| config.get("accounts").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    for account in accounts {
        if let Some(id) = account.get("id").and_then(Value::as_str) {
            adopt_legacy_quota_history(state, id);
        }
    }
}

fn record_quota_snapshot(state: &ServerState, account_id: &str, quota: &Value) {
    let result = quota_owner_key(state, account_id).ok().and_then(|owner| {
        state
            .backend
            .quota
            .record_snapshot(&owner, quota, system_now().trunc() as i64)
            .ok()
    });
    if result.is_none() {
        state.backend.diagnostics.journal.event("error", "quota_history_save_failed",
            &serde_json::json!({"account":state.backend.diagnostics.journal.pseudonym(account_id),"operation":"snapshot"}));
    }
}

fn refresh_imported_account(
    state: &ServerState,
    account_id: &str,
    window: RefreshWindow<'_>,
) -> Result<QuotaSnapshot, QuotaError> {
    crate::modules::module_policy(state)
        .refresh_access(account_id)
        .map_err(quota_auth_required)?;
    let cancellation = quota_refresh_cancellation(state, account_id)
        .ok_or_else(|| QuotaError::new("Codex account quota check failed", "quota_error"))?;
    let window = window.with_account_cancelled(&cancellation);
    window.next_query()?;
    let credentials = AccountCredentials::for_account(state, account_id)?;
    let auth_file = credentials.auth_file();
    let allow_refresh = account_allows_refresh(state, account_id);
    let read_auth = || {
        window.next_query()?;
        credentials.read()
    };
    let query = |auth: &Value, refresh: bool| {
        let control = window.next_query()?;
        let binary = crate::services::runtime::helper_binary(state)?;
        let mut rotated = None;
        let result = if allow_refresh {
            run_quota_query_persisting(auth, &binary, control, refresh, |refreshed| {
                credentials.persist(refreshed)?;
                rotated = Some(sampler::credential_fingerprint(refreshed, allow_refresh));
                Ok(())
            })
        } else {
            run_quota_query(&access_token_snapshot(auth), &binary, control, false)
                .map(|result| result.quota)
        };
        Ok::<_, QuotaError>((result, rotated))
    };
    let mut auth = read_auth()?;
    window.next_query()?;
    if native_auth_document(&state.backend.codex.auth_path)
        .is_some_and(|native| same_account_auth(&auth, &native))
    {
        let control = window.next_query()?;
        return match query_native_quota(state, control) {
            Ok(quota) => {
                let _ = save_native_quota(state, &quota);
                save_account_quota_state(state, account_id, auth_file, "valid", Some(&quota))
                    .inspect(|_| record_quota_snapshot(state, account_id, &quota))
            }
            Err(error) => {
                if error.code() == "quota_auth_required" {
                    let _ = save_account_quota_state(state, account_id, auth_file, "invalid", None);
                }
                Err(error)
            }
        };
    }
    let (mut result, mut rotated) = query(&auth, false)?;
    if allow_refresh
        && result.as_ref().is_err_and(|error| {
            error.code() == "quota_auth_required" || error.should_retry_imported_refresh()
        })
    {
        state.lifecycle.test_hooks.quota_retry();
        auth = read_auth()?;
        (result, rotated) = query(&auth, true)?;
    }
    state
        .backend
        .quota
        .observe_credential(account_id, &result, || {
            rotated.unwrap_or_else(|| sampler::credential_fingerprint(&auth, allow_refresh))
        });
    let quota = result.inspect_err(|error| {
        if error.code() == "quota_auth_required" {
            let _ = save_account_quota_state(state, account_id, auth_file, "invalid", None);
        }
    })?;
    save_account_quota_state(state, account_id, auth_file, "valid", Some(&quota))
        .inspect(|_| record_quota_snapshot(state, account_id, &quota))
}

fn quota_auth_required(error: emp_router::native_http::NativeHttpError) -> QuotaError {
    QuotaError::new(
        error.body["error"]["message"]
            .as_str()
            .expect("public error message"),
        "quota_auth_required",
    )
}

fn with_refresh_target<T>(
    state: &ServerState,
    account_id: &str,
    refresh: impl FnOnce(Option<&str>, Result<(), QuotaError>) -> T,
) -> Option<T> {
    let team = crate::modules::module_policy(state);
    let mut refresh = Some(refresh);
    loop {
        let target = team.refresh_target(account_id)?;
        state.lifecycle.test_hooks.quota_target_checked();
        if let Some(result) = with_refresh_target_locks(state, account_id, target, |target| {
            target.unchanged(state).then(|| {
                refresh.take().expect("refresh target checked")(
                    target.replacement.as_deref(),
                    target.authorized.map_err(quota_auth_required),
                )
            })
        })
        .ok()?
        {
            return Some(result);
        }
    }
}

fn with_refresh_target_locks<T>(
    state: &ServerState,
    account_id: &str,
    target: crate::modules::RefreshTarget,
    refresh: impl FnOnce(crate::modules::RefreshTarget) -> T,
) -> Result<T, ()> {
    let locks = quota_refresh_locks(
        state,
        std::iter::once(account_id).chain(target.replacement.as_deref()),
    )
    .ok_or(())?;
    let _guards = locks
        .iter()
        .map(|lock| lock.lock().ok())
        .collect::<Option<Vec<_>>>()
        .ok_or(())?;
    Ok(refresh(target))
}

fn refresh_locked_account_inner(
    state: &ServerState,
    account_id: &str,
    replacement: Option<&str>,
    control: QuotaControl<'_>,
) -> Result<QuotaSnapshot, QuotaError> {
    if let Some(source) = replacement {
        refresh_locked_account_with(state, source, None, control)?;
        return QuotaSnapshot::imported(state, account_id);
    }
    if account_id != "@native" {
        return refresh_imported_account(state, account_id, RefreshWindow::new(control));
    }
    let quota = query_native_quota(state, control)?;
    save_native_quota(state, &quota)?;
    let config = state
        .backend
        .configuration
        .versioned()
        .map_err(|_| QuotaError::new("Codex account quota check failed", "quota_error"))?;
    record_quota_snapshot(state, account_id, &quota);
    Ok(QuotaSnapshot::Public(
        native_account_snapshot(state, &config.config),
        config,
    ))
}

fn query_native_quota(state: &ServerState, control: QuotaControl<'_>) -> Result<Value, QuotaError> {
    let binary = crate::services::runtime::helper_binary(state)?;
    let auth = read_native_quota_auth(&state.backend.codex.auth_path)?;
    let result = run_quota_query(&auth, &binary, control, false).map(|result| result.quota);
    state
        .backend
        .quota
        .observe_credential("@native", &result, || {
            sampler::credential_fingerprint(&auth, false)
        });
    result
}

fn refresh_locked_account(
    state: &ServerState,
    account_id: &str,
    replacement: Option<&str>,
) -> Result<QuotaSnapshot, QuotaError> {
    refresh_locked_account_with(state, account_id, replacement, quota_control(state))
}

fn refresh_locked_account_with(
    state: &ServerState,
    account_id: &str,
    replacement: Option<&str>,
    control: QuotaControl<'_>,
) -> Result<QuotaSnapshot, QuotaError> {
    let started = std::time::Instant::now();
    let result = refresh_locked_account_inner(state, account_id, replacement, control);
    let journal = &state.backend.diagnostics.journal;
    journal.event(
        if result.is_ok() { "info" } else { "warning" },
        "quota_refresh",
        &serde_json::json!({
            "account": journal.pseudonym(account_id),
            "success": result.is_ok(),
            "error_class": result.as_ref().err().map(|error| error.code()),
            "duration_ms": started.elapsed().as_millis() as u64,
            "diagnostics": result.as_ref().err().map(|error| error.diagnostics()),
        }),
    );
    if let Err(error) = &result {
        let saved = quota_owner_key(state, account_id).ok().and_then(|owner| {
            state
                .backend
                .quota
                .history
                .append_failure(&owner, &error.diagnostics(), system_now().trunc() as i64)
                .ok()
        });
        if saved.is_none() {
            journal.event(
                "error",
                "quota_history_save_failed",
                &serde_json::json!({"account":journal.pseudonym(account_id),"operation":"failure"}),
            );
        }
    }
    notify_quota_update(
        state,
        account_id,
        result.as_ref().err().map(|error| error.code()),
    );
    result
}

pub(crate) fn quota_history_response(
    state: &ServerState,
    account_id: &str,
    range_name: &str,
    period: Option<(i64, i64)>,
    now: i64,
) -> Result<Value, QuotaHistoryResponseError> {
    let owner = quota_owner_key(state, account_id).map_err(QuotaHistoryResponseError::Account)?;
    let quota = &state.backend.quota;
    let mut result = match period {
        Some((start, end)) => quota.history_for_period(&owner, start, end),
        None => quota.history_for_range(&owner, range_name, now),
    }
    .map_err(QuotaHistoryResponseError::History)?;
    result["account_id"] = Value::String(account_id.to_owned());
    Ok(result)
}

pub(crate) enum QuotaHistoryResponseError {
    Account(QuotaError),
    History(QuotaHistoryError),
}

pub(crate) fn consume_quota_reset_for_account(
    state: &ServerState,
    account_id: &str,
    idempotency_key: &str,
    credit_id: Option<&str>,
) -> Result<String, QuotaError> {
    if account_id == "@native" {
        return consume_native_quota_reset(
            &state.backend.codex.auth_path,
            &crate::services::runtime::helper_binary(state)?,
            Duration::from_secs(45),
            idempotency_key,
            credit_id,
        );
    }
    let credentials = AccountCredentials::for_account(state, account_id)?;
    let allow_refresh = account_allows_refresh(state, account_id);
    let read_auth = || credentials.read();
    let auth = read_auth()?;
    if native_auth_document(&state.backend.codex.auth_path)
        .is_some_and(|native| same_account_auth(&auth, &native))
    {
        return consume_native_quota_reset(
            &state.backend.codex.auth_path,
            &crate::services::runtime::helper_binary(state)?,
            Duration::from_secs(45),
            idempotency_key,
            credit_id,
        )
        .inspect_err(|error| {
            if !allow_refresh && error.code() == "quota_auth_required" {
                let _ = save_account_quota_state(
                    state,
                    account_id,
                    credentials.auth_file(),
                    "invalid",
                    None,
                );
            }
        });
    }
    let query = |auth: &Value, refresh: bool| {
        let binary = crate::services::runtime::helper_binary(state)?;
        if !allow_refresh {
            return run_quota_reset(
                &access_token_snapshot(auth),
                &binary,
                Duration::from_secs(45),
                false,
                idempotency_key,
                credit_id,
            );
        }
        run_quota_reset_persisting(
            auth,
            &binary,
            Duration::from_secs(45),
            refresh,
            idempotency_key,
            credit_id,
            |refreshed| credentials.persist(refreshed),
        )
    };
    let result = match query(&auth, false) {
        Ok(outcome) => Ok(outcome),
        Err(error) if allow_refresh && error.code() == "quota_auth_required" => {
            query(&read_auth()?, true)
        }
        Err(error) => Err(error),
    };
    if !allow_refresh
        && result
            .as_ref()
            .is_err_and(|error| error.code() == "quota_auth_required")
    {
        let _ =
            save_account_quota_state(state, account_id, credentials.auth_file(), "invalid", None);
    }
    result
}

pub(crate) fn refresh_account_serialized(
    state: &ServerState,
    account_id: &str,
) -> Result<Value, QuotaError> {
    refresh_account(state, account_id, false).expect("explicit quota refresh is never skipped")
}

fn refresh_account(
    state: &ServerState,
    account_id: &str,
    background: bool,
) -> Option<Result<Value, QuotaError>> {
    with_refresh_target(state, account_id, |replacement, authorized| {
        if background
            && authorized.is_ok()
            && sampler::paused(state, replacement.unwrap_or(account_id))
        {
            return None;
        }
        Some(crate::services::observation::operation::observe(
            &state.backend.diagnostics,
            None,
            "quota_read",
            |receipt| {
                receipt.subject(account_id);
                receipt.automatic_feedback();
                let result = receipt.step("refresh_quota", || {
                    authorized?;
                    refresh_locked_account(state, account_id, replacement)?
                        .public(state, account_id)
                        .map(|(account, _)| account)
                });
                if let Err(error) = &result {
                    commands::observe_quota_error(receipt, error, false);
                }
                result
            },
        ))
    })
    .unwrap_or_else(|| {
        Some(Err(QuotaError::new(
            "Codex account quota check failed",
            "quota_error",
        )))
    })
}

#[derive(Clone, Default)]
pub(super) struct RetryRefresh(Arc<RetryRefreshState>);

#[derive(Default)]
struct RetryRefreshState {
    cancelled: std::sync::atomic::AtomicBool,
    completion: Mutex<Option<oneshot::Receiver<()>>>,
}

impl RetryRefresh {
    fn begin(&self) -> Option<oneshot::Sender<()>> {
        let mut completion = self.0.completion.lock().unwrap();
        if self.0.cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let (finished, receiver) = oneshot::channel();
        *completion = Some(receiver);
        Some(finished)
    }

    pub(super) fn cancel(&self) -> Option<oneshot::Receiver<()>> {
        let mut completion = self.0.completion.lock().unwrap();
        self.0
            .cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        completion.take()
    }
}

pub(super) async fn refresh_for_retry(
    state: &ServerState,
    account_id: &str,
    mut context: crate::modules::AccessContext<'_, '_>,
    deadline: std::time::Instant,
    refresh: &RetryRefresh,
) -> Result<(), emp_router::native_http::NativeHttpError> {
    use emp_router::native_http::NativeHttpError;

    let state = state.shared().expect("request has a live host");
    let unavailable = || NativeHttpError::router(503, "Codex account quota check failed");
    let hooks = context.captured_hooks(&state);
    let generation = hooks.projection_generation();
    let generation_changed = move |state: &ServerState| {
        crate::modules::module_policy(state).projection_generation() != generation
    };
    loop {
        if generation_changed(&state) {
            return Err(unavailable());
        }
        let team = crate::modules::module_policy(&state);
        let target = team
            .refresh_target_until(account_id, context.reborrow().with_hooks(&hooks))
            .await?;
        state.lifecycle.test_hooks.quota_target_checked();
        let state = Arc::clone(&state);
        let refresh = refresh.clone();
        let account_id = account_id.to_owned();
        let refreshed = tokio::task::spawn_blocking(move || {
            with_refresh_target_locks(&state, &account_id, target, |target| {
                if generation_changed(&state) {
                    return Err(unavailable());
                }
                if !target.unchanged(&state) {
                    return Ok(None);
                }
                target.authorized?;
                let deadline = deadline.min(Instant::now() + Duration::from_secs(45));
                let _finished = refresh.begin().ok_or_else(unavailable)?;
                refresh_locked_account_with(
                    &state,
                    &account_id,
                    target.replacement.as_deref(),
                    QuotaControl {
                        deadline: Some(deadline),
                        start_cancelled: Some(&refresh.0.cancelled),
                        ..quota_control(&state)
                    },
                )
                .map(Some)
                .map_err(|error| NativeHttpError::router(503, error.to_string()))
            })
            .map_err(|()| unavailable())?
        })
        .await
        .map_err(|_| unavailable())??;
        if refreshed.is_some() {
            return Ok(());
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct QuotaSampleCounts {
    pub(crate) sampled: usize,
    pub(crate) failed: usize,
}
