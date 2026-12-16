use emp_modules::{
    handshake::{INITIALIZE, Initialize, Initialized},
    manifest::{
        ApiRequirement, Contribution, HookPhase, ModuleManifest, PanelRead, READ_PANEL, RouteAuth,
        panel::{Panel, PanelFormat, PanelKind, PanelRequest, PanelUses, ToolbarSlot},
    },
    peer::{CancellationToken, ErrorCode, Handlers, Peer, PeerHandle, ResponseError, Side},
    team_hooks::{AccessFacts, AccountsSnapshot, CatalogSnapshot, HookInput},
    team_host::{
        ACTIVATE, BEGIN_OPERATION, COMPLETE_OPERATION, CallbackScope, CompletionReceipt, DRAIN,
        MANAGEMENT_HOOKS, MANAGEMENT_ROUTES, OperationClaim, OperationId, OperationResult,
        USAGE_READY, WRITER_PROBE,
    },
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Write},
    path::PathBuf,
    sync::Arc,
};

mod commands;
mod discovery;
mod management;
mod notices;
mod protocol;
mod rules;
mod workspace;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn run(
    input: impl BufRead + Send + 'static,
    output: impl Write + Send + 'static,
) -> io::Result<()> {
    let workspace = Arc::new(workspace::Client::new()?);
    let candidate = workspace.clone();
    let mut handlers = Handlers::default();
    let api = ApiRequirement {
        major: 3,
        min_minor: 0,
    };
    handlers.register(INITIALIZE, move |params, _, peer| {
        let input: Initialize = decode(params)?;
        if !api.accepts(input.host_api) {
            return Err(error(ErrorCode::InvalidParams, "unsupported host API"));
        }
        let port = management::listen(candidate.clone(), peer.clone(), input.module_bearer)
            .map_err(|cause| error(ErrorCode::InternalError, cause))?;
        Ok(Initialized {
            manifest: ModuleManifest {
                id: "team".into(),
                module_version: VERSION.into(),
                host_api: api,
                contributions: MANAGEMENT_HOOKS
                    .into_iter()
                    .map(|phase| Contribution::Hook { phase })
                    .chain([Contribution::Catalog, panel()])
                    .chain(MANAGEMENT_ROUTES.into_iter().map(|(path, method, id)| {
                        Contribution::HttpRoute {
                            id: id.into(),
                            method: method.into(),
                            path: path.into(),
                            auth: RouteAuth::Management,
                        }
                    }))
                    .collect(),
            },
            data_port: Some(port),
        }
        .with_capabilities(&[
            (emp_modules::handshake::LIFECYCLE, 1),
            (emp_modules::handshake::TEAM_OPERATIONS, 2),
            (emp_modules::handshake::TEAM_NOTICE, 1),
            (emp_modules::handshake::DIAGNOSTICS, 1),
        ]))
    });
    handlers.register(WRITER_PROBE, |_, _, _| Ok(Value::Null));
    let client = workspace.clone();
    handlers.register(ACTIVATE, move |params, _, peer| {
        let already_activated = || error(ErrorCode::InvalidParams, "Team already activated");
        if client.notices().is_some() {
            return Err(already_activated());
        }
        let path: PathBuf = decode(params)?;
        let notices = notices::Notices::open(path).map_err(|cause| ResponseError {
            code: if cause.kind() == io::ErrorKind::InvalidData {
                -32010
            } else {
                -32011
            },
            message: "Team notice history unavailable".into(),
            data: None,
        })?;
        client.activate(peer.clone(), notices).map_err(|cause| {
            if cause.kind() == io::ErrorKind::AlreadyExists {
                already_activated()
            } else {
                error(ErrorCode::InternalError, cause)
            }
        })?;
        Ok(Value::Null)
    });
    let client = workspace.clone();
    handlers.register(DRAIN, move |_, _, _| {
        client.drain();
        Ok(Value::Null)
    });
    let client = workspace.clone();
    handlers.register(USAGE_READY, move |_, _, _| {
        client.ready.notify_one();
        Ok(Value::Null)
    });
    handlers.register(READ_PANEL, |params, _, _| {
        let input: PanelRead = decode(params)?;
        if input.entry != "team.js" {
            return Err(error(ErrorCode::InvalidParams, "unknown panel entry"));
        }
        Ok(json!(concat!(
            "const teamStyles = String.raw`",
            include_str!("../web/team.css"),
            include_str!("../../../modules/team/usage.css"),
            "`\n",
            include_str!("../../../modules/team/usage.js"),
            "\n",
            include_str!("../web/workspace.js"),
            "\n",
            include_str!("../web/panel.js"),
        )))
    });
    handlers.register(HookPhase::ProjectAccounts.method(), |params, _, peer| {
        let HookInput::<AccountsSnapshot> {
            input, host_lease, ..
        } = decode(params)?;
        let profile = workspace::profile(&workspace::Host::inherit(peer, host_lease.as_deref()))?;
        Ok(json!({"status":"claimed", "value":rules::project(&profile, input)}))
    });
    handlers.register(HookPhase::ProjectCatalog.method(), |params, _, peer| {
        let HookInput::<CatalogSnapshot> {
            input, host_lease, ..
        } = decode(params)?;
        let profile = workspace::profile(&workspace::Host::inherit(peer, host_lease.as_deref()))?;
        Ok(json!({"status":"claimed", "value":rules::project_catalog(&profile, input)}))
    });
    handlers.register(
        HookPhase::CheckAccess.method(),
        move |params, cancel, peer| check_access(&workspace, params, cancel, peer),
    );
    Peer::connect(Side::Module, input, output, handlers)?.wait()
}

