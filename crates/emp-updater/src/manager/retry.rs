//! Retry only idempotent network steps, never installation or replacement.
use super::{Result, UpdateDiagnostic, UpdateError, UpdateManager, json};
use emp_domain::FixedWait;
use std::time::Duration;

pub const NETWORK_RETRY_BACKOFF: [FixedWait; 3] = [
    FixedWait::new(Duration::from_secs(1)),
    FixedWait::new(Duration::from_secs(2)),
    FixedWait::new(Duration::from_secs(4)),
];
pub(super) const MAX_RETRIES: u8 = NETWORK_RETRY_BACKOFF.len() as u8;

impl UpdateManager {
    pub(super) fn network_failure(&self, error: &str) -> Option<UpdateDiagnostic> {
        self.0
            .diagnostic
            .lock()
            .ok()
            .map(|value| value.clone())
            .filter(|value| {
                matches!(error, "update_failed" | "check_failed")
                    && matches!(
                        value.stage.as_str(),
                        "check_release" | "read_release" | "download_package"
                    )
                    && match value.http_status {
                        Some(status) => matches!(status, 408 | 500 | 502 | 503 | 504),
                        None => matches!(
                            value.reason.as_deref(),
                            Some(
                                "connection"
                                    | "timeout"
                                    | "request"
                                    | "incomplete_download"
                                    | "ConnectionReset"
                                    | "ConnectionAborted"
                                    | "BrokenPipe"
                                    | "UnexpectedEof"
                            )
                        ),
                    }
            })
    }

    pub(crate) fn retry_network<T>(&self, mut operation: impl FnMut() -> Result<T>) -> Result<T> {
        if let Ok(mut snapshot) = self.0.snapshot.lock() {
            snapshot.retry_count = 0;
        }
        loop {
            if self.background_stopped(Duration::ZERO) {
                return Err(UpdateError("module_migration_stopped"));
            }
            let error = match operation() {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };
            let Some(diagnostic) = self.network_failure(error.0) else {
                return Err(error);
            };
            let count = {
                let Ok(mut snapshot) = self.0.snapshot.lock() else {
                    return Err(error);
                };
                if snapshot.retry_count == MAX_RETRIES {
                    return Err(error);
                }
                snapshot.retry_count += 1;
                snapshot.progress = 0;
                snapshot.retry_count
            };
            self.trace_retry(&diagnostic, count);
            eprintln!(
                "EMP update retry: {}",
                json!({
                    "retry_count": count, "retry_limit": MAX_RETRIES,
                    "stage": diagnostic.stage, "reason": diagnostic.reason,
                    "http_status": diagnostic.http_status, "os_error": diagnostic.os_error
                })
            );
            let delay = NETWORK_RETRY_BACKOFF[usize::from(count - 1)].get();
            if self.0.stop_background.is_some() {
                if self.background_stopped(delay) {
                    return Err(UpdateError("module_migration_stopped"));
                }
                continue;
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "更新请求失败后按既有指数退避间隔重试"
            )]
            std::thread::sleep(delay);
        }
    }
}
