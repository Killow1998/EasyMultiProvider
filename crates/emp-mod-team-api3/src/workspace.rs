use crate::rules::{Denied, Imported, Profile, Session, administrator};
use crate::{notices::Notices, protocol};
use emp_modules::{
    peer::{CallError, CancellationToken, ErrorCode, PeerHandle, ResponseError},
    team_host::{
        AckUsage, BEGIN_OPERATION, BudgetKind, BudgetStatuses, COMPLETE_OPERATION,
        CREDENTIALS_APPLY, CallbackScope, ClearSession, DISPLAY_NOTICE, END_OPERATION, Endpoint,
        LeasedCall, Method, Operation, OperationClaim, PendingBatch, PendingUsage, STATE_CLEAR,
        STATE_LOGIN, STATE_LOGOUT, STATE_READ, STATE_SAVE, USAGE_ACK, USAGE_PENDING, USAGE_TAIL,
        VersionedProfile, management_result_limit,
    },
};
use emp_transport::{HttpClient, HttpClientPolicy, HttpMethod, ProxyPolicy, TimeoutPolicy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Condvar, Mutex, RwLock, RwLockReadGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const IO_TIMEOUT: Duration = Duration::from_secs(20);
const _: () = assert!(IO_TIMEOUT.as_secs() < emp_modules::manifest::CHECK_ACCESS_CEILING.as_secs());
const HOST_READ_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Client {
    pub(super) activity: emp_modules::team_host::SessionActivity,
    transport: HttpClient,
    pub(super) runtime: tokio::runtime::Runtime,
    reports: Reports,
    pub(super) commands: Mutex<()>,
    pub(super) announcement: Mutex<Option<tokio::task::AbortHandle>>,
    notices: std::sync::OnceLock<Notices>,
    active: AtomicBool,
    operations: RwLock<()>,
    pub(super) ready: tokio::sync::Notify,
}

#[derive(Default)]
struct Reports {
    state: Mutex<ReportState>,
    changed: Condvar,
}

impl Reports {
    #[cfg(not(test))]
    fn lock_for_check(&self) -> std::sync::MutexGuard<'_, ReportState> {
        self.state.lock().expect("Team report state")
    }

    fn begin_check(
        &self,
        peer: &Host<'_>,
        scope: &str,
        cancel: &CancellationToken,
    ) -> Result<(CheckPermit<'_>, Option<String>), Denied> {
        {
            let mut state = self.lock_for_check();
            if cancel.is_cancelled() {
                return Err(Denied::BudgetUnavailable);
            }
            state.checks += 1;
        }
        let check = CheckPermit(self);
        let through = host(
            peer,
            USAGE_TAIL,
            PendingUsage {
                scope_ref: scope.into(),
                through: None,
            },
        )
        .map_err(|_| Denied::BudgetUnavailable)?;
        Ok((check, through))
    }
}

#[derive(Default)]
struct ReportState {
    in_flight: bool,
    checks: usize,
}

struct ReportPermit<'a>(&'a Reports);
struct CheckPermit<'a>(&'a Reports);

impl Drop for ReportPermit<'_> {
    fn drop(&mut self) {
        self.0.state.lock().expect("Team report state").in_flight = false;
        self.0.changed.notify_all();
    }
}

impl Drop for CheckPermit<'_> {
    fn drop(&mut self) {
        self.0.state.lock().expect("Team report state").checks -= 1;
        self.0.changed.notify_all();
    }
}

pub(super) type Failure = (u16, String);

pub(super) fn versioned(peer: &Host<'_>) -> Result<VersionedProfile, ResponseError> {
    host(peer, STATE_READ, ())
}

pub(super) fn profile(peer: &Host<'_>) -> Result<Profile, ResponseError> {
    let raw = versioned(peer)?;
    let mut profile: Profile = crate::decode(raw.profile)?;
    if let Some(session) = profile.session.as_mut() {
        session.revision = raw.revision;
    }
    profile.device = raw.device;
    profile.scope_ref = raw.scope_ref;
    profile.recovery_required = raw.recovery_required;
    Ok(profile)
}

pub(super) struct Host<'a> {
    peer: &'a PeerHandle,
    lease: Option<std::borrow::Cow<'a, str>>,
}

impl<'a> Host<'a> {
    pub(super) fn unleased(peer: &'a PeerHandle) -> Self {
        Self::inherit(peer, None)
    }

    pub(super) fn inherit(peer: &'a PeerHandle, lease: Option<&'a str>) -> Self {
        Self {
            peer,
            lease: lease.map(std::borrow::Cow::Borrowed),
        }
    }

