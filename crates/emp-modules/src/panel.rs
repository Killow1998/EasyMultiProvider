use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Panel {
    #[serde(rename = "type")]
    pub kind: PanelKind,
    pub id: String,
    pub entry: String,
    pub revision: String,
    pub format: PanelFormat,
    pub uses: PanelUses,
    pub requests: Vec<PanelRequest>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelKind {
    Panel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelFormat {
    Esm,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PanelUses {
    pub settings: bool,
    pub toolbar: Option<ToolbarSlot>,
    pub catalog_edit: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolbarSlot {
    Workspace,
    ModelRoutes,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum PanelRequest {
    #[serde(rename = "management.read")]
    ManagementRead { operation: String },
    #[serde(rename = "management.write")]
    ManagementWrite { operation: String },
    #[serde(rename = "settings.read")]
    SettingsRead,
    #[serde(rename = "settings.write")]
    SettingsWrite,
    #[serde(rename = "navigation.open")]
    NavigationOpen,
    #[serde(rename = "notification.show")]
    NotificationShow,
    #[serde(rename = "notification.withdraw")]
    NotificationWithdraw,
    #[serde(rename = "notification.remember")]
    NotificationRemember,
    #[serde(rename = "presentation.update")]
    PresentationUpdate,
}

impl Panel {
    pub fn settings(entry: &str, revision: &str, requests: Vec<PanelRequest>) -> Self {
        Self {
            kind: PanelKind::Panel,
            id: "settings".into(),
            entry: entry.into(),
            revision: revision.into(),
            format: PanelFormat::Esm,
            uses: PanelUses {
                settings: true,
                ..PanelUses::default()
            },
            requests,
        }
    }

    pub(crate) fn valid(&self) -> bool {
        let uses = self.uses;
        super::valid_route_id(&self.id)
            && (!uses.settings || self.id == "settings")
            && (uses.settings || uses.toolbar.is_some() || uses.catalog_edit)
            && self.requests.iter().all(|request| match request {
                PanelRequest::ManagementRead { .. } | PanelRequest::ManagementWrite { .. } => {
                    request.route().is_some()
                }
                _ => true,
            })
    }
}

impl PanelRequest {
    pub fn descriptor(&self) -> Value {
        let mut descriptor = serde_json::to_value(self).expect("panel request");
        if let Some((method, path)) = self.route() {
            descriptor["method"] = json!(method);
            descriptor["path"] = json!(path);
            if matches!(
                path.as_str(),
                "/api/team/sync" | "/api/team/logout" | "/api/team/handover"
            ) {
                descriptor["refresh_accounts"] = json!(true);
            }
        }
        descriptor
    }

    fn route(&self) -> Option<(&'static str, String)> {
        let (operation, method) = match self {
            Self::ManagementRead { operation } => (
                operation.as_str(),
                match operation.as_str() {
                    "team.status"
                    | "team.notices"
                    | "gateway.connection"
                    | "gateway.clients"
                    | "gateway.usage"
                    | "decision.connection" => "GET",
                    "team.overview"
                    | "team.refresh_status"
                    | "team.usage"
                    | "team.backup"
                    | "team.list_members"
                    | "team.profiles"
                    | "team.profile"
                    | "team.subscriptions"
                    | "team.audit"
                    | "team.shared_services"
                    | "team.discover"
                    | "team.publish_source"
                    | "team.join_code"
                    | "decision.models" => "POST",
                    _ => return None,
                },
            ),
            Self::ManagementWrite { operation } => (
                operation.as_str(),
                match operation.as_str() {
                    "team.login"
                    | "team.logout"
                    | "team.join"
                    | "team.profile_visibility"
                    | "team.members"
                    | "team.subscription_reminder"
                    | "team.member_access"
                    | "team.member_tiers"
                    | "team.remove_member"
                    | "team.reject_member"
                    | "team.budget"
                    | "team.weekly_budget"
                    | "team.handover"
                    | "team.publish"
                    | "team.sync"
                    | "team.issue_invite"
                    | "team.review_service"
                    | "team.remove_service"
                    | "gateway.create_client"
                    | "gateway.rotate_client" => "POST",
                    "gateway.revoke_client" => "DELETE",
                    _ => return None,
                },
            ),
            _ => return None,
        };
        let path = match operation {
            "team.refresh_status" => "/api/team/status".into(),
            "gateway.connection" => "/api/gateway".into(),
            "gateway.create_client" | "gateway.rotate_client" | "gateway.revoke_client" => {
                "/api/gateway/clients".into()
            }
            _ => format!(
                "/api/{}",
                operation
                    .replace("decision.", "decisions.")
                    .replace('.', "/")
            ),
        };
        Some((method, path))
    }
}
