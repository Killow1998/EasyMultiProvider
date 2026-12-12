use super::{Imported, Profile, Result, Session, Store};
use crate::app::ServerState;
use serde_json::Value;

#[derive(Debug, Clone, Copy)]
pub(crate) enum RequestDenied {
    ModuleUnavailable,
    ShareUnavailable,
    Fast,
    Ultrafast,
    DailyBudgetReached,
    WeeklyBudgetReached,
    BudgetUnavailable,
    Deadline,
}

impl RequestDenied {
    pub(crate) fn public_error(
        self,
        state: &ServerState,
    ) -> emp_router::native_http::NativeHttpError {
        let (status, code, chinese, english) = match self {
            Self::ModuleUnavailable => (
                503,
                "module_unavailable",
                "This EMP module is not active",
                "This EMP module is not active",
            ),
            Self::Deadline => {
                return emp_router::native_http::NativeHttpError::router(
                    504,
                    "upstream request timed out",
                );
            }
            Self::ShareUnavailable => (
                403,
                "workspace_permission_required",
                "此团队订阅目前未向你开放。",
                "This team subscription is not available to your account.",
            ),
            Self::Fast => (
                403,
                "workspace_fast_forbidden",
                "团队管理员尚未授予你 Fast（快速模式）权限。",
                "Your team administrator has not enabled Fast for you.",
            ),
            Self::Ultrafast => (
                403,
                "workspace_ultrafast_forbidden",
                "团队管理员尚未授予你 Ultrafast（极速模式）权限。",
                "Your team administrator has not enabled Ultrafast for you.",
            ),
            Self::DailyBudgetReached => (
                403,
                "workspace_budget_reached",
                "你已达到团队每日 USD 上限，团队调用已暂停。",
                "You have reached your daily team USD limit. Team requests are paused.",
            ),
            Self::WeeklyBudgetReached => (
                403,
                "workspace_budget_reached",
                "你已达到团队每周 USD 上限，团队调用已暂停。",
                "You have reached your weekly team USD limit. Team requests are paused.",
            ),
            Self::BudgetUnavailable => (
                503,
                "workspace_budget_unavailable",
                "暂时无法向团队 VPS 核对预算，团队调用已暂停。",
                "EMP could not confirm your budget with the team VPS. Team requests are paused.",
            ),
        };
        let english_ui = state
            .backend
            .configuration
            .read()
            .is_ok_and(|config| config["language"] == "en");
        let mut error = emp_router::native_http::NativeHttpError::router(
            status,
            if english_ui { english } else { chinese },
        );
        error.body["error"]["code"] = code.into();
        error
    }
}

impl Session {
    pub(in crate::modules) fn can_sync(&self, record: &Imported) -> bool {
        self.workspace() == record.workspace && self.identity["member"]["sync"] == true
    }
}

impl Store {
    pub(in crate::modules) fn grant(&self, id: &str) -> Option<&Imported> {
        self.imported.get(id).or_else(|| {
            self.imported
                .values()
                .filter(|record| record.local_account.as_deref() == Some(id))
                .max_by_key(|record| {
                    let current = self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.workspace() == record.workspace);
                    (current, record.usable(), record.expires_at)
                })
        })
    }

    pub(in crate::modules) fn native_usage_grant(
        &self,
        identity: &str,
    ) -> Option<(&Session, &str)> {
        let session = self
            .session
            .as_ref()
            .filter(|session| session.identity["member"]["sync"] == true)?;
        let share = match session.identity["native_usage"].as_array() {
            Some(grants) => grants.iter().find_map(|grant| {
                let share = grant["share"]
                    .as_str()
                    .filter(|id| super::valid_identifier(id))?;
                (grant["account_identity"] == identity).then_some(share)
            }),
            None => self
                .imported
                .values()
                .find(|source| {
                    source.usable()
                        && session.workspace() == source.workspace
                        && source.account_identity.as_deref() == Some(identity)
                })
                .map(|source| source.share.as_str()),
        }?;
        Some((session, share))
    }
}

impl Profile {
    pub(in crate::modules) fn check_route(
        &self,
        provider: &str,
        active: bool,
        tier: Option<&str>,
    ) -> std::result::Result<(), RequestDenied> {
        self.check_service(provider, false, active, tier)
    }

    pub(in crate::modules) fn check_service(
        &self,
        provider: &str,
        shared: bool,
        active: bool,
        tier: Option<&str>,
    ) -> std::result::Result<(), RequestDenied> {
        let store = self
            .store
            .lock()
            .map_err(|_| RequestDenied::ShareUnavailable)?;
        let Some((store, record)) = store
            .as_ref()
            .and_then(|store| store.grant(provider).map(|record| (store, record)))
        else {
            return if shared || self.recovery_share(store.as_ref(), provider) {
                Err(RequestDenied::ShareUnavailable)
            } else {
                Ok(())
            };
        };
        if record.expires_at.is_none() {
            return Err(RequestDenied::ShareUnavailable);
        }
        let session = store
            .session
            .as_ref()
            .filter(|session| active && record.usable() && session.can_sync(record))
            .ok_or(RequestDenied::ShareUnavailable)?;
        check_tier(&session.identity["member"], tier)
    }

    pub(in crate::modules) fn unavailable_providers<'a>(
        &self,
        active: bool,
        config: &'a Value,
    ) -> Vec<&'a str> {
        ["accounts", "providers"]
            .into_iter()
            .flat_map(|kind| config[kind].as_array().expect("normalized services"))
            .filter_map(|entry| {
                let id = entry["id"].as_str()?;
                self.check_service(id, entry["workspace_shared"] == true, active, None)
                    .is_err()
                    .then_some(id)
            })
            .collect()
    }

    pub(in crate::modules) fn has_native_usage_grant(&self, identity: &str) -> bool {
        self.store.lock().is_ok_and(|store| {
            store
                .as_ref()
                .is_some_and(|store| store.native_usage_grant(identity).is_some())
        })
    }

    pub(in crate::modules) fn exclude_shared_migration_providers(
        &self,
        config: &mut Value,
    ) -> Result<()> {
        let store = self.snapshot()?;
        let shared = |id: &str| {
            store
                .imported
                .get(id)
                .is_some_and(|record| record.expires_at.is_none())
        };
        config["providers"]
            .as_array_mut()
            .expect("normalized providers")
            .retain(|provider| !provider["id"].as_str().is_some_and(shared));
        config["models"]
            .as_array_mut()
            .expect("normalized models")
            .retain(|model| !model["provider"].as_str().is_some_and(shared));
        config["model_groups"]
            .as_array_mut()
            .expect("normalized model groups")
            .retain(|group| {
                !group["sources"]
                    .as_array()
                    .expect("normalized sources")
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|source| source.split_once('/'))
                    .any(|(provider, _)| shared(provider))
            });
        Ok(())
    }
}

pub(in crate::modules) fn check_tier(
    member: &Value,
    tier: Option<&str>,
) -> std::result::Result<(), RequestDenied> {
    match tier {
        Some("ultrafast") if member["ultrafast"] != true => Err(RequestDenied::Ultrafast),
        Some("priority" | "fast") if member["fast"] != true => Err(RequestDenied::Fast),
        _ => Ok(()),
    }
}