    pub(super) fn begin(
        peer: &'a PeerHandle,
        claim: OperationClaim,
    ) -> Result<Self, ResponseError> {
        let mut host = Self::unleased(peer);
        host.lease = Some(std::borrow::Cow::Owned(self::host(
            &host,
            BEGIN_OPERATION,
            claim,
        )?));
        Ok(host)
    }
}

impl Drop for Host<'_> {
    fn drop(&mut self) {
        if let Some(std::borrow::Cow::Owned(lease)) = self.lease.take() {
            let _ = self.peer.notify(END_OPERATION, json!(lease));
        }
    }
}

pub(super) fn host<T: DeserializeOwned>(
    peer: &Host<'_>,
    method: &str,
    params: impl Serialize,
) -> Result<T, ResponseError> {
    let started = Instant::now();
    let params = json!(params);
    let params = match &peer.lease {
        Some(lease) => json!(LeasedCall {
            lease: lease.to_string(),
            params
        }),
        None => params,
    };
    let reply = if matches!(
        method,
        BEGIN_OPERATION
            | COMPLETE_OPERATION
            | STATE_SAVE
            | STATE_CLEAR
            | STATE_LOGIN
            | STATE_LOGOUT
            | CREDENTIALS_APPLY
            | USAGE_ACK
            | DISPLAY_NOTICE
    ) {
        peer.peer
            .start_request(method, params)
            .and_then(|pending| pending.wait_until(None))
    } else {
        peer.peer.call(method, params, HOST_READ_TIMEOUT)
    }
    .map_err(|error| {
        if matches!(method, USAGE_TAIL | USAGE_PENDING | USAGE_ACK) {
            let (reason, status) = match &error {
                CallError::TimedOut => ("host_ipc_timeout", None),
                CallError::Cancelled => ("host_ipc_cancelled", None),
                CallError::RequestNotSent | CallError::Disconnected => {
                    ("host_ipc_disconnected", None)
                }
                CallError::InvalidFrame => ("host_ipc_invalid_frame", None),
                CallError::Remote(error) => ("host_rejected", u16::try_from(error.code).ok()),
            };
            budget_stage_failed(method, started, reason, status);
        }
        match error {
            CallError::Remote(error) => error,
            _ => crate::error(ErrorCode::InternalError, error),
        }
    })?;
    crate::decode(reply)
}

