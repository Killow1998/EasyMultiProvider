use super::{
    Connection, Path, Result, UsageError, UsageLedger, calls,
    database::{Paths, open},
    sessions,
};
use rusqlite::{OpenFlags, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use std::fs;

const MAX_REBUILT_PAGES_PER_RECLAIMED_PAGE: u32 = 4;

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Legacy,
    Retry,
    Reclaimable,
    Current,
}

#[derive(Serialize)]
pub struct LedgerMaintenance {
    state: State,
    last_reclaimed_bytes: Option<i64>,
}

impl LedgerMaintenance {
    fn inspect(connection: &Connection) -> Result<Self> {
        let db = connection.unchecked_transaction()?;
        let (pending, last_reclaimed_bytes) = if db.table_exists(None, "ledger_maintenance")? {
            db.query_row(
                "SELECT legacy_reclaim_pending,last_reclaimed_bytes FROM ledger_maintenance WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or_default()
        } else {
            (false, None)
        };
        let state = if sessions::legacy_layout(&db)? {
            State::Legacy
        } else if pending {
            State::Retry
        } else if worthwhile(&db)? {
            State::Reclaimable
        } else {
            State::Current
        };
        Ok(Self {
            state,
            last_reclaimed_bytes,
        })
    }
}

#[derive(Serialize)]
pub struct LedgerCompaction {
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub reclaimed_bytes: u64,
}

impl LedgerCompaction {
    fn measured(before_bytes: u64, after_bytes: u64) -> Self {
        Self {
            before_bytes,
            after_bytes,
            reclaimed_bytes: before_bytes.saturating_sub(after_bytes),
        }
    }
}

impl UsageLedger {
    pub fn maintenance_status(path: &Path) -> Result<Option<LedgerMaintenance>> {
        let paths = Paths::new(path.to_owned());
        if paths.inspect()?.main.is_none() {
            return Ok(None);
        }
        let db = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        LedgerMaintenance::inspect(&db).map(Some)
    }

    pub fn maintain_after_shutdown(&self) -> Result<Option<LedgerCompaction>> {
        *self.reports.usage.lock().map_err(|_| UsageError)? = None;
        *self.reports.calls.lock().map_err(|_| UsageError)? = None;
        *self.writer.lock().map_err(|_| UsageError)? = None;
        if self.paths.inspect()?.main.is_none() {
            return Ok(None);
        }
        let db = open(&self.paths.main, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        if LedgerMaintenance::inspect(&db)?.state == State::Current {
            return Ok(None);
        }
        self.paths.compact(db).map(Some)
    }

    pub fn compact_offline(path: &Path) -> Result<LedgerCompaction> {
        let paths = Paths::new(path.to_owned());
        if paths.inspect()?.main.is_none() {
            return Err(UsageError);
        }
        let before_bytes = paths.disk_bytes()?;
        paths.compact(open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?)?;
        Ok(LedgerCompaction::measured(
            before_bytes,
            paths.disk_bytes()?,
        ))
    }
}

impl Paths {
    fn compact(&self, mut db: Connection) -> Result<LedgerCompaction> {
        db.pragma_update(None, "synchronous", "FULL")?;
        db.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        let result = compact(self, &mut db)?;
        db.close().map_err(|_| UsageError)?;
        Ok(result)
    }
}

fn worthwhile(db: &Connection) -> Result<bool> {
    let free_pages: u32 = db.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
    let checkpoint_pages: u32 =
        db.pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))?;
    if free_pages == 0 || free_pages < checkpoint_pages {
        return Ok(false);
    }
    let pages: u32 = db.pragma_query_value(None, "page_count", |row| row.get(0))?;
    let live_pages = pages.saturating_sub(free_pages);
    Ok(free_pages >= live_pages.div_ceil(MAX_REBUILT_PAGES_PER_RECLAIMED_PAGE))
}

fn compact(paths: &Paths, db: &mut Connection) -> Result<LedgerCompaction> {
    check(db)?;
    checkpoint(db)?;
    let before_bytes = fs::metadata(&paths.main)?.len();
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let migrated = sessions::compact(&tx)?;
    calls::compact_recovery_index(&tx)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS ledger_maintenance (
            id INTEGER PRIMARY KEY CHECK(id=1),
            legacy_reclaim_pending INTEGER NOT NULL,
            last_reclaimed_bytes INTEGER
         );",
    )?;
    tx.execute(
        "INSERT INTO ledger_maintenance(id,legacy_reclaim_pending) VALUES(1,?)
         ON CONFLICT(id) DO UPDATE SET legacy_reclaim_pending=
             MAX(ledger_maintenance.legacy_reclaim_pending,excluded.legacy_reclaim_pending)",
        [migrated],
    )?;
    tx.commit()?;
    db.execute_batch("VACUUM")?;
    check(db)?;
    checkpoint(db)?;
    let result = LedgerCompaction::measured(before_bytes, fs::metadata(&paths.main)?.len());
    db.execute(
        "UPDATE ledger_maintenance SET legacy_reclaim_pending=0,last_reclaimed_bytes=? WHERE id=1",
        [i64::try_from(result.reclaimed_bytes).map_err(|_| UsageError)?],
    )?;
    Ok(result)
}

