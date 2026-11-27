use emp_modules::{
    handshake::{INITIALIZE, Initialize, Initialized},
    manifest::{
        ApiRequirement, Contribution, HookPhase, ModuleManifest, PanelRead, READ_PANEL, RouteAuth,
    },
    peer::{ErrorCode, Handlers, Peer, ResponseError, Side},
    team_hooks::{AccessFacts, AccessOperation, AccountsSnapshot, CatalogSnapshot, HookInput},
    team_host::{
        ACTIVATE, COMMAND_ROUTE, DRAIN, NOTICES_ROUTE, STATUS_ROUTE, TAKE_NOTICE, USAGE_READY,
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
        Ok(json!(Initialized {
            manifest: ModuleManifest {
                id: "team".into(),
                module_version: env!("CARGO_PKG_VERSION").into(),
                host_api: api,
                contributions: [
                    HookPhase::ProjectAccounts,
                    HookPhase::CheckAccess,
                    HookPhase::ProjectCatalog
                ]
                .into_iter()
                .map(|phase| Contribution::Hook { phase })
                .chain([
                    Contribution::Catalog,
                    Contribution::Panel {
                        id: "team".into(),
                        entry: "team.js".into(),
                        revision: env!("CARGO_PKG_VERSION").into()
                    }
                ])
                .chain(
                    [
                        (STATUS_ROUTE, "GET", "/status"),
                        (NOTICES_ROUTE, "GET", "/notices"),
                        (COMMAND_ROUTE, "POST", "/command"),
                    ]
                    .into_iter()
                    .map(|(id, method, path)| Contribution::HttpRoute {
                        id: id.into(),
                        method: method.into(),
                        path: path.into(),
                        auth: RouteAuth::Management
                    })
                )
                .collect(),
            },
            data_port: Some(port),
        }))
    });
    let client = workspace.clone();
    handlers.register(ACTIVATE, move |params, _, peer| {
        let path: PathBuf = decode(params)?;
        client
            .notices
            .set(notices::Notices::open(path))
            .map_err(|_| error(ErrorCode::InvalidParams, "Team already activated"))?;
        client
            .activate(peer.clone())
            .map_err(|cause| error(ErrorCode::InternalError, cause))?;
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
    #[cfg(windows)]
    {
        let client = workspace.clone();
        handlers.register(TAKE_NOTICE, move |_, _, _| {
            Ok(json!(
                client
                    .notices
                    .get()
                    .and_then(notices::Notices::take_desktop)
            ))
        });
    }
    #[cfg(not(windows))]
    let _ = TAKE_NOTICE;
    handlers.register(READ_PANEL, |params, _, _| {
        let input: PanelRead = decode(params)?;
        if input.entry != "team.js" {
            return Err(error(ErrorCode::InvalidParams, "unknown panel entry"));
        }
        Ok(json!(concat!(
            "(()=>{const style=document.getElementById('emp_team_style')||document.head.appendChild(Object.assign(document.createElement('style'),{id:'emp_team_style'}));style.textContent=String.raw`",
            include_str!("../../emp-mod-team/web/team.css"),
            "`;})();\n",
            include_str!("../../emp-mod-team/web/team-profile.js"),
            "\n",
            include_str!("../../emp-mod-team/web/team-workspace.js")
        )))
    });
    handlers.register(HookPhase::ProjectAccounts.method(), |params, _, peer| {
        let HookInput::<AccountsSnapshot> { input, .. } = decode(params)?;
        let profile = workspace::profile(peer)?;
        Ok(json!({"status":"claimed", "value":rules::project(&profile, input)}))
    });
    handlers.register(HookPhase::ProjectCatalog.method(), |params, _, peer| {
        let HookInput::<CatalogSnapshot> { input, .. } = decode(params)?;
        let profile = workspace::profile(peer)?;
        Ok(json!({"status":"claimed", "value":rules::project_catalog(&profile, input)}))
    });
    handlers.register(
        HookPhase::CheckAccess.method(),
        move |params, cancel, peer| {
            let _permit = workspace
                .enter()
                .ok_or_else(|| error(ErrorCode::InternalError, "Team is not active"))?;
            let HookInput::<AccessFacts> { input, .. } = decode(params)?;
            let profile = workspace::profile(peer)?;
            let decision = rules::access(&profile, &input, |check, session| match check {
                AccessOperation::Reset => workspace.reset(
                    peer,
                    session,
                    &input.credential_source.id,
                    &profile,
                    &cancel,
                ),
                AccessOperation::Migration => workspace.migration(peer, session, &cancel),
                _ => workspace.budget(peer, session, profile.scope_ref.as_deref(), &cancel),
            });
            Ok(json!({"status":"claimed", "value":decision}))
        },
    );
    Peer::connect(Side::Module, input, output, handlers)?.wait()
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
