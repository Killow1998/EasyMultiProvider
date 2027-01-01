use super::pricing::PriceCatalog;
use super::{CATEGORIES, TOKEN_FIELDS, python_json, token_count};
use rusqlite::{
    Connection, params, params_from_iter,
    types::{Value as SqlValue, ValueRef},
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
pub struct UsageError;
impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Usage history is unavailable")
    }
}
impl std::error::Error for UsageError {}
impl From<rusqlite::Error> for UsageError {
    fn from(_: rusqlite::Error) -> Self {
        Self
    }
}
impl From<std::io::Error> for UsageError {
    fn from(_: std::io::Error) -> Self {
        Self
    }
}
mod affinity;
pub use affinity::AggregateBinding;
mod calls;
mod database;
pub use database::{USAGE_DATABASE_COMPANIONS, USAGE_DATABASE_NAME, backup_usage_database};
mod team;
pub use calls::CallFilter;
mod identities;
mod maintenance;
pub use maintenance::{LedgerCompaction, LedgerMaintenance};
mod query;
mod read_cache;
mod report_hours;
mod series;
pub use series::UsageSeriesFilter;
mod sessions;
pub use sessions::SessionBillPage;
mod session_scope;
pub use emp_domain::{SessionMetadata, SessionScope};

pub const RESOLVED_USAGE: &str = include_str!("../../../../contracts/usage-owners.sql");

type Result<T> = std::result::Result<T, UsageError>;

fn chart_bucket(span: f64) -> f64 {
    if span <= 3600.0 {
        600.0
    } else if span <= 86400.0 {
        3600.0
    } else {
        86400.0
    }
}

pub struct UsageLedger {
    paths: Arc<database::Paths>,
    pub prices: Arc<PriceCatalog>,
    writer: Mutex<Option<database::Database>>,
    reports: read_cache::ReadCache,
    write_error: AtomicBool,
}

struct UsageEntry {
    id: String,
    quote: Value,
}

const CREATE:&str="CREATE TABLE IF NOT EXISTS usage_events (
    id TEXT PRIMARY KEY, observed_at REAL NOT NULL, category TEXT NOT NULL, owner TEXT NOT NULL, model TEXT NOT NULL,
    service_tier TEXT NOT NULL, operation TEXT NOT NULL, input_tokens INTEGER, output_tokens INTEGER, cached_input_tokens INTEGER,
    cache_write_tokens INTEGER, cache_write_1h_tokens INTEGER, reasoning_tokens INTEGER, cost_nanos INTEGER, price_issue TEXT,
    price_key TEXT, price_fetched_at REAL, price_revision TEXT, rates TEXT NOT NULL);
    CREATE INDEX IF NOT EXISTS usage_period ON usage_events(observed_at);";
const INDEXES:&str="CREATE INDEX IF NOT EXISTS usage_match ON usage_events(match_key,origin);
    CREATE INDEX IF NOT EXISTS usage_owner_period ON usage_events(owner,observed_at);
    CREATE INDEX IF NOT EXISTS usage_turn ON usage_events(usage_turn,route_model,origin);
    CREATE TABLE IF NOT EXISTS usage_files(path TEXT PRIMARY KEY,checkpoint TEXT NOT NULL);
    DROP VIEW IF EXISTS accounted_usage;
    CREATE VIEW accounted_usage AS SELECT h.* FROM usage_events h WHERE h.origin='realtime' OR h.match_key=''
    OR NOT EXISTS(SELECT 1 FROM usage_events r WHERE r.origin='realtime' AND r.match_key=h.match_key)
    OR (SELECT COUNT(*) FROM usage_events r WHERE r.origin='realtime' AND r.match_key=h.match_key)
     < (SELECT COUNT(*) FROM usage_events p WHERE p.origin='history' AND p.match_key=h.match_key
        AND (p.observed_at<h.observed_at OR (p.observed_at=h.observed_at AND p.id<=h.id)));";
fn sql(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Number(value) => value
            .as_i64()
            .map(SqlValue::Integer)
            .unwrap_or_else(|| SqlValue::Real(value.as_f64().unwrap_or(0.0))),
        Value::String(value) => SqlValue::Text(value.clone()),
        _ => SqlValue::Text(value.to_string()),
    }
}
fn text<'a>(event: &'a Value, key: &str, default: &'a str) -> &'a str {
    event[key]
        .as_str()
        .filter(|v| !v.is_empty())
        .unwrap_or(default)
}
fn sha(value: &Value) -> String {
    format!("{:x}", Sha256::digest(python_json(value, true).as_bytes()))
}

