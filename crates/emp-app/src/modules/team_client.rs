mod transition;
pub(crate) type TeamResult<T> = Result<T>;
use super::{
    host::TEAM,
    registry::{ActiveModule, GenerationLease},
    team::{Failure, Result, subscriptions::PublishSelection},
};
pub(crate) use crate::services::modules::TeamClient;
use crate::{
    app::ServerState,
    server::http::error::{EntryError, JsonReply},
};
use emp_modules::{
    handshake::{OPERATION_HEADER, ROUTE_ID_HEADER},
    peer::CallError,
    team_host::{
        ACTIVATE, COMMAND_ROUTE, CallbackScope, CompletionReceipt, DRAIN, MANAGEMENT_ROUTES,
        ManagementClaim, ManagementCommand, NOTICES_ROUTE, OperationClaim, OperationId,
        OperationResult, STATUS_ROUTE, management_result_limit,
    },
};
use emp_transport::{HttpMethod, HttpTransportError, HttpTransportErrorKind};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
pub(crate) use transition::drain;

#[derive(Default)]
pub(crate) struct Operations {
    admissions: Mutex<Admissions>,
}

#[derive(Default)]
struct Admissions {
    active: Weak<ActiveModule>,
    operations: HashMap<String, Operation>,
    callbacks: HashMap<String, (CallbackScope, Arc<GenerationLease>)>,
}

