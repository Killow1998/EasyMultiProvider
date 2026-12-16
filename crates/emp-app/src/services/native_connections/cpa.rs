use emp_domain::ResolvedRoute;
use emp_router::RouterError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct CpaTurn([u8; 32]);

impl CpaTurn {
    pub(crate) fn identify(
        route: &ResolvedRoute,
        body: &Value,
        headers: &BTreeMap<String, String>,
    ) -> Option<Self> {
        if !route.can_try_cpa_websocket() || body["generate"] == false {
            return None;
        }
        let anchor = emp_context::request_history_anchor(body.as_object()?, headers).ok()?;
        let mut hash = Sha256::new();
        for part in [
            &route.provider_id,
            &route.endpoint_fingerprint,
            &route.deployment_identity,
            &route.upstream_model,
            route.provider.value().get("api_key")?.as_str()?,
            anchor.thread_id.as_deref()?,
            anchor.window_id.as_deref().unwrap_or_default(),
            anchor.turn_id.as_deref()?,
        ] {
            hash.update(part.len().to_le_bytes());
            hash.update(part);
        }
        Some(Self(hash.finalize().into()))
    }
}

enum NextAttempt {
    Http,
    Wait { until: Instant, error: RouterError },
}

#[derive(Default)]
pub(crate) struct Recovery(Mutex<VecDeque<(CpaTurn, NextAttempt)>>);

impl Recovery {
    fn remember(&self, turn: CpaTurn, next: NextAttempt) {
        let mut entries = self.0.lock().unwrap();
        entries.retain(|(key, _)| *key != turn);
        if entries.len() == 32 {
            entries.pop_front();
        }
        entries.push_back((turn, next));
    }

    pub(crate) fn interrupted(&self, turn: CpaTurn) {
        self.remember(turn, NextAttempt::Http);
    }

    pub(crate) fn observe_error(
        &self,
        route: &ResolvedRoute,
        body: &Value,
        headers: &BTreeMap<String, String>,
        event: &Value,
    ) {
        if matches!(event["type"].as_str(), Some("error" | "response.failed"))
            && let Some(turn) = CpaTurn::identify(route, body, headers)
            && let Some(error) = emp_router::upstream_retry_advice(event)
        {
            self.defer(turn, &error);
        }
    }

    pub(crate) fn defer(&self, turn: CpaTurn, error: &RouterError) {
        if let Some(seconds) = error.retry_after_seconds().filter(|s| *s > 0)
            && let Some(until) = Instant::now().checked_add(Duration::from_secs(seconds))
        {
            self.remember(
                turn,
                NextAttempt::Wait {
                    until,
                    error: error.deferred(seconds),
                },
            );
        }
    }

    pub(crate) fn retry_over_http(&self, turn: CpaTurn) -> Result<bool, RouterError> {
        let mut entries = self.0.lock().unwrap();
        let Some(index) = entries.iter().position(|(key, _)| *key == turn) else {
            return Ok(false);
        };
        if let NextAttempt::Wait { until, error } = &entries[index].1
            && let Some(left) = until.checked_duration_since(Instant::now())
            && !left.is_zero()
        {
            let remaining = left.as_secs() + u64::from(left.subsec_nanos() != 0);
            return Err(error.deferred(remaining));
        }
        Ok(matches!(
            entries.remove(index),
            Some((_, NextAttempt::Http))
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn reconnecting_does_not_extend_the_upstream_wait() {
        let recovery = Recovery::default();
        let turn = CpaTurn([1; 32]);
        let busy = emp_router::upstream_error(503, b"server overloaded", Some(36));
        recovery.defer(turn, &busy);
        tokio::time::advance(Duration::from_secs(35)).await;
        assert_eq!(
            recovery
                .retry_over_http(turn)
                .unwrap_err()
                .retry_after_seconds(),
            Some(1)
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!recovery.retry_over_http(turn).unwrap());
    }
}