fn check_access(
    workspace: &workspace::Client,
    params: Value,
    cancel: CancellationToken,
    peer: &PeerHandle,
) -> Result<Value, ResponseError> {
    let _permit = workspace
        .enter()
        .ok_or_else(|| error(ErrorCode::InternalError, "Team is not active"))?;
    let HookInput::<AccessFacts> {
        input, host_lease, ..
    } = decode(params)?;
    let unleased = workspace::Host::unleased(peer);
    let id: Option<OperationId> = host_lease
        .map(|lease| workspace::host(&unleased, BEGIN_OPERATION, OperationClaim::Inherited(lease)))
        .transpose()?;
    let stream = if let Some(id) = &id {
        workspace::Host::inherit(peer, Some(&id.operation_id))
    } else {
        workspace::Host::begin(peer, OperationClaim::Callback(CallbackScope::Usage))?
    };
    let decision = if cancel.is_cancelled() {
        Err(error(ErrorCode::InternalError, "workspace_timeout"))
    } else {
        workspace::profile(&stream).map(|profile| {
            if let Some(session) = &profile.session
                && input.is_model_use()
            {
                workspace.activity.mark(&session.token);
            }
            rules::access(&profile, &input, |check, session| match check {
                rules::RemoteCheck::Reset(record) => {
                    workspace.reset(&stream, session, record, &cancel)
                }
                rules::RemoteCheck::Migration => workspace.migration(&stream, session, &cancel),
                rules::RemoteCheck::Budget => {
                    workspace.budget(&stream, session, profile.scope_ref.as_deref(), &cancel)
                }
            })
        })
    };
    drop(stream);
    if let Some(id) = id {
        workspace::host::<Value>(
            &unleased,
            COMPLETE_OPERATION,
            CompletionReceipt {
                id,
                result: OperationResult::Hook,
            },
        )?;
    }
    Ok(json!({"status":"claimed", "value":decision?}))
}

fn panel() -> Contribution {
    use PanelRequest::{
        ManagementRead, ManagementWrite, NotificationRemember, NotificationShow,
        NotificationWithdraw, PresentationUpdate,
    };

    Contribution::EsmPanel(Panel {
        kind: PanelKind::Panel,
        id: "settings".into(),
        entry: "team.js".into(),
        revision: VERSION.into(),
        format: PanelFormat::Esm,
        uses: PanelUses {
            settings: true,
            toolbar: Some(ToolbarSlot::Workspace),
            background: true,
            ..PanelUses::default()
        },
        requests: [
            "status",
            "refresh_status",
            "notices",
            "overview",
            "usage",
            "backup",
            "list_members",
            "profiles",
            "profile",
            "subscriptions",
            "audit",
            "shared_services",
            "discover",
            "publish_source",
            "join_code",
        ]
        .into_iter()
        .map(|name| ManagementRead {
            operation: format!("team.{name}"),
        })
        .chain(
            [
                "login",
                "logout",
                "join",
                "profile_visibility",
                "member_access",
                "member_tiers",
                "remove_member",
                "reject_member",
                "budget",
                "weekly_budget",
                "handover",
                "publish",
                "sync",
                "issue_invite",
                "review_service",
                "remove_service",
            ]
            .into_iter()
            .map(|name| ManagementWrite {
                operation: format!("team.{name}"),
            }),
        )
        .chain([
            NotificationShow,
            NotificationWithdraw,
            NotificationRemember,
            PresentationUpdate,
        ])
        .collect(),
    })
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, ResponseError> {
    serde_json::from_value(value).map_err(|error| self::error(ErrorCode::InvalidParams, error))
}

fn error(code: ErrorCode, message: impl ToString) -> ResponseError {
    ResponseError {
        code: code as i32,
        message: message.to_string(),
        data: None,
    }
}
