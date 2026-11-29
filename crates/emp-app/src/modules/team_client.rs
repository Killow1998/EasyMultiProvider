mod transition;
use super::{
    host::TEAM,
    registry::{ActiveModule, GenerationLease},
    team::{Failure, Result, subscriptions::PublishSelection},
};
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
use emp_transport::HttpMethod;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::sync::oneshot;
pub(crate) use transition::drain;

#[derive(Default)]
pub(crate) struct TeamClient {
    admissions: Mutex<Admissions>,
    pub(crate) probes: crate::services::modules::TeamOperationProbes,
}

#[derive(Default)]
struct Admissions {
    active: Weak<ActiveModule>,
    operations: HashMap<String, Operation>,
    callbacks: HashMap<String, (CallbackScope, Arc<GenerationLease>)>,
}

impl TeamClient {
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
        for (id, operation) in admissions.operations.drain() {
            if let (OperationState::Started(_), Some(command)) =
                (operation.state, operation.command)
            {
                unconfirmed(&id);
                let _ = command.reply.send(Completion::Unconfirmed);
            }
        }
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
                .or_else(|| {
                    let operation = admissions.operations.get(key)?;
                    operation
                        .state
                        .lease()
                        .filter(|_| {
                            operation.command.is_some() || CallbackScope::Usage.allows(method)
                        })
                        .cloned()
                }),
            None => active.admission.acquire(),
        }
        .ok_or_else(stopping)?;
        Ok((active, permit))
    }

    pub(super) fn queue(
        &self,
        parent: Option<Arc<GenerationLease>>,
        command: Option<Command>,
    ) -> Result<OperationGuard<'_>> {
        let key = crate::util::random_hex(32).map_err(|_| Failure::unavailable())?;
        let mut admissions = self.admissions();
        if admissions.active()?.admission.draining() {
            return Err(stopping());
        }
        admissions.operations.insert(
            key.clone(),
            Operation {
                command,
                state: OperationState::Queued(parent),
            },
        );
        self.probes.queued();
        Ok(OperationGuard { client: self, key })
    }

    pub(super) fn begin(&self, claim: OperationClaim) -> Result<Value> {
        let mut admissions = self.admissions();
        let active = admissions.active()?;
        let permit = active.admission.acquire().ok_or_else(stopping)?;
        let (operation_id, command) = match claim {
            OperationClaim::Management(ManagementClaim { key, command }) => (key, Some(command)),
            OperationClaim::Inherited(key) => (key, None),
            OperationClaim::Callback(scope) => {
                return admissions.callback(scope, permit).map(|key| json!(key));
            }
        };
        let invalid = || Failure(503, "workspace_timeout".into());
        let operation = admissions
            .operations
            .get_mut(&operation_id)
            .ok_or_else(invalid)?;
        let OperationState::Queued(parent) = &mut operation.state else {
            return Err(invalid());
        };
        if operation.command.as_ref().map(|command| &command.name) != command.as_ref() {
            return Err(invalid());
        }
        operation.state = OperationState::Started(parent.take().unwrap_or(permit));
        Ok(json!(OperationId {
            generation: active.generation,
            operation_id
        }))
    }

    pub(super) fn cancel_queued(&self) {
        self.admissions()
            .operations
            .retain(|_, operation| operation.state.lease().is_some());
    }

    pub(super) fn complete(&self, state: &ServerState, receipt: CompletionReceipt) -> Result<()> {
        let CompletionReceipt { id, result } = receipt;
        let key = &id.operation_id;
        let journal = &state.backend.diagnostics.journal;
        let data = matches!(result, OperationResult::Data { .. });
        let fields = || json!({"generation":id.generation,"operation_id":key,"via_http":data});
        let management = !matches!(result, OperationResult::Hook);
        if management {
            self.probes.received();
        }
        let invalid = || Failure(409, "module_generation_inactive".into());
        let (active, operation) = {
            let mut admissions = self.admissions();
            let active = admissions.active()?;
            if active.generation != id.generation {
                return Err(invalid());
            }
            match admissions.operations.entry(key.clone()) {
                std::collections::hash_map::Entry::Occupied(entry)
                    if entry.get().state.lease().is_some()
                        && entry.get().command.is_some() == management =>
                {
                    (active, entry.remove())
                }
                _ => return Err(invalid()),
            }
        };
        let Some(command) = operation.command else {
            return Ok(());
        };
        let reply = match result {
            OperationResult::Hook => unreachable!(),
            OperationResult::Inline { status, body } => (100..1000).contains(&status).then(|| {
                (
                    status,
                    serde_json::to_vec(&body).expect("workspace response"),
                )
            }),
            OperationResult::Data { status } => state
                .backend
                .transport
                .runtime
                .block_on(forward(
                    state,
                    &active,
                    COMMAND_ROUTE,
                    key,
                    None,
                    management_result_limit(command.name == "backup"),
                ))
                .filter(|(received, _)| *received == status),
        };
        journal.event("debug", "team_operation_completed", &fields());
        let _ = command.reply.send(Completion::Completed(reply));
        Ok(())
    }

    pub(super) fn end(&self, key: &str) {
        self.admissions().callbacks.remove(key);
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

struct Operation {
    command: Option<Command>,
    state: OperationState,
}

pub(super) struct Command {
    name: String,
    selection: Option<Result<PublishSelection>>,
    reply: oneshot::Sender<Completion>,
}

enum OperationState {
    Queued(Option<Arc<GenerationLease>>),
    Started(Arc<GenerationLease>),
}

impl OperationState {
    fn lease(&self) -> Option<&Arc<GenerationLease>> {
        match self {
            Self::Queued(_) => None,
            Self::Started(lease) => Some(lease),
        }
    }
}

pub(super) enum Completion {
    Completed(Option<(u16, Vec<u8>)>),
    Unconfirmed,
}

pub(crate) fn dispatching(active: &ActiveModule) -> bool {
    let team_available = || active.team_client.admissions().active().is_ok();
    !active.admission.draining() && (active.id.as_ref() != TEAM || team_available())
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
        .get(TEAM)
        .filter(|module| module.team_management)
}

fn started_command<R>(
    active: &ActiveModule,
    key: &str,
    access: impl FnOnce(&Command) -> R,
) -> Option<R> {
    let admissions = active.team_client.admissions();
    let operation = admissions.operations.get(key)?;
    operation.state.lease()?;
    operation.command.as_ref().map(access)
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

pub(super) struct OperationGuard<'a> {
    client: &'a TeamClient,
    pub(super) key: String,
}

impl OperationGuard<'_> {
    fn cancel(&self) -> bool {
        let mut admissions = self.client.admissions();
        admissions.callbacks.remove(&self.key);
        if admissions
            .operations
            .get(&self.key)
            .is_some_and(|operation| operation.state.lease().is_none())
        {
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
) -> Option<(u16, Vec<u8>)> {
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
    let target = format!("http://127.0.0.1:{}{path}", endpoint.port);
    let response = state
        .backend
        .transport
        .client
        .open(method, &target, headers, body, false)
        .await
        .ok()?;
    Some((response.status(), response.read_limited(limit).await.ok()?))
}

pub(in crate::modules) fn request(
    state: &ServerState,
    active: &ActiveModule,
    path: &str,
    body: Option<Value>,
) -> JsonReply {
    let timeout = state.backend.modules.registry.probes.team_forward_timeout();
    if !dispatching(active) {
        return EntryError::MODULE_DISABLED.reply();
    }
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
        let Ok(operation) = client.queue(
            None,
            Some(Command {
                name: command.into(),
                selection,
                reply: sender,
            }),
        ) else {
            return EntryError::MODULE_DISABLED.reply();
        };
        let body = serde_json::to_vec(&ManagementCommand {
            command: command.into(),
            body,
        })
        .expect("workspace request");
        (operation, Some(received), COMMAND_ROUTE, Some(body))
    } else {
        let Some(lease) = active.admission.acquire() else {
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
                response = forward(state, active, route, &operation.key, body, limit) => response,
                () = client.probes.expire(timeout) => None,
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
        match result {
            Ok(Completion::Completed(reply)) => reply,
            _ => None,
        }
    });
    match response {
        Some((status, body)) => JsonReply::new(status, body),
        None => JsonReply::error(
            503,
            "Workspace request could not be completed",
            Some("module_unavailable"),
        ),
    }
    .with_header("Cache-Control", "no-store")
}
