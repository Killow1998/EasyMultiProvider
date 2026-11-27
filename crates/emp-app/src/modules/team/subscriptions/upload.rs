use super::super::{Failure, Result};
use super::{plan, stored_auth, subscription};
use crate::{
    app::ServerState, modules::registry::ActiveModule,
    services::native_login::RetainedSelection as Selection,
};
use emp_modules::team_host::{
    ExportRequest, ExportResult, ExportSelection, NATIVE_SHARE, SharePayload, SubscriptionSnapshot,
};
use serde_json::{Value, json};

struct UploadSource {
    name: String,
    selection: PublishSelection,
    snapshot: SubscriptionSnapshot,
}

impl UploadSource {
    fn details(&self) -> Value {
        json!({"id":self.selection.account_ref,"name":self.name,"plan":self.snapshot.plan})
    }
}

enum Upload {
    Source(UploadSource),
    Choose(Vec<UploadSource>),
    SignIn,
}

fn upload_source(state: &ServerState) -> Result<Upload> {
    let path = &state.backend.codex.auth_path;
    let document = crate::services::accounts::native_auth_document(path);
    let now = crate::util::system_now() as i64;
    let Some(auth) = document else {
        return Ok(Upload::SignIn);
    };
    if !emp_codex::configuration::local_auth::is_local(&auth) {
        let Some(mut snapshot) = subscription(&auth).filter(|snapshot| snapshot.expires_at > now)
        else {
            return Ok(Upload::SignIn);
        };
        snapshot.plan = state
            .backend
            .quota
            .with_native_quota(|quota| plan(quota["plan_type"].as_str()?))
            .flatten()
            .or(snapshot.plan);
        return Ok(Upload::Source(UploadSource {
            name: "Native · Codex".into(),
            selection: PublishSelection {
                account_ref: None,
                identity: emp_state::accounts::account_auth_identity(&auth),
            },
            snapshot,
        }));
    }

    let stored = Selection::load(state).map_err(|_| Failure::unavailable())?;
    if matches!(stored, Some(Selection::Removed)) {
        return Ok(Upload::SignIn);
    }
    let settings = &state.backend.configuration;
    let config = settings.read().map_err(|_| Failure::unavailable())?;
    let mut options = Vec::new();
    for account in config["accounts"].as_array().expect("normalized accounts") {
        if account["workspace_shared"] == true || account["credential_status"] == "invalid" {
            continue;
        }
        let id = account["id"].as_str().expect("normalized account ID");
        if let Some(Selection::Kept { account_id, .. }) = &stored
            && account_id != id
        {
            continue;
        }
        let Some(auth) = stored_auth(&settings.vault, account) else {
            continue;
        };
        let Some(snapshot) = subscription(&auth).filter(|snapshot| snapshot.expires_at > now)
        else {
            continue;
        };
        let source = UploadSource {
            name: account["name"]
                .as_str()
                .expect("normalized account name")
                .into(),
            selection: PublishSelection {
                account_ref: Some(id.into()),
                identity: emp_state::accounts::account_auth_identity(&auth),
            },
            snapshot,
        };
        if let Some(Selection::Kept { identity, .. }) = &stored {
            if source.selection.identity == *identity {
                return Ok(Upload::Source(source));
            }
        } else {
            options.push(source);
        }
    }
    Ok(if options.is_empty() {
        Upload::SignIn
    } else {
        Upload::Choose(options)
    })
}

pub(in crate::modules) fn upload_details(state: &ServerState) -> Result<Value> {
    Ok(match upload_source(state)? {
        Upload::Source(source) => json!({"source":source.details()}),
        Upload::Choose(options) => {
            json!({"choices":options.iter().map(UploadSource::details).collect::<Vec<_>>()})
        }
        Upload::SignIn => json!({}),
    })
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PublishSelection {
    account_ref: Option<String>,
    identity: String,
}

impl PublishSelection {
    pub(crate) fn confirm(state: &ServerState, account_ref: Option<String>) -> Result<Self> {
        let (source, _) = upload_source(state)?.select(account_ref.as_deref())?;
        Ok(source.selection)
    }
}

fn invalid_selection() -> Failure {
    Failure(409, "workspace_subscription_selection_invalid".into())
}

impl Upload {
    fn select(self, selected: Option<&str>) -> Result<(UploadSource, bool)> {
        match self {
            Self::Source(source)
                if selected.is_none() || selected == source.selection.account_ref.as_deref() =>
            {
                Ok((source, false))
            }
            Self::Source(_) => Err(invalid_selection()),
            Self::Choose(options) => {
                let selected = selected.ok_or_else(|| {
                    Failure(409, "workspace_subscription_selection_required".into())
                })?;
                Ok((
                    options
                        .into_iter()
                        .find(|source| source.selection.account_ref.as_deref() == Some(selected))
                        .ok_or_else(invalid_selection)?,
                    true,
                ))
            }
            Self::SignIn => Err(Failure(
                409,
                "workspace_subscription_sign_in_required".into(),
            )),
        }
    }
}

pub(in crate::modules) fn publish(
    state: &ServerState,
    account_id: Result<Option<String>>,
    expected: Option<&PublishSelection>,
) -> Result<SharePayload> {
    let _operation = state
        .backend
        .integration
        .manager
        .operation_lock()
        .map_err(|_| Failure::unavailable())?;
    let account_id = account_id?;
    let (source, retain) = upload_source(state)?.select(account_id.as_deref())?;
    if expected
        .is_some_and(|expected| expected.account_ref != account_id || expected != &source.selection)
    {
        return Err(invalid_selection());
    }
    if retain {
        Selection::Kept {
            account_id: source.selection.account_ref.expect("personal subscription"),
            identity: source.selection.identity,
        }
        .save(state)
        .map_err(|_| Failure::unavailable())?;
    }
    Ok(SharePayload {
        provider: json!({"id":NATIVE_SHARE,"name":"Native","auth_mode":"codex_subscription"}),
        models: Vec::new(),
        subscription: Some(source.snapshot),
    })
}

pub(in crate::modules) fn export(
    state: &ServerState,
    active: &ActiveModule,
    request: ExportRequest,
) -> Result<ExportResult> {
    if matches!(request.selection, ExportSelection::Describe)
        && crate::modules::team_client::authorized(
            active,
            &request.authorized_operation,
            &["publish_source"],
        )
    {
        return Ok(ExportResult::Description {
            details: upload_details(state)?,
        });
    }
    if let ExportSelection::Select { account_ref } = &request.selection
        && let Some(selection) =
            crate::modules::team_client::publish_selection(active, &request.authorized_operation)
    {
        let selection = selection?;
        if account_ref.is_some() && *account_ref != selection.account_ref {
            return Err(invalid_selection());
        }
        return Ok(ExportResult::Selected {
            payload: publish(state, Ok(selection.account_ref.clone()), Some(&selection))?,
        });
    }
    let selection = active
        .data_endpoint
        .as_ref()
        .and_then(|endpoint| endpoint.callbacks.as_ref())
        .and_then(|callbacks| callbacks.team_publish(&request.authorized_operation))
        .ok_or_else(|| Failure(403, "workspace_publish_not_authorized".into()))?;
    match request.selection {
        ExportSelection::Describe => Ok(ExportResult::Description {
            details: upload_details(state)?,
        }),
        ExportSelection::Select { account_ref } => Ok(ExportResult::Selected {
            payload: publish(state, Ok(account_ref), Some(&selection))?,
        }),
    }
}
