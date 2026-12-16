use super::{Failure, Imported, Result, Session, owns_credential, stored_auth};
use crate::app::ServerState;
use emp_modules::team_host::{SharedService, SubscriptionSnapshot};
use serde_json::{Value, json};
use std::path::PathBuf;

mod upload;
pub(in crate::modules) use upload::{PublishSelection, export};

pub(in crate::modules) fn subscription(auth: &Value) -> Option<SubscriptionSnapshot> {
    let headers = emp_codex::account_auth_headers(auth)?;
    let access_token = headers.get("Authorization")?.strip_prefix("Bearer ")?;
    let claims = emp_state::accounts::local_token_claims(access_token)?;
    let account_id = headers.get("chatgpt-account-id")?;
    let tokens = auth.get("tokens").unwrap_or(auth);
    Some(SubscriptionSnapshot {
        access_token: access_token.to_owned(),
        id_token: tokens["id_token"].as_str().map(str::to_owned),
        account_id: account_id.to_owned(),
        expires_at: claims["exp"].as_i64()?,
        plan: claims["https://api.openai.com/auth"]["chatgpt_plan_type"]
            .as_str()
            .and_then(plan),
    })
}

fn plan(value: &str) -> Option<String> {
    let key = value.to_ascii_lowercase().replace([' ', '-', '_'], "");
    let plan = match key.as_str() {
        "prolite" | "litepro" => "prolite",
        "promax" => "promax",
        "team" | "enterprise" | "edu" | "business" => "business",
        "free" | "go" | "plus" | "pro" => key.as_str(),
        _ => return None,
    };
    Some(plan.to_owned())
}

pub(in crate::modules) fn imported(workspace: &str, share: &SharedService) -> Result<Imported> {
    let auth = share
        .payload
        .subscription
        .as_ref()
        .ok_or_else(|| Failure(502, "invalid_workspace_share".into()))?;
    Ok(Imported {
        workspace: workspace.to_owned(),
        share: share.id.clone(),
        version: share.version,
        available: true,
        expired: false,
        local_account: None,
        expires_at: Some(auth.expires_at),
        account_identity: Some(emp_state::accounts::account_auth_identity(
            &auth.auth_document(),
        )),
    })
}

pub(super) fn check_share(
    record: Option<&Imported>,
    workspace: &str,
    share: &str,
    version: Option<i64>,
) -> Result<()> {
    if let Some(record) = record {
        if record.workspace != workspace || record.share != share {
            return Err(Failure(409, "workspace_share_collision".into()));
        }
        if version.is_some_and(|version| record.version > version) {
            return Err(Failure(409, "workspace_share_version_conflict".into()));
        }
    }
    Ok(())
}

pub(super) fn matches_snapshot(
    state: &ServerState,
    config: &Value,
    account: &Value,
    id: &str,
    document: &Value,
) -> bool {
    let settings = &state.backend.configuration;
    let Ok(path) = emp_state::account_auth_path(config, id, &settings.config_path) else {
        return false;
    };
    owns_credential(account, &path)
        && settings
            .vault
            .read_encrypted_json(&path)
            .is_ok_and(|stored| stored == *document)
}

pub(in crate::modules) fn stage(
    state: &ServerState,
    updated: &mut Value,
    session: &Session,
    retained_id: Option<&str>,
    existing: Option<&Imported>,
    share: &SharedService,
    credentials: &mut Vec<(PathBuf, Value)>,
) -> Result<bool> {
    let auth = share
        .payload
        .subscription
        .as_ref()
        .expect("subscription share");
    let document = auth.auth_document();
    if subscription(&document).is_none_or(|snapshot| snapshot.expires_at != auth.expires_at)
        || auth.expires_at <= crate::util::system_now() as i64
    {
        return Err(Failure(502, "invalid_workspace_share".into()));
    }
    let generated = format!("team-{}", share.id);
    let local_id = retained_id.unwrap_or(&generated);
    let path =
        emp_state::account_auth_path(updated, local_id, &state.backend.configuration.config_path)
            .map_err(|_| Failure::unavailable())?;
    let accounts = updated["accounts"].as_array().expect("normalized accounts");
    let index = accounts
        .iter()
        .position(|account| account["id"] == local_id);
    if updated["providers"]
        .as_array()
        .expect("normalized providers")
        .iter()
        .any(|provider| provider["id"] == local_id)
        || index.is_some_and(|index| {
            let account = &accounts[index];
            if account["workspace_shared"] == true || retained_id.is_none() {
                !owns_credential(account, &path)
            } else {
                account["auth_file"].as_str().is_some_and(|configured| {
                    !configured.is_empty() && std::path::Path::new(configured) != path
                }) || (account["auth_file"] == "" && path.symlink_metadata().is_ok())
            }
        })
        || (index.is_none() && path.symlink_metadata().is_ok())
    {
        return Err(Failure(409, "workspace_share_collision".into()));
    }
    let label = share.owner.as_deref().unwrap_or("Native");
    let old_default = format!(
        "{label} ({})",
        session.identity["workspace"]["name"]
            .as_str()
            .unwrap_or("Team")
    )
    .replace(['/', '\\'], " ")
    .chars()
    .take(54)
    .collect::<String>();
    let renamed = retained_id.is_none()
        && index.is_none_or(|index| {
            let name = accounts[index]["name"].as_str().expect("normalized name");
            name == old_default
                || name
                    .strip_prefix(&old_default)
                    .and_then(|suffix| suffix.strip_prefix(' '))
                    .is_some_and(|suffix| suffix.parse::<u32>().is_ok())
        });
    let new_name = renamed.then(|| {
        let preferred = label.replace(['/', '\\'], " ");
        let preferred = preferred.trim();
        let preferred = if preferred.is_empty() {
            "Codex"
        } else {
            preferred
        };
        emp_state::config::available_service_name(updated, preferred, Some(local_id))
    });
    check_share(
        existing,
        session.workspace(),
        &share.id,
        Some(share.version),
    )?;
    if existing.is_some_and(|record| record.version == share.version)
        && index.is_some_and(|index| accounts[index]["credential_status"] != "invalid")
        && state
            .backend
            .configuration
            .vault
            .read_encrypted_json(&path)
            .is_ok_and(|auth| auth == document)
    {
        if let (Some(index), Some(name)) = (index, new_name) {
            updated["accounts"][index]["name"] = json!(name);
        }
        return Ok(false);
    }
    if let Some(index) = index.filter(|_| retained_id.is_some()) {
        let account = &mut updated["accounts"][index];
        if account["workspace_shared"] != true
            && account["credential_status"] != "invalid"
            && stored_auth(&state.backend.configuration.vault, account)
                .and_then(|old| subscription(&old))
                .is_some_and(|old| old.expires_at >= auth.expires_at)
        {
            return Ok(false);
        }
        account["retained_identity"] = json!(emp_state::accounts::account_auth_identity(&document));
        account
            .as_object_mut()
            .expect("account")
            .remove("credential_source");
    }
    let accounts = updated["accounts"]
        .as_array_mut()
        .expect("normalized accounts");
    if let Some(index) = index {
        if let Some(name) = new_name {
            accounts[index]["name"] = json!(name);
        }
        accounts[index]["credential_status"] = json!("unknown");
        accounts[index]["auth_file"] = json!(path);
        accounts[index]["workspace_shared"] = json!(true);
    } else {
        let name = new_name.expect("name for new team subscription");
        accounts.push(json!({"id":local_id,"prefix":local_id,"name":name,"auth_file":path,"workspace_shared":true}));
    }
    credentials.push((path, document));
    Ok(true)
}
