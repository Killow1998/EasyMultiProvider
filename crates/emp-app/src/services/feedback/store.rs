use super::{
    Error,
    observation::{Continuation, Finished, Issue, Outcome},
    report::Draft,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::{collections::HashMap, path::PathBuf};
use uuid::Uuid;

pub(super) const DAY: i64 = 86_400;
const ISSUE_LIFETIME: i64 = 30 * DAY;
const ISSUE_LIMIT: i64 = 10 * 1024 * 1024;
const DELIVERY_LIFETIME: i64 = 7 * DAY;
const ACCOUNT_SIGN_IN_NOTICE: &str = "(operation = 'quota_read'
    AND json_extract(CAST(issue AS TEXT), '$.summary.cause') = 'sign_in_required'
    AND COALESCE(json_extract(CAST(issue AS TEXT), '$.summary.status'), 0) != 403)";
const DIAGNOSTIC: &str = "(json_extract(CAST(issue AS TEXT), '$.summary.outcome') IN
    ('automatic_recovery', 'succeeded_later') OR (
        json_extract(CAST(issue AS TEXT), '$.summary.cause') = 'network'
        AND json_extract(CAST(issue AS TEXT), '$.summary.outcome') != 'partial'
        AND COALESCE(json_extract(CAST(issue AS TEXT), '$.continuation_required'), 0) = 0
    ))";

fn recent_problems() -> String {
    format!(
        "SELECT issue FROM problems WHERE NOT {ACCOUNT_SIGN_IN_NOTICE} AND {DIAGNOSTIC} = ?1
         ORDER BY updated DESC, rowid DESC LIMIT 100"
    )
}

