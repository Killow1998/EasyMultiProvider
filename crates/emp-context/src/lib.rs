use std::fmt;

pub mod context;
mod diagnostic;
pub use diagnostic::HistoryDiagnostic;

pub const ACTIVE_INPUT_START: &str = "_emp_active_input_start";
const COMPACTION_PREFIX: &str = "emp1:";
pub(crate) const CHECKPOINT_PREFIX: &str = "Portable checkpoint from Codex-visible local history. Continue from this state without repeating completed work.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryError {
    reason: String,
}

impl HistoryError {
    pub fn new(reason: impl AsRef<str>) -> Self {
        let reason = reason
            .as_ref()
            .trim()
            .to_ascii_lowercase()
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || character == '_' {
                    character
                } else {
                    '_'
                }
            })
            .take(64)
            .collect::<String>();
        Self {
            reason: if reason.is_empty() {
                "history_unavailable".to_owned()
            } else {
                reason
            },
        }
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl fmt::Display for HistoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "history_reconstruction_failed: reason={}; Codex history was not modified",
            self.reason
        )
    }
}

impl std::error::Error for HistoryError {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryAnchor {
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub window_id: Option<String>,
    pub forked_from_thread_id: Option<String>,
}

mod anchor;
mod preparation;
#[cfg(test)]
mod tests;
mod tool_pairs;
mod wire;

pub use anchor::request_history_anchor;
pub use preparation::{prepare_window, take_effort_updates};