fn check(db: &Connection) -> Result<()> {
    if db.pragma_query_value(None, "quick_check", |row| row.get::<_, String>(0))? != "ok" {
        return Err(UsageError);
    }
    Ok(())
}

fn checkpoint(db: &Connection) -> Result<()> {
    if db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        row.get::<_, bool>(0)
    })? {
        return Err(UsageError);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::pricing::PriceCatalog;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::Arc;

    fn fixture() -> (tempfile::TempDir, UsageLedger) {
        let directory = emp_test_support::fixture_dir().unwrap();
        let ledger = UsageLedger::new(
            directory.path().join("usage.sqlite3"),
            Arc::new(PriceCatalog::new(directory.path().join("prices.json"), 1.)),
        );
        ledger
            .record_call(
                &serde_json::json!({"request_id":"fixture","route":"responses","success":true}),
                1.,
                2.,
            )
            .unwrap();
        (directory, ledger)
    }

    #[test]
    fn maintenance_only_rebuilds_current_ledgers_when_whole_page_savings_justify_it() {
        let (_directory, ledger) = fixture();
        let path = &ledger.paths.main;
        assert!(ledger.maintain_after_shutdown().unwrap().is_none());
        for name in super::super::USAGE_DATABASE_COMPANIONS {
            assert!(!path.with_file_name(name).try_exists().unwrap(), "{name}");
        }
        let initial = fs::metadata(path).unwrap().len();
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE churn (payload BLOB);
             INSERT INTO churn VALUES(zeroblob(32768));
             DELETE FROM churn;",
        )
        .unwrap();
        drop(db);
        let with_slack = fs::metadata(path).unwrap().len();
        assert!(with_slack > initial);
        assert!(ledger.maintain_after_shutdown().unwrap().is_none());
        assert_eq!(fs::metadata(path).unwrap().len(), with_slack);

        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE retained (payload BLOB);
             INSERT INTO retained VALUES(zeroblob(24*1024*1024));
             INSERT INTO churn VALUES(zeroblob(5*1024*1024));
             DELETE FROM churn;",
        )
        .unwrap();
        drop(db);
        assert!(ledger.maintain_after_shutdown().unwrap().is_none());

        let db = Connection::open(path).unwrap();
        db.execute("DELETE FROM retained", []).unwrap();
        drop(db);
        let observed = ledger.maintain_after_shutdown().unwrap().unwrap();
        assert!(observed.reclaimed_bytes >= 24 * 1024 * 1024);
        assert!(ledger.maintain_after_shutdown().unwrap().is_none());
    }

    #[test]
    fn maintenance_retries_after_legacy_table_commits_but_vacuum_fails() {
        let (_directory, ledger) = fixture();
        let path = &ledger.paths.main;
        drop(ledger.writer.lock().unwrap().take());
        let mut db = Connection::open(path).unwrap();
        db.execute_batch(
            "DROP TABLE usage_sessions;
             CREATE TABLE usage_sessions (
                 event_id TEXT NOT NULL, session_id TEXT NOT NULL,
                 PRIMARY KEY(event_id,session_id)
             );
             INSERT INTO usage_sessions VALUES('event','session');
             DROP INDEX call_recovery_from;
             CREATE INDEX call_recovery_from ON call_records(operation,
                 CAST(CASE WHEN json_valid(facts)
                 THEN json_extract(facts,'$.continuation_recovery_from') END AS TEXT));",
        )
        .unwrap();
        db.authorizer(Some(|context: AuthContext<'_>| {
            if matches!(context.action, AuthAction::Attach { .. }) {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }))
        .unwrap();
        assert!(compact(&ledger.paths, &mut db).is_err());
        assert!(!sessions::legacy_layout(&db).unwrap());
        assert!(
            db.query_row(
                "SELECT partial FROM pragma_index_list('call_records') WHERE name='call_recovery_from'",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        );
        assert!(!worthwhile(&db).unwrap());
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM usage_sessions", [], |row| row
                .get::<_, u32>(0))
                .unwrap(),
            1
        );
        drop(db);
        let status = UsageLedger::maintenance_status(path).unwrap().unwrap();
        assert!(status.state == State::Retry);
        assert!(status.last_reclaimed_bytes.is_none());
        assert!(ledger.maintain_after_shutdown().unwrap().is_some());
        assert!(ledger.maintain_after_shutdown().unwrap().is_none());
    }
}
