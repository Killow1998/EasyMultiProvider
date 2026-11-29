use crate::services::observation::diagnostics::Diagnostics;
use emp_modules::manifest::HookPhase;
use emp_modules::peer::{CallError, RequestCanceller};
use emp_modules::team_host::CallbackScope;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

use super::registry::ActiveModule;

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

enum Outcome<T> {
    Claimed(Option<T>),
    Declined,
    Failed {
        module_id: Arc<str>,
        reason: Failure,
    },
}

#[derive(Debug)]
enum Failure {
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
            CallError::Remote(_) => Self::InvalidReply,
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
            None,
            self.caller.get().map(String::as_str),
        )
    }

    pub(crate) fn dispatch_until<T: DeserializeOwned, R>(
        &self,
        phase: HookPhase,
        input: impl FnOnce() -> Value,
        claim: impl FnMut(&ActiveModule, T) -> Result<Option<R>, ()>,
        deadline: Option<Instant>,
        caller: Option<&str>,
    ) -> Result<Option<R>, ()> {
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
            (deadline, caller),
            None,
        )
    }

    pub(super) fn collect<T: DeserializeOwned>(
        &self,
        phase: HookPhase,
        settings: bool,
        input: impl FnMut(&ActiveModule) -> Value,
        mut accept: impl FnMut(&ActiveModule, T) -> Result<(), ()>,
    ) {
        let _ = self.dispatch_hooks::<T, ()>(
            phase,
            input,
            |module, value| accept(module, value).map(|()| None),
            (None, self.caller.get().map(String::as_str)),
            Some(settings),
        );
    }

    fn dispatch_hooks<T: DeserializeOwned, R>(
        &self,
        phase: HookPhase,
        mut input: impl FnMut(&ActiveModule) -> Value,
        mut claim: impl FnMut(&ActiveModule, T) -> Result<Option<R>, ()>,
        (deadline, caller): (Option<Instant>, Option<&str>),
        collect: Option<bool>,
    ) -> Result<Option<R>, ()> {
        let deadline = self.deadline.into_iter().chain(deadline).min();
        let local = Instant::now() + phase.local_budget();
        let deadline = Some(deadline.map_or(local, |deadline| deadline.min(local)));
        for module in self.modules.iter().filter(|module| {
            module.hooks.contains(&phase)
                && collect.is_none_or(|settings| module.settings.is_some() == settings)
        }) {
            let lease = module.admission.acquire().ok_or(())?;
            let inherited = if module.id.as_ref() == super::host::TEAM {
                let scope = match phase {
                    HookPhase::CheckAccess => Some(CallbackScope::Usage),
                    HookPhase::ProjectAccounts | HookPhase::ProjectCatalog => {
                        Some(CallbackScope::Read)
                    }
                    _ => None,
                };
                scope
                    .map(|scope| module.team_client.inherit(scope, lease.clone()))
                    .transpose()
                    .map_err(|_| ())?
            } else {
                None
            };
            let mut params =
                json!({"operation_id":self.id, "caller_id":caller, "input":input(module)});
            if let Some(inherited) = &inherited {
                params["host_lease"] = json!(inherited.key);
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
            let failed = |reason| Outcome::Failed {
                module_id: module.id.clone(),
                reason,
            };
            let outcome = match result {
                Ok(None) => Outcome::Claimed(None),
                Ok(Some(Reply::Declined)) => Outcome::Declined,
                Ok(Some(Reply::Claimed(value))) => match claim(module, value) {
                    Ok(value) => Outcome::Claimed(value),
                    Err(()) => failed(Failure::InvalidReply),
                },
                Err(reason) => failed(reason),
            };
            match outcome {
                Outcome::Claimed(value @ Some(_)) => return Ok(value),
                Outcome::Claimed(None) | Outcome::Declined => {}
                Outcome::Failed { module_id, reason } => {
                    self.diagnostics.journal.event(
                        "warning",
                        "module_hook_failed",
                        &json!({
                            "operation_id":self.id, "module_id":module_id.as_ref(),
                            "phase":phase.method(), "reason":format!("{reason:?}")
                        }),
                    );
                    if collect.is_none()
                        && matches!(phase, HookPhase::ResolveRoute | HookPhase::CheckAccess)
                    {
                        return Err(());
                    }
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn notify_finished(&self, facts: Value) {
        let _ = self.dispatch::<Value, ()>(HookPhase::CallFinished, || facts, |_, _| Ok(None));
    }
}
