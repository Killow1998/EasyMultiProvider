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
    io::{self, Write as _},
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
    history: Mutex<io::Result<Vec<Notice>>>,
}

impl Notices {
    pub(super) fn open(path: PathBuf) -> Self {
        let history = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Vec<Notice>>(&bytes).map_err(io::Error::from),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        };
        let notices = Self {
            path,
            history: Mutex::new(history),
        };
        {
            let mut loaded = notices.history.lock().expect("Team notice history");
            if let Ok(history) = loaded.as_mut() {
                let displayed: Vec<_> = history.iter().map(|entry| entry.displayed).collect();
                let keep = retained_notices(&displayed);
                if keep.contains(&false) {
                    let mut keep = keep.into_iter();
                    history.retain(|_| keep.next().expect("one flag per notice"));
                    if let Err(error) = notices.write(history) {
                        let _ = writeln!(
                            std::io::stderr(),
                            "Team notice history migration failed: {error:?}"
                        );
                    }
                }
            }
        }
        notices
    }

    pub(super) fn history(&self, session: &Session) -> Value {
        let loaded = self.history.lock().expect("Team notice history");
        let Ok(history) = loaded.as_ref() else {
            return json!([]);
        };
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

    fn save(
        &self,
        history: &mut Vec<Notice>,
    ) -> Result<(), emp_files::filesystem::FilesystemError> {
        let displayed: Vec<_> = history.iter().map(|entry| entry.displayed).collect();
        let keep = retained_notices(&displayed);
        let retained: Vec<_> = history
            .iter()
            .zip(&keep)
            .filter_map(|(entry, keep)| keep.then_some(entry))
            .collect();
        self.write(&retained)?;
        let mut keep = keep.into_iter();
        history.retain(|_| keep.next().expect("one flag per notice"));
        Ok(())
    }

    fn write(
        &self,
        history: &impl Serialize,
    ) -> Result<(), emp_files::filesystem::FilesystemError> {
        let bytes = serde_json::to_vec(history).expect("serializable notice history");
        emp_files::filesystem::atomic_write_private_state(&self.path, &bytes)
    }

    fn mark_displayed(
        &self,
        history: &mut Vec<Notice>,
        index: usize,
    ) -> Result<(), emp_files::filesystem::FilesystemError> {
        history[index].displayed = true;
        self.save(history)
            .inspect_err(|_| history[index].displayed = false)
    }
}

impl Client {
    pub(super) fn observe_budget(
        &self,
        peer: &Host<'_>,
        session: &Session,
        status: &BudgetStatuses,
    ) {
        let Some(notices) = self.notices() else {
            return;
        };
        let mut loaded = notices.history.lock().expect("Team notice history");
        let Ok(history) = loaded.as_mut() else { return };
        let Ok(profile) = versioned(peer) else { return };
        if profile.profile["session"]["token"] != session.token {
            return;
        }
        for status in std::iter::once(&status.daily).chain(status.weekly.as_ref()) {
            let Some(notice) = Notice::from_status(session, *status, history) else {
                continue;
            };
            history.push(notice);
            if notices.save(history).is_err() {
                history.pop();
            }
        }
        while let Some(index) = history
            .iter()
            .position(|entry| !entry.displayed && entry.belongs_to(session))
        {
            let notice = history[index].display(profile.english);
            if host::<Value>(peer, DISPLAY_NOTICE, notice).is_err()
                || notices.mark_displayed(history, index).is_err()
            {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivering_a_pending_notice_keeps_only_fifty_displayed_on_disk_and_in_memory() {
        let root = std::env::temp_dir().join(format!("emp-team-notices-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let notices = Notices::open(root.join("notices.json"));
        let mut loaded = notices.history.lock().unwrap();
        let history = loaded.as_mut().unwrap();
        history.extend((0..=50).map(|day| Notice {
            workspace: "workspace".into(),
            member: "member".into(),
            day,
            at: day,
            reached: false,
            used: 9,
            limit: 10,
            kind: BudgetKind::DailyUsd,
            displayed: day < 50,
        }));
        notices.save(history).unwrap();
        assert_eq!(history.len(), 51);
        notices.mark_displayed(history, 50).unwrap();
        let disk: Vec<Notice> =
            serde_json::from_slice(&std::fs::read(&notices.path).unwrap()).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        for records in [&*history, &disk] {
            assert_eq!(records.len(), 50);
            assert!(records.iter().all(|notice| notice.displayed));
            assert_eq!(records[0].day, 1);
            assert_eq!(records[49].day, 50);
        }
    }

    #[test]
    fn opening_an_over_limit_history_trims_it_on_disk_and_in_memory() {
        let root =
            std::env::temp_dir().join(format!("emp-team-notices-open-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("notices.json");
        let records: Vec<_> = (0..=50)
            .map(|day| {
                json!({"workspace":"workspace","member":"member","day":day,"at":day,
                "reached":false,"used":9,"limit":10})
            })
            .collect();
        std::fs::write(&path, serde_json::to_vec(&records).unwrap()).unwrap();
        let notices = Notices::open(path);
        let disk: Vec<Notice> =
            serde_json::from_slice(&std::fs::read(&notices.path).unwrap()).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        let loaded = notices.history.lock().unwrap();
        for records in [loaded.as_ref().unwrap(), &disk] {
            assert_eq!(records.len(), 50);
            assert_eq!(records[0].day, 1);
        }
    }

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