impl Operations {
    pub(super) fn inherit(&self, permit: Arc<GenerationLease>) -> Result<OperationGuard<'_>> {
        let key = self.admissions().callback(CallbackScope::Read, permit)?;
        Ok(OperationGuard { client: self, key })
    }

    fn admissions(&self) -> std::sync::MutexGuard<'_, Admissions> {
        self.admissions.lock().expect("Team generation admissions")
    }

    pub(super) fn bind(&self, active: &Arc<ActiveModule>) {
        self.admissions().active = Arc::downgrade(active);
    }

    pub(super) fn revoke(&self, mut unconfirmed: impl FnMut(&str)) {
        let mut admissions = self.admissions();
        admissions.active = Weak::new();
        admissions.callbacks.clear();
        admissions
            .operations
            .retain(|id, operation| match operation {
                Operation::Completed(_) => true,
                Operation::Started(lease, command) if command.is_some() => {
                    let command = command.take().unwrap();
                    let _lease = lease.clone();
                    *operation = Operation::Completed(None);
                    unconfirmed(id);
                    let _ = command.reply.send(Err("module_unavailable"));
                    true
                }
                _ => false,
            });
    }

    pub(super) fn admit(
        &self,
        lease: Option<&str>,
        method: &str,
    ) -> Result<(Arc<ActiveModule>, Arc<GenerationLease>)> {
        let admissions = self.admissions();
        let active = admissions.active()?;
        let permit = match lease {
            Some(key) => admissions
                .callbacks
                .get(key)
                .filter(|(scope, _)| scope.allows(method))
                .map(|(_, lease)| lease.clone())
                .or_else(|| match admissions.operations.get(key)? {
                    Operation::Started(lease, command)
                        if command.is_some() || CallbackScope::Usage.allows(method) =>
                    {
                        Some(lease.clone())
                    }
                    _ => None,
                }),
            None => active.admission.acquire(),
        }
        .ok_or_else(stopping)?;
        Ok((active, permit))
    }

    pub(crate) fn queue(
        &self,
        parent: Option<Arc<GenerationLease>>,
        command: Option<Command>,
    ) -> std::result::Result<OperationGuard<'_>, EntryError> {
        let key = crate::util::random_hex(32).map_err(|_| EntryError::internal())?;
        let mut admissions = self.admissions();
        let active = admissions
            .active()
            .map_err(|_| EntryError::MODULE_DISABLED)?;
        if parent.is_none() && active.admission.draining() {
            return Err(MODULE_UNAVAILABLE);
        }
        admissions
            .operations
            .insert(key.clone(), Operation::Queued(parent, command));
        Ok(OperationGuard { client: self, key })
    }

    pub(crate) fn begin(&self, claim: OperationClaim) -> TeamResult<Value> {
        let mut admissions = self.admissions();
        let active = admissions.active()?;
        let acquire = || active.admission.acquire().ok_or_else(stopping);
        let (operation_id, command) = match claim {
            OperationClaim::Management(ManagementClaim { key, command }) => (key, Some(command)),
            OperationClaim::Inherited(key) => (key, None),
            OperationClaim::Callback(scope) => {
                return admissions.callback(scope, acquire()?).map(|key| json!(key));
            }
        };
        let invalid = || Failure(503, "workspace_timeout".into());
        let operation = admissions
            .operations
            .get_mut(&operation_id)
            .ok_or_else(invalid)?;
        let Operation::Queued(parent, queued) = operation else {
            return Err(invalid());
        };
        if queued.as_ref().map(|command| &command.name) != command.as_ref() {
            return Err(invalid());
        }
        let permit = parent.take().map_or_else(acquire, Ok)?;
        *operation = Operation::Started(permit, queued.take());
        Ok(json!(OperationId {
            generation: active.generation,
            operation_id
        }))
    }

    pub(super) fn cancel_queued(&self) {
        self.admissions()
            .operations
            .retain(|_, operation| !matches!(operation, Operation::Queued(None, _)));
    }

    pub(crate) fn complete(
        &self,
        state: &ServerState,
        receipt: CompletionReceipt,
    ) -> TeamResult<()> {
        let CompletionReceipt { id, result } = receipt;
        let key = &id.operation_id;
        let terminal = match &result {
            OperationResult::Hook => None,
            OperationResult::Inline { status, .. } => Some((*status, false)),
            OperationResult::Data { status } => Some((*status, true)),
        };
        let invalid = || Failure(409, "module_generation_inactive".into());
        let (active, command, mut lease) = {
            let mut admissions = self.admissions();
            let active = admissions.active()?;
            let operation = admissions.operations.get_mut(key).ok_or_else(invalid)?;
            let Operation::Started(lease, command) = operation else {
                return Err(invalid());
            };
            if active.generation != id.generation || command.is_some() != terminal.is_some() {
                return Err(invalid());
            }
            let Some(command) = command.take() else {
                admissions.operations.remove(key);
                return Ok(());
            };
            let lease = Some(lease.clone());
            *operation = Operation::Completed(terminal);
            (active, command, lease)
        };
        let (status, via_http) = terminal.unwrap();
        let mut sender = Some(command.reply);
        let reply = match result {
            OperationResult::Hook => unreachable!(),
            OperationResult::Inline { body, .. } if (100..1000).contains(&status) => Ok((
                status,
                serde_json::to_vec(&body).expect("workspace response"),
            )),
            OperationResult::Inline { .. } => Err("module_unavailable"),
            OperationResult::Data { .. } => state.backend.transport.runtime.block_on(async {
                let limit = management_result_limit(command.name == "backup");
                let fetch = || fetch_result(state, &active, key, status, limit);
                if let Ok(reply) = tokio::time::timeout_at(command.deadline.into(), fetch()).await {
                    return reply;
                }
                let _ = sender.take().unwrap().send(Err("module_timeout"));
                drop(lease.take());
                tokio::time::timeout(command.timeout, fetch())
                    .await
                    .unwrap_or(Err("module_timeout"))
            }),
        };
        state.backend.diagnostics.journal.event(
            "debug",
            "team_operation_completed",
            &json!({"generation":id.generation,"operation_id":key,"status":status,"via_http":via_http}),
        );
        let ack = match &reply {
            Ok(_) => Ok(()),
            Err(code @ ("module_timeout" | "workspace_connection_failed")) => {
                Err(Failure(410, (*code).into()))
            }
            Err(code) => Err(Failure(503, (*code).into())),
        };
        let ended = reply == Err("workspace_connection_failed");
        let handed_over = sender.is_none_or(|sender| sender.send(reply).is_ok());
        if ended || (ack.is_ok() && handed_over) {
            self.admissions().operations.remove(key);
        }
        ack
    }

    pub(crate) fn terminal(&self, key: &str) -> Option<Option<(u16, bool)>> {
        match self.admissions().operations.get(key)? {
            Operation::Completed(terminal) => Some(*terminal),
            _ => None,
        }
    }

    pub(crate) async fn expire(&self, deadline: tokio::time::Instant) {
        tokio::time::sleep_until(deadline).await;
    }

    pub(crate) fn result_endpoint(&self, active: &ActiveModule) -> std::num::NonZeroU16 {
        active
            .data_endpoint
            .as_ref()
            .expect("Team data endpoint")
            .port
    }

    pub(super) fn end(&self, key: &str) {
        self.admissions().callbacks.remove(key);
    }
}

