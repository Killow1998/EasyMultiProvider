use super::{
    body::JsonBody,
    error::{EntryError, HttpReply, JsonReply},
    management::{read_route, same_origin, write_route},
    proxy::RequestAccess,
    raw_head,
};
use crate::{
    app::ServerState,
    http::request::{Request, query_values},
    server::run_blocking,
    services::{
        configuration::{ChangeError, CommittedChange, after_commit, settings},
        feedback::Cause,
        management_events::Change,
        modules::Action,
        observation::operation::observe,
    },
};
use axum::{
    Extension, Router,
    extract::{FromRequest, State},
    routing::{MethodFilter, get},
};
use emp_modules::{
    Module,
    manifest::{PanelRead, READ_PANEL, panel::PanelRequest},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

pub(crate) const PATH: &str = "/api/modules";

fn panel_response(module: Module, request: Request<'_>, state: &ServerState) -> HttpReply {
    let snapshot = state.backend.modules.registry.running(module);
    let source = snapshot.runtime.and_then(|active| {
        let revision = query_values(request.target, "revision");
        let digest = &active.artifact()?.digest;
        if query_values(request.target, "digest").as_slice() != [digest.as_str()] {
            return None;
        }
        let ids = query_values(request.target, "panel");
        let [id] = ids.as_slice() else { return None };
        let panel = active.panels.get(id)?;
        if revision.as_slice() != [panel.revision.as_str()] {
            return None;
        }
        let reply = active
            .connection
            .call(
                READ_PANEL,
                json!(PanelRead {
                    entry: panel.entry.clone(),
                }),
                Duration::from_secs(5),
            )
            .ok()?;
        serde_json::from_value::<String>(reply)
            .ok()
            .filter(|source| !source.is_empty())
    });
    match source {
        Some(source) => HttpReply::new(200, source.into_bytes())
            .with_content_type("text/javascript; charset=utf-8")
            .with_header("Cache-Control", "no-store"),
        None => HttpReply::new(404, Vec::new()).with_content_type("text/plain"),
    }
}

pub(in crate::server) fn routes() -> Router<Arc<ServerState>> {
    let write = write_route(
        MethodFilter::POST,
        |action: ModuleAction, state, request_id| action.execute(state, request_id),
    );
    let mut router = Router::new()
        .route(PATH, read_route(module_status).merge(write))
        .route(
            "/api/modules/settings",
            write_route(MethodFilter::POST, save_settings),
        )
        .route(
            "/api/modules/aero-pair-notice",
            write_route(MethodFilter::POST, |_: Value, state, _| {
                match state
                    .backend
                    .modules
                    .aero_pair_notice(&state.backend.configuration, true)
                {
                    Ok(_) => {
                        state.backend.management_events.publish(Change::Modules);
                        JsonReply::ok_json(&json!({"status":"ok"}))
                    }
                    Err(_) => EntryError::internal().reply(),
                }
            }),
        );
    for module in Module::ALL {
        router = router.route(
            &format!("/assets/module-{}.js", module.id()),
            get(read_panel).layer(Extension(module)),
        );
    }
    router
}

fn module_status(state: &ServerState) -> JsonReply {
    JsonReply::ok_json(&json!({
        "modules":state.backend.modules.status(),
        "aero_removed_pairs":state.backend.modules
            .aero_pair_notice(&state.backend.configuration, false).unwrap_or_default(),
        "migration_allowed":!crate::modules::module_policy(state).migration_restricted(),
    }))
    .with_header("Cache-Control", "no-store")
}

async fn read_panel(
    _access: RequestAccess,
    Extension(module): Extension<Module>,
    State(state): State<Arc<ServerState>>,
    request: axum::extract::Request,
) -> Result<HttpReply, EntryError> {
    let raw = raw_head(request.extensions())?.clone();
    if !same_origin(raw.request(), state.port) {
        return Err(EntryError::NotFound);
    }
    run_blocking(move || panel_response(module, raw.request(), &state))
        .await
        .map_err(|_| EntryError::internal())
}

pub(crate) enum ModuleAction {
    CheckUpdates,
    Change {
        module: Module,
        action: Action,
        revision: Option<String>,
    },
}

impl ModuleAction {
    pub(crate) fn parse(body: Value) -> Result<Self, EntryError> {
        if body["action"] == "check_updates" {
            return Ok(Self::CheckUpdates);
        }
        let module = Module::deserialize(&body["id"])
            .map_err(|_| EntryError::Json(400, "Unknown EMP module", None))?;
        let action = Action::deserialize(&body["action"]).map_err(|_| {
            EntryError::Json(
                409,
                "The EMP module could not be changed",
                Some("invalid_module_action"),
            )
        })?;
        Ok(Self::Change {
            module,
            action,
            revision: body["revision"].as_str().map(str::to_owned),
        })
    }

    fn execute(self, state: &ServerState, request_id: Option<&str>) -> JsonReply {
        let updater = &state.lifecycle.updates().manager;
        let Self::Change {
            module,
            action,
            revision,
        } = self
        else {
            return match state.backend.modules.check_updates(updater) {
                Ok(updates) => JsonReply::new(200, json!({"updates":updates}).to_string())
                    .with_header("Cache-Control", "no-store"),
                Err(error) => {
                    JsonReply::error(409, "Could not check EMP module updates", Some(&error))
                }
            };
        };
        let operation = match action {
            Action::Install => "module_install",
            Action::Update => "module_update",
            Action::Enable => "module_enable",
            Action::Disable => "module_disable",
            Action::Uninstall => "module_uninstall",
        };
        let result = observe(
            &state.backend.diagnostics,
            request_id,
            operation,
            |receipt| {
                receipt.subject(module.id());
                let result = receipt.step("apply", || {
                    crate::modules::module_policy(state).change_module(
                        module.id(),
                        action,
                        revision.as_deref(),
                        updater,
                    )
                });
                if let Err(error) = &result {
                    let cause = match error.as_str() {
                        "module_not_installed"
                        | "module_disable_before_uninstall"
                        | "module_busy"
                        | "incompatible_module"
                        | "module_install_changed" => Cause::Expected,
                        "network_error" | "module_download_failed" => Cause::Network,
                        _ => Cause::Unexpected,
                    };
                    receipt.feedback(cause, None, false);
                }
                result
            },
        );
        match result {
            Ok(()) => {
                let _ = after_commit(state, CommittedChange::Module(module));
                module_status(state)
            }
            Err(error) => {
                JsonReply::error(409, "The EMP module could not be changed", Some(&error))
            }
        }
    }
}

impl FromRequest<Arc<ServerState>> for JsonBody<ModuleAction> {
    type Rejection = EntryError;

    async fn from_request(
        request: axum::extract::Request,
        state: &Arc<ServerState>,
    ) -> Result<Self, EntryError> {
        let JsonBody(body) = JsonBody::<Value>::from_request(request, state).await?;
        Ok(Self(ModuleAction::parse(body)?))
    }
}

fn save_settings(body: Value, state: &ServerState, request_id: Option<&str>) -> JsonReply {
    let result = settings::update(request_id, state, false, |current| {
        let invalid = || ChangeError::Invalid("invalid_module_settings".into());
        let module = Module::deserialize(&body["module"]).map_err(|_| invalid())?;
        let inactive = || ChangeError::Conflict("module_generation_inactive".into());
        let generation = body["generation"].as_u64().ok_or_else(inactive)?;
        let registry = &state.backend.modules.registry;
        let panel = body["panel"].as_str();
        if !registry
            .get(module.id())
            .filter(|active| active.generation == generation)
            .is_some_and(|active| {
                panel
                    .and_then(|id| active.panels.get(id))
                    .is_some_and(|panel| panel.requests.contains(&PanelRequest::SettingsWrite))
            })
        {
            return Err(inactive());
        }
        let id = body["id"].as_str().ok_or_else(invalid)?;
        let value = body.get("value").ok_or_else(invalid)?;
        let mut input = (*current.config).clone();
        let section = match module {
            Module::Aero => "aero_profiles",
            Module::Aggregate => "model_groups",
            Module::Decision => {
                if !id.is_empty() {
                    let provider = input["providers"]
                        .as_array_mut()
                        .into_iter()
                        .flatten()
                        .find(|provider| {
                            provider["id"] == id
                                && provider["enabled"] != false
                                && provider["auth_mode"] == "api_key"
                                && provider["execution_backend"] != "claude_cli"
                        })
                        .ok_or_else(invalid)?;
                    provider["decision_api"] = value.clone();
                }
                input["decision_provider"] = json!(id);
                return Ok(input);
            }
            _ => return Err(invalid()),
        };
        if id.is_empty() {
            return Err(invalid());
        }
        let mut entries = input[section].as_array().cloned().unwrap_or_default();
        let index = entries.iter().position(|entry| entry["id"] == id);
        if value.is_null() {
            if let Some(index) = index {
                entries.remove(index);
            }
        } else {
            let mut entry = value.as_object().cloned().ok_or_else(invalid)?;
            entry.insert("id".to_owned(), json!(id));
            if let Some(index) = index {
                entries[index] = Value::Object(entry);
            } else {
                entries.push(Value::Object(entry));
            }
        }
        input[section] = json!(entries);
        Ok(input)
    });
    match result {
        Ok(saved) => JsonReply::ok_json(&saved.stamp(json!({
            "status":"ok", "generation":body["generation"], "aero_profiles":saved.config["aero_profiles"],
            "model_groups":saved.config["model_groups"],
            "aggregate":(body["module"] == "aggregate").then(|| {
                let id = &body["id"];
                let group = saved.config["model_groups"].as_array().into_iter().flatten()
                    .find(|group| group["id"] == *id);
                json!({"id":id, "value":group})
            }),
            "decision":(body["module"] == "decision").then(|| {
                let id = &saved.config["decision_provider"];
                let provider = saved.config["providers"].as_array().into_iter().flatten()
                    .find(|provider| provider["id"] == *id);
                json!({"id":id, "value":provider.map(|provider| &provider["decision_api"])})
            })
        }))),
        Err(ChangeError::Invalid(message)) => JsonReply::error(400, &message, None),
        Err(ChangeError::Conflict(message)) => JsonReply::error(409, &message, None),
        Err(ChangeError::Unavailable) => EntryError::internal().reply(),
    }
}
