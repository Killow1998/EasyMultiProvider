use emp_modules::{
    handshake::{INITIALIZE, Initialize, Initialized},
    manifest::{ApiRequirement, Contribution, HookPhase, ModuleManifest},
    peer::{ErrorCode, Handlers, Peer, ResponseError, Side},
    team_hooks::{AccessFacts, AccessOperation, AccountsSnapshot, CatalogSnapshot, HookInput},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::io::{self, BufReader};

mod rules;
mod workspace;

fn main() -> io::Result<()> {
    let workspace = workspace::Client::new()?;
    let mut handlers = Handlers::default();
    let api = ApiRequirement {
        major: 3,
        min_minor: 0,
    };
    handlers.register(INITIALIZE, move |params, _, _| {
        let input: Initialize = decode(params)?;
        if !api.accepts(input.host_api) {
            return Err(error(ErrorCode::InvalidParams, "unsupported host API"));
        }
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
                .chain([Contribution::Catalog])
                .collect(),
            },
            data_port: None,
        }))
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
            let HookInput::<AccessFacts> { input, .. } = decode(params)?;
            let profile = workspace::profile(peer)?;
            let decision = rules::access(&profile, &input, |check, session| match check {
                AccessOperation::Reset => {
                    workspace.reset(session, &input.credential_source.id, &profile, &cancel)
                }
                AccessOperation::Migration => workspace.migration(session, &cancel),
                _ => workspace.budget(peer, session, profile.scope_ref.as_deref(), &cancel),
            });
            Ok(json!({"status":"claimed", "value":decision}))
        },
    );
    Peer::connect(
        Side::Module,
        BufReader::new(io::stdin()),
        io::stdout(),
        handlers,
    )?
    .wait()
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