fn records_usage(event: &Value) -> bool {
    let operation = event["route"].as_str().unwrap_or("");
    (matches!(
        operation,
        "responses"
            | "compact"
            | "history_summary"
            | "image_generation"
            | "image_edit"
            | "agent_task_recovery"
            | "memory_extraction"
            | "memory_consolidation"
            | "decisions"
    ) || emp_domain::MODEL_TEST_OPERATIONS.contains(&operation))
        && event["usage_category"]
            .as_str()
            .is_some_and(|value| CATEGORIES.contains(&value))
        && event["recovery_mode"] != "native_http_fallback"
}

fn prediction_failure_without_usage(event: &Value) -> bool {
    event["session_kind"] == "composer_predictions"
        && event["success"] == false
        && TOKEN_FIELDS
            .iter()
            .all(|field| token_count(event.get(field)).is_none())
}

impl UsageLedger {
    pub fn new(path: PathBuf, prices: Arc<PriceCatalog>) -> Self {
        Self {
            paths: Arc::new(database::Paths::new(path)),
            prices,
            writer: Mutex::default(),
            reports: read_cache::ReadCache::default(),
            write_error: AtomicBool::new(false),
        }
    }
    fn database<'a>(
        &self,
        writer: &'a mut Option<database::Database>,
    ) -> Result<&'a mut database::Database> {
        let files = self.paths.inspect()?;
        if let Some(database) = writer.as_ref()
            && database.files != files
        {
            if !database.files.replaced_by(&files) {
                return Err(UsageError);
            }
            *writer = None;
        }
        if writer.is_none() {
            *writer = Some(database::Database::writer(
                self.paths.clone(),
                |connection| self.initialize(connection),
            )?);
        }
        Ok(writer.as_mut().unwrap())
    }

    fn write<T>(&self, operation: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut writer = self.writer.lock().map_err(|_| UsageError)?;
        operation(&mut self.database(&mut writer)?.connection)
    }

    fn reader(&self) -> Result<database::Database> {
        let mut writer = self.writer.lock().map_err(|_| UsageError)?;
        self.database(&mut writer)?.reader()
    }

    fn initialize(&self, connection: &mut Connection) -> Result<()> {
        connection.execute_batch(CREATE)?;
        let columns = rows(connection, "PRAGMA table_info(usage_events)", &[])?;
        if !columns.iter().any(|row| row["name"] == "origin") {
            if connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM usage_events LIMIT 1)",
                [],
                |row| row.get::<_, bool>(0),
            )? {
                let backup = self.paths.main.with_extension("pre-v011.sqlite3");
                if !backup.try_exists()? {
                    database::backup(connection, &backup)?;
                }
            }
            let tx = connection.transaction()?;
            for (name, default) in [
                ("origin", "realtime"),
                ("usage_turn", ""),
                ("route_model", ""),
                ("match_key", ""),
            ] {
                tx.execute_batch(&format!(
                    "ALTER TABLE usage_events ADD COLUMN {name} TEXT NOT NULL DEFAULT '{default}'"
                ))?;
            }
            tx.commit()?;
        }
        connection.execute_batch(INDEXES)?;
        calls::initialize(connection)?;
        identities::initialize(connection)?;
        sessions::initialize(connection)?;
        calls::restore_auxiliary_usage(self, connection)?;
        report_hours::initialize(connection)?;
        Ok(())
    }
    fn prepare_usage(&self, event: &Value) -> Result<UsageEntry> {
        let response = event
            .get("usage_response_id")
            .filter(|value| value.as_str().is_some_and(|s| !s.is_empty()));
        let category = text(event, "usage_category", "");
        let owner = text(event, "usage_owner", "");
        let model = text(event, "upstream_model", "");
        let operation = text(event, "route", "");
        let id = if let Some(response) = response {
            sha(&json!([category, owner, model, operation, response]))
        } else if let Some(id) = event["observation_id"].as_str().filter(|s| !s.is_empty()) {
            id.to_owned()
        } else if let Some(request) = event["request_id"].as_str().filter(|s| !s.is_empty()) {
            sha(&json!([category, owner, model, operation, request]))
        } else {
            let mut bytes = [0; 16];
            getrandom::getrandom(&mut bytes).map_err(|_| UsageError)?;
            bytes.iter().map(|byte| format!("{byte:02x}")).collect()
        };
        Ok(UsageEntry {
            id,
            quote: self.usage_quote(event)?,
        })
    }
    fn usage_quote(&self, event: &Value) -> Result<Value> {
        let mut quote = self.prices.quote(event).map_err(|_| UsageError)?;
        if event["usage_issue"].as_str().is_some_and(|s| !s.is_empty()) {
            quote["cost_nanos"] = Value::Null;
            quote["price_issue"] = event["usage_issue"].clone();
            quote["rates"] = json!({});
        }
        Ok(quote)
    }
    pub fn record(&self, event: &Value, observed: f64) {
        if !records_usage(event) {
            return;
        }
        let result = (|| -> Result<()> {
            let usage = self.prepare_usage(event)?;
            self.write(|connection| {
                let transaction = connection.transaction()?;
                insert_usage(&transaction, event, observed, &usage)?;
                transaction.commit()?;
                Ok(())
            })
        })();
        if result.is_err() {
            self.write_error.store(true, Ordering::Release);
        }
    }
    pub fn record_completion(
        &self,
        event: &Value,
        observed: f64,
        started: f64,
        finished: f64,
    ) -> Result<()> {
        let diagnostic_only = prediction_failure_without_usage(event);
        let billable = records_usage(event) && !diagnostic_only;
        let result = (|| -> Result<()> {
            let request_id = calls::request_id(event, started, finished)?;
            let usage = match (billable, diagnostic_only) {
                (true, _) => Some(self.prepare_usage(event)?),
                (_, false) => self.prepare_usage(event).ok(),
                (_, true) => None,
            };
            self.write(|connection| {
                let transaction = connection.transaction()?;
                if let Some(usage) = usage.as_ref().filter(|_| billable) {
                    insert_usage(&transaction, event, observed, usage)?;
                }
                Self::insert_call(
                    &transaction,
                    event,
                    request_id,
                    started,
                    finished,
                    usage.as_ref(),
                )?;
                transaction.commit()?;
                Ok(())
            })
        })();
        if billable && result.is_err() {
            self.write_error.store(true, Ordering::Release);
        }
        result
    }
    pub fn history_checkpoint(&self, path: &str) -> Result<Option<Value>> {
        use rusqlite::OptionalExtension;
        let mut writer = self.writer.lock().map_err(|_| UsageError)?;
        let raw: Option<String> = self
            .database(&mut writer)?
            .reader()?
            .query_row(
                "SELECT checkpoint FROM usage_files WHERE path=?",
                [path],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|raw| serde_json::from_str(&raw).map_err(|_| UsageError))
            .transpose()
    }
    pub fn record_history(
        &self,
        events: &[(Value, f64)],
        path: &str,
        checkpoint: &Value,
    ) -> Result<()> {
        let usage = events
            .iter()
            .map(|(event, _)| self.prepare_usage(event))
            .collect::<Result<Vec<_>>>()?;
        self.write(|connection| {
            let transaction = connection.transaction()?;
            for (usage, (event, observed)) in usage.iter().zip(events) {
                insert_usage(&transaction, event, *observed, usage)?;
            }
            transaction.execute(
                "INSERT OR REPLACE INTO usage_files VALUES (?,?)",
                params![path, python_json(checkpoint, true)],
            )?;
            transaction.commit()?;
            Ok(())
        })
    }
    pub fn price_pending(&self, stop: &AtomicBool) {
        if self.price_pending_inner(stop).is_err() {
            self.write_error.store(true, Ordering::Release);
        }
    }
    fn price_pending_inner(&self, stop: &AtomicBool) -> Result<()> {
        while !stop.load(Ordering::Acquire) {
            let mut writer = self.writer.lock().map_err(|_| UsageError)?;
            if let Err(error) = self.paths.main.symlink_metadata()
                && error.kind() == std::io::ErrorKind::NotFound
            {
                return Ok(());
            }
            let connection = &mut self.database(&mut writer)?.connection;
            let pending = rows(
                connection,
                "SELECT * FROM usage_events WHERE price_issue IN ('unknown_model','missing_rate','unknown_tier') AND (cost_nanos IS NULL OR cost_nanos=0) AND input_tokens IS NOT NULL AND output_tokens IS NOT NULL AND price_revision != ? LIMIT 200",
                &[SqlValue::Text(self.prices.revision())],
            )?;
            if pending.is_empty() {
                return Ok(());
            }
            let tx = connection.transaction()?;
            for mut event in pending {
                event["upstream_model"] = event["model"].clone();
                for field in [
                    "cache_write_tokens",
                    "cache_write_1h_tokens",
                    "reasoning_tokens",
                ] {
                    if event[field].is_null() {
                        event.as_object_mut().unwrap().remove(field);
                    }
                }
                let quote = self.prices.quote(&event).map_err(|_| UsageError)?;
                let mut values = [
                    "cost_nanos",
                    "price_issue",
                    "price_key",
                    "price_fetched_at",
                    "price_revision",
                ]
                .map(|key| sql(&quote[key]))
                .to_vec();
                values.push(SqlValue::Text(quote["rates"].to_string()));
                values.push(sql(&event["id"]));
                tx.prepare_cached(
                    "UPDATE usage_events SET cost_nanos=?,price_issue=?,price_key=?,
                        price_fetched_at=?,price_revision=?,rates=?
                     WHERE id=? AND (cost_nanos IS NULL OR price_issue IN ('unknown_model','missing_rate'))"
                )?.execute(params_from_iter(values))?;
            }
            tx.commit()?;
        }
        Ok(())
    }
}
fn insert_usage(
    transaction: &rusqlite::Transaction<'_>,
    event: &Value,
    observed: f64,
    usage: &UsageEntry,
) -> Result<()> {
    let mut values = vec![
        SqlValue::Text(usage.id.clone()),
        SqlValue::Real(observed),
        SqlValue::Text(text(event, "usage_category", "").into()),
        SqlValue::Text(text(event, "usage_owner", "").into()),
        SqlValue::Text(text(event, "upstream_model", "").into()),
        SqlValue::Text(text(event, "service_tier", "default").into()),
        SqlValue::Text(text(event, "route", "").into()),
    ];
    for field in TOKEN_FIELDS {
        values.push(
            token_count(event.get(field))
                .map_or(SqlValue::Null, |value| SqlValue::Integer(value as i64)),
        );
    }
    for field in [
        "cost_nanos",
        "price_issue",
        "price_key",
        "price_fetched_at",
        "price_revision",
    ] {
        values.push(sql(&usage.quote[field]));
    }
    values.push(SqlValue::Text(usage.quote["rates"].to_string()));
    let turn = text(event, "usage_turn", "");
    let route_model = text(event, "route_model", "");
    let counts = ["input_tokens", "output_tokens", "cached_input_tokens"]
        .map(|key| token_count(event.get(key)));
    let match_key =
        if !turn.is_empty() && !route_model.is_empty() && counts.iter().all(Option::is_some) {
            sha(&json!([turn, route_model, counts]))
        } else {
            String::new()
        };
    values.extend([
        SqlValue::Text(text(event, "origin", "realtime").into()),
        SqlValue::Text(turn.into()),
        SqlValue::Text(route_model.into()),
        SqlValue::Text(match_key),
    ]);
    let fields = vec!["?"; values.len()].join(",");
    transaction
        .prepare_cached(&format!(
            "INSERT OR IGNORE INTO usage_events VALUES ({fields})"
        ))?
        .execute(params_from_iter(values))?;
    sessions::remember(
        transaction,
        &usage.id,
        text(event, "thread_id", text(event, "session_id", "")),
    )
}
fn rows(connection: &Connection, query: &str, parameters: &[SqlValue]) -> Result<Vec<Value>> {
    let mut statement = connection.prepare(query)?;
    let names = statement
        .column_names()
        .iter()
        .map(|name| name.to_string())
        .collect::<Vec<_>>();
    let rows = statement.query_map(params_from_iter(parameters), |row| {
        let mut value = Map::new();
        for (index, name) in names.iter().enumerate() {
            let item = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!(value),
                ValueRef::Real(value) => json!(value),
                ValueRef::Text(value) => json!(String::from_utf8_lossy(value)),
                ValueRef::Blob(_) => Value::Null,
            };
            value.insert(name.clone(), item);
        }
        Ok(Value::Object(value))
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}
