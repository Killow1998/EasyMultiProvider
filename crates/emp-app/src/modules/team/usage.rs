use super::{Failure, Profile, Result, Store, valid_identifier};
use crate::app::ServerState;
use emp_modules::team_hooks::UsageAttachment;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub(super) struct DeferredNative {
    account: String,
    share: String,
    scope: String,
}

fn held_scope(scope: &str, account: &str, share: &str) -> String {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &(scope, account, share)).expect("team usage identity");
    format!("held:{:x}", hash.finalize())
}

impl Store {
    pub(in crate::modules) fn report_scopes(&self, scope: String) -> Result<Vec<String>> {
        let session = self.session.as_ref().ok_or_else(Failure::signed_out)?;
        if session.scope(&self.device) != scope {
            return Err(Failure(403, "workspace_usage_scope_forbidden".into()));
        }
        let mut scopes = vec![scope];
        if session.identity["member"]["sync"] == true
            && let Some(grants) = session.identity["native_usage"].as_array()
        {
            for grant in grants {
                if let Some(account) = grant["account_identity"].as_str()
                    && let Some(share) = grant["share"].as_str().filter(|id| valid_identifier(id))
                {
                    scopes.push(held_scope(&scopes[0], account, share));
                }
            }
        }
        Ok(scopes)
    }

    pub(in crate::modules) fn expire_login(&mut self, state: &ServerState) {
        let native =
            crate::services::accounts::native_auth_document(&state.backend.codex.auth_path);
        self.deferred_native = native.and_then(|auth| {
            let account = emp_state::accounts::account_auth_identity(&auth);
            let (session, share) = self.native_usage_grant(&account)?;
            Some(DeferredNative {
                scope: held_scope(&session.scope(&self.device), &account, share),
                share: share.to_owned(),
                account,
            })
        });
        self.session = None;
        self.sign_in_required = true;
    }

    pub(in crate::modules) fn start_login(&mut self, session: super::Session) {
        self.deferred_native = None;
        self.session = Some(session);
        self.sign_in_required = false;
        self.recovery_required = false;
    }
}

impl Profile {
    pub(in crate::modules) fn deferred_usage(&self, identity: &str) -> Option<UsageAttachment> {
        let store = self.store.lock().ok()?;
        let store = store.as_ref()?;
        let pending = store.deferred_native.as_ref()?;
        (store.sign_in_required && store.session.is_none() && identity == pending.account).then(
            || UsageAttachment {
                scope: pending.scope.clone(),
                share: pending.share.clone(),
            },
        )
    }

    pub(in crate::modules) fn notify_expiry(&self, state: &ServerState) {
        let english = state
            .backend
            .configuration
            .read()
            .is_ok_and(|config| config["language"] == "en");
        let (title, message) = if english {
            (
                "EMP · Team Workspace",
                "Sign in again on this device to resume team subscriptions and usage reporting.",
            )
        } else {
            (
                "EMP · 团队空间",
                "请在这台设备上重新登录团队空间，恢复共享订阅和用量上报。",
            )
        };
        self.desktop_notices.display(title.into(), message.into());
    }
}
