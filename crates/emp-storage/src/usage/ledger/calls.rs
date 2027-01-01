use super::*;

mod report;
pub use report::CallFilter;

fn recovery_sql(prior: &str) -> String {
    include_str!("calls/recovery.sql").replace("{prior}", prior)
}

const CREATE_RECOVERY_INDEX: &str = "CREATE INDEX IF NOT EXISTS call_recovery_from
    ON call_records(operation, CAST(CASE WHEN json_valid(facts)
        THEN json_extract(facts,'$.continuation_recovery_from') END AS TEXT))
    WHERE CAST(CASE WHEN json_valid(facts)
        THEN json_extract(facts,'$.continuation_recovery_from') END AS TEXT) IS NOT NULL;";

pub(super) fn initialize(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS aggregate_bindings (caller TEXT NOT NULL, thread TEXT NOT NULL, model TEXT NOT NULL, owner TEXT NOT NULL, source TEXT, PRIMARY KEY(caller,thread,model));
        CREATE TABLE IF NOT EXISTS aggregate_cursors (model TEXT PRIMARY KEY, next INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS call_records (
        request_id TEXT NOT NULL, operation TEXT NOT NULL, started_at REAL NOT NULL,
        finished_at REAL NOT NULL, provider_id TEXT NOT NULL, account_id TEXT NOT NULL,
        model_id TEXT NOT NULL, session_id TEXT NOT NULL, state TEXT NOT NULL, facts TEXT NOT NULL,
        delivery TEXT, PRIMARY KEY(request_id, operation));
        CREATE TABLE IF NOT EXISTS team_outbox (
            scope TEXT NOT NULL, event_id TEXT NOT NULL, payload TEXT NOT NULL,
            PRIMARY KEY(scope,event_id));
        CREATE INDEX IF NOT EXISTS call_period ON call_records(started_at);
        CREATE INDEX IF NOT EXISTS call_session ON call_records(session_id);",
    )?;
    connection.execute_batch(CREATE_RECOVERY_INDEX)?;
    if !rows(connection, "PRAGMA table_info(aggregate_bindings)", &[])?
        .iter()
        .any(|column| column["name"] == "source")
    {
        connection.execute_batch("ALTER TABLE aggregate_bindings ADD COLUMN source TEXT")?;
    }
    Ok(())
}

pub(super) fn compact_recovery_index(transaction: &rusqlite::Transaction<'_>) -> Result<()> {
    let partial = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_index_list('call_records')
         WHERE name='call_recovery_from' AND partial=1)",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !partial {
        transaction.execute_batch("DROP INDEX IF EXISTS call_recovery_from;")?;
        transaction.execute_batch(CREATE_RECOVERY_INDEX)?;
    }
    Ok(())
}