const SCHEMA: &str = "
PRAGMA foreign_keys = ON;
PRAGMA secure_delete = ON;
CREATE TABLE IF NOT EXISTS preferences (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS problems (
    id TEXT PRIMARY KEY,
    run TEXT NOT NULL,
    group_key TEXT,
    operation TEXT NOT NULL,
    updated INTEGER NOT NULL,
    open INTEGER NOT NULL,
    issue BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS problem_group ON problems (run, group_key, operation, open, updated);
CREATE INDEX IF NOT EXISTS problem_age ON problems (updated);
CREATE TABLE IF NOT EXISTS problem_refs (
    reference TEXT PRIMARY KEY,
    problem TEXT NOT NULL REFERENCES problems(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS refs_by_problem ON problem_refs(problem);
CREATE TABLE IF NOT EXISTS deliveries (
    id TEXT PRIMARY KEY,
    phase TEXT NOT NULL,
    created INTEGER NOT NULL,
    retry_at INTEGER NOT NULL,
    revision TEXT NOT NULL,
    receipt BLOB,
    ciphertext BLOB,
    automatic INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS delivery_schedule ON deliveries(phase, retry_at);
";

pub(super) struct Store {
    file: PathBuf,
    database: Option<Connection>,
    run: String,
    pub drafts: HashMap<Uuid, Draft>,
    pub offline: HashMap<Uuid, i64>,
}

impl Store {
    pub fn new(file: PathBuf) -> Self {
        Self {
            file,
            database: None,
            run: Uuid::new_v4().to_string(),
            drafts: HashMap::new(),
            offline: HashMap::new(),
        }
    }

    pub fn generation(&self, epoch: u64) -> String {
        format!("{}:{epoch}", self.run)
    }

    pub fn db(&mut self) -> Result<&mut Connection, Error> {
        if self.database.is_none() {
            emp_state::create_private_directory(self.file.parent().ok_or(Error::Storage)?)
                .map_err(|_| Error::Storage)?;
            let database = Connection::open(&self.file)?;
            database.execute_batch(SCHEMA)?;
            self.database = Some(database);
        }
        Ok(self.database.as_mut().expect("opened feedback database"))
    }

    pub fn existing(&self) -> bool {
        self.file.exists()
    }

    pub fn settings(&mut self) -> Result<(bool, bool), Error> {
        let Some(db) = &self.database else {
            return Ok((false, false));
        };
        Ok((
            meta(db, "enabled")?.as_deref() == Some("true"),
            meta(db, "introduced")?.is_some(),
        ))
    }

    pub fn see_invitation(&mut self) -> Result<bool, Error> {
        let inserted = self.db()?.execute(
            "INSERT OR IGNORE INTO preferences VALUES ('introduced', '1')",
            [],
        )?;
        Ok(inserted == 1)
    }

    pub fn set_enabled(&mut self, enabled: bool) -> Result<(), Error> {
        let tx = self.db()?.transaction()?;
        set_meta(&tx, "enabled", if enabled { "true" } else { "false" })?;
        if !enabled {
            tx.execute("DELETE FROM problems", [])?;
            tx.execute("DELETE FROM deliveries WHERE phase = 'queued'", [])?;
        }
        tx.commit()?;
        if !enabled {
            self.drafts.clear();
            self.offline.clear();
        }
        Ok(())
    }

    pub fn clear(&mut self) -> Result<(), Error> {
        if let Some(db) = &self.database {
            db.execute("DELETE FROM problems", [])?;
        }
        Ok(())
    }

    pub fn installation(&mut self) -> Result<String, Error> {
        let db = self.db()?;
        if let Some(value) = meta(db, "installation")? {
            return Ok(value);
        }
        let id = crate::util::random_hex(32).map_err(|_| Error::Storage)?;
        set_meta(db, "installation", &id)?;
        Ok(id)
    }

    pub fn prune(&mut self, now: i64) -> Result<(), Error> {
        if let Some(db) = &self.database {
            db.execute(
                "DELETE FROM problems WHERE updated <= ?1",
                [now - ISSUE_LIFETIME],
            )?;
            db.execute(
                "DELETE FROM deliveries WHERE created <= ?1",
                [now - DELIVERY_LIFETIME],
            )?;
        }
        self.drafts.retain(|_, draft| !draft.expired(now));
        self.offline.retain(|id, _| self.drafts.contains_key(id));
        Ok(())
    }

    pub fn next_expiry(&self, now: i64) -> Result<std::time::Duration, Error> {
        let Some(db) = &self.database else {
            return Ok(std::time::Duration::from_secs(3600));
        };
        let expires: Option<i64> = db.query_row(
            "SELECT min(expires) FROM (SELECT min(updated) + ?1 AS expires FROM problems
             UNION ALL SELECT min(created) + ?2 AS expires FROM deliveries)",
            params![ISSUE_LIFETIME, DELIVERY_LIFETIME],
            |row| row.get(0),
        )?;
        let expires = expires.map_or(3600, |at| (at - now).clamp(1, 3600));
        Ok(std::time::Duration::from_secs(expires as u64))
    }

    pub fn problems(&self, diagnostic: bool) -> Result<Vec<Issue>, Error> {
        let Some(db) = &self.database else {
            return Ok(Vec::new());
        };
        db.prepare_cached(&recent_problems())?
            .query_map([diagnostic], |row| row.get::<_, Vec<u8>>(0))?
            .map(|row| decode(&row?))
            .collect()
    }

    pub fn unread(&self) -> Result<bool, Error> {
        let Some(db) = &self.database else {
            return Ok(false);
        };
        let query = format!(
            "SELECT EXISTS(SELECT 1 FROM ({}) WHERE json_extract(CAST(issue AS TEXT), '$.unread') = 1)",
            recent_problems(),
        );
        Ok(db
            .prepare_cached(&query)?
            .query_row([false], |row| row.get(0))?)
    }

    pub fn issue(&self, id: Uuid) -> Result<Option<Issue>, Error> {
        let Some(db) = &self.database else {
            return Ok(None);
        };
        get_issue(
            db,
            &format!("SELECT issue FROM problems WHERE id = ?1 AND NOT {ACCOUNT_SIGN_IN_NOTICE}"),
            &id.to_string(),
        )
    }

    pub fn by_reference(&self, reference: &str) -> Result<Option<Issue>, Error> {
        let Some(db) = &self.database else {
            return Ok(None);
        };
        get_issue(
            db,
            &format!(
                "SELECT issue FROM problem_refs JOIN problems ON problems.id = problem_refs.problem
             WHERE reference = ?1 AND NOT {ACCOUNT_SIGN_IN_NOTICE}"
            ),
            reference,
        )
    }

    pub fn view(&mut self, id: Uuid) -> Result<Issue, Error> {
        let mut issue = self.issue(id)?.ok_or(Error::NotFound)?;
        if issue.unread {
            issue.unread = false;
            self.db()?.execute(
                "UPDATE problems SET issue = ?1 WHERE id = ?2",
                params![encode(&issue)?, id.to_string()],
            )?;
        }
        Ok(issue)
    }

    pub fn reconcile_continuations(
        &mut self,
        ledger: &emp_storage::usage::ledger::UsageLedger,
    ) -> Result<(), Error> {
        let db = self.db()?;
        let candidates = db.prepare(
            "SELECT issue, (SELECT json_group_array(reference) FROM problem_refs WHERE problem=id)
             FROM problems WHERE operation='responses'
               AND json_type(CAST(issue AS TEXT), '$.continuation_required') IS NULL"
        )?.query_map([], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?)))?
            .map(|row| {
                let (issue, refs) = row?;
                Ok((decode::<Issue>(&issue)?, decode::<Vec<String>>(refs.as_bytes())?))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let references: Vec<_> = candidates
            .iter()
            .flat_map(|(_, refs)| refs.iter().cloned())
            .collect();
        let recoveries = ledger
            .continuation_recoveries(&references)
            .map_err(|_| Error::Storage)?;
        let tx = db.transaction()?;
        for (mut issue, references) in candidates {
            let has_continuation = references.iter().any(|id| recoveries.contains_key(id));
            let fully_recovered = !references.is_empty()
                && references.len() == issue.summary.occurrences as usize
                && references
                    .iter()
                    .all(|id| recoveries.get(id) == Some(&true));
            if fully_recovered {
                let updated_at = issue.updated_at;
                recover(&tx, issue, updated_at, true)?;
            } else if has_continuation {
                issue.continuation_required = true;
                issue.summary.outcome = Outcome::Failed;
                tx.execute(
                    "UPDATE problems SET issue = ?1, open = 1, group_key = NULL WHERE id = ?2",
                    params![encode(&issue)?, issue.id.to_string()],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn record(&mut self, result: Finished<'_>, now: i64) -> Result<(), Error> {
        let run = self.run.clone();
        let db = self.db()?;
        if let Some(Continuation::Completed(reference)) = result.continuation
            && let Some(issue) = get_issue(
                db,
                "SELECT issue FROM problem_refs JOIN problems ON problems.id = problem_refs.problem
                 WHERE reference = ?1 AND open = 1",
                reference,
            )?
            && issue.continuation_required
            && issue.summary.operation == result.operation
            && issue.summary.occurrences == 1
        {
            recover(db, issue, now, true)?;
        }
        let prior = match result.group {
            Some(group) => open_issue(db, &run, group, result.operation)?,
            None => None,
        };
        let Some(mut summary) = result.summary else {
            if let Some(prior) = prior {
                recover(db, prior, now, result.automatic)?;
            }
            if let (Some(group), Some(operation)) = (result.group, result.heals)
                && let Some(prior) = open_issue(db, &run, group, operation)?
                && prior.summary.outcome == Outcome::Partial
                && prior.summary.stage == "refresh_after_reset"
            {
                recover(db, prior, now, result.automatic)?;
            }
            return Ok(());
        };

        let tx = db.transaction()?;
        let mut first_at = now;
        let mut id = Uuid::new_v4();
        let mut unread = summary.unread();
        if let Some(prior) = prior {
            if prior.summary.cause == summary.cause
                && prior.summary.stage == summary.stage
                && prior.summary.outcome == summary.outcome
                && prior.summary.status == summary.status
            {
                summary.occurrences = prior.summary.occurrences.saturating_add(1);
                summary.span_seconds = now.saturating_sub(prior.first_at);
                first_at = prior.first_at;
                id = prior.id;
                unread = prior.unread;
            } else {
                tx.execute(
                    "UPDATE problems SET open = 0 WHERE id = ?1",
                    [prior.id.to_string()],
                )?;
            }
        }
        let open = matches!(summary.outcome, Outcome::Failed | Outcome::Partial);
        let issue = Issue {
            id,
            first_at,
            updated_at: now,
            unread,
            summary,
            continuation_required: matches!(result.continuation, Some(Continuation::Rejected)),
        };
        let id = id.to_string();
        tx.execute(
            "INSERT INTO problems VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET updated = excluded.updated, open = excluded.open, issue = excluded.issue",
            params![id, run, result.group, result.operation, now, open, encode(&issue)?],
        )?;
        if let Some(reference) = result.reference.filter(|reference| {
            reference.len() == 16 && reference.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            tx.execute(
                "INSERT OR REPLACE INTO problem_refs VALUES (?1, ?2)",
                params![reference, id],
            )?;
            tx.execute(
                "DELETE FROM problem_refs WHERE rowid IN
                 (SELECT rowid FROM problem_refs WHERE problem = ?1 ORDER BY rowid DESC LIMIT -1 OFFSET 16)",
                [&id],
            )?;
        }
        tx.execute(
            "DELETE FROM problems WHERE updated <= ?1",
            [now - ISSUE_LIFETIME],
        )?;
        tx.execute(
            &format!("DELETE FROM problems WHERE id IN
             (SELECT id FROM (SELECT id, sum(length(issue) + 1024)
              OVER (ORDER BY {ACCOUNT_SIGN_IN_NOTICE}, {DIAGNOSTIC}, updated DESC, rowid DESC) AS bytes
              FROM problems) WHERE bytes > ?1)"),
            [ISSUE_LIMIT],
        )?;
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn meta(db: &Connection, key: &str) -> Result<Option<String>, Error> {
    Ok(db
        .query_row(
            "SELECT value FROM preferences WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn set_meta(db: &Connection, key: &str, value: &str) -> Result<(), Error> {
    db.execute(
        "INSERT INTO preferences VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [key, value],
    )?;
    Ok(())
}

fn get_issue(db: &Connection, query: &str, key: &str) -> Result<Option<Issue>, Error> {
    let bytes: Option<Vec<u8>> = db.query_row(query, [key], |row| row.get(0)).optional()?;
    bytes.as_deref().map(decode).transpose()
}

fn open_issue(
    db: &Connection,
    run: &str,
    group: &str,
    operation: &str,
) -> Result<Option<Issue>, Error> {
    let bytes: Option<Vec<u8>> = db.query_row(
        "SELECT issue FROM problems WHERE run = ?1 AND group_key = ?2 AND operation = ?3 AND open = 1
         ORDER BY updated DESC, rowid DESC LIMIT 1",
        params![run, group, operation], |row| row.get(0),
    ).optional()?;
    bytes.as_deref().map(decode).transpose()
}

fn recover(db: &Connection, mut issue: Issue, now: i64, automatic: bool) -> Result<(), Error> {
    issue.summary.outcome = if automatic {
        Outcome::AutomaticRecovery
    } else {
        Outcome::SucceededLater
    };
    issue.unread = false;
    issue.updated_at = now;
    db.execute(
        "UPDATE problems SET open = 0, updated = ?1, issue = ?2 WHERE id = ?3",
        params![now, encode(&issue)?, issue.id.to_string()],
    )?;
    Ok(())
}

pub(super) fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(value).map_err(|_| Error::Storage)
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(value: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(value).map_err(|_| Error::Storage)
}
