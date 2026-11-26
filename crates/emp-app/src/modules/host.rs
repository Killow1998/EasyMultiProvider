use super::{
    registry::ModuleRegistry,
    team::{Failure, Profile, Result, subscriptions},
};
use emp_modules::{
    peer::{CancellationToken, Handlers, ResponseError},
    team_host::{
        AckUsage, CREDENTIALS_APPLY, CREDENTIALS_EXPORT, PendingBatch, PendingUsage, STATE_READ,
        STATE_SAVE, USAGE_ACK, USAGE_PENDING, USAGE_READY,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::sync::{Arc, OnceLock, Weak};

pub(crate) const TEAM: &str = "team";

struct TeamHost {
    registry: Weak<ModuleRegistry>,
    generation: u64,
    scope: OnceLock<Option<String>>,
    scope_ref: String,
}

pub(crate) fn handlers(
    registry: &Arc<ModuleRegistry>,
    id: &str,
    generation: u64,
) -> std::io::Result<Handlers> {
    let mut handlers = Handlers::default();
    if id != TEAM {
        return Ok(handlers);
    }
    let host = Arc::new(TeamHost {
        registry: Arc::downgrade(registry),
        generation,
        scope: OnceLock::new(),
        scope_ref: crate::util::random_hex(16).map_err(std::io::Error::other)?,
    });
    for method in [
        STATE_READ,
        STATE_SAVE,
        CREDENTIALS_APPLY,
        CREDENTIALS_EXPORT,
        USAGE_PENDING,
        USAGE_ACK,
    ] {
        let host = host.clone();
        handlers.register(method, move |params, cancellation, _| {
            host.call(method, params, cancellation)
                .map_err(|Failure(status, message)| ResponseError {
                    code: i32::from(status),
                    message,
                    data: None,
                })
        });
    }
    Ok(handlers)
}

pub(crate) fn usage_ready(active: &super::registry::ActiveModule) {
    let _ = active.connection.notify(USAGE_READY, Value::Null);
}

fn decode<T: DeserializeOwned>(params: Value) -> Result<T> {
    serde_json::from_value(params).map_err(|_| Failure::invalid())
}

fn encode<T: Serialize>(value: T) -> Value {
    serde_json::to_value(value).expect("serializable Team host result")
}

impl TeamHost {
    fn call(&self, method: &str, params: Value, cancellation: CancellationToken) -> Result<Value> {
        let inactive = || Failure(409, "module_generation_inactive".into());
        let registry = self.registry.upgrade().ok_or_else(inactive)?;
        let state = registry
            .host_state
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(inactive)?;
        let active = || {
            registry
                .get(TEAM)
                .filter(|active| {
                    active.generation == self.generation && !*active.disconnected.borrow()
                })
                .ok_or_else(inactive)
        };
        active()?;
        let _change = (method != STATE_READ)
            .then(|| state.backend.modules.team_host_change())
            .transpose()
            .map_err(|code| Failure(409, code.into()))?;
        let active = registry.probes.admit_team_host_call(method, || {
            let active = active()?;
            if cancellation.is_cancelled() {
                return Err(Failure(409, "module_request_cancelled".into()));
            }
            Ok(active)
        })?;
        let profile = state.backend.team.profile();
        if self.scope.get().is_none() {
            let _ = self.scope.set(profile.snapshot()?.scope());
        }
        let ledger = &state.backend.usage.ledger;
        Ok(match method {
            STATE_READ => {
                decode::<()>(params)?;
                let scope_ref = self.current_scope(profile)?.map(|_| self.scope_ref.clone());
                encode(profile.versioned(&state, scope_ref)?)
            }
            STATE_SAVE => Value::String(profile.save(&state, decode(params)?)?),
            CREDENTIALS_APPLY => encode(profile.apply(&state, decode(params)?)?),
            CREDENTIALS_EXPORT => encode(subscriptions::export(&state, &active, decode(params)?)?),
            USAGE_PENDING => {
                let request: PendingUsage = decode(params)?;
                let events = ledger
                    .team_events(self.authorized_scope(profile, &request.scope_ref)?)
                    .map_err(|_| Failure::unavailable())?;
                encode(PendingBatch {
                    events: events.into_iter().map(|(_, payload)| payload).collect(),
                })
            }
            USAGE_ACK => {
                let request: AckUsage = decode(params)?;
                let ids = request
                    .event_ids
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                ledger
                    .ack_team_events(self.authorized_scope(profile, &request.scope_ref)?, &ids)
                    .map_err(|_| Failure::unavailable())?;
                Value::Null
            }
            _ => unreachable!("registered Team host method"),
        })
    }

    fn current_scope(&self, profile: &Profile) -> Result<Option<&str>> {
        let current = profile.snapshot()?.scope();
        Ok(self
            .scope
            .get()
            .and_then(Option::as_deref)
            .filter(|scope| Some(*scope) == current.as_deref()))
    }

    fn authorized_scope(&self, profile: &Profile, scope_ref: &str) -> Result<&str> {
        self.current_scope(profile)?
            .filter(|_| self.scope_ref == scope_ref)
            .ok_or_else(|| Failure(403, "workspace_usage_scope_forbidden".into()))
    }
}