pub(super) fn restore_auxiliary_usage(
    ledger: &UsageLedger,
    connection: &mut Connection,
) -> Result<()> {
    let missing = rows(connection, "SELECT facts,finished_at FROM call_records c
        WHERE operation IN ('memory_extraction','memory_consolidation','history_summary')
        AND CASE WHEN json_valid(facts) THEN
            json_type(facts,'$.usage_event_id')='text'
            AND NOT EXISTS(SELECT 1 FROM usage_events u WHERE u.id=json_extract(c.facts,'$.usage_event_id'))
        END", &[])?;
    let transaction = connection.transaction()?;
    for record in missing {
        let mut event: Value = serde_json::from_str(record["facts"].as_str().ok_or(UsageError)?)
            .map_err(|_| UsageError)?;
        if !records_usage(&event) {
            continue;
        }
        if event["usage_turn"].is_null() {
            event["usage_turn"] = event["turn_id"].clone();
        }
        if event["route_model"].is_null() {
            event["route_model"] = event["model_id"].clone();
        }
        let observed = record["finished_at"].as_f64().ok_or(UsageError)?;
        let quote = match event["team_estimated_usd_nanos"].as_u64() {
            Some(cost) => json!({"cost_nanos":cost, "rates":{}}),
            None => ledger.usage_quote(&event)?,
        };
        let usage = UsageEntry {
            id: event["usage_event_id"].as_str().ok_or(UsageError)?.into(),
            quote,
        };
        insert_usage(&transaction, &event, observed, &usage)?;
    }
    transaction.commit()?;
    Ok(())
}

pub(super) fn request_id(event: &Value, started: f64, finished: f64) -> Result<&str> {
    let id = text(event, "request_id", "");
    if id.is_empty() || id.len() > 256 || !started.is_finite() || !finished.is_finite() {
        return Err(UsageError);
    }
    Ok(id)
}

fn allowlisted_facts(event: &Value) -> Value {
    let mut result = Map::new();
    for field in [
        "request_id",
        "caller_id",
        "caller_name",
        "client_kind",
        "peer_ip",
        "aggregate_model",
        "aggregate_source",
        "route",
        "client_model",
        "upstream_model",
        "response_model",
        "provider_id",
        "model_id",
        "account_id",
        "session_id",
        "thread_id",
        "turn_id",
        "parent_thread_id",
        "session_kind",
        "resolved_protocol",
        "transport",
        "response_model_source",
        "model_name_status",
        "model_declarations",
        "selected_name",
        "provider_name",
        "requested_effort",
        "reported_effort",
        "requested_service_tier",
        "reported_service_tier",
        "service_tier",
        "performance_schema",
        "speed_mode",
        "response_status",
        "error_class",
        "error_origin",
        "error_code",
        "failure_reason",
        "answer_not_sent",
        "status",
        "success",
        "duration_ms",
        "ttft_ms",
        "first_content_ms",
        "tokens_per_second",
        "generation_tokens_per_second",
        "generation_ms",
        "attempts",
        "retry_after_seconds",
        "continuation_recovery_from",
        "output_emitted",
        "tool_activity",
        "retries",
        "attempt_routes",
        "usage_response_id",
        "usage_turn",
        "route_model",
        "input_tokens",
        "output_tokens",
        "cached_input_tokens",
        "cache_write_tokens",
        "cache_write_1h_tokens",
        "reasoning_tokens",
        "usage_category",
        "usage_owner",
        "image_credit_cost_nanos",
    ] {
        if let Some(value) = event.get(field) {
            let value = match value {
                Value::String(text)
                    if text.len() <= 4096 && !text.chars().any(char::is_control) =>
                {
                    value.clone()
                }
                Value::Null
                    if matches!(
                        field,
                        "caller_id"
                            | "caller_name"
                            | "client_kind"
                            | "client_model"
                            | "parent_thread_id"
                            | "peer_ip"
                            | "provider_name"
                            | "reported_effort"
                            | "reported_service_tier"
                            | "requested_effort"
                            | "selected_name"
                            | "session_kind"
                            | "thread_id"
                            | "turn_id"
                    ) =>
                {
                    continue;
                }
                Value::Number(_) | Value::Bool(_) | Value::Null => value.clone(),
                Value::Array(items)
                    if matches!(field, "model_declarations" | "retries" | "attempt_routes") =>
                {
                    json!(items.iter().take(16).collect::<Vec<_>>())
                }
                _ => continue,
            };
            result.insert(field.into(), value);
        }
    }
    Value::Object(result)
}

impl UsageLedger {
    pub fn image_credit_cost(&self, provider: &str, since: i64) -> Result<(i64, i64)> {
        let mut writer = self.writer.lock().map_err(|_| UsageError)?;
        Ok(self.database(&mut writer)?.reader()?.query_row(
            "SELECT COALESCE(SUM(json_extract(facts,'$.image_credit_cost_nanos')),0),
                    COUNT(CASE WHEN json_type(facts,'$.image_credit_cost_nanos')='null' THEN 1 END)
             FROM call_records WHERE provider_id=? AND started_at>=? AND operation IN ('image_generation','image_edit')",
            params![provider, since],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }
    pub fn query_callers(
        &self,
        start: f64,
        end: f64,
        device_ids: Option<&[&str]>,
    ) -> Result<Value> {
        if !Self::valid_period(start, end, "all") {
            return Err(UsageError);
        }
        if device_ids.is_some_and(<[_]>::is_empty) {
            return Ok(json!({"start":start,"end":end,"rows":[]}));
        }
        let mut writer = self.writer.lock().map_err(|_| UsageError)?;
        let connection = self.database(&mut writer)?.reader()?;
        let probes = emp_domain::MODEL_TEST_OPERATIONS.map(|_| "?").join(",");
        let mut args = [SqlValue::Real(start), SqlValue::Real(end)]
            .into_iter()
            .chain(emp_domain::MODEL_TEST_OPERATIONS.map(|name| SqlValue::Text(name.into())))
            .collect::<Vec<_>>();
        let (detail, group, selection) = if let Some(ids) = device_ids {
            args.push(SqlValue::Text(json!(ids).to_string()));
            (
                "COALESCE(NULLIF(json_extract(c.facts,'$.upstream_model'),''),NULLIF(c.model_id,'')) AS usage_model,",
                "caller_id,usage_model",
                "AND json_extract(c.facts,'$.caller_id') IN (SELECT value FROM json_each(?))",
            )
        } else {
            (
                "json_extract(c.facts,'$.caller_name') AS caller_name,
                json_extract(c.facts,'$.client_kind') AS client_kind,
                GROUP_CONCAT(DISTINCT json_extract(c.facts,'$.peer_ip')) AS peer_ips,
                c.operation,c.provider_id,c.account_id,c.model_id,",
                "caller_id,caller_name,client_kind,c.operation,c.provider_id,c.account_id,c.model_id",
                "",
            )
        };
        let grouped = format!("SELECT
            COALESCE(json_extract(c.facts,'$.caller_id'),'unknown') AS caller_id,
            {detail}
            COUNT(*) AS calls,SUM(c.state='completed') AS completed,
            SUM(json_extract(c.facts,'$.input_tokens')) AS input_tokens,
            SUM(json_extract(c.facts,'$.output_tokens')) AS output_tokens,
            SUM(json_extract(c.facts,'$.cached_input_tokens')) AS cached_input_tokens,
            COUNT(CASE WHEN json_type(c.facts,'$.input_tokens')='integer'
                AND json_type(c.facts,'$.output_tokens')='integer' THEN 1 END) AS reported_calls,
            SUM(json_extract(c.facts,'$.duration_ms')) AS duration_ms,
            SUM(CASE WHEN u.price_issue IS NULL THEN u.cost_nanos END) AS cost_nanos,
            COUNT(CASE WHEN u.price_issue IS NULL THEN u.cost_nanos END) AS priced_calls
            FROM ({}) AS c LEFT JOIN accounted_usage u ON u.id=json_extract(c.facts,'$.usage_event_id')
            WHERE c.started_at>=? AND c.started_at<?
            AND c.operation NOT IN ({probes}) {selection}
            GROUP BY {group}", crate::usage::call_outcome::REPORT_CALLS);
        let report = if device_ids.is_some() {
            let mut device_rows = rows(&connection, &format!(
                "WITH model_usage AS ({grouped})
                SELECT caller_id,SUM(calls) AS calls,SUM(completed) AS completed,
                    SUM(input_tokens) AS input_tokens,SUM(output_tokens) AS output_tokens,
                    SUM(cached_input_tokens) AS cached_input_tokens,SUM(reported_calls) AS reported_calls,
                    SUM(duration_ms) AS duration_ms,SUM(cost_nanos) AS cost_nanos,SUM(priced_calls) AS priced_calls,
                    json_group_array(json_object(
                        'model',usage_model,'calls',calls,'input_tokens',input_tokens,'output_tokens',output_tokens,
                        'reported_calls',reported_calls,'cost_nanos',cost_nanos,'priced_calls',priced_calls
                    ) ORDER BY calls DESC,usage_model) AS models
                FROM model_usage GROUP BY caller_id"
            ), &args)?;
            for row in &mut device_rows {
                row["models"] = serde_json::from_str(row["models"].as_str().ok_or(UsageError)?)
                    .map_err(|_| UsageError)?;
            }
            device_rows
        } else {
            rows(&connection, &format!("{grouped} ORDER BY {group}"), &args)?
        };
        Ok(json!({"start":start,"end":end,"rows":report}))
    }

    /// The last completed conversation turn identifies its account across restarts.
    /// Auxiliary jobs must never replace the conversation's selected route.
    pub fn latest_conversation_call(&self, thread: &str) -> Result<Option<Value>> {
        self.latest_conversation_call_for(thread, None, None)
    }

    pub fn latest_conversation_call_for(
        &self,
        thread: &str,
        caller: Option<&str>,
        turn: Option<&str>,
    ) -> Result<Option<Value>> {
        let mut writer = self.writer.lock().map_err(|_| UsageError)?;
        let connection = self.database(&mut writer)?.reader()?;
        rows(
            &connection,
            "SELECT facts FROM call_records WHERE session_id=? AND operation='responses'
             AND state='completed' AND COALESCE(json_extract(facts,'$.session_kind'),'')
             NOT IN ('review','memory','memory_extraction','memory_consolidation','composer_predictions')
             AND (?2 IS NULL OR COALESCE(json_extract(facts,'$.caller_id'),'local')=?2)
             AND (?3 IS NULL OR json_extract(facts,'$.turn_id')=?3)
             ORDER BY finished_at DESC,request_id DESC LIMIT 1",
            &[
                SqlValue::Text(thread.into()),
                caller.map_or(SqlValue::Null, |caller| SqlValue::Text(caller.into())),
                turn.map_or(SqlValue::Null, |turn| SqlValue::Text(turn.into())),
            ],
        )?
        .first()
        .map(|row| {
            serde_json::from_str(row["facts"].as_str().ok_or(UsageError)?).map_err(|_| UsageError)
        })
        .transpose()
    }

    pub fn record_call(&self, event: &Value, started: f64, finished: f64) -> Result<()> {
        let id = request_id(event, started, finished)?;
        let usage = self.prepare_usage(event).ok();
        self.write(|connection| {
            let transaction = connection.transaction()?;
            Self::insert_call(&transaction, event, id, started, finished, usage.as_ref())?;
            transaction.commit()?;
            Ok(())
        })
    }

    pub(super) fn insert_call(
        transaction: &rusqlite::Transaction<'_>,
        event: &Value,
        id: &str,
        started: f64,
        finished: f64,
        usage: Option<&UsageEntry>,
    ) -> Result<()> {
        let mut record = allowlisted_facts(event);
        if let Some(usage) = usage {
            record["usage_event_id"] = json!(usage.id);
        }
        let state = crate::usage::call_state(event);
        let operation = text(event, "route", "responses");
        record["state"] = json!(state);
        record["started_at"] = json!(started);
        record["finished_at"] = json!(finished);
        let session = text(&record, "thread_id", text(&record, "session_id", "")).to_owned();
        record["session_id"] = json!(session);
        let team = match (
            event["team_usage"]["scope"].as_str(),
            event["team_usage"]["share"].as_str(),
            usage,
        ) {
            (Some(scope), Some(share), Some(usage))
                if event["attempts"]
                    .as_u64()
                    .is_some_and(|attempts| attempts > 0)
                    && !emp_domain::MODEL_TEST_OPERATIONS.contains(&operation) =>
            {
                let has_usage: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM usage_events WHERE id=?)",
                    [&usage.id],
                    |row| row.get(0),
                )?;
                if !has_usage && usage.quote["price_issue"].is_null() {
                    record["team_estimated_usd_nanos"] = usage.quote["cost_nanos"].clone();
                }
                Some((scope, share))
            }
            _ => None,
        };
        transaction.execute("INSERT INTO call_records
            (request_id,operation,started_at,finished_at,provider_id,account_id,model_id,session_id,state,facts)
            VALUES (?,?,?,?,?,?,?,?,?,?) ON CONFLICT(request_id,operation) DO UPDATE SET
            started_at=excluded.started_at,finished_at=excluded.finished_at,provider_id=excluded.provider_id,
            account_id=excluded.account_id,model_id=excluded.model_id,session_id=excluded.session_id,
            state=excluded.state,facts=CASE
                WHEN NOT json_valid(call_records.facts) OR NOT json_valid(excluded.facts) THEN excluded.facts
                WHEN json_type(excluded.facts,'$.continuation_recovery_from') IS NULL
                 AND json_type(call_records.facts,'$.continuation_recovery_from') IS NOT NULL
                THEN json_set(excluded.facts,'$.continuation_recovery_from',
                              call_records.facts -> '$.continuation_recovery_from')
                ELSE excluded.facts END", params![id, operation,
            started, finished, text(event,"provider_id",""), text(event,"account_id",""),
            text(event,"model_id",""), &session, state, record.to_string()])?;
        if let Some((scope, share)) = team {
            Self::insert_team_event(transaction, scope, share, id, operation, event)?;
        }
        Ok(())
    }

    pub fn record_call_delivery(&self, id: &str, operation: &str, delivery: &Value) -> Result<()> {
        let delivery: Map<String, Value> = [
            "delivery",
            "downstream_terminal",
            "duration_ms",
            "writes_completed",
            "error_origin",
            "error_code",
            "last_phase",
            "response_status",
        ]
        .into_iter()
        .filter_map(|key| delivery.get(key).map(|value| (key.into(), value.clone())))
        .collect();
        self.write(|connection| {
            connection.execute(
                "UPDATE call_records SET delivery=? WHERE request_id=? AND operation=?",
                params![Value::Object(delivery).to_string(), id, operation],
            )?;
            Ok(())
        })
    }
}

impl UsageLedger {
    pub fn continuation_recoveries(
        &self,
        references: &[String],
    ) -> Result<std::collections::HashMap<String, bool>> {
        if references.is_empty() {
            return Ok(Default::default());
        }
        use rusqlite::OptionalExtension;
        let database = self.reader()?;
        let mut lookup = database.connection.prepare(&format!(
            "SELECT EXISTS({}) FROM call_records AS prior
             WHERE prior.request_id=? AND prior.operation='responses' AND prior.state='recovery_required'",
            recovery_sql("prior"),
        ))?;
        let mut result = std::collections::HashMap::new();
        for reference in references {
            if let Some(recovered) = lookup.query_row([reference], |row| row.get(0)).optional()? {
                result.insert(reference.clone(), recovered);
            }
        }
        Ok(result)
    }
}
