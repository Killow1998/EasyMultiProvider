use crate::{
    protocol::notice_text,
    rules::Session,
    workspace::{Client, Host, host, versioned},
};
use emp_modules::team_host::{
    BudgetKind, BudgetStatus, BudgetStatuses, DISPLAY_NOTICE, DisplayNotice, retained_notices,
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
    #[serde(default = "displayed")]
    displayed: bool,
}

fn displayed() -> bool {
    true
}

impl Notice {
    fn from_status(session: &Session, status: BudgetStatus, history: &[Self]) -> Option<Self> {
        let (used, limit) = (status.used?, status.limit?);
        let reached = used >= limit;
        if (!reached && i128::from(used) * 10 < i128::from(limit) * 9)
            || history.iter().any(|entry| {
                entry.day == status.day
                    && entry.kind == status.kind
                    && entry.belongs_to(session)
                    && (entry.reached || !reached)
            })
        {
            return None;
        }
        Some(Self {
            workspace: session.workspace().to_owned(),
            member: session.identity["member"]["id"]
                .as_str()
                .expect("validated member")
                .into(),
            day: status.day,
            at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            reached,
            used,
            limit,
            kind: status.kind,
            displayed: false,
        })
    }

    fn id(&self) -> String {
        let prefix = match self.kind {
            BudgetKind::DailyUsd => "team-budget",
            BudgetKind::WeeklyUsd => "team-weekly-usds",
        };
        format!(
            "{prefix}-{}-{}-{}-{}",
            self.workspace, self.member, self.day, self.reached
        )
    }

    fn belongs_to(&self, session: &Session) -> bool {
        self.workspace == session.workspace() && session.identity["member"]["id"] == self.member
    }

    fn display(&self, english: bool) -> DisplayNotice {
        let (title, message) = notice_text(self.kind, english, self.reached, self.used, self.limit);
        DisplayNotice {
            id: self.id(),
            workspace: self.workspace.clone(),
            member: self.member.clone(),
            title,
            message,
        }
    }
}

pub(super) struct Notices {
    path: PathBuf,
    history: Mutex<Vec<Notice>>,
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
        }
    }

    pub(super) fn history(&self, session: &Session) -> Value {
        let history = self.history.lock().expect("Team notice history");
        json!(
            history
                .iter()
                .filter(|entry| entry.belongs_to(session))
                .map(|entry| {
                    json!({
                        "id":entry.id(),"at":entry.at,"reached":entry.reached,
                        "used":entry.used,"limit":entry.limit,"kind":entry.kind
                    })
                })
                .collect::<Vec<_>>()
        )
    }

    fn save<'a>(
        &self,
        history: impl IntoIterator<Item = &'a Notice>,
    ) -> Result<(), emp_files::filesystem::FilesystemError> {
        let history: Vec<_> = history.into_iter().collect();
        let bytes = serde_json::to_vec(&history).expect("serializable notice history");
        emp_files::filesystem::atomic_write_private_state(&self.path, &bytes)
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
            let Some(notice) = Notice::from_status(session, *status, &history) else {
                continue;
            };
            history.push(notice);
            let displayed: Vec<_> = history.iter().map(|entry| entry.displayed).collect();
            let keep = retained_notices(&displayed);
            if notices
                .save(
                    history
                        .iter()
                        .zip(&keep)
                        .filter_map(|(entry, keep)| keep.then_some(entry)),
                )
                .is_err()
            {
                history.pop();
                continue;
            }
            let mut keep = keep.into_iter();
            history.retain(|_| keep.next().expect("one flag per notice"));
        }
        for index in 0..history.len() {
            let entry = &mut history[index];
            if entry.displayed || !entry.belongs_to(session) {
                continue;
            }
            if host::<Value>(peer, DISPLAY_NOTICE, entry.display(profile.english)).is_err() {
                break;
            }
            entry.displayed = true;
            if notices.save(history.iter()).is_err() {
                history[index].displayed = false;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_notices_warn_once_per_period_then_allow_a_reached_notice() {
        let session = Session {
            base: String::new(),
            token: String::new(),
            revision: String::new(),
            identity: json!({"workspace":{"id":"workspace"},"member":{"id":"member"}}),
        };
        let weekly = |used| BudgetStatus {
            day: 17,
            used: Some(used),
            limit: Some(1_000_000_000),
            kind: BudgetKind::WeeklyUsd,
        };
        assert!(Notice::from_status(&session, weekly(899_999_999), &[]).is_none());
        let near = Notice::from_status(&session, weekly(900_000_000), &[]).unwrap();
        assert_eq!(
            near.display(true).message,
            "Approaching the weekly team budget. US$0.10 remaining."
        );
        let mut history = vec![near];
        assert!(Notice::from_status(&session, weekly(999_999_999), &history).is_none());
        let reached = Notice::from_status(&session, weekly(1_000_000_000), &history).unwrap();
        assert_eq!(reached.display(false).message, "已达到团队每周预算。");
        history.push(reached);
        assert!(Notice::from_status(&session, weekly(1_100_000_000), &history).is_none());
    }
}