async fn fetch_result(
    state: &ServerState,
    active: &ActiveModule,
    key: &str,
    status: u16,
    limit: usize,
) -> CommandResult {
    let mut disconnected = active.disconnected.clone();
    let fetch = async {
        loop {
            use HttpTransportErrorKind::*;
            match forward(state, active, COMMAND_ROUTE, key, None, limit)
                .await
                .map_err(HttpTransportError::kind)
            {
                Ok(reply) if reply.0 == status && !reply.1.is_empty() => return Ok(reply),
                Err(Network | ConnectTimeout | ReadTimeout) => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                Err(ResponseTooLarge) => return Err("workspace_connection_failed"),
                _ => return Err("module_unavailable"),
            }
        }
    };
    tokio::select! {
        biased;
        _ = disconnected.wait_for(|closed| *closed) => Err("module_unavailable"),
        reply = fetch => reply,
    }
}

impl Admissions {
    fn callback(&mut self, scope: CallbackScope, permit: Arc<GenerationLease>) -> Result<String> {
        let key = crate::util::random_hex(32).map_err(|_| Failure::unavailable())?;
        self.callbacks.insert(key.clone(), (scope, permit));
        Ok(key)
    }

    fn active(&self) -> Result<Arc<ActiveModule>> {
        self.active
            .upgrade()
            .filter(|active| !*active.disconnected.borrow())
            .ok_or_else(|| Failure(409, "module_generation_inactive".into()))
    }
}

fn stopping() -> Failure {
    Failure(409, "module_generation_stopping".into())
}

pub(crate) struct Command {
    name: String,
    selection: Option<Result<PublishSelection>>,
    deadline: Instant,
    timeout: Duration,
    reply: oneshot::Sender<CommandResult>,
}

enum Operation {
    Queued(Option<Arc<GenerationLease>>, Option<Command>),
    Started(Arc<GenerationLease>, Option<Command>),
    Completed(Option<(u16, bool)>),
}

type CommandResult = std::result::Result<(u16, Vec<u8>), &'static str>;

const MODULE_UNAVAILABLE: EntryError = EntryError::Json(
    503,
    "This EMP module is not active",
    Some("module_unavailable"),
);

pub(crate) fn dispatching(active: &ActiveModule) -> bool {
    !active.admission.draining()
        && (active.id.as_ref() != TEAM || active.team_client.admissions().active().is_ok())
}

pub(crate) fn activate(
    state: &ServerState,
    active: &ActiveModule,
    deadline: Duration,
) -> std::result::Result<(), CallError> {
    let path = state.backend.team.profile().budget_notices_path();
    active
        .connection
        .call(ACTIVATE, json!(path), deadline)
        .map(drop)
}

pub(in crate::modules) fn active(state: &ServerState) -> Option<Arc<ActiveModule>> {
    state
        .backend
        .modules
        .registry
        .team_generation()
        .filter(|module| module.team_management)
}

fn started_command<R>(
    active: &ActiveModule,
    key: &str,
    access: impl FnOnce(&Command) -> R,
) -> Option<R> {
    let admissions = active.team_client.admissions();
    match admissions.operations.get(key)? {
        Operation::Started(_, Some(command)) => Some(access(command)),
        _ => None,
    }
}

pub(super) fn authorized(active: &ActiveModule, key: &str, commands: &[&str]) -> bool {
    started_command(active, key, |command| {
        commands.contains(&command.name.as_str())
    })
    .unwrap_or(false)
}

pub(super) fn publish_selection(
    active: &ActiveModule,
    key: &str,
) -> Option<Result<PublishSelection>> {
    started_command(active, key, |command| command.selection.clone()).flatten()
}

pub(crate) struct OperationGuard<'a> {
    client: &'a Operations,
    pub(crate) key: String,
}

impl OperationGuard<'_> {
    fn cancel(&self) -> bool {
        let mut admissions = self.client.admissions();
        admissions.callbacks.remove(&self.key);
        if matches!(
            admissions.operations.get(&self.key),
            Some(Operation::Queued(..))
        ) {
            admissions.operations.remove(&self.key);
            return true;
        }
        false
    }
}

