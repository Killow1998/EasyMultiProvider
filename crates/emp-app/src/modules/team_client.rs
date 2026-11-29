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
    manifest::RouteAuth,
    team_host::{
        ACTIVATE, BEGIN_OPERATION, COMMAND_ROUTE, CallbackScope, DRAIN, MAX_BACKUP_WIRE_BYTES,
        ManagementClaim, ManagementCommand, NOTICES_ROUTE, OperationClaim, STATE_READ,
        STATUS_ROUTE,
    },
};
use emp_transport::HttpMethod;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Condvar, Mutex, Weak},
    time::Duration,
};
pub(crate) use transition::drain;

#[derive(Default)]
pub(crate) struct TeamClient {
    admissions: Mutex<Admissions>,
    completed: Condvar,
}

#[derive(Default)]
struct Admissions {
    active: Weak<ActiveModule>,
    stopping: bool,
    activated: bool,
    operations: HashMap<String, ManagementOperation>,
    callbacks: HashMap<String, (CallbackScope, Arc<GenerationLease>)>,
}

impl TeamClient {
    pub(super) fn inherit(
        &self,
        scope: CallbackScope,
        permit: Arc<GenerationLease>,
    ) -> Result<Inherited<'_>> {
        let key = crate::util::random_hex(32).map_err(|_| Failure::unavailable())?;
        self.admissions()
            .callbacks
            .insert(key.clone(), (scope, permit));
        Ok(Inherited { client: self, key })
    }
    fn admissions(&self) -> std::sync::MutexGuard<'_, Admissions> {
        self.admissions.lock().expect("Team generation admissions")
    }

    pub(super) fn bind(&self, active: &Arc<ActiveModule>) {
        self.admissions().active = Arc::downgrade(active);
    }

    pub(super) fn revoke(&self) {
        let mut admissions = self.admissions();
        admissions.active = Weak::new();
        admissions.callbacks.clear();
    }

    pub(super) fn admit(
        &self,
        lease: Option<&str>,
        method: &str,
    ) -> Result<(Arc<ActiveModule>, Arc<GenerationLease>)> {
        let admissions = self.admissions();
        let active = admissions.admit(lease, method)?;
        let permit = match lease {
            Some(key) => admissions
                .callbacks
                .get(key)
                .map(|(_, lease)| lease.clone())
                .or_else(|| admissions.operations.get(key)?.lease.clone()),
            None => active.admission.acquire(),
        }
        .ok_or_else(stopping)?;
        Ok((active, permit))
    }

    pub(super) fn begin(&self, claim: OperationClaim) -> Result<String> {
        let mut admissions = self.admissions();
        let active = admissions.admit(None, BEGIN_OPERATION)?;
        let permit = active.admission.acquire().ok_or_else(stopping)?;
        if let OperationClaim::Management(ManagementClaim { key, command }) = claim {
            let operation = admissions
                .operations
                .get_mut(&key)
                .filter(|operation| operation.lease.is_none() && operation.command == command)
                .ok_or_else(|| Failure(503, "workspace_timeout".into()))?;
            operation.lease = Some(permit);
            return Ok(key);
        }
        let OperationClaim::Callback(scope) = claim else {
            unreachable!("management claims return above")
        };
        let key = crate::util::random_hex(32).map_err(|_| Failure::unavailable())?;
        admissions.callbacks.insert(key.clone(), (scope, permit));
        Ok(key)
    }

    pub(super) fn end(&self, key: &str) {
        self.admissions().callbacks.remove(key);
    }
}

pub(super) struct Inherited<'a> {
    client: &'a TeamClient,
    pub(super) key: String,
}

impl Drop for Inherited<'_> {
    fn drop(&mut self) {
        self.client.end(&self.key);
    }
}

impl Admissions {
    /// A generation that goes through `ACTIVATE` gets writes and leases only after it
    /// succeeded; a callback lease admits only the callbacks of the scope it was granted for.
    fn admit(&self, lease: Option<&str>, method: &str) -> Result<Arc<ActiveModule>> {
        let active = self
            .active
            .upgrade()
            .filter(|active| !*active.disconnected.borrow())
            .filter(|active| self.activated || method == STATE_READ || !uses_team_routes(active))
            .ok_or_else(|| Failure(409, "module_generation_inactive".into()))?;
        match lease {
            Some(key)
                if self
                    .callbacks
                    .get(key)
                    .is_some_and(|(scope, _)| scope.allows(method))
                    || self
                        .operations
                        .get(key)
                        .is_some_and(|operation| operation.lease.is_some()) =>
            {
                Ok(active)
            }
            None if !self.stopping && !active.admission.draining() => Ok(active),
            _ => Err(stopping()),
        }
    }
}

fn stopping() -> Failure {
    Failure(409, "module_generation_stopping".into())
}

struct ManagementOperation {
    command: String,
    lease: Option<Arc<GenerationLease>>,
    selection: Option<Result<PublishSelection>>,
}

pub(crate) fn uses_team_routes(active: &ActiveModule) -> bool {
    active.id.as_ref() == TEAM
        && active.data_endpoint.is_some()
        && [
            ("/status", "GET", STATUS_ROUTE),
            ("/notices", "GET", NOTICES_ROUTE),
            ("/command", "POST", COMMAND_ROUTE),
        ]
        .into_iter()
        .all(|(path, method, id)| {
            active
                .routes
                .get(path)
                .and_then(|routes| routes.get(method))
                .is_some_and(|route| route.id == id && route.auth == RouteAuth::Management)
        })
}

