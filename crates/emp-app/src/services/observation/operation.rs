//! Passive command receipts access only diagnostics, with completion distinct from
//! observed effects and client delivery.
use crate::services::{feedback::Cause, observation::diagnostics::Diagnostics};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Instant;

pub(crate) struct OperationObservation {
    diagnostics: Arc<Diagnostics>,
    started: Instant,
    fields: Value,
    feedback_epoch: Option<u64>,
    feedback_classification: Option<(Cause, Option<u16>, bool)>,
    feedback_suppressed: bool,
    feedback_automatic: bool,
}

pub(crate) fn observe<T, E>(
    diagnostics: &Arc<Diagnostics>,
    request_id: Option<&str>,
    operation: &'static str,
    execute: impl FnOnce(&mut OperationObservation) -> Result<T, E>,
) -> Result<T, E> {
    let mut receipt = OperationObservation {
        diagnostics: Arc::clone(diagnostics),
        started: Instant::now(),
        feedback_epoch: diagnostics.feedback.epoch(),
        feedback_classification: None,
        feedback_suppressed: false,
        feedback_automatic: false,
        fields: json!({
            "operation_id":crate::util::random_hex(8).ok(), "request_id":request_id, "operation":operation,
            "outcome":"interrupted", "last_stage":"prepare", "stages":[],
            "checks":{}, "facts":{}, "client_effect":"unknown",
        }),
    };
    receipt.emit("operation_started");
    let result = execute(&mut receipt);
    receipt.fields["outcome"] = json!(if result.is_ok() {
        "completed"
    } else {
        "failed"
    });
    result
}

impl OperationObservation {
    fn emit(&self, name: &'static str) {
        let failed = (name == "operation_finished" && self.fields["outcome"] != "completed")
            || (name == "operation_stage_finished"
                && self.fields["stages"]
                    .as_array()
                    .and_then(|stages| stages.last())
                    .is_some_and(|stage| stage["outcome"] == "failed"));
        self.diagnostics
            .journal
            .event(if failed { "warning" } else { "info" }, name, &self.fields);
    }

    /// Preserve the exact result, including errors ignored by existing policy.
    pub(crate) fn step<T, E>(
        &mut self,
        stage: &'static str,
        execute: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        self.fields["last_stage"] = json!(stage);
        self.emit("operation_stage_started");
        let started = Instant::now();
        let result = execute();
        self.fields["stages"].as_array_mut().unwrap().push(json!({
            "stage":stage, "outcome":if result.is_ok() { "completed" } else { "failed" },
            "duration_ms":started.elapsed().as_millis() as u64,
        }));
        self.emit("operation_stage_finished");
        result
    }

    pub(crate) fn fact(&mut self, fixed_name: &'static str, fixed_value: &'static str) {
        self.fields["facts"][fixed_name] = json!(fixed_value);
    }

    /// None means unobserved, not a mismatch. Checks never determine execution.
    pub(crate) fn check(&mut self, name: &'static str, matches: Option<bool>) {
        self.fields["checks"][name] = json!(matches);
    }

    pub(crate) fn number(&mut self, name: &'static str, value: u64) {
        self.fields["facts"][name] = json!(value);
    }

    pub(crate) fn feedback(&mut self, cause: Cause, status: Option<u16>, partial: bool) {
        self.feedback_classification = Some((cause, status, partial));
    }

    pub(crate) fn automatic_feedback(&mut self) {
        self.feedback_automatic = true;
    }

    pub(crate) fn suppress_feedback(&mut self) {
        self.feedback_suppressed = true;
    }

    pub(crate) fn subject(&mut self, id: &str) {
        self.fields["subject"] = json!(self.diagnostics.journal.pseudonym(id));
    }
}

impl Drop for OperationObservation {
    fn drop(&mut self) {
        self.fields["duration_ms"] = json!(self.started.elapsed().as_millis() as u64);
        self.fields["handler_panicked"] = json!(std::thread::panicking());
        self.emit("operation_finished");
        if let Some(epoch) = self.feedback_epoch.filter(|_| !self.feedback_suppressed) {
            self.diagnostics.feedback.observe_operation(
                epoch,
                &self.fields,
                self.feedback_classification,
                self.fields["subject"].as_str(),
                self.feedback_automatic,
            );
        }
    }
}

#[cfg(test)]
mod tests;
