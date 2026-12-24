use crate::services::observation::operation::observe;
use crate::{app::ServerState, services::feedback::Cause};
use emp_domain::FixedWait;
use std::time::Duration;

pub(crate) const QUIT_PRECHECK_WAIT: FixedWait = FixedWait::new(Duration::from_secs(15));

pub(crate) struct ShutdownError {
    pub(crate) code: Option<&'static str>,
    pub(crate) message: &'static str,
}

pub(crate) fn prepare_quit(
    request_id: Option<&str>,
    state: &ServerState,
    management_connections: usize,
) -> Result<(), ShutdownError> {
    observe(&state.backend.diagnostics, request_id, "quit", |receipt| {
        let ensure_update_inactive = || {
            if matches!(
                state.lifecycle.updates().snapshot().state.as_str(),
                "downloading" | "verifying" | "waiting" | "installing"
            ) {
                Err(ShutdownError {
                    code: None,
                    message: "Wait for the update to finish before exiting EMP",
                })
            } else {
                Ok(())
            }
        };
        ensure_update_inactive()?;
        let Some(restore_gate) = state
            .lifecycle
            .admission
            .quiesce_work(management_connections, QUIT_PRECHECK_WAIT.get())
        else {
            return Err(ShutdownError {
                code: Some("active_conversations"),
                message: "Finish active Codex requests and WebSockets, then retry shutdown",
            });
        };
        ensure_update_inactive()?;
        if let Err(error) = receipt.step("restore_owned_configuration", || {
            state.backend.integration.restore_owned()
        }) {
            receipt.feedback(Cause::Unexpected, None, false);
            let (code, message) = match error {
                crate::error::AppError::NativeRestoreBlocked(reason) => (
                    Some(reason),
                    crate::services::integration::restore_error_message(reason),
                ),
                _ => (
                    None,
                    "Native configuration could not be restored; EMP is still running",
                ),
            };
            return Err(ShutdownError { code, message });
        }
        let manager = &state.backend.integration.manager;
        let native = manager.pinned_home_available().then(|| {
            receipt
                .step("verify_native_configuration", || manager.status())
                .is_ok_and(|status| {
                    matches!(status.state.as_str(), "native" | "restored")
                        && matches!(status.relation.as_str(), "unleased" | "original")
                })
        });
        receipt.check("native_configuration_restored", native);
        if native == Some(false) {
            receipt.feedback(Cause::Unexpected, None, false);
            return Err(ShutdownError {
                code: Some("native_restore_unresolved"),
                message: "Codex integration is still applied or unresolved. Use Restore Native or resolve the configuration conflict before exiting EMP",
            });
        }
        restore_gate.keep_closed();
        state
            .lifecycle
            .user_quit
            .store(true, std::sync::atomic::Ordering::Release);
        receipt.fact("service_shutdown", "ready_after_response");
        receipt.check("desktop_effect_verified", None);
        state
            .backend
            .management_events
            .publish(crate::services::management_events::Change::Quit);
        Ok(())
    })
}