pub(crate) fn dispatching(active: &ActiveModule) -> bool {
    !active.admission.draining()
        && (active.id.as_ref() != TEAM
            || active
                .team_client
                .admissions()
                .admit(None, STATE_READ)
                .is_ok())
}

pub(crate) fn activate(state: &ServerState, active: &ActiveModule) -> Result<()> {
    if !uses_team_routes(active) {
        return Err(Failure::unavailable());
    }
    let path = state.backend.team.profile().budget_notices_path();
    active
        .connection
        .call(ACTIVATE, json!(path), Duration::from_secs(5))
        .map_err(|_| Failure::unavailable())?;
    active.team_client.admissions().activated = true;
    Ok(())
}

pub(in crate::modules) fn active(state: &ServerState) -> Option<Arc<ActiveModule>> {
    state
        .backend
        .modules
        .registry
        .get(TEAM)
        .filter(|module| uses_team_routes(module))
}

pub(super) fn authorized(active: &ActiveModule, key: &str, commands: &[&str]) -> bool {
    active
        .team_client
        .admissions()
        .operations
        .get(key)
        .is_some_and(|operation| {
            operation.lease.is_some() && commands.contains(&operation.command.as_str())
        })
}

pub(super) fn publish_selection(
    active: &ActiveModule,
    key: &str,
) -> Option<Result<PublishSelection>> {
    let admissions = active.team_client.admissions();
    admissions
        .operations
        .get(key)
        .filter(|operation| operation.lease.is_some())?
        .selection
        .clone()
}

struct Operation<'a> {
    client: &'a TeamClient,
    key: String,
}

impl Operation<'_> {
    fn started_or_cancel(&self) -> bool {
        let mut admissions = self.client.admissions();
        if admissions
            .operations
            .get(&self.key)
            .is_some_and(|operation| operation.lease.is_some())
        {
            return true;
        }
        admissions.operations.remove(&self.key);
        false
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        self.client.admissions().operations.remove(&self.key);
        self.client.completed.notify_all();
    }
}

pub(in crate::modules) fn request(
    state: &ServerState,
    active: &ActiveModule,
    path: &str,
    body: Option<Value>,
) -> JsonReply {
    if !dispatching(active) {
        return EntryError::MODULE_DISABLED.reply();
    }
    let endpoint = active.data_endpoint.as_ref().expect("Team data endpoint");
    let (method, route, target) = match (path, &body) {
        ("/api/team/notices", None) => (HttpMethod::Get, NOTICES_ROUTE, "/notices"),
        (_, None) => (HttpMethod::Get, STATUS_ROUTE, "/status"),
        (_, Some(_)) => (HttpMethod::Post, COMMAND_ROUTE, "/command"),
    };
    let mut headers = BTreeMap::from([
        (
            "Authorization".into(),
            endpoint
                .authorization
                .to_str()
                .expect("Team data bearer")
                .into(),
        ),
        (ROUTE_ID_HEADER.into(), route.into()),
    ]);
    let _read = if method == HttpMethod::Get {
        let Some(lease) = active.admission.acquire() else {
            return EntryError::MODULE_DISABLED.reply();
        };
        let Ok(read) = active.team_client.inherit(CallbackScope::Read, lease) else {
            return EntryError::internal().reply();
        };
        headers.insert(OPERATION_HEADER.into(), read.key.clone());
        Some(read)
    } else {
        None
    };
    let (operation, body) = if let Some(body) = body {
        let command = path.strip_prefix("/api/team/").expect("Team command path");
        let Ok(key) = crate::util::random_hex(32) else {
            return EntryError::internal().reply();
        };
        let selection = if command == "publish"
            && (body["provider"].is_null()
                || body["provider"] == emp_modules::team_host::NATIVE_SHARE)
        {
            let id = body
                .get("account_id")
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(Failure::invalid)
                })
                .transpose();
            Some(id.and_then(|id| PublishSelection::confirm(state, id)))
        } else {
            None
        };
        let client = &active.team_client;
        client.admissions().operations.insert(
            key.clone(),
            ManagementOperation {
                command: command.into(),
                lease: None,
                selection,
            },
        );
        headers.insert(OPERATION_HEADER.into(), key.clone());
        headers.insert("Content-Type".into(), "application/json".into());
        let bytes = serde_json::to_vec(&ManagementCommand {
            command: command.into(),
            body,
        })
        .expect("workspace request");
        (Some(Operation { client, key }), Some(bytes))
    } else {
        (None, None)
    };
    let target = format!("http://127.0.0.1:{}{target}", endpoint.port);
    let transport = &state.backend.transport;
    let limit = if path == "/api/team/backup" {
        MAX_BACKUP_WIRE_BYTES
    } else {
        16 * 1024 * 1024
    };
    let response = transport.runtime.block_on(async {
        let forward = async {
            let reply = transport
                .client
                .open(method, &target, headers, body, false)
                .await?;
            let status = reply.status();
            reply.read_limited(limit).await.map(|bytes| (status, bytes))
        };
        tokio::pin!(forward);
        let timeout = state.backend.modules.registry.probes.team_forward_timeout();
        match tokio::time::timeout(timeout, &mut forward).await {
            Err(_) if operation.as_ref().is_some_and(Operation::started_or_cancel) => {
                Ok(forward.await)
            }
            result => result,
        }
    });
    drop(operation);
    match response {
        Ok(Ok((status, body))) => {
            JsonReply::new(status, body).with_header("Cache-Control", "no-store")
        }
        _ => JsonReply::error(
            503,
            "Workspace request could not be completed",
            Some("module_unavailable"),
        )
        .with_header("Cache-Control", "no-store"),
    }
}