fn enforce_budget(budgets: BudgetStatuses) -> Result<(), Denied> {
    let active = budgets.weekly.unwrap_or(budgets.daily);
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

#[derive(Deserialize)]
struct ReportReceipt {
    inserted: usize,
    budget: BudgetStatuses,
}

impl Client {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self {
            activity: Default::default(),
            transport: HttpClient::new(HttpClientPolicy::new(
                ProxyPolicy::dynamic_environment(),
                TimeoutPolicy::default(),
            ))
            .map_err(io::Error::other)?,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?,
            reports: Reports::default(),
            commands: Mutex::default(),
            announcement: Mutex::default(),
            notices: Default::default(),
            active: AtomicBool::new(false),
            operations: RwLock::default(),
            ready: tokio::sync::Notify::new(),
        })
    }

    pub(super) fn notices(&self) -> Option<&Notices> {
        self.notices.get()
    }

    pub(super) fn enter(&self) -> Option<RwLockReadGuard<'_, ()>> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        let permit = self.operations.read().expect("Team operations");
        self.active.load(Ordering::Acquire).then_some(permit)
    }

    pub(super) fn activate(self: &Arc<Self>, peer: PeerHandle, notices: Notices) -> io::Result<()> {
        self.notices
            .set(notices)
            .map_err(|_| io::Error::new(io::ErrorKind::AlreadyExists, "Team already activated"))?;
        self.active.store(true, Ordering::Release);
        let client = self.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("emp-team-usage".into())
            .spawn(move || client.background(&peer))
        {
            self.active.store(false, Ordering::Release);
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn drain(&self) {
        self.active.store(false, Ordering::Release);
        self.ready.notify_one();
        let _permit = self.operations.write().expect("Team operations");
        self.stop_discovery();
    }

    fn background(&self, connection: &PeerHandle) {
        let mut next_budget = Instant::now();
        let mut migrate_notices = true;
        self.runtime.block_on(self.ready.notified());
        loop {
            let Some(permit) = self.enter() else { return };
            if let Ok(operation) =
                Host::begin(connection, OperationClaim::Callback(CallbackScope::Usage))
            {
                if std::mem::take(&mut migrate_notices) {
                    self.notices.get().expect("activated Team").migrate();
                }
                let peer = &operation;
                let cancel = CancellationToken::default();
                if let Ok(profile) = profile(peer)
                    && let (Some(session), Some(scope)) = (profile.session, profile.scope_ref)
                {
                    let flushed = self.report_batch(peer, &session, &scope, None, &cancel);
                    if flushed == Ok(true) {
                        self.ready.notify_one();
                    }
                }
            }
            if Instant::now() >= next_budget
                && let Ok(poll) =
                    Host::begin(connection, OperationClaim::Callback(CallbackScope::Poll))
            {
                let peer = &poll;
                let cancel = CancellationToken::default();
                next_budget = Instant::now() + Duration::from_secs(60);
                if let Ok(_command) = self.commands.try_lock()
                    && let Ok(profile) = versioned(peer)
                    && profile.profile["session"].is_object()
                {
                    let _ = self.refresh_status(peer, &profile);
                }
                if let Ok(profile) = profile(peer)
                    && let Some(session) = profile.session
                    && let Ok(status) =
                        self.authenticated(peer, &session, Operation::BudgetStatus, None, &cancel)
                {
                    self.observe_budget(peer, &session, &status);
                    let _ = self.authenticated::<Value>(
                        peer,
                        &session,
                        Operation::Heartbeat,
                        None,
                        &cancel,
                    );
                }
            }
            drop(permit);
            self.runtime.block_on(async {
                let _ = tokio::time::timeout(Duration::from_secs(15), self.ready.notified()).await;
            });
        }
    }

    pub(super) fn budget(
        &self,
        peer: &Host<'_>,
        session: &Session,
        scope: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), Denied> {
        if cancel.is_cancelled() {
            return Err(Denied::BudgetUnavailable);
        }
        let scope = scope.ok_or(Denied::BudgetUnavailable)?;
        let (check, through) = self.reports.begin_check(peer, scope, cancel)?;
        if let Some(through) = through.as_deref() {
            while !cancel.is_cancelled()
                && self
                    .report_batch(peer, session, scope, Some(through), cancel)
                    .map_err(budget_failure)?
            {}
        }
        drop(check);
        let status = self
            .authenticated(peer, session, Operation::BudgetStatus, None, cancel)
            .map_err(budget_failure)?;
        self.observe_budget(peer, session, &status);
        enforce_budget(status)
    }

    fn report_batch(
        &self,
        peer: &Host<'_>,
        session: &Session,
        scope: &str,
        through: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<bool, Failure> {
        let mut state = self.reports.state.lock().expect("Team report state");
        let events = loop {
            if cancel.is_cancelled() {
                return Err(failure(503, "workspace_timeout"));
            }
            if through.is_none() {
                if !self.active.load(Ordering::Acquire) {
                    return Ok(false);
                }
                if state.checks > 0 {
                    state = self.reports.changed.wait(state).expect("Team report state");
                    continue;
                }
            }
            let PendingBatch { events } = host(
                peer,
                USAGE_PENDING,
                PendingUsage {
                    scope_ref: scope.into(),
                    through: through.map(str::to_owned),
                },
            )
            .map_err(host_failure)?;
            if events.is_empty() {
                return Ok(false);
            }
            if !state.in_flight {
                state.in_flight = true;
                break events;
            }
            state = self.reports.changed.wait(state).expect("Team report state");
        };
        drop(state);
        let _permit = ReportPermit(&self.reports);
        if cancel.is_cancelled() {
            return Err(failure(503, "workspace_timeout"));
        }
        let receipt: ReportReceipt = self.authenticated(
            peer,
            session,
            Operation::Report,
            Some(json!({"events":events})),
            &CancellationToken::default(),
        )?;
        if receipt.inserted > events.len() {
            return Err(failure(502, "invalid_workspace_reply"));
        }
        let event_ids = events
            .iter()
            .map(|event| {
                event["id"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| failure(502, "invalid_workspace_reply"))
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
        .map_err(host_failure)?;
        self.observe_budget(peer, session, &receipt.budget);
        Ok(true)
    }

    pub(super) fn reset(
        &self,
        peer: &Host<'_>,
        session: &Session,
        record: &Imported,
        cancel: &CancellationToken,
    ) -> Result<(), Denied> {
        let reply: Value = self
            .authenticated(
                peer,
                session,
                Operation::ResetAuthority,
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
        peer: &Host<'_>,
        session: &Session,
        cancel: &CancellationToken,
    ) -> Result<(), Denied> {
        let identity: Value = self
            .authenticated(peer, session, Operation::Status, None, cancel)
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

    pub(super) fn authenticated<T: DeserializeOwned>(
        &self,
        peer: &Host<'_>,
        session: &Session,
        operation: Operation,
        body: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<T, Failure> {
        let started = Instant::now();
        let origin =
            protocol::workspace_origin(&session.base).map_err(|code| failure(400, code))?;
        let endpoint = protocol::endpoint(origin, operation);
        self.send_authenticated(peer, session, &endpoint, body, cancel)
            .inspect_err(|(status, code)| {
                let stage = match operation {
                    Operation::BudgetStatus => "workspace_budget_http",
                    Operation::Report => "workspace_report_http",
                    _ => return,
                };
                let cause = match code.as_str() {
                    "workspace_timeout" => "workspace_timeout",
                    "workspace_connection_failed" => "workspace_connection_failed",
                    "invalid_workspace_reply" => "invalid_workspace_reply",
                    "workspace_authentication_required" => "workspace_authentication_required",
                    _ => "workspace_request_failed",
                };
                budget_stage_failed(stage, started, cause, Some(*status));
            })
    }

    pub(super) fn send_authenticated<T: DeserializeOwned>(
        &self,
        peer: &Host<'_>,
        session: &Session,
        endpoint: &Endpoint,
        body: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<T, Failure> {
        let result = self.send(endpoint, Some(&session.token), body, cancel);
        if result.as_ref().is_err_and(|(status, code)| {
            *status == 401 && code == "workspace_authentication_required"
        }) {
            self.activity.acknowledge(&session.token);
            host::<Value>(
                peer,
                STATE_CLEAR,
                ClearSession {
                    authorized_operation: None,
                    expected_revision: session.revision.clone(),
                    token: session.token.clone(),
                },
            )
            .map_err(host_failure)?;
        }
        result
    }

    pub(super) fn send<T: DeserializeOwned>(
        &self,
        endpoint: &Endpoint,
        token: Option<&str>,
        body: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<T, Failure> {
        if cancel.is_cancelled() {
            return Err(failure(503, "workspace_timeout"));
        }
        let mut headers = BTreeMap::from([("Accept".into(), "application/json".into())]);
        if let Some(token) = token {
            headers.insert("Authorization".into(), format!("Bearer {token}"));
        }
        let activity = token.filter(|token| self.activity.attach(token, &mut headers));
        let method = match (&endpoint.method, &body) {
            (Method::Get, None) => HttpMethod::Get,
            (Method::Post, Some(_)) => {
                headers.insert("Content-Type".into(), "application/json".into());
                HttpMethod::Post
            }
            _ => return Err(failure(400, "invalid_module_reply")),
        };
        let backup = endpoint.url.ends_with("/workspace/v1/backup");
        let timeout = if backup {
            Duration::from_secs(120)
        } else {
            IO_TIMEOUT
        };
        let limit = management_result_limit(backup);
        let report_stage = if endpoint.url.ends_with("/workspace/v1/budget-status") {
            Some("workspace_budget_http")
        } else if endpoint.url.ends_with("/workspace/v1/report") {
            Some("workspace_report_http")
        } else {
            None
        };
        let started = Instant::now();
        let cancelled = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = std::sync::Arc::clone(&cancelled);
        cancel.on_cancel(move || signal.notify_one());
        let (status, bytes) = self.runtime.block_on(async {
            let request = tokio::time::timeout(timeout, async {
                let body = body.map(|value| serde_json::to_vec(&value).expect("workspace request"));
                let response = self
                    .transport
                    .open(method, &endpoint.url, headers, body, false)
                    .await?;
                let status = response.status();
                response
                    .read_limited(limit)
                    .await
                    .map(|bytes| (status, bytes))
            });
            tokio::select! {
                biased;
                () = cancelled.notified() => Err(failure(503, "workspace_timeout")),
                result = request => result
                    .map_err(|_| failure(503, "workspace_timeout"))?
                    .map_err(|error| {
                        if let Some(stage) = report_stage {
                            eprintln!(
                                "team_budget_transport_failed stage={stage} elapsed_ms={} transport={:?} may_have_dispatched={}",
                                started.elapsed().as_millis(),
                                error.kind(),
                                error.may_have_dispatched()
                            );
                        }
                        failure(503, "workspace_connection_failed")
                    }),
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
        let reply =
            serde_json::from_slice(&bytes).map_err(|_| failure(502, "invalid_workspace_reply"))?;
        if let Some(token) = activity {
            self.activity.acknowledge(token);
        }
        Ok(reply)
    }
}

pub(super) fn host_failure(error: ResponseError) -> Failure {
    match u16::try_from(error.code) {
        Ok(status @ 400..=599) => (status, error.message),
        _ => failure(503, "workspace_local_storage_unavailable"),
    }
}

pub(super) fn failure(status: u16, code: &str) -> (u16, String) {
    (status, code.into())
}

fn budget_stage_failed(stage: &str, started: Instant, cause: &str, status: Option<u16>) {
    eprintln!(
        "team_budget_stage_failed stage={stage} elapsed_ms={} cause={cause} status={status:?}",
        started.elapsed().as_millis()
    );
}

fn budget_failure((status, _): (u16, String)) -> Denied {
    match status {
        401 | 403 => Denied::ShareUnavailable,
        _ => Denied::BudgetUnavailable,
    }
}

#[cfg(test)]
mod tests;
