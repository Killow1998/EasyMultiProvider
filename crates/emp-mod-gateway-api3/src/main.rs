use emp_modules::{
    gateway_plan::{PLAN, Reply, Request},
    handshake::{INITIALIZE, Initialize, Initialized},
    manifest::{ApiRequirement, Contribution, ModuleManifest, PanelRead, READ_PANEL},
    peer::{ErrorCode, Handlers, Peer, ResponseError, Side},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::io::{self, BufReader};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const PANEL_ENTRY: &str = "gateway-settings.js";
const PANEL_SOURCE: &str = include_str!("../../emp-mod-gateway/web/gateway-settings.js");
const API: ApiRequirement = ApiRequirement {
    major: 3,
    min_minor: 0,
};

fn main() -> io::Result<()> {
    let mut handlers = Handlers::default();
    register(&mut handlers, INITIALIZE, |input: Initialize| {
        if !API.accepts(input.host_api) {
            return Err(rpc_error(ErrorCode::InvalidParams, "unsupported host API"));
        }
        Ok(Initialized {
            manifest: ModuleManifest {
                id: "gateway".into(),
                module_version: VERSION.into(),
                host_api: API,
                contributions: vec![
                    Contribution::GatewayPlan {},
                    Contribution::Panel {
                        id: "gateway".into(),
                        entry: PANEL_ENTRY.into(),
                        revision: VERSION.into(),
                    },
                ],
            },
            data_port: None,
        })
    });
    register(&mut handlers, PLAN, |input: Request| {
        let reply: Reply<Value> = emp_mod_gateway::handle(input.into()).map_err(str::to_owned);
        Ok(reply)
    });
    register(&mut handlers, READ_PANEL, |PanelRead { entry }| {
        if entry == PANEL_ENTRY {
            Ok(PANEL_SOURCE)
        } else {
            Err(rpc_error(ErrorCode::InvalidParams, "unknown panel entry"))
        }
    });
    Peer::connect(
        Side::Module,
        BufReader::new(io::stdin()),
        io::stdout(),
        handlers,
    )?
    .wait()
}

fn register<P: DeserializeOwned, R: Serialize>(
    handlers: &mut Handlers,
    method: &str,
    run: impl Fn(P) -> Result<R, ResponseError> + Send + Sync + 'static,
) {
    handlers.register(method, move |params, _, _| {
        let input = serde_json::from_value(params)
            .map_err(|error| rpc_error(ErrorCode::InvalidParams, error))?;
        serde_json::to_value(run(input)?)
            .map_err(|error| rpc_error(ErrorCode::InternalError, error))
    });
}

fn rpc_error(code: ErrorCode, message: impl ToString) -> ResponseError {
    ResponseError {
        code: code as i32,
        message: message.to_string(),
        data: None,
    }
}
