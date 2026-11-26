use crate::rules::{Denied, Profile, Session, administrator};
use emp_modules::{
    peer::{CancellationToken, ErrorCode, PeerHandle, ResponseError},
    team_host::{
        AckUsage, PendingBatch, PendingUsage, STATE_READ, USAGE_ACK, USAGE_PENDING,
        VersionedProfile,
    },
};
use emp_transport::{HttpClient, HttpClientPolicy, HttpMethod, ProxyPolicy, TimeoutPolicy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io, sync::Mutex, time::Duration};

const IO_TIMEOUT: Duration = Duration::from_secs(20);
// One batch + budget-status fits; a longer backlog drains across checks (acked batches stay acked) and fails closed meanwhile.
const _: () =
    assert!(2 * IO_TIMEOUT.as_secs() < emp_modules::manifest::CHECK_ACCESS_CEILING.as_secs());
const HOST_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Client {
    transport: HttpClient,
    runtime: tokio::runtime::Runtime,
    reports: Mutex<()>,
}

pub(super) fn profile(peer: &PeerHandle) -> Result<Profile, ResponseError> {
    let raw: VersionedProfile = host(peer, STATE_READ, ())?;
    let mut profile: Profile = crate::decode(raw.profile)?;
    profile.device = raw.device;
    profile.scope_ref = raw.scope_ref;
    profile.recovery_required = raw.recovery_required;
    Ok(profile)
}

fn host<T: DeserializeOwned>(
    peer: &PeerHandle,
    method: &str,
    params: impl Serialize,
) -> Result<T, ResponseError> {
    let reply = peer
        .call(method, json!(params), HOST_TIMEOUT)
        .map_err(|error| crate::error(ErrorCode::InternalError, error))?;
    crate::decode(reply)
}

#[derive(Deserialize)]
struct Budgets {
    #[serde(flatten)]
    daily: Budget,
    weekly: Option<Budget>,
}

