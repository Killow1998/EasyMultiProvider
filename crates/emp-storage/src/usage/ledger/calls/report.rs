use super::*;

const CALL_MODEL: &str = "CASE WHEN session_kind='review' OR upstream_model='codex-auto-review'
    THEN 'codex-auto-review' ELSE model_id END";

pub struct CallFilter {
    pub start: f64,
    pub end: f64,
    pub category: Option<String>,
    pub provider: Option<String>,
    pub account: Option<String>,
    pub model: Option<String>,
    pub models: Vec<String>,
    pub session: Option<String>,
    pub state: Option<String>,
    pub request: Option<String>,
    pub offset: usize,
    pub limit: usize,
    pub models_offset: usize,
    pub models_sort: String,
}

impl UsageLedger {
    pub fn query_calls(&self, filter: &CallFilter) -> Result<Value> {
        self.query_calls_with_progress(filter, |_, _| Ok(()), None)
    }

    pub fn query_calls_with_progress(
        &self,
        filter: &CallFilter,
        progress: impl Fn(i64, i64) -> std::io::Result<()> + Send + 'static,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<Value> {
        if !Self::valid_period(filter.start, filter.end, "all")
            || filter.limit == 0
            || filter.limit > 100
        {
            return Err(UsageError);
        }
        let mut conditions = vec!["started_at >= ?".to_owned(), "started_at < ?".to_owned()];
        let mut args = vec![SqlValue::Real(filter.start), SqlValue::Real(filter.end)];
        if filter.request.is_none() {
            for operation in emp_domain::MODEL_TEST_OPERATIONS {
                conditions.push("operation != ?".into());
                args.push(SqlValue::Text(operation.into()));
            }
        }
        for (column, value) in [
            ("provider_id", &filter.provider),
            ("account_id", &filter.account),
            (CALL_MODEL, &filter.model),
            ("session_id", &filter.session),
            ("state", &filter.state),
            ("request_id", &filter.request),
        ] {
            if let Some(value) = value {
                conditions.push(format!("{column}=?"));
                args.push(SqlValue::Text(value.clone()));
            }
        }
        if let Some(category) = &filter.category {
            if !CATEGORIES.contains(&category.as_str()) {
                return Err(UsageError);
            }
            conditions.push("usage_category=?".into());
            args.push(SqlValue::Text(category.clone()));
        }
        if !filter.models.is_empty() {
            if filter.models.len() > 64 {
                return Err(UsageError);
            }
            conditions.push(format!(
                "model_id IN ({})",
                vec!["?"; filter.models.len()].join(",")
            ));
            args.extend(filter.models.iter().cloned().map(SqlValue::Text));
        }
        let predicate = conditions.join(" AND ");
        let mut cache = self.reports.calls.lock().map_err(|_| UsageError)?;
        let facts = format!(
            include_str!("report_facts.sql"),
            crate::usage::call_outcome::REPORT_CALLS
        );
        let (connection, records) = read_cache::CachedRows::select(
            &mut cache,
            self,
            &[("cached_rows", &facts)],
            "started_at",
            filter.start..filter.end,
            cancelled,
            |snapshot| call_page(snapshot, filter, &predicate, &args),
        )?;
        query(&connection, filter, &predicate, &args, records, progress)
    }
}