impl Drop for OperationGuard<'_> {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn forward(
    state: &ServerState,
    active: &ActiveModule,
    route: &str,
    key: &str,
    body: Option<Vec<u8>>,
    limit: usize,
) -> std::result::Result<(u16, Vec<u8>), HttpTransportError> {
    let (path, _, _) = MANAGEMENT_ROUTES
        .into_iter()
        .find(|(_, _, id)| *id == route)
        .expect("Team management route");
    let method = if body.is_some() {
        HttpMethod::Post
    } else {
        HttpMethod::Get
    };
    let endpoint = active.data_endpoint.as_ref().expect("Team data endpoint");
    let authorization = endpoint.authorization.to_str().expect("Team data bearer");
    let headers = BTreeMap::from([
        ("Authorization".into(), authorization.into()),
        (ROUTE_ID_HEADER.into(), route.into()),
        (OPERATION_HEADER.into(), key.into()),
        ("Content-Type".into(), "application/json".into()),
    ]);
    let port = if route == COMMAND_ROUTE && body.is_none() {
        active.team_client.result_endpoint(active)
    } else {
        endpoint.port
    };
    let target = format!("http://127.0.0.1:{port}{path}");
    let response = state
        .backend
        .transport
        .client
        .open(method, &target, headers, body, false)
        .await?;
    Ok((response.status(), response.read_limited(limit).await?))
}

pub(in crate::modules) fn request(
    state: &ServerState,
    active: &ActiveModule,
    path: &str,
    body: Option<Value>,
) -> JsonReply {
    let timeout = state.backend.modules.registry.probes.team_forward_timeout();
    let deadline = Instant::now() + timeout;
    let client = &active.team_client;
    let runtime = &state.backend.transport.runtime;
    let command = path.strip_prefix("/api/team/").expect("Team command path");
    let limit = management_result_limit(command == "backup");
    let (operation, receipt, route, body) = if let Some(body) = body {
        let selection = if command == "publish"
            && (body["provider"].is_null()
                || body["provider"] == emp_modules::team_host::NATIVE_SHARE)
        {
            let id = body
                .get("account_id")
                .map(|value| value.as_str().ok_or_else(Failure::invalid))
                .transpose();
            Some(id.and_then(|id| PublishSelection::confirm(state, id.map(str::to_owned))))
        } else {
            None
        };
        let (sender, received) = oneshot::channel();
        let operation = match client.queue(
            None,
            Some(Command {
                name: command.into(),
                selection,
                deadline,
                timeout,
                reply: sender,
            }),
        ) {
            Ok(operation) => operation,
            Err(error) => return error.reply(),
        };
        let body = serde_json::to_vec(&ManagementCommand {
            command: command.into(),
            body,
        })
        .expect("workspace request");
        (operation, Some(received), COMMAND_ROUTE, Some(body))
    } else {
        let lease = client
            .admissions()
            .active()
            .ok()
            .and_then(|active| active.admission.acquire());
        let Some(lease) = lease else {
            return EntryError::MODULE_DISABLED.reply();
        };
        let Ok(read) = client.inherit(lease) else {
            return EntryError::internal().reply();
        };
        let route = if command == "notices" {
            NOTICES_ROUTE
        } else {
            STATUS_ROUTE
        };
        (read, None, route, None)
    };
    let response = runtime.block_on(async {
        let transfer = async {
            tokio::select! {
                biased;
                response = forward(state, active, route, &operation.key, body, limit) => response.map_err(|_| "module_unavailable"),
                () = client.expire(deadline.into()) => Err("module_unavailable"),
            }
        };
        let Some(mut receipt) = receipt else {
            return transfer.await;
        };
        let result = tokio::select! {
            biased;
            result = &mut receipt => result,
            response = transfer => {
                if operation.cancel() {
                    return response;
                }
                receipt.await
            }
        };
        result.unwrap_or(Err("module_unavailable"))
    });
    match response {
        Ok((status, body)) => JsonReply::new(status, body),
        Err(code) => JsonReply::error(503, "Workspace request could not be completed", Some(code)),
    }
    .with_header("Cache-Control", "no-store")
}

#[cfg(test)]
mod tests {
    use super::Operations;

    impl Operations {
        #[cfg(unix)]
        pub(crate) fn operation_count(&self) -> usize {
            self.admissions().operations.len()
        }
    }
}
