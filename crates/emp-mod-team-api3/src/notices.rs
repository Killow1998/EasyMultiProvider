use crate::{
    protocol::budget_notice,
    rules::Session,
    workspace::{Client, Host, host, versioned},
};
use emp_modules::team_host::{BudgetKind, BudgetOccurrence, BudgetStatuses, DISPLAY_NOTICE};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize, Serialize)]
struct Notice {
    workspace: String,
    member: String,
    day: i64,
    at: i64,
    reached: bool,
    used: i64,
    limit: i64,
    #[serde(default)]
    kind: BudgetKind,
}

impl Notice {
    fn belongs_to(&self, session: &Session) -> bool {
        self.workspace == session.workspace() && session.identity["member"]["id"] == self.member
    }
}

pub(super) struct Notices {
    path: PathBuf,
    history: Mutex<Vec<Notice>>,
    /// Recorded in history but not yet accepted by Core's display queue; resent in order.
    undisplayed: Mutex<Vec<(String, String)>>,
}

impl Notices {
    pub(super) fn open(path: PathBuf) -> Self {
        let history = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            history: Mutex::new(history),
            undisplayed: Mutex::default(),
        }
    }

    pub(super) fn history(&self, session: &Session) -> Value {
        let history = self.history.lock().expect("Team notice history");
        json!(history.iter().filter(|entry| entry.belongs_to(session)).map(|entry| {
            let prefix = match entry.kind {
                BudgetKind::DailyUsd => "team-budget",
                BudgetKind::WeeklyUsd => "team-weekly-usds",
            };
            json!({
                "id":format!("{prefix}-{}-{}-{}-{}",entry.workspace,entry.member,entry.day,entry.reached),
                "at":entry.at,"reached":entry.reached,"used":entry.used,"limit":entry.limit,"kind":entry.kind
            })
        }).collect::<Vec<_>>())
    }
}

impl Client {
    pub(super) fn observe_budget(
        &self,
        peer: &Host<'_>,
        session: &Session,
        status: &BudgetStatuses,
    ) {
        let Some(notices) = self.notices.get() else {
            return;
        };
        let mut history = notices.history.lock().expect("Team notice history");
        let Ok(profile) = versioned(peer) else { return };
        if profile.profile["session"]["token"] != session.token {
            return;
        }
        for status in std::iter::once(&status.daily).chain(status.weekly.as_ref()) {
            let kind = status.kind;
            let previous = history
                .iter()
                .filter(|entry| entry.kind == kind && entry.belongs_to(session))
                .map(|entry| BudgetOccurrence {
                    day: entry.day,
                    reached: entry.reached,
                })
                .collect::<Vec<_>>();
            let Some(notice) = budget_notice(*status, &previous, profile.english) else {
                continue;
            };
            history.push(Notice {
                workspace: session.workspace().to_owned(),
                member: session.identity["member"]["id"]
                    .as_str()
                    .expect("validated member")
                    .into(),
                day: notice.day,
                at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64,
                reached: notice.reached,
                used: notice.used,
                limit: notice.limit,
                kind,
            });
            let discard = history.len().saturating_sub(50);
            let bytes =
                serde_json::to_vec(&history[discard..]).expect("serializable notice history");
            if emp_files::filesystem::atomic_write_private_state(&notices.path, &bytes).is_err() {
                history.pop();
                continue;
            }
            history.drain(..discard);
            notices
                .undisplayed
                .lock()
                .expect("Team undisplayed notices")
                .push((notice.title, notice.message));
        }
        drop(history);
        let mut undisplayed = notices
            .undisplayed
            .lock()
            .expect("Team undisplayed notices");
        while let Some(notice) = undisplayed.first() {
            if host::<Value>(peer, DISPLAY_NOTICE, notice).is_err() {
                break;
            }
            undisplayed.remove(0);
        }
    }
}
