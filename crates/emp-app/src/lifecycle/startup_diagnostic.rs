use super::{Launch, startup_error_class};
use crate::error::AppError;
use serde_json::json;
use std::path::Path;

pub(crate) fn record(config: &Path, launch: Launch, updating: bool, error: &AppError) {
    let config = emp_state::config::resolve_user_path(config);
    let Some(root) = config.parent() else {
        return;
    };
    let launcher_pid = match launch {
        Launch::Desktop if cfg!(target_os = "linux") => std::env::var("EMP_DESKTOP_LAUNCHER_PID")
            .ok()
            .and_then(|value| value.parse::<u32>().ok()),
        _ => None,
    };
    let source = match launch {
        Launch::Server | Launch::Shared { .. } => "cli",
        Launch::Desktop if launcher_pid.is_some() => "desktop_detached",
        Launch::Desktop => "desktop",
        Launch::CustomDesktop => "cli_browser",
        Launch::Login => "login",
    };
    let os_error = match error {
        AppError::Io(error) => error.raw_os_error(),
        _ => None,
    };
    let record = json!({
        "at": emp_storage::diagnostics::timestamp(),
        "version": crate::VERSION,
        "source": source,
        "updating": updating,
        "pid": std::process::id(),
        "parent_pid": emp_process::parent_process_id(),
        "launcher_pid": launcher_pid,
        "reason": startup_error_class(error),
        "os_error": os_error,
    });
    if let Ok(record) = serde_json::to_vec_pretty(&record) {
        let _ =
            emp_state::filesystem::atomic_write_config(&root.join("startup-failure.json"), &record);
    }
}
