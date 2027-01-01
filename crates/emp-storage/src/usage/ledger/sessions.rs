//! Session attribution indexes existing accounting events without recounting them.
use super::*;

pub struct SessionBillPage {
    pub offset: usize,
    pub limit: usize,
    pub sort: String,
    pub matching_sessions: Option<Vec<String>>,
}

const CREATE_SESSIONS: &str = "CREATE TABLE usage_sessions (
    event_id TEXT NOT NULL, session_id TEXT NOT NULL,
    PRIMARY KEY(event_id,session_id)) WITHOUT ROWID;";

pub(super) fn legacy_layout(connection: &Connection) -> Result<bool> {
    connection
        .query_row(
            "SELECT wr=0 FROM pragma_table_list('usage_sessions') WHERE schema='main'",
            [],
            |row| row.get(0),
        )
        .map_err(Into::into)
}

pub(super) fn compact(tx: &rusqlite::Transaction<'_>) -> Result<bool> {
    if !legacy_layout(tx)? {
        return Ok(false);
    }
    tx.execute_batch("ALTER TABLE usage_sessions RENAME TO old_usage_sessions;")?;
    tx.execute_batch(CREATE_SESSIONS)?;
    tx.execute_batch(
        "INSERT INTO usage_sessions SELECT * FROM old_usage_sessions ORDER BY event_id,session_id;
        DROP TABLE old_usage_sessions;",
    )?;
    report_hours::install(tx)?;
    Ok(true)
}

pub(super) fn initialize(connection: &Connection) -> Result<()> {
    if connection.table_exists(None, "usage_sessions")? {
        return Ok(());
    }
    let transaction = connection.unchecked_transaction()?;
    transaction.execute_batch(CREATE_SESSIONS)?;
    transaction.execute_batch(
        "INSERT OR IGNORE INTO usage_sessions
         SELECT json_extract(facts,'$.usage_event_id'),session_id FROM call_records
         WHERE length(session_id) BETWEEN 1 AND 256
           AND CASE WHEN json_valid(facts) THEN
               json_type(facts,'$.usage_event_id')='text'
               AND length(json_extract(facts,'$.usage_event_id')) BETWEEN 1 AND 256
           END;",
    )?;
    transaction.commit()?;
    Ok(())
}

pub(super) fn remember(connection: &Connection, id: &str, session: &str) -> Result<()> {
    if !session.is_empty() && session.len() <= 256 && !session.chars().any(char::is_control) {
        connection
            .prepare_cached("INSERT OR IGNORE INTO usage_sessions VALUES (?,?)")?
            .execute(params![id, session])?;
    }
    Ok(())
}

pub(super) fn cached_usage<'a>(
    cache: &'a mut Option<read_cache::CachedRows>,
    ledger: &UsageLedger,
    filter: &UsageSeriesFilter,
    cancelled: Option<Arc<AtomicBool>>,
) -> Result<read_cache::QueryConnection<'a>> {
    let events = format!(
        "SELECT * FROM {} WHERE observed_at>=?1 AND observed_at<?2",
        source()
    );
    let minutes = format!(
        "SELECT CAST(u.observed_at/60 AS INTEGER)*60 AS observed_at,
            u.category,u.owner,u.model,{}
         FROM cached_rows u WHERE u.observed_at>=?1 AND u.observed_at<?2
         GROUP BY 1,2,3,4",
        series::aggregate()
    );
    let start = (filter.start / 60.).floor() * 60.;
    let end = (filter.end / 60.).ceil() * 60.;
    let (connection, ()) = read_cache::CachedRows::select(
        cache,
        ledger,
        &[("cached_rows", &events), ("cached_minutes", &minutes)],
        "observed_at",
        start..end,
        cancelled,
        |_| Ok(()),
    )?;
    Ok(connection)
}

pub(super) fn source() -> String {
    format!(
        "(SELECT u.id,u.observed_at,u.category,u.owner,u.model,u.route_model,u.cost_nanos,u.price_issue,{},
          COALESCE((SELECT MIN(s.session_id) FROM usage_sessions s
          WHERE s.event_id=u.id HAVING COUNT(*)=1),'') AS session_id
          FROM {RESOLVED_USAGE} u)",
        TOKEN_FIELDS.iter().map(|field| format!("u.{field}")).collect::<Vec<_>>().join(",")
    )
}

