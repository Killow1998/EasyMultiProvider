use super::{
    host::TEAM,
    registry::ActiveModule,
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
        ACTIVATE, COMMAND_ROUTE, DRAIN, MAX_BACKUP_WIRE_BYTES, ManagementCommand, NOTICES_ROUTE,
        STATUS_ROUTE,
    },
};
use emp_transport::HttpMethod;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Default)]
pub(super) struct TeamClient {
    stopping: AtomicBool,
    operations: Mutex<HashMap<String, ManagementOperation>>,
}

struct ManagementOperation {
    command: String,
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

pub(super) fn stopping(active: &ActiveModule) -> bool {
    active.team_client.stopping.load(Ordering::Acquire)
}

pub(crate) fn activate(state: &ServerState, active: &ActiveModule) -> Result<()> {
    if uses_team_routes(active) {
        let path = state.backend.team.profile().budget_notices_path();
        active
            .connection
            .call(ACTIVATE, json!(path), Duration::from_secs(5))
            .map_err(|_| Failure::unavailable())?;
    }
    Ok(())
}

pub(crate) fn drain(
    active: &ActiveModule,
    probes: &crate::server::ModuleHooks,
) -> std::result::Result<(), &'static str> {
    if uses_team_routes(active) {
        active.team_client.stopping.store(true, Ordering::Release);
        probes.team_draining();
        match active
            .connection
            .start_request(DRAIN, Value::Null)
            .and_then(|pending| pending.wait_until(None))
        {
            Ok(_)
            | Err(
                emp_modules::peer::CallError::Disconnected
                | emp_modules::peer::CallError::RequestNotSent,
            ) => {}
            Err(_) => return Err("module_unavailable"),
        }
    }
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

#[cfg(windows)]
pub(super) fn take_notice(active: &ActiveModule) -> Option<(String, String)> {
    let reply = active
        .connection
        .call(
            emp_modules::team_host::TAKE_NOTICE,
            Value::Null,
            Duration::from_secs(5),
        )
        .ok()?;
    serde_json::from_value(reply).ok().flatten()
}

pub(super) fn authorized(active: &ActiveModule, key: &str, commands: &[&str]) -> bool {
    active
        .team_client
        .operations
        .lock()
        .expect("Team management operations")
        .get(key)
        .is_some_and(|operation| commands.contains(&operation.command.as_str()))
}

pub(super) fn publish_selection(
    active: &ActiveModule,
    key: &str,
) -> Option<Result<PublishSelection>> {
    let operations = active
        .team_client
        .operations
        .lock()
        .expect("Team management operations");
    operations.get(key)?.selection.clone()
}

struct Operation<'a> {
    client: &'a TeamClient,
    key: String,
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        self.client
            .operations
            .lock()
            .expect("Team management operations")
            .remove(&self.key);
    }
}

pub(in crate::modules) fn request(
    state: &ServerState,
    active: &ActiveModule,
    path: &str,
    body: Option<Value>,
) -> JsonReply {
    if stopping(active) {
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
        client
            .operations
            .lock()
            .expect("Team management operations")
            .insert(
                key.clone(),
                ManagementOperation {
                    command: command.into(),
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
        tokio::time::timeout(Duration::from_secs(300), async {
            let reply = transport
                .client
                .open(method, &target, headers, body, false)
                .await?;
            let status = reply.status();
            reply.read_limited(limit).await.map(|bytes| (status, bytes))
        })
        .await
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
