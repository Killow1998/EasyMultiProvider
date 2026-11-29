use super::{Result, Session};
use crate::modules::team::{read_budget_notices, write_budget_notices};
use emp_modules::team::{BudgetKind, BudgetNotice, BudgetOccurrence, BudgetStatus, Request};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io, path::PathBuf, sync::Mutex};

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
    /// API3's pending-display flag; kept on rewrite so a fallback to API2 does not mark
    /// API3's undelivered notices as delivered. Absent means displayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    displayed: Option<bool>,
}

pub(super) struct Notices {
    path: PathBuf,
    history: Mutex<io::Result<Vec<Notice>>>,
}

impl Notices {
    pub(super) fn open(path: PathBuf) -> Self {
        let history = read_budget_notices(&path);
        Self {
            path,
            history: Mutex::new(history),
        }
    }

    pub(super) fn available(&self) -> bool {
        self.history.lock().is_ok_and(|history| history.is_ok())
    }

    pub(super) fn reload(&self) -> io::Result<()> {
        *self.history.lock().expect("Team budget notices") = Ok(read_budget_notices(&self.path)?);
        Ok(())
    }

    pub(super) fn history(&self, session: &Session) -> Value {
        let history = self.history.lock().ok();
        let Some(history) = history.as_ref().and_then(|history| history.as_ref().ok()) else {
            return json!([]);
        };
        json!(history.iter().filter(|entry| entry.belongs_to(session)).map(|entry| json!({
            "id": format!("{}-{}-{}-{}-{}", entry.id_prefix(),entry.workspace,entry.member,entry.day,entry.reached),
            "at":entry.at,"reached":entry.reached,"used":entry.used,"limit":entry.limit,"kind":entry.kind
        })).collect::<Vec<_>>())
    }

    pub(super) fn observe(
        &self,
        english: bool,
        session: &Session,
        status: BudgetStatus,
        plan: impl FnOnce(Request) -> Result<Option<BudgetNotice>>,
    ) -> Option<(String, String)> {
        let mut loaded = self.history.lock().ok()?;
        let history = loaded.as_mut().ok()?;
        let kind = status.kind;
        let previous = history
            .iter()
            .filter(|entry| entry.belongs_to(session) && entry.kind == kind)
            .map(|entry| BudgetOccurrence {
                day: entry.day,
                reached: entry.reached,
            })
            .collect();
        let Ok(Some(BudgetNotice {
            day,
            reached,
            used,
            limit,
            title,
            message,
        })) = plan(Request::BudgetNotice {
            status,
            previous,
            english,
        })
        else {
            return None;
        };
        history.push(Notice {
            workspace: session.workspace().to_owned(),
            member: session.member().to_owned(),
            day,
            at: crate::util::system_now() as i64,
            reached,
            used,
            limit,
            kind,
            displayed: None,
        });
        let displayed: Vec<_> = history
            .iter()
            .map(|entry| entry.displayed != Some(false))
            .collect();
        let keep = emp_modules::team_host::retained_notices(&displayed);
        let kept: Vec<_> = history
            .iter()
            .zip(&keep)
            .filter_map(|(entry, keep)| keep.then_some(entry))
            .collect();
        if write_budget_notices(&self.path, &kept).is_err() {
            history.pop();
            return None;
        }
        let mut keep = keep.into_iter();
        history.retain(|_| keep.next().expect("one flag per notice"));
        Some((title, message))
    }
}

impl Notice {
    fn id_prefix(&self) -> &'static str {
        match self.kind {
            BudgetKind::DailyUsd => "team-budget",
            BudgetKind::WeeklyUsd => "team-weekly-usds",
        }
    }

    fn belongs_to(&self, session: &Session) -> bool {
        self.workspace == session.workspace() && self.member == session.member()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rewriting_history_keeps_the_api3_pending_flag_and_the_legacy_default() {
        let entry = |extra: serde_json::Value| {
            let mut entry = serde_json::json!({"workspace":"w","member":"m","day":1,"at":1,
                "reached":true,"used":10,"limit":10,"kind":"daily_usd"});
            entry
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            entry
        };
        let file = serde_json::json!([
            entry(serde_json::json!({"displayed":false})),
            entry(serde_json::json!({}))
        ]);
        let history: Vec<super::Notice> = serde_json::from_value(file.clone()).unwrap();
        assert_eq!(serde_json::to_value(&history).unwrap(), file);
    }
}
