//! Restore this service's configuration before its listener goes away.
use super::IntegrationState;
use crate::error::AppError;
use emp_codex::configuration::IntegrationManager;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryRestore {
    BestEffort,
    Required,
}

pub(crate) fn restore_native_configuration(
    manager: &IntegrationManager,
    search: &emp_codex::configuration::search::SearchFeatureManager,
    preferences: &emp_codex::configuration::preferences::CodexPreferences,
    home: &std::path::Path,
    history: HistoryRestore,
) -> Result<
    (
        emp_codex::configuration::IntegrationResult,
        serde_json::Value,
    ),
    &'static str,
> {
    if manager
        .status()
        .map_err(|_| "integration_status_unavailable")?
        .relation
        == "other"
    {
        if history == HistoryRestore::Required {
            return Err("native_configuration_conflict");
        }
        let result = manager
            .restore()
            .map_err(|_| "native_configuration_restore_failed")?;
        return Ok((result, serde_json::Value::Null));
    }
    let migration = emp_codex::history::repair::repair_idle_before_native_restore(home);
    let history_complete = migration
        .as_ref()
        .is_ok_and(|(_, report)| report.threads_deferred == 0 && report.threads_skipped == 0);
    let (history_lock, report) = match migration {
        Ok((lock, report)) => {
            let status = if report.threads_deferred > 0 {
                "partial"
            } else if report.threads_skipped > 0 {
                "unchecked"
            } else {
                "complete"
            };
            (
                Some(lock),
                serde_json::json!({"status":status, "report":report}),
            )
        }
        Err(error) => (
            None,
            serde_json::json!({"status":"deferred", "reason":error.reason()}),
        ),
    };
    let path = manager.lease_path().with_file_name("history-restore.json");
    if let Ok(bytes) = serde_json::to_vec(&serde_json::json!({"codex_home":home,"outcome":report}))
        && std::fs::read(&path).ok().as_deref() != Some(bytes.as_slice())
    {
        let _ = emp_state::atomic_write_private_state(&path, &bytes);
    }
    if history == HistoryRestore::Required && !history_complete {
        return Err("native_history_unverified");
    }
    preferences
        .restore()
        .map_err(|_| "compaction_configuration_restore_failed")?;
    search
        .restore()
        .map_err(|_| "search_configuration_restore_failed")?;
    let result = manager
        .restore()
        .map_err(|_| "native_configuration_restore_failed")?;
    if result.ok() {
        emp_codex::configuration::local_auth::restore(&home.join("auth.json"))
            .map_err(|_| "native_authentication_restore_failed")?;
    }
    drop(history_lock);
    Ok((result, report))
}

pub(super) fn read_history_restore(
    manager: &IntegrationManager,
    home: &std::path::Path,
) -> serde_json::Value {
    let saved = std::fs::read(manager.lease_path().with_file_name("history-restore.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .unwrap_or_default();
    if saved["codex_home"].as_str() == home.to_str()
        && matches!(
            saved["outcome"]["status"].as_str(),
            Some("partial" | "unchecked" | "deferred" | "complete")
        )
    {
        let mut outcome = saved["outcome"].clone();
        if outcome["status"] == "partial"
            && outcome["report"].is_object()
            && outcome["report"]["threads_skipped"].is_null()
        {
            let unclassified_histories =
                outcome["report"]["threads_deferred"].as_u64().unwrap_or(0);
            outcome["status"] = "unchecked".into();
            outcome["report"]["threads_deferred"] = 0.into();
            outcome["report"]["threads_skipped"] = unclassified_histories.into();
            outcome["report"]["skipped_reasons"] =
                serde_json::json!({"legacy_report_unclassified":unclassified_histories});
        }
        outcome
    } else {
        serde_json::Value::Null
    }
}

impl IntegrationState {
    pub(crate) fn restore_native_configuration(
        &self,
        manager: &IntegrationManager,
    ) -> Result<emp_codex::configuration::IntegrationResult, &'static str> {
        let (result, report) = restore_native_configuration(
            manager,
            &self.search,
            &self.preferences,
            &self.codex_home,
            HistoryRestore::BestEffort,
        )?;
        if let Ok(mut saved) = self.history_restore.lock() {
            *saved = report;
        }
        Ok(result)
    }

    pub(crate) fn restore_owned(&self) -> Result<(), AppError> {
        self.restore_owned_with(&self.manager, false)
    }

    pub(crate) fn restore_owned_on_exit(&self) -> Result<(), AppError> {
        let _exit_restore = self
            .exit_restore
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let manager = self
            .manager
            .clone()
            .with_lock_timeout(Duration::from_millis(400));
        self.restore_owned_with(&manager, true)
    }

    fn restore_owned_with(
        &self,
        manager: &IntegrationManager,
        exiting: bool,
    ) -> Result<(), AppError> {
        let _operation = match manager.restore_lock() {
            Ok(lock) => lock,
            Err(_) if !manager.pinned_home_available() => {
                return if self.owned.load(Ordering::Acquire) {
                    Err(AppError::NativeRestoreBlocked("codex_home_unavailable"))
                } else {
                    Ok(())
                };
            }
            Err(_) => return Err(AppError::NativeRestoreBlocked("integration_busy")),
        };
        let owned = self.owned.load(Ordering::Acquire);
        if !owned && !exiting {
            return Ok(());
        }
        let status = manager
            .status()
            .map_err(|_| AppError::NativeRestoreBlocked("integration_status_unavailable"))?;
        if !status.same_instance {
            return if owned {
                Err(AppError::NativeRestoreBlocked("integration_owner_changed"))
            } else {
                Ok(())
            };
        }
        if exiting {
            return self.release_overrides(manager);
        }
        let result = self
            .restore_native_configuration(manager)
            .map_err(AppError::NativeRestoreBlocked)?;
        if !result.ok() {
            return Err(AppError::NativeRestoreBlocked(
                "native_configuration_conflict",
            ));
        }
        self.owned.store(false, Ordering::Release);
        Ok(())
    }

    pub(super) fn release_overrides(&self, manager: &IntegrationManager) -> Result<(), AppError> {
        let preferences = self.preferences.restore();
        let search = self.search.restore();
        let result = manager
            .restore_owned_fields()
            .map_err(|_| AppError::NativeRestoreBlocked("native_configuration_restore_failed"))?;
        if !result.ok() {
            return Err(AppError::NativeRestoreBlocked(
                "native_configuration_conflict",
            ));
        }
        emp_codex::configuration::local_auth::restore(&self.codex_home.join("auth.json"))
            .map_err(|_| AppError::NativeRestoreBlocked("native_authentication_restore_failed"))?;
        search
            .map_err(|_| AppError::NativeRestoreBlocked("search_configuration_restore_failed"))?;
        preferences.map_err(|_| {
            AppError::NativeRestoreBlocked("compaction_configuration_restore_failed")
        })?;
        self.owned.store(false, Ordering::Release);
        Ok(())
    }
}
