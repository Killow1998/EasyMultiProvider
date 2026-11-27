use crate::{
    protocol::budget_notice,
    rules::Session,
    workspace::{Client, versioned},
};
use emp_modules::{
    peer::PeerHandle,
    team_host::{BudgetKind, BudgetOccurrence, BudgetStatuses},
};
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
    #[cfg(windows)]
    desktop: Mutex<std::collections::VecDeque<(String, String)>>,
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
            #[cfg(windows)]
            desktop: Mutex::default(),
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

    #[cfg(windows)]
    pub(super) fn take_desktop(&self) -> Option<(String, String)> {
        self.desktop.lock().ok()?.pop_front()
    }
}

impl Client {
    pub(super) fn observe_budget(
        &self,
        peer: &PeerHandle,
        session: &Session,
        status: BudgetStatuses,
    ) {
        let Some(notices) = self.notices.get() else {
            return;
        };
        let mut history = notices.history.lock().expect("Team notice history");
        let Ok(profile) = versioned(peer) else { return };
        if profile.profile["session"]["token"] != session.token {
            return;
        }
        for status in std::iter::once(status.daily).chain(status.weekly) {
            let kind = status.kind;
            let previous = history
                .iter()
                .filter(|entry| entry.kind == kind && entry.belongs_to(session))
                .map(|entry| BudgetOccurrence {
                    day: entry.day,
                    reached: entry.reached,
                })
                .collect::<Vec<_>>();
            let Some(notice) = budget_notice(status, &previous, profile.english) else {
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
            #[cfg(not(windows))]
            let _ = crate::workspace::host::<Value>(
                peer,
                emp_modules::team_host::DISPLAY_NOTICE,
                (notice.title, notice.message),
            );
            #[cfg(windows)]
            notices
                .desktop
                .lock()
                .expect("Team desktop notices")
                .push_back((notice.title, notice.message));
        }
    }
}