#[derive(Deserialize)]
struct Budget {
    #[serde(rename = "day")]
    _day: i64,
    used: Option<i64>,
    limit: Option<i64>,
    #[serde(default)]
    kind: BudgetKind,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BudgetKind {
    #[default]
    DailyUsd,
    WeeklyUsd,
}

impl Budgets {
    fn enforce(self) -> Result<(), Denied> {
        let active = self.weekly.unwrap_or(self.daily);
        if active
            .limit
            .is_some_and(|limit| active.used.unwrap_or(0) >= limit)
        {
            return Err(match active.kind {
                BudgetKind::DailyUsd => Denied::DailyBudgetReached,
                BudgetKind::WeeklyUsd => Denied::WeeklyBudgetReached,
            });
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct ReportReceipt {
    inserted: usize,
    #[serde(rename = "budget")]
    _budget: Budgets,
}

impl Client {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self {
            transport: HttpClient::new(HttpClientPolicy::new(
                ProxyPolicy::dynamic_environment(),
                TimeoutPolicy::default(),
            ))
            .map_err(io::Error::other)?,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?,
            reports: Mutex::default(),
        })
    }

    pub(super) fn budget(
        &self,
        peer: &PeerHandle,
        session: &Session,
        scope: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), Denied> {
        let scope = scope.ok_or(Denied::BudgetUnavailable)?;
        let reports = self.reports.lock().expect("serialize Team reports");
        while !cancel.is_cancelled() {
            let PendingBatch { events } = host(
                peer,
                USAGE_PENDING,
                PendingUsage {
                    scope_ref: scope.into(),
                },
            )
            .map_err(|_| Denied::BudgetUnavailable)?;
            if events.is_empty() {
                break;
            }
            let receipt: ReportReceipt = self
                .send(session, "report", Some(json!({"events":events})), cancel)
                .map_err(budget_failure)?;
            if receipt.inserted > events.len() {
                return Err(Denied::BudgetUnavailable);
            }
            let event_ids = events
                .iter()
                .map(|event| {
                    event["id"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or(Denied::BudgetUnavailable)
                })
                .collect::<Result<_, _>>()?;
            host::<Value>(
                peer,
                USAGE_ACK,
                AckUsage {
                    scope_ref: scope.into(),
                    event_ids,
                },
            )
            .map_err(|_| Denied::BudgetUnavailable)?;
        }
        drop(reports);
        self.send::<Budgets>(session, "budget-status", None, cancel)
            .map_err(budget_failure)?
            .enforce()
    }

    pub(super) fn reset(
        &self,
        session: &Session,
        id: &str,
        profile: &Profile,
        cancel: &CancellationToken,
    ) -> Result<(), Denied> {
        let record = &profile.imported[id];
        let reply: Value = self
            .send(
                session,
                "reset-authority",
                Some(json!({"share": record.share, "version": record.version})),
                cancel,
            )
            .map_err(|_| Denied::ShareUnavailable)?;
        if reply["workspace"] != record.workspace {
            return Err(Denied::ShareUnavailable);
        }
        Ok(())
    }

    pub(super) fn migration(
        &self,
        session: &Session,
        cancel: &CancellationToken,
    ) -> Result<(), Denied> {
        let identity: Value = self
            .send(session, "status", None, cancel)
            .map_err(|(status, code)| Denied::MigrationUnavailable(status, code))?;
        if identity["workspace"]["id"] != session.identity["workspace"]["id"]
            || identity["member"]["id"] != session.identity["member"]["id"]
        {
            return Err(Denied::MigrationUnavailable(
                401,
                "workspace_login_required".into(),
            ));
        }
        administrator(&identity)
            .then_some(())
            .ok_or(Denied::MigrationRequired)
    }

    fn send<T: DeserializeOwned>(
        &self,
        session: &Session,
        path: &str,
        body: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<T, (u16, String)> {
        if cancel.is_cancelled() {
            return Err(failure(503, "workspace_timeout"));
        }
        let base = if session.base.contains("://") {
            session.base.clone()
        } else {
            format!("https://{}", session.base)
        };
        let mut url = url::Url::parse(&base).map_err(|_| failure(400, "invalid_team_url"))?;
        if (url.scheme() != "https"
            && !(url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))))
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err(failure(400, "invalid_team_url"));
        }
        url.set_path(&format!("/workspace/v1/{path}"));
        let mut headers = BTreeMap::from([
            ("Accept".into(), "application/json".into()),
            ("Authorization".into(), format!("Bearer {}", session.token)),
        ]);
        let method = if body.is_some() {
            headers.insert("Content-Type".into(), "application/json".into());
            HttpMethod::Post
        } else {
            HttpMethod::Get
        };
        let cancelled = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = std::sync::Arc::clone(&cancelled);
        cancel.on_cancel(move || signal.notify_one());
        let (status, bytes) = self.runtime.block_on(async {
            let request = tokio::time::timeout(IO_TIMEOUT, async {
                let body = body.map(|value| serde_json::to_vec(&value).expect("workspace request"));
                let response = self
                    .transport
                    .open(method, url.as_str(), headers, body, false)
                    .await?;
                let status = response.status();
                response
                    .read_limited(16 * 1024 * 1024)
                    .await
                    .map(|bytes| (status, bytes))
            });
            tokio::select! {
                biased;
                () = cancelled.notified() => Err(failure(503, "workspace_timeout")),
                result = request => result
                    .map_err(|_| failure(503, "workspace_timeout"))?
                    .map_err(|_| failure(503, "workspace_connection_failed")),
            }
        })?;
        if !(200..300).contains(&status) {
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| failure(502, "invalid_workspace_reply"))?;
            return Err(failure(
                status,
                value["error"]["code"]
                    .as_str()
                    .unwrap_or("workspace_rejected_request"),
            ));
        }
        serde_json::from_slice(&bytes).map_err(|_| failure(502, "invalid_workspace_reply"))
    }
}

fn failure(status: u16, code: &str) -> (u16, String) {
    (status, code.into())
}

fn budget_failure((status, _): (u16, String)) -> Denied {
    match status {
        401 | 403 => Denied::ShareUnavailable,
        _ => Denied::BudgetUnavailable,
    }
}

#[cfg(test)]
mod tests;
