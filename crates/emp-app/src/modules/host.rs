use super::{
    registry::ModuleRegistry,
    team::{Failure, Profile, Result, subscriptions},
    team_client::TeamClient,
};
use emp_modules::{
    peer::{CancellationToken, Handlers, ResponseError},
    team_host::{
        AckUsage, BEGIN_OPERATION, COMPLETE_OPERATION, CREDENTIALS_APPLY, CREDENTIALS_EXPORT,
        ClearSession, DISPLAY_NOTICE, DisplayNotice, END_OPERATION, LoginState, PendingBatch,
        PendingUsage, STATE_CLEAR, STATE_LOGIN, STATE_LOGOUT, STATE_READ, STATE_SAVE, USAGE_ACK,
        USAGE_PENDING, USAGE_READY, USAGE_TAIL,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

pub(crate) const TEAM: &str = "team";

struct TeamHost {
    registry: Weak<ModuleRegistry>,
    client: Arc<TeamClient>,
    scope_ref: String,
}

pub(crate) fn handlers(
    registry: &Arc<ModuleRegistry>,
    id: &str,
    client: &Arc<TeamClient>,
) -> std::io::Result<Handlers> {
    let mut handlers = Handlers::default();
    if id != TEAM {
        return Ok(handlers);
    }
    let host = Arc::new(TeamHost {
        registry: Arc::downgrade(registry),
        client: client.clone(),
        scope_ref: crate::util::random_hex(16).map_err(std::io::Error::other)?,
    });
    for method in [
        BEGIN_OPERATION,
        COMPLETE_OPERATION,
        END_OPERATION,
        STATE_READ,
        STATE_CLEAR,
        STATE_LOGIN,
        STATE_LOGOUT,
        DISPLAY_NOTICE,
        USAGE_TAIL,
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
        let check_cancel = || {
            if cancellation.is_cancelled() {
                return Err(Failure(409, "module_request_cancelled".into()));
            }
            Ok(())
        };
        match method {
            BEGIN_OPERATION => {
                check_cancel()?;
                let claim = decode(params)?;
                if matches!(claim, emp_modules::team_host::OperationClaim::Callback(_))
                    && !state.backend.modules.team_recovered()
                {
                    return Err(inactive());
                }
                return self.client.begin(claim);
            }
            COMPLETE_OPERATION => {
                self.client.complete(&state, decode(params)?)?;
                return Ok(Value::Null);
            }
            END_OPERATION => {
                self.client.end(decode::<String>(params)?.as_str());
                return Ok(Value::Null);
            }
            _ => {}
        }
        let (lease, params) = if params.get("lease").is_some() {
            let call: emp_modules::team_host::LeasedCall = decode(params)?;
            (Some(call.lease), call.params)
        } else {
            (None, params)
        };
        let (active, _lease) = self.client.admit(lease.as_deref(), method)?;
        if matches!(method, USAGE_TAIL | USAGE_PENDING | USAGE_ACK)
            && !state.backend.modules.team_recovered()
        {
            return Err(inactive());
        }
        let _change = (!matches!(
            method,
            STATE_READ | DISPLAY_NOTICE | USAGE_TAIL | USAGE_PENDING
        ))
        .then(|| state.backend.modules.team_host_change())
        .transpose()
        .map_err(|code| Failure(409, code.into()))?;
        registry.probes.admit_team_host_call(method, check_cancel)?;
        let profile = state.backend.team.profile();
        let ledger = &state.backend.usage.ledger;
        Ok(match method {
            STATE_READ => {
                decode::<()>(params)?;
                encode(profile.versioned(
                    &state,
                    |scope| scope.map(|scope| self.scope_reference(&scope)),
                    &self.scope_ref,
                )?)
            }
            STATE_LOGIN => {
                let request: LoginState = decode(params)?;
                if !super::team_client::authorized(
                    &active,
                    &request.authorized_operation,
                    &["login"],
                ) {
                    return Err(Failure(403, "workspace_profile_scope_forbidden".into()));
                }
                profile.login(&state, request, &self.scope_ref)?
            }
            STATE_CLEAR | STATE_LOGOUT => {
                let request: ClearSession = decode(params)?;
                let logout = method == STATE_LOGOUT;
                if logout
                    && !request
                        .authorized_operation
                        .as_deref()
                        .is_some_and(|operation| {
                            super::team_client::authorized(
                                &active,
                                operation,
                                &["logout", "handover"],
                            )
                        })
                {
                    return Err(Failure(403, "workspace_profile_scope_forbidden".into()));
                }
                profile.clear_session(&state, request, logout)?
            }
            DISPLAY_NOTICE => {
                let notice: DisplayNotice = decode(params)?;
                let store = profile.store.lock().map_err(|_| Failure::unavailable())?;
                let session = store
                    .as_ref()
                    .and_then(|store| store.session.as_ref())
                    .ok_or_else(Failure::signed_out)?;
                if session.workspace() != notice.workspace || session.member() != notice.member {
                    return Err(Failure(403, "workspace_profile_scope_forbidden".into()));
                }
                if !registry.probes.deliver_team_notice(|| {
                    let displayed = registry
                        .displayed_team_notices
                        .lock()
                        .expect("Team notice IDs")
                        .insert(notice.id);
                    if displayed {
                        super::module_policy(&state)
                            .display_budget_notice(notice.title, notice.message);
                    }
                    displayed
                }) {
                    return Err(Failure::unavailable());
                }
                Value::Null
            }
            STATE_SAVE => Value::String(profile.save(&state, decode(params)?, lease.is_some())?),
            CREDENTIALS_APPLY => encode(profile.apply(&state, decode(params)?, lease.is_some())?),
            CREDENTIALS_EXPORT => encode(subscriptions::export(&state, &active, decode(params)?)?),
            USAGE_TAIL | USAGE_PENDING => {
                let request: PendingUsage = decode(params)?;
                let started = Instant::now();
                let scopes = self.authorized_scopes(profile, &request.scope_ref)?;
                let authorized = Instant::now();
                let result = if method == USAGE_TAIL {
                    ledger.team_tail(&scopes).map(encode)
                } else {
                    ledger
                        .pending_team_events(&scopes, request.through.as_deref())
                        .map(|events| {
                            encode(PendingBatch {
                                events: events.into_iter().map(|(_, payload)| payload).collect(),
                            })
                        })
                };
                let elapsed = started.elapsed();
                if result.is_err() || elapsed >= Duration::from_secs(1) {
                    state.backend.diagnostics.journal.event(
                        if result.is_ok() { "info" } else { "warning" },
                        "team_outbox_read",
                        &serde_json::json!({
                            "method":method,
                            "authorization_ms":(authorized - started).as_millis(),
                            "ledger_ms":authorized.elapsed().as_millis(),
                            "ok":result.is_ok(),
                        }),
                    );
                }
                let reply = result.map_err(|_| Failure::unavailable())?;
                registry.probes.before_team_outbox_reply();
                check_cancel()?;
                if self.authorized_scopes(profile, &request.scope_ref)? != scopes {
                    return Err(Failure(403, "workspace_usage_scope_forbidden".into()));
                }
                reply
            }
            USAGE_ACK => {
                let request: AckUsage = decode(params)?;
                let ids = request
                    .event_ids
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                ledger
                    .ack_team_events(&self.authorized_scopes(profile, &request.scope_ref)?, &ids)
                    .map_err(|_| Failure::unavailable())?;
                Value::Null
            }
            _ => unreachable!("registered Team host method"),
        })
    }

    fn scope_reference(&self, scope: &str) -> String {
        let mut digest = Sha256::new();
        digest.update(self.scope_ref.as_bytes());
        digest.update(scope.as_bytes());
        format!("{:x}", digest.finalize())
    }

    fn authorized_scopes(&self, profile: &Profile, scope_ref: &str) -> Result<Vec<String>> {
        let guard = profile.store.lock().map_err(|_| Failure::unavailable())?;
        let store = guard.as_ref().ok_or_else(Failure::unavailable)?;
        let scope = store
            .scope()
            .filter(|scope| self.scope_reference(scope) == scope_ref)
            .ok_or_else(|| Failure(403, "workspace_usage_scope_forbidden".into()))?;
        store.report_scopes(scope)
    }
}