impl UsageLedger {
    pub fn session_ids(&self, filter: &UsageSeriesFilter) -> Result<Vec<String>> {
        let (selection, args) = series::selection(filter, false)?;
        let connection = self.reader()?;
        let values = rows(
            &connection,
            &format!(
                "SELECT DISTINCT u.session_id FROM {} u WHERE {selection} AND u.session_id!=''",
                source()
            ),
            &args,
        )?;
        Ok(values
            .into_iter()
            .filter_map(|row| row["session_id"].as_str().map(str::to_owned))
            .collect())
    }

    pub fn query_sessions(
        &self,
        filter: &UsageSeriesFilter,
        page: &SessionBillPage,
        scope: Option<&SessionScope>,
        now: f64,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<Value> {
        let order = match page.sort.as_str() {
            "recent" => "last_at DESC,session_id",
            "tokens" => "input_tokens+output_tokens DESC,session_id",
            "cost" => "cost_nanos DESC,session_id",
            _ => return Err(UsageError),
        };
        if !(1..=100).contains(&page.limit) || page.offset > i64::MAX as usize {
            return Err(UsageError);
        }
        let (mut selection, mut args) = series::selection(filter, scope.is_some())?;
        let session = if scope.is_some() {
            "conversation_id"
        } else {
            "session_id"
        };
        if let Some(ids) = &page.matching_sessions {
            selection.push_str(&format!(
                " AND u.{session} IN (SELECT value FROM json_each(?))"
            ));
            args.push(SqlValue::Text(json!(ids).to_string()));
        }
        let mut cache = self.reports.usage.lock().map_err(|_| UsageError)?;
        let connection = cached_usage(&mut cache, self, filter, cancelled)?;
        connection.execute_batch("DROP TABLE IF EXISTS session_bills")?;
        let source = scoped_source(&connection, scope, "cached_rows")?;
        connection.execute(
            &format!(
                "CREATE TEMP TABLE session_bills AS SELECT u.{session} AS session_id,
                MIN(u.observed_at) AS first_at,MAX(u.observed_at) AS last_at,{}
                FROM {source} u WHERE {selection} GROUP BY u.{session}",
                series::aggregate()
            ),
            params_from_iter(&args),
        )?;
        let totals = rows(
            &connection,
            &format!("SELECT {} FROM session_bills u", series::sum_fields()),
            &[],
        )?;
        let unassigned = rows(
            &connection,
            "SELECT * FROM session_bills WHERE session_id=''",
            &[],
        )?;
        let total: i64 = connection.query_row(
            "SELECT COUNT(*) FROM session_bills WHERE session_id!=''",
            [],
            |row| row.get(0),
        )?;
        let records = rows(
            &connection,
            &format!(
                "SELECT * FROM session_bills WHERE session_id!='' ORDER BY {order} LIMIT ? OFFSET ?"
            ),
            &[
                SqlValue::Integer(page.limit as i64),
                SqlValue::Integer(page.offset as i64),
            ],
        )?;
        Ok(
            json!({"start":filter.start,"end":filter.end,"offset":page.offset,"limit":page.limit,
            "total":total,"records":records,"totals":totals.first(),"unassigned":unassigned.first(),
            "pricing":self.prices.snapshot(now),"currency":"USD"}),
        )
    }
}

pub(super) fn scoped_source(
    connection: &Connection,
    scope: Option<&SessionScope>,
    source: &str,
) -> Result<String> {
    let Some(scope) = scope else {
        return Ok(source.to_owned());
    };
    connection.execute_batch("DROP TABLE IF EXISTS conversation_scope")?;
    session_scope::install(scope, connection)?;
    Ok(format!(
        "(SELECT s.*,COALESCE((SELECT MIN(m.root_id) FROM usage_sessions e
          LEFT JOIN conversation_scope m ON m.thread_id=e.session_id WHERE e.event_id=s.id
          HAVING COUNT(DISTINCT COALESCE(m.root_id,''))=1),'') AS conversation_id,
          COALESCE(n.name,'') AS session_name,COALESCE(n.kind,'shared') AS session_kind
          FROM {} s LEFT JOIN conversation_scope n ON n.thread_id=s.session_id)",
        source
    ))
}
