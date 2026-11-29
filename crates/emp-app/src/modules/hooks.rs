use crate::{server::http::error::EntryError, services::observation::diagnostics::Diagnostics};
use emp_modules::manifest::HookPhase;
use emp_modules::peer::{CallError, RequestCanceller};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

use super::registry::ActiveModule;

pub(super) struct CancelOnDrop(pub(super) Option<Arc<HookOperation>>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(operation) = &self.0 {
            operation.cancel();
        }
    }
}

pub(crate) struct HookOperation {
    modules: Vec<Arc<ActiveModule>>,
    id: Option<String>,
    caller: OnceLock<String>,
    deadline: Option<Instant>,
    diagnostics: Arc<Diagnostics>,
    cancellation: Mutex<Cancellation>,
}

#[derive(Default)]
struct Cancellation {
    cancelled: bool,
    pending: Option<RequestCanceller>,
}

enum Reply<T> {
    Claimed(T),
    Declined,
}

impl<T: DeserializeOwned> Reply<T> {
    fn decode(reply: Value) -> Result<Self, Failure> {
        let mut reply = emp_modules::reply_object(reply).map_err(|_| Failure::InvalidReply)?;
        match reply.remove("status").as_ref().and_then(Value::as_str) {
            Some("claimed") if reply.len() == 1 => reply
                .remove("value")
                .ok_or(Failure::InvalidReply)
                .and_then(|value| serde_json::from_value(value).map_err(|_| Failure::InvalidReply))
                .map(Self::Claimed),
            Some("declined") if reply.is_empty() => Ok(Self::Declined),
            _ => Err(Failure::InvalidReply),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    InactiveTeam,
    Unavailable,
    Timeout,
    Exited,
    InvalidReply,
    InvalidFrame,
    Cancelled,
}

impl From<CallError> for Failure {
    fn from(error: CallError) -> Self {
        match error {
            CallError::TimedOut => Self::Timeout,
            CallError::RequestNotSent | CallError::Disconnected => Self::Exited,
            CallError::Remote(error) => match error.message.as_str() {
                "module_generation_inactive" | "module_generation_stopping" => Self::Unavailable,
                _ => Self::InvalidReply,
            },
            CallError::InvalidFrame => Self::InvalidFrame,
            CallError::Cancelled => Self::Cancelled,
        }
    }
}

impl HookOperation {
    pub(crate) fn from_snapshot(
        modules: Vec<Arc<ActiveModule>>,
        diagnostics: &Arc<Diagnostics>,
        id: Option<&str>,
        deadline: Option<Instant>,
    ) -> Option<Arc<Self>> {
        (!modules.is_empty()).then(|| {
            Arc::new(Self {
                modules,
                id: id.map(str::to_owned),
                caller: OnceLock::new(),
                deadline,
                diagnostics: diagnostics.clone(),
                cancellation: Mutex::default(),
            })
        })
    }

    pub(crate) fn has_phase(&self, phase: HookPhase) -> bool {
        self.modules
            .iter()
            .any(|module| module.hooks.contains(&phase))
    }

    pub(super) fn projects_ordinary_catalog(&self) -> bool {
        self.modules.iter().any(|module| {
            module.settings.is_none() && module.hooks.contains(&HookPhase::ProjectCatalog)
        })
    }

    pub(super) fn module(&self, id: &str) -> Option<&ActiveModule> {
        self.generation(id).map(Arc::as_ref)
    }

    pub(super) fn generation(&self, id: &str) -> Option<&Arc<ActiveModule>> {
        self.modules.iter().find(|module| module.id.as_ref() == id)
    }

    pub(crate) fn bind_caller(&self, caller: &str) {
        self.caller.get_or_init(|| caller.to_owned());
    }

    pub(crate) fn cancel(&self) {
        let pending = {
            let mut cancellation = self.cancellation.lock().expect("hook cancellation");
            cancellation.cancelled = true;
            cancellation.pending.take()
        };
        if let Some(pending) = pending {
            pending.cancel();
        }
    }

    pub(crate) fn dispatch<T: DeserializeOwned, R>(
        &self,
        phase: HookPhase,
        input: impl FnOnce() -> Value,
        claim: impl FnMut(&ActiveModule, T) -> Result<Option<R>, ()>,
    ) -> Result<Option<R>, ()> {
        self.dispatch_until(
            phase,
            input,
            claim,
            (None, self.caller.get().map(String::as_str)),
            false,
        )
        .map_err(|_| ())
    }

    pub(super) fn dispatch_until<T: DeserializeOwned, R>(
        &self,
        phase: HookPhase,
        input: impl FnOnce() -> Value,
        claim: impl FnMut(&ActiveModule, T) -> Result<Option<R>, ()>,
        timing: (Option<Instant>, Option<&str>),
        skip_unavailable_team: bool,
    ) -> Result<Option<R>, Failure> {
        let mut prepare = Some(input);
        let value = std::cell::OnceCell::new();
        self.dispatch_hooks(
            phase,
            |_| {
                value
                    .get_or_init(|| prepare.take().expect("hook input")())
                    .clone()
            },
            claim,
            timing,
            None,
            skip_unavailable_team,
        )
    }

    pub(super) fn collect<T: DeserializeOwned>(
        &self,
        settings: bool,
        deadline: Option<Instant>,
        input: impl FnMut(&ActiveModule) -> Value,
        mut accept: impl FnMut(&ActiveModule, T) -> Result<(), ()>,
    ) -> Result<(), Failure> {
        self.dispatch_hooks::<T, ()>(
            HookPhase::ProjectCatalog,
            input,
            |module, value| accept(module, value).map(|()| None),
            (deadline, self.caller.get().map(String::as_str)),
            Some(settings),
            false,
        )
        .map(|_| ())
    }

    fn dispatch_hooks<T: DeserializeOwned, R>(
        &self,
        phase: HookPhase,
        mut input: impl FnMut(&ActiveModule) -> Value,
        mut claim: impl FnMut(&ActiveModule, T) -> Result<Option<R>, ()>,
        (deadline, caller): (Option<Instant>, Option<&str>),
        collect: Option<bool>,
        skip_unavailable_team: bool,
    ) -> Result<Option<R>, Failure> {
        let deadline = self.deadline.into_iter().chain(deadline).min();
        let local = Instant::now() + phase.local_budget();
        let deadline = Some(deadline.map_or(local, |deadline| deadline.min(local)));
        let mut incomplete = None;
        for module in self.modules.iter().filter(|module| {
            module.hooks.contains(&phase)
                && collect.is_none_or(|settings| module.settings.is_some() == settings)
        }) {
            let team = module.id.as_ref() == super::host::TEAM;
            let check_team = team && phase == HookPhase::CheckAccess;
            let lease = match module.admission.acquire() {
                Some(lease) => lease,
                None if check_team && skip_unavailable_team
                    || !team && phase == HookPhase::ProjectAccounts =>
                {
                    continue;
                }
                None if check_team
                    || matches!(
                        phase,
                        HookPhase::ProjectAccounts | HookPhase::ProjectCatalog
                    ) =>
                {
                    return Err(Failure::Unavailable);
                }
                None => return Err(Failure::Exited),
            };
            let operation = match (team, phase) {
                (true, HookPhase::CheckAccess) => {
                    match module.team_client.queue(Some(lease.clone()), None) {
                        Ok(operation) => Some(operation),
                        Err(EntryError::Json(404, ..)) if skip_unavailable_team => continue,
                        Err(EntryError::Json(404, ..)) => return Err(Failure::InactiveTeam),
                        Err(_) => return Err(Failure::Unavailable),
                    }
                }
                (true, HookPhase::ProjectAccounts | HookPhase::ProjectCatalog) => Some(
                    module
                        .team_client
                        .inherit(lease.clone())
                        .map_err(|_| Failure::Exited)?,
                ),
                _ => None,
            };
            let mut params =
                json!({"operation_id":self.id, "caller_id":caller, "input":input(module)});
            if let Some(operation) = &operation {
                params["host_lease"] = json!(operation.key);
            }
            let result = if phase == HookPhase::CallFinished {
                module
                    .connection
                    .notify(phase.method(), params)
                    .map(|()| None)
                    .map_err(Failure::from)
            } else {
                let pending = (|| {
                    if self
                        .cancellation
                        .lock()
                        .expect("hook cancellation")
                        .cancelled
                    {
                        return Err(Failure::Cancelled);
                    }
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Err(Failure::Timeout);
                    }
                    let prepared = module.connection.prepare_request(phase.method(), params)?;
                    let mut cancellation = self.cancellation.lock().expect("hook cancellation");
                    if cancellation.cancelled {
                        return Err(Failure::Cancelled);
                    }
                    let pending = prepared.enqueue(deadline)?;
                    cancellation.pending = Some(pending.canceller());
                    Ok(pending)
                })();
                pending.and_then(|pending| {
                    let result = pending.wait_until(deadline);
                    self.cancellation.lock().expect("hook cancellation").pending = None;
                    Reply::decode(result?).map(Some)
                })
            };
            let reason = match result {
                Ok(None | Some(Reply::Declined)) => continue,
                Ok(Some(Reply::Claimed(value))) => match claim(module, value) {
                    Ok(value @ Some(_)) => return Ok(value),
                    Ok(None) => continue,
                    Err(()) => Failure::InvalidReply,
                },
                Err(reason) => reason,
            };
            self.diagnostics.journal.event(
                "warning",
                "module_hook_failed",
                &json!({
                    "operation_id":self.id, "module_id":module.id.as_ref(),
                    "phase":phase.method(), "reason":format!("{reason:?}")
                }),
            );
            if check_team && reason == Failure::Unavailable && skip_unavailable_team {
                continue;
            }
            if matches!(phase, HookPhase::ResolveRoute | HookPhase::CheckAccess)
                || team && phase == HookPhase::ProjectAccounts
            {
                return Err(reason);
            }
            if incomplete != Some(Failure::Unavailable) {
                incomplete = Some(reason);
            }
        }
        if collect.is_some()
            && let Some(reason) = incomplete
        {
            return Err(reason);
        }
        Ok(None)
    }

    pub(crate) fn notify_finished(&self, facts: Value) {
        let _ = self.dispatch::<Value, ()>(HookPhase::CallFinished, || facts, |_, _| Ok(None));
    }
}