fn query(
    connection: &Connection,
    filter: &CallFilter,
    predicate: &str,
    args: &[SqlValue],
    records: Vec<Value>,
    progress: impl Fn(i64, i64) -> std::io::Result<()> + Send + 'static,
) -> Result<Value> {
    connection
        .execute_batch("DROP TABLE IF EXISTS report_calls; DROP TABLE IF EXISTS report_models")?;
    let count: i64 = connection.query_row(
        &format!("SELECT COUNT(*) FROM cached_rows WHERE {predicate}"),
        params_from_iter(args),
        |row| row.get(0),
    )?;
    let total = count * 4;
    progress(0, total)?;
    connection.execute(
        &format!("CREATE TEMP TABLE report_calls AS SELECT * FROM cached_rows WHERE {predicate}"),
        params_from_iter(args),
    )?;
    progress(count, total)?;
    let mut summary = rows(connection, "SELECT COUNT(*) AS calls,
            SUM(input_tokens) AS input_tokens,
            SUM(output_tokens) AS output_tokens,
            SUM(CASE WHEN input_tokens >= cached_input_tokens THEN cached_input_tokens END) AS cached_input_tokens,
            SUM(CASE WHEN input_tokens >= cached_input_tokens THEN input_tokens END) AS cache_input_tokens,
            SUM(state='completed') AS completed,
            SUM(state='failed') AS failed,
            SUM(state='interrupted') AS interrupted,
            SUM(state='cancelled') AS cancelled,
            SUM(state='recovery_required') AS recovery_required,
            SUM(state='unknown') AS unknown,
            SUM(state IN ('completed','failed')) AS success_samples,
            AVG(CASE WHEN state='completed' THEN duration_ms END) AS duration_ms,
            AVG(CASE WHEN state='completed' THEN first_content_ms END) AS ttft_ms,
            COUNT(CASE WHEN state='completed' THEN first_content_ms END) AS ttft_samples,
            AVG(CASE WHEN state='completed' THEN generation_tokens_per_second END) AS tokens_per_second,
            COUNT(CASE WHEN state='completed' THEN generation_tokens_per_second END) AS tps_samples
            FROM report_calls", &[])?;
    progress(count * 2, total)?;
    let failures = rows(
        connection,
        "SELECT origin,code,status,COUNT(*) AS count FROM report_calls WHERE state='failed'
         GROUP BY origin,code,status ORDER BY count DESC,origin,code,status LIMIT 12",
        &[],
    )?;
    if let Some(summary) = summary.first_mut() {
        summary["failure_breakdown"] = json!(failures);
    }
    let model_order = match filter.models_sort.as_str() {
        "calls" => "calls DESC",
        "model" => "model_id ASC",
        "duration" => "duration_ms DESC",
        "ttft" => "ttft_ms DESC",
        "tps" => "tokens_per_second DESC",
        _ => return Err(UsageError),
    };
    connection.execute("CREATE TEMP TABLE report_models AS SELECT provider_id, account_id, model_id,
            upstream_model,
            speed_mode,
            requested_effort,
            reported_effort,
            COUNT(*) AS calls, SUM(state='completed') AS completed,
            AVG(CASE WHEN state='completed' THEN duration_ms END) AS duration_ms,
            AVG(CASE WHEN state='completed' THEN first_content_ms END) AS ttft_ms,
            AVG(CASE WHEN state='completed' THEN generation_tokens_per_second END) AS tokens_per_second
            FROM report_calls
            GROUP BY provider_id,account_id,model_id,upstream_model,speed_mode,requested_effort,reported_effort", [])?;
    progress(count * 3, total)?;
    let models_total: i64 =
        connection.query_row("SELECT COUNT(*) FROM report_models", [], |row| row.get(0))?;
    let model_args = [SqlValue::Integer(
        filter.models_offset.min(i64::MAX as usize) as i64,
    )];
    let models = rows(
        connection,
        &format!(
            "SELECT * FROM report_models ORDER BY {model_order},provider_id,account_id,model_id,upstream_model,speed_mode,requested_effort,reported_effort LIMIT 50 OFFSET ?"
        ),
        &model_args,
    )?;
    let bucket = chart_bucket(filter.end - filter.start);
    let periods = rows(connection, &format!("SELECT CAST((started_at-{})/{bucket} AS INTEGER)*{bucket}+{} AS start,
            COUNT(*) AS calls, AVG(CASE WHEN state='completed' THEN first_content_ms END) AS ttft_ms,
            COUNT(CASE WHEN state='completed' THEN first_content_ms END) AS ttft_samples,
            AVG(CASE WHEN state='completed' THEN generation_tokens_per_second END) AS tokens_per_second,
            COUNT(CASE WHEN state='completed' THEN generation_tokens_per_second END) AS tps_samples
            FROM report_calls GROUP BY CAST((started_at-{})/{bucket} AS INTEGER) ORDER BY start",filter.start,filter.start,filter.start), &[])?;
    progress(total, total)?;
    Ok(
        json!({"records":records,"total":count,"offset":filter.offset,"limit":filter.limit,
            "summary":summary.first(),"models":models,"periods":periods,"models_total":models_total,"models_offset":filter.models_offset,"models_limit":50,
            "start":filter.start,"end":filter.end,"bucket":bucket,"metric_schema":5}),
    )
}

fn call_page(
    snapshot: &Connection,
    filter: &CallFilter,
    predicate: &str,
    args: &[SqlValue],
) -> Result<Vec<Value>> {
    let paging = [
        SqlValue::Integer(filter.limit as i64),
        SqlValue::Integer(filter.offset.min(i64::MAX as usize) as i64),
    ];
    let mut statement = snapshot.prepare(&format!(
        include_str!("report_page.sql"),
        predicate = predicate,
        details = crate::usage::call_outcome::REPORT_CALLS,
        recovery = recovery_sql("source"),
    ))?;
    statement
        .query_map(params_from_iter(args.iter().chain(&paging)), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .map(|row| {
            let (raw, delivery, cost, state, recovery) = row?;
            let mut value: Value = serde_json::from_str(&raw).map_err(|_| UsageError)?;
            value["state"] = json!(state);
            if let Some(delivery) = delivery {
                value["delivery"] =
                    serde_json::from_str::<Value>(&delivery).map_err(|_| UsageError)?;
                if matches!(state.as_str(), "failed" | "recovery_required") {
                    for key in ["error_origin", "error_code"] {
                        if value[key].is_null() {
                            value[key] = value["delivery"][key].clone();
                        }
                    }
                }
            }
            if let Some(cost) = cost {
                value["pricing"] = serde_json::from_str::<Value>(&cost).map_err(|_| UsageError)?;
            }
            if let Some(recovery) = recovery {
                value["recovery_request_id"] = json!(recovery);
            }
            let facts = value.as_object_mut().unwrap();
            facts.remove("usage_event_id");
            facts.remove("team_estimated_usd_nanos");
            Ok(value)
        })
        .collect()
}
