use crate::{
    protocol::{endpoint, identifier, workspace_origin},
    rules::{Profile, Session},
    workspace::{Client, Failure, Host, failure, host, host_failure, versioned},
};
use emp_modules::{
    peer::{CancellationToken, PeerHandle},
    team_host::{
        CREDENTIALS_APPLY, CREDENTIALS_EXPORT, ClearSession, CommitReceipt, ExportRequest,
        ExportResult, ExportSelection, LoginState, ManagementClaim, NATIVE_SHARE, Operation,
        OperationClaim, ProfileUpdate, STATE_LOGIN, STATE_LOGOUT, STATE_SAVE, SaveState,
        SharedCredentialChange, SharedCredentialsChange, SharedService, VersionedProfile,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

fn invalid() -> Failure {
    failure(400, "invalid_workspace_request")
}

fn signed_out() -> Failure {
    failure(401, "workspace_login_required")
}

fn invalid_reply() -> Failure {
    failure(502, "invalid_workspace_reply")
}

fn session(view: &VersionedProfile) -> Result<Session, Failure> {
    let mut session = serde_json::from_value::<Option<Session>>(view.profile["session"].clone())
        .map_err(|_| invalid_reply())?
        .ok_or_else(signed_out)?;
    session.revision.clone_from(&view.revision);
    Ok(session)
}

fn session_status(mut session: Session) -> Value {
    session
        .identity
        .as_object_mut()
        .expect("validated identity")
        .remove("native_usage");
    json!({"joined":true,"base":session.base,"identity":session.identity})
}

fn budget_scope(session: &Session) -> Value {
    let identity = (
        &session.base,
        &session.identity["member"]["id"],
        &session.token,
    );
    let bytes = serde_json::to_vec(&identity).expect("serializable session");
    json!({"workspace":session.workspace(),"session":format!("{:x}", Sha256::digest(bytes))})
}

fn weekly_budget_body(session: &Session, mut body: Value) -> Result<Value, Failure> {
    if let Some(scope) = body.as_object_mut().and_then(|data| data.remove("scope"))
        && scope != budget_scope(session)
    {
        return Err(failure(409, "workspace_profile_revision_conflict"));
    }
    Ok(body)
}

impl Client {
    pub(super) fn status(&self, peer: &Host<'_>) -> Result<Value, Failure> {
        let profile = crate::workspace::profile(peer).map_err(host_failure)?;
        Ok(if let Some(session) = profile.session {
            session_status(session)
        } else {
            json!({"joined":false,"recovery_required":profile.recovery_required || !profile.imported.is_empty()})
        })
    }

    pub(super) fn notice_history(&self, peer: &Host<'_>) -> Value {
        versioned(peer)
            .ok()
            .and_then(|view| session(&view).ok())
            .map_or_else(
                || json!([]),
                |session| {
                    self.notices
                        .get()
                        .expect("activated notices")
                        .history(&session)
                },
            )
    }

    pub(super) fn command(
        &self,
        connection: &PeerHandle,
        command: &str,
        body: Value,
        authorized_operation: String,
    ) -> Result<Value, Failure> {
        let _command = self.commands.lock().expect("Team commands");
        let operation = Host::begin(
            connection,
            OperationClaim::Management(ManagementClaim {
                key: authorized_operation.clone(),
                command: command.into(),
            }),
        )
        .map_err(host_failure)?;
        let peer = &operation;
        let cancel = CancellationToken::default();
        if command == "discover" {
            return self.discover();
        }
        let view = versioned(peer).map_err(host_failure)?;
        if matches!(command, "join" | "login") {
            let base = body["base"].as_str().ok_or_else(invalid)?;
            if command == "join" {
                let origin = workspace_origin(base).map_err(|code| failure(400, code))?;
                return self.send(
                    &endpoint(origin, Operation::Join),
                    None,
                    Some(body),
                    &cancel,
                );
            }
            let name = body["name"].as_str().ok_or_else(invalid)?;
            let password = body["password"].as_str().ok_or_else(invalid)?;
            let origin = workspace_origin(base).map_err(|code| failure(400, code))?;
            let mut identity: Value = self.send(
                &endpoint(origin, Operation::Login),
                None,
                Some(json!({"name":name,"password":password,"device":view.device})),
                &cancel,
            )?;
            let token = identity
                .as_object_mut()
                .and_then(|value| value.remove("token"))
                .and_then(|token| token.as_str().map(str::to_owned))
                .ok_or_else(|| failure(503, "workspace_local_storage_unavailable"))?;
            validate_identity(&identity, None)?;
            let session = Session {
                base: base.into(),
                token,
                identity,
                revision: String::new(),
            };
            host::<Value>(
                peer,
                STATE_LOGIN,
                LoginState {
                    authorized_operation,
                    expected_revision: view.revision,
                    session: json!(session),
                },
            )
            .map_err(host_failure)?;
            self.ready.notify_one();
            return Ok(session_status(session));
        }
        let session = session(&view)?;
        let request =
            |operation, body| self.authenticated::<Value>(peer, &session, operation, body, &cancel);
        match command {
            "status" => {
                self.refresh_status(peer, &view)?;
                self.status(peer)
            }
            "logout" | "handover" => {
                if command == "handover" {
                    request(Operation::Handover, Some(body))?;
                }
                if let Err(error) = request(Operation::Logout, Some(json!({})))
                    && error.0 < 500
                    && error.0 != 401
                {
                    return Err(error);
                }
                let current = versioned(peer).map_err(host_failure)?;
                host::<Value>(
                    peer,
                    STATE_LOGOUT,
                    ClearSession {
                        authorized_operation: Some(authorized_operation),
                        expected_revision: current.revision,
                        token: session.token,
                    },
                )
                .map_err(host_failure)?;
                self.stop_discovery();
                self.status(peer)
            }
            "publish" => {
                if !body["provider"].is_null() && body["provider"] != NATIVE_SHARE {
                    return Err(failure(400, "workspace_only_native_subscription"));
                }
                let version = request(Operation::PublishVersion, None)?;
                let expected_version = version["version"].as_i64().ok_or_else(invalid)?;
                let account_ref = body
                    .get("account_id")
                    .map(|id| id.as_str().map(str::to_owned).ok_or_else(invalid))
                    .transpose()?;
                let ExportResult::Selected { payload } = host(
                    peer,
                    CREDENTIALS_EXPORT,
                    ExportRequest {
                        authorized_operation,
                        selection: ExportSelection::Select { account_ref },
                    },
                )
                .map_err(host_failure)?
                else {
                    return Err(invalid_reply());
                };
                request(
                    Operation::Publish,
                    Some(json!({
                        "source": NATIVE_SHARE, "expected_version": expected_version, "payload": payload,
                    })),
                )
            }
            "publish_source" => {
                if session.identity["member"]["publish"] != true {
                    return Err(failure(403, "workspace_permission_required"));
                }
                let ExportResult::Description { details } = host(
                    peer,
                    CREDENTIALS_EXPORT,
                    ExportRequest {
                        authorized_operation,
                        selection: ExportSelection::Describe,
                    },
                )
                .map_err(host_failure)?
                else {
                    return Err(invalid_reply());
                };
                Ok(details)
            }
            "sync" => self.sync(peer, &view, session, &cancel),
            "usage" => {
                self.ready.notify_one();
                let reply = if let Some(period) = body.get("period") {
                    request(Operation::UsageFiltered, Some(json!({"period":period})))?
                } else {
                    request(Operation::Usage, None)?
                };
                validate_usage(&reply)?;
                Ok(reply)
            }
            "issue_invite" => {
                let origin = workspace_origin(&session.base).map_err(|code| failure(400, code))?;
                let endpoint = endpoint(origin, Operation::IssueInvite);
                let reply =
                    self.send_authenticated(peer, &session, &endpoint, Some(json!({})), &cancel)?;
                if let Some(origin) = endpoint.announcement_origin {
                    let _ = self.announce(&origin, &reply);
                }
                Ok(reply)
            }
            "list_members" => {
                let mut reply = request(Operation::ListMembers, None)?;
                if !reply["members"].as_array().is_some_and(|members| {
                    members
                        .iter()
                        .all(|member| member["id"].as_str().is_some_and(identifier))
                }) {
                    return Err(invalid_reply());
                }
                reply["budget_scope"] = budget_scope(&session);
                Ok(reply)
            }
            "audit" => {
                let reply = request(Operation::Audit, Some(body))?;
                validate_audit(&reply)?;
                Ok(reply)
            }
            command => {
                let (operation, body) = match command {
                    "members" => (Operation::Members, Some(body)),
                    "member_access" => (Operation::MemberAccess, Some(body)),
                    "reject_member" => (Operation::RejectMember, Some(body)),
                    "remove_member" => (Operation::RemoveMember, Some(body)),
                    "budget" => (Operation::Budget, Some(body)),
                    "weekly_budget" => (
                        Operation::WeeklyBudget,
                        Some(weekly_budget_body(&session, body)?),
                    ),
                    "review_service" => (Operation::ReviewService, Some(body)),
                    "remove_service" => (Operation::RemoveService, Some(body)),
                    "member_tiers" => (Operation::MemberTiers, Some(body)),
                    "profile" => (Operation::Profile, Some(body)),
                    "profile_visibility" => (Operation::ProfileVisibility, Some(body)),
                    "subscription_reminder" => (Operation::SubscriptionReminder, Some(body)),
                    "profiles" => (Operation::Profiles, None),
                    "overview" => (Operation::Overview, None),
                    "backup" => (Operation::Backup, None),
                    "subscriptions" => (Operation::Subscriptions, None),
                    "shared_services" => (Operation::SharedServices, None),
                    "join_code" => (Operation::JoinCode, None),
                    _ => return Err(invalid()),
                };
                request(operation, body)
            }
        }
    }

    pub(super) fn refresh_status(
        &self,
        peer: &Host<'_>,
        view: &VersionedProfile,
    ) -> Result<(), Failure> {
        let session = session(view)?;
        let identity = self.remote_identity(peer, &session, &CancellationToken::default())?;
        self.save_identity(peer, view, session, identity)
    }

    fn remote_identity(
        &self,
        peer: &Host<'_>,
        session: &Session,
        cancel: &CancellationToken,
    ) -> Result<Value, Failure> {
        let identity: Value = self.authenticated(peer, session, Operation::Status, None, cancel)?;
        validate_identity(&identity, Some(&session.identity))?;
        Ok(identity)
    }

    fn save_identity(
        &self,
        peer: &Host<'_>,
        view: &VersionedProfile,
        mut session: Session,
        identity: Value,
    ) -> Result<(), Failure> {
        if session.identity == identity {
            return Ok(());
        }
        let mut profile = view.profile.clone();
        session.identity = identity;
        profile["session"] = json!(session);
        let result = host::<Value>(
            peer,
            STATE_SAVE,
            SaveState {
                expected_revision: view.revision.clone(),
                profile: profile.clone(),
            },
        );
        match result {
            Ok(_) => Ok(()),
            Err(error) if error.message == "workspace_shared_credentials_require_apply" => self
                .apply(peer, view, profile["session"].clone(), Vec::new(), false)
                .map(|_| ()),
            Err(error) => Err(host_failure(error)),
        }
    }

    fn apply(
        &self,
        peer: &Host<'_>,
        view: &VersionedProfile,
        session: Value,
        changes: Vec<SharedCredentialChange>,
        synchronize: bool,
    ) -> Result<CommitReceipt, Failure> {
        host(
            peer,
            CREDENTIALS_APPLY,
            SharedCredentialsChange {
                expected_config: view.config_revision.clone(),
                expected_profile: view.revision.clone(),
                profile_update: ProfileUpdate { session },
                changes,
                synchronize,
            },
        )
        .map_err(host_failure)
    }

    fn sync(
        &self,
        peer: &Host<'_>,
        view: &VersionedProfile,
        mut session: Session,
        cancel: &CancellationToken,
    ) -> Result<Value, Failure> {
        let identity = self.remote_identity(peer, &session, cancel)?;
        if identity["member"]["sync"] != true {
            self.save_identity(peer, view, session, identity)?;
            return Err(failure(403, "workspace_permission_required"));
        }
        session.identity = identity;
        let snapshot: Value =
            self.authenticated(peer, &session, Operation::Shares, None, cancel)?;
        if snapshot["workspace_id"] != session.workspace() {
            return Err(failure(409, "workspace_identity_changed"));
        }
        let shares: Vec<SharedService> =
            serde_json::from_value(snapshot["shares"].clone()).map_err(|_| invalid_reply())?;
        if shares.iter().any(|share| !identifier(&share.id)) {
            return Err(failure(502, "invalid_workspace_share"));
        }
        let profile: Profile =
            serde_json::from_value(view.profile.clone()).map_err(|_| invalid_reply())?;
        let available = shares
            .iter()
            .map(|share| share.id.as_str())
            .collect::<BTreeSet<_>>();
        let mut changes = profile
            .imported
            .values()
            .filter(|entry| {
                entry.workspace == session.workspace()
                    && entry.available
                    && !available.contains(entry.share.as_str())
            })
            .map(|entry| SharedCredentialChange::Revoke {
                share_ref: entry.share.clone(),
            })
            .collect::<Vec<_>>();
        let count = shares.len();
        changes.extend(
            shares
                .into_iter()
                .map(|share| SharedCredentialChange::Upsert {
                    share_ref: share.id,
                    version: share.version,
                    owner: share.owner,
                    payload: share.payload,
                }),
        );
        let receipt = self.apply(peer, view, json!(session), changes, true)?;
        let sync = receipt.sync.ok_or_else(invalid_reply)?;
        Ok(json!({
            "synced":sync.installed,
            "unchanged": count - sync.installed - sync.skipped_native,
            "skipped_native": sync.skipped_native,
        }))
    }
}

fn validate_identity(identity: &Value, previous: Option<&Value>) -> Result<(), Failure> {
    let ids = |value: &Value| {
        [
            value["workspace"]["id"].clone(),
            value["member"]["id"].clone(),
        ]
    };
    let received = ids(identity);
    if let Some(previous) = previous {
        if received != ids(previous) {
            return Err(signed_out());
        }
    } else if !received
        .iter()
        .all(|id| id.as_str().is_some_and(identifier))
    {
        return Err(failure(502, "invalid_workspace_identity"));
    }
    Ok(())
}

fn validate_usage(reply: &Value) -> Result<(), Failure> {
    reply["rows"]
        .as_array()
        .is_some_and(|rows| {
            rows.iter().all(|row| {
                row["member"].as_str().is_some_and(identifier)
                    && row["requests"].as_u64().is_some()
                    && row["unknown_cost_requests"].as_u64().is_some()
                    && row["models"].as_array().is_some_and(|models| {
                        models.iter().all(|model| {
                            model["model"].is_string()
                                && model["unknown_cost_requests"].as_u64().is_some()
                        })
                    })
            })
        })
        .then_some(())
        .ok_or_else(invalid_reply)
}

fn validate_audit(reply: &Value) -> Result<(), Failure> {
    ((reply["before"].is_null() || reply["before"].as_u64().is_some())
        && reply["entries"].as_array().is_some_and(|entries| {
            entries.iter().all(|entry| {
                entry["at"].as_i64().is_some()
                    && ["actor", "actor_login", "kind"]
                        .iter()
                        .all(|key| entry[*key].is_string())
                    && ["target", "target_login"]
                        .iter()
                        .all(|key| entry[*key].is_null() || entry[*key].is_string())
                    && entry["details"].is_object()
            })
        }))
    .then_some(())
    .ok_or_else(invalid_reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekly_budget_rejects_a_different_workspace_or_login() {
        let session = |workspace: &str, member: &str, token: &str| Session {
            base: "https://workspace.example".into(),
            token: token.into(),
            identity: json!({"workspace":{"id":workspace},"member":{"id":member}}),
            revision: String::new(),
        };
        let first = session("workspace-a", "manager", "original");
        let change = json!({"action":"mode","mode":"weekly_usd","scope":budget_scope(&first)});
        assert_eq!(
            weekly_budget_body(&first, change.clone()),
            Ok(json!({"action":"mode","mode":"weekly_usd"}))
        );
        for current in [
            session("workspace-b", "manager", "original"),
            session("workspace-a", "other", "original"),
            session("workspace-a", "manager", "new-login"),
        ] {
            assert_eq!(
                weekly_budget_body(&current, change.clone()),
                Err(failure(409, "workspace_profile_revision_conflict"))
            );
        }
    }
}
