mod engine;
mod http;
mod profiles;
mod runtime;

use emp_modules::{
    handshake::{
        AERO_ACTIVATE, AERO_DRAIN, AERO_ID, AERO_LEGACY_PAIRS, AERO_LEGACY_PAIRS_MINOR,
        AeroActivated, DIAGNOSTICS, INITIALIZE, Initialize, Initialized, LIFECYCLE, STATE_CHECK,
    },
    manifest::{
        ApiRequirement, Contribution, HookPhase, ModuleManifest, PanelRead, READ_PANEL,
        SettingsSection,
        panel::{Panel, PanelRequest, ToolbarSlot},
        settings::NORMALIZE,
    },
    peer::{CancellationToken, ErrorCode, Handlers, Peer, ResponseError, Side},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    io::{self, BufReader},
    num::NonZeroU16,
    sync::Arc,
};

const PANEL_ENTRY: &str = "panel.js";
const INVALID_PARAMS: i32 = ErrorCode::InvalidParams as i32;
const INTERNAL_ERROR: i32 = ErrorCode::InternalError as i32;
const API: ApiRequirement = ApiRequirement {
    major: 3,
    min_minor: AERO_LEGACY_PAIRS_MINOR,
};

fn main() -> io::Result<()> {
    std::panic::set_hook(Box::new(|_| eprintln!("Aero worker panicked")));
    let runtime = Arc::new(runtime::Runtime::new()?);
    let mut handlers = Handlers::default();
    let initializing = runtime.clone();
    register(
        &mut handlers,
        INITIALIZE,
        move |input: Initialize, cancelled| initializing.initialize(input, cancelled).map(probe),
    );
    let activating = runtime.clone();
    register(&mut handlers, AERO_ACTIVATE, move |directory, cancelled| {
        activating
            .activate(directory, cancelled)
            .map(|()| AeroActivated::MigrateLegacyPairs)
    });
    let draining = runtime.clone();
    register(&mut handlers, AERO_DRAIN, move |timeout_ms: u64, _| {
        Ok(draining.drain(timeout_ms))
    });
    register(&mut handlers, AERO_LEGACY_PAIRS, |profiles, _| {
        Ok(profiles::legacy_pairs(profiles))
    });
    register(
        &mut handlers,
        HookPhase::ProjectCatalog.method(),
        |params, _| Ok(profiles::project(params)),
    );
    register(&mut handlers, NORMALIZE, |params, _| {
        profiles::normalize(params)
    });
    register(&mut handlers, READ_PANEL, |PanelRead { entry }, _| {
        if entry == PANEL_ENTRY {
            Ok(include_str!("../web/panel.js"))
        } else {
            Err(rpc_error(404, "Aero panel unavailable"))
        }
    });
    let peer = Peer::connect(
        Side::Module,
        BufReader::new(io::stdin()),
        io::stdout(),
        handlers,
    )?;
    let result = peer.wait();
    result.and(runtime.close())
}

fn probe(port: NonZeroU16) -> Value {
    use PanelRequest::{NotificationShow, SettingsRead, SettingsWrite};
    let requests = vec![SettingsRead, SettingsWrite, NotificationShow];
    let mut panel = Panel::settings(PANEL_ENTRY, "1", requests);
    panel.uses.catalog_edit = true;
    panel.uses.toolbar = Some(ToolbarSlot::ModelRoutes);
    Initialized {
        manifest: ModuleManifest {
            id: AERO_ID.into(),
            module_version: env!("CARGO_PKG_VERSION").into(),
            host_api: API,
            contributions: vec![
                Contribution::InferenceBackend {
                    id: AERO_ID.into(),
                    responses: http::RESPONSES.into(),
                    compact: http::COMPACT.into(),
                },
                Contribution::ClaudeCliCallbacks {},
                Contribution::Catalog,
                Contribution::Hook {
                    phase: HookPhase::ProjectCatalog,
                },
                Contribution::SettingsSection {
                    section: SettingsSection::AeroProfiles,
                },
                Contribution::EsmPanel(panel),
            ],
        },
        data_port: Some(port),
    }
    .with_capabilities(&[
        (LIFECYCLE, 1),
        (DIAGNOSTICS, 1),
        (STATE_CHECK, 1),
        ("aero_catalog", 1),
        ("aero_history", 1),
    ])
}

fn register<P: DeserializeOwned, R: Serialize>(
    handlers: &mut Handlers,
    method: &str,
    run: impl Fn(P, &CancellationToken) -> Result<R, ResponseError> + Send + Sync + 'static,
) {
    handlers.register(method, move |params, cancelled, _| {
        let input = serde_json::from_value(params)
            .map_err(|_| rpc_error(INVALID_PARAMS, "Invalid params"))?;
        serde_json::to_value(run(input, &cancelled)?)
            .map_err(|_| rpc_error(INTERNAL_ERROR, "Internal error"))
    });
}

fn rpc_error(code: i32, message: &str) -> ResponseError {
    ResponseError {
        code,
        message: message.into(),
        data: None,
    }
}
