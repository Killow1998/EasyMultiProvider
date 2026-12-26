mod delivery;
mod observation;
mod report;
mod store;

use base64::{Engine, engine::general_purpose::STANDARD};
use delivery::Endpoint;
use emp_transport::HttpClient;
use observation::Finished;
pub(crate) use observation::{Cause, ServiceRead};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};
use store::{Store, meta, set_meta};
use uuid::Uuid;

pub(crate) struct Feedback {
    store: Mutex<Store>,
    epoch: AtomicU64,
    endpoint: Option<Endpoint>,
    wake: tokio::sync::Notify,
    transmission: tokio::sync::Mutex<()>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Error {
    Storage,
    Disabled,
    ParticipationChanged,
    NotFound,
    InvalidReport,
    InvalidScreenshot,
    NotOffline,
    Unavailable,
    Busy,
}

impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

impl Error {
    pub(crate) fn response(self) -> (u16, &'static str) {
        match self {
            Self::Storage => (500, "feedback_storage_unavailable"),
            Self::Disabled => (409, "feedback_disabled"),
            Self::ParticipationChanged => (409, "feedback_participation_changed"),
            Self::NotFound => (404, "feedback_not_found"),
            Self::InvalidReport => (400, "feedback_invalid_report"),
            Self::InvalidScreenshot => (400, "feedback_invalid_screenshot"),
            Self::NotOffline => (409, "feedback_not_offline"),
            Self::Unavailable => (503, "feedback_receiver_unavailable"),
            Self::Busy => (409, "feedback_busy"),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Command {
    Visit,
    SetEnabled { enabled: bool },
    Recent,
    View { issue: Uuid },
    Find { reference: String },
    Clear,
    Prepare { input: report::Input },
    Discard { draft: Uuid },
    Export { draft: Uuid },
    Public { draft: Uuid, chinese: bool },
    Send { draft: Uuid },
    Queue { draft: Uuid },
    Check { draft: Uuid },
    Cancel { draft: Uuid },
    Acknowledge { draft: Uuid },
}

impl Feedback {
    pub(crate) fn new(state_root: &Path) -> Self {
        Self {
            store: Mutex::new(Store::new(state_root.join("feedback/local.sqlite3"))),
            epoch: AtomicU64::new(0),
            endpoint: Endpoint::configured(),
            wake: tokio::sync::Notify::new(),
            transmission: tokio::sync::Mutex::new(()),
        }
    }

    pub(crate) fn initialize(&self, new_install: bool) -> Result<(), Error> {
        let mut store = self.lock()?;
        let db = store.db()?;
        if meta(db, "invitation")?.is_none() {
            set_meta(
                db,
                "invitation",
                if new_install { "usage" } else { "feedback" },
            )?;
        }
        if store.settings()?.0 {
            self.epoch.store(1, Ordering::Release);
        }
        store.prune(now())
    }

    pub(crate) fn reconcile_continuations(
        &self,
        ledger: &emp_storage::usage::ledger::UsageLedger,
    ) -> Result<(), Error> {
        if let Some(store) = self.epoch().map(|_| self.participating()) {
            store?.reconcile_continuations(ledger)?;
        }
        Ok(())
    }

    pub(crate) fn epoch(&self) -> Option<u64> {
        let epoch = self.epoch.load(Ordering::Acquire);
        (epoch % 2 == 1).then_some(epoch)
    }

    pub(crate) fn is_current(&self, epoch: u64) -> bool {
        self.epoch() == Some(epoch)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Store>, Error> {
        self.store.lock().map_err(|_| Error::Storage)
    }

    fn participating(&self) -> Result<MutexGuard<'_, Store>, Error> {
        let store = self.lock()?;
        self.epoch().map(|_| store).ok_or(Error::Disabled)
    }

    fn record(&self, epoch: u64, result: Finished<'_>) {
        if !self.is_current(epoch)
            || (result.summary.is_none() && result.group.is_none() && result.continuation.is_none())
            || result
                .summary
                .as_ref()
                .is_some_and(observation::Summary::account_sign_in_notice)
        {
            return;
        }
        if let Ok(mut store) = self.lock()
            && self.is_current(epoch)
            && let Err(error) = store.record(result, now())
        {
            let (_, code) = error.response();
            eprintln!("EMP feedback: {code}");
        }
    }

    pub(crate) fn reference(&self, request: &str) -> Option<Uuid> {
        let store = self.participating().ok()?;
        store
            .by_reference(request)
            .ok()
            .flatten()
            .map(|issue| issue.id)
    }

    pub(crate) fn status(&self) -> Result<Value, Error> {
        let mut store = self.lock()?;
        let (enabled, introduced) = store.settings()?;
        if enabled {
            store.prune(now())?;
        }
        let quota = self
            .endpoint
            .as_ref()
            .map(|endpoint| store.quota(endpoint, now()))
            .transpose()?;
        let deliveries = if enabled {
            store.deliveries()?
        } else {
            Vec::new()
        };
        Ok(json!({
            "enabled":enabled, "introduced":introduced,
            "participation_generation":self.epoch().map(|epoch| store.generation(epoch)),
            "recipient": self.endpoint.as_ref().map(Endpoint::destination),
            "unread":enabled && store.unread()?,
            "quota":quota, "deliveries":deliveries,
        }))
    }

    fn visit(&self) -> Result<Value, Error> {
        let introduction = {
            let mut store = self.lock()?;
            if store.see_invitation()? {
                meta(store.db()?, "invitation")?
            } else {
                None
            }
        };
        let mut status = self.status()?;
        status["introduction"] = json!(introduction);
        Ok(status)
    }

    fn set_enabled(&self, enabled: bool) -> Result<Value, Error> {
        {
            let mut store = self.lock()?;
            store.set_enabled(enabled)?;
            if self.epoch().is_some() != enabled {
                self.epoch.fetch_add(1, Ordering::AcqRel);
            }
        }
        self.wake.notify_one();
        self.status()
    }

    fn prepare(&self, input: report::Input) -> Result<Value, Error> {
        let epoch = self.epoch().ok_or(Error::Disabled)?;
        let issue = {
            let mut store = self.participating()?;
            store.prune(now())?;
            match &input.participation_generation {
                Some(generation) if *generation == store.generation(epoch) => {}
                None if input.steps.is_empty() => {}
                _ => return Err(Error::ParticipationChanged),
            }
            input
                .issue
                .map(|id| {
                    store
                        .issue(id)?
                        .map(|issue| issue.summary)
                        .ok_or(Error::NotFound)
                })
                .transpose()?
        };
        let draft = report::Draft::new(input, issue, now())?;
        let id = Uuid::new_v4();
        let result = json!({"draft":id, "report":draft.report});
        let mut store = self.participating()?;
        if !self.is_current(epoch) {
            return Err(Error::Disabled);
        }
        store.drafts.insert(id, draft);
        Ok(result)
    }

    pub(crate) fn execute_local(&self, command: Command) -> Result<Value, Error> {
        match command {
            Command::Visit => self.visit(),
            Command::SetEnabled { enabled } => self.set_enabled(enabled),
            Command::Prepare { input } => self.prepare(input),
            Command::Recent => {
                let mut store = self.participating()?;
                store.prune(now())?;
                Ok(json!({"problems":store.problems(false)?, "diagnostics":store.problems(true)?}))
            }
            Command::View { issue } => {
                let mut store = self.participating()?;
                store.prune(now())?;
                Ok(json!(store.view(issue)?))
            }
            Command::Find { reference } => {
                let mut store = self.participating()?;
                store.prune(now())?;
                Ok(json!(store.by_reference(&reference)?))
            }
            Command::Clear => {
                self.participating()?.clear()?;
                Ok(json!({}))
            }
            Command::Discard { draft } => {
                let mut store = self.participating()?;
                store.drafts.remove(&draft);
                store.offline.remove(&draft);
                Ok(json!({}))
            }
            Command::Export { draft } | Command::Public { draft, .. } => {
                let mut store = self.participating()?;
                store.prune(now())?;
                let draft = store.drafts.get(&draft).ok_or(Error::NotFound)?;
                match command {
                    Command::Public { chinese, .. } => {
                        Ok(json!({"markdown":draft.public_markdown(chinese)}))
                    }
                    _ => Ok(json!({"zip":STANDARD.encode(&draft.zip)})),
                }
            }
            Command::Queue { draft } => Ok(json!(self.enqueue(draft)?)),
            Command::Cancel { draft } => {
                self.cancel(draft)?;
                Ok(json!({}))
            }
            Command::Acknowledge { draft } => {
                self.acknowledge(draft)?;
                Ok(json!({}))
            }
            Command::Send { .. } | Command::Check { .. } => Err(Error::Unavailable),
        }
    }

    pub(crate) async fn execute_network(
        &self,
        command: Command,
        client: &HttpClient,
    ) -> Result<Value, Error> {
        match command {
            Command::Send { draft } => Ok(json!(self.send(draft, client).await?)),
            Command::Check { draft } => Ok(json!(self.check(draft, client).await?)),
            _ => Err(Error::Unavailable),
        }
    }
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}
