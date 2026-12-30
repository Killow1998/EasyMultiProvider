use super::*;
use emp_domain::MAX_USAGE_MODEL_BYTES;
use rusqlite::OptionalExtension;

fn report_model(model: &str) -> &str {
    &model[..model.floor_char_boundary(MAX_USAGE_MODEL_BYTES)]
}

impl UsageLedger {
    pub fn count_pending_team_reports(path: &std::path::Path) -> Result<u64> {
        let database = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let exists = database.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='team_outbox')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        if !exists {
            return Ok(0);
        }
        let count: i64 =
            database.query_row("SELECT COUNT(*) FROM team_outbox", [], |row| row.get(0))?;
        u64::try_from(count).map_err(|_| UsageError)
    }

    pub(super) fn insert_team_event(
        transaction: &rusqlite::Transaction<'_>,
        scope: &str,
        share: &str,
        request_id: &str,
        operation: &str,
        event: &Value,
    ) -> Result<()> {
        let model = report_model(text(
            event,
            "response_model",
            text(event, "upstream_model", ""),
        ));
        let (id, finished, from_usage, facts): (String, f64, bool, String) = transaction.query_row(
            "SELECT json_extract(c.facts,'$.usage_event_id'), c.finished_at, u.id IS NOT NULL,
                CASE WHEN u.id IS NULL THEN c.facts ELSE json_object(
                    'input_tokens',u.input_tokens,'cached_input_tokens',u.cached_input_tokens,
                    'output_tokens',u.output_tokens,
                    'team_estimated_usd_nanos',CASE WHEN u.price_issue IS NULL THEN u.cost_nanos END)
                END
             FROM call_records c LEFT JOIN usage_events u ON u.id=json_extract(c.facts,'$.usage_event_id')
             WHERE c.request_id=? AND c.operation=?",
            params![request_id, operation],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let facts: Value = serde_json::from_str(&facts).map_err(|_| UsageError)?;
        let tokens = |field| {
            if from_usage {
                facts[field].clone()
            } else {
                json!(token_count(facts.get(field)))
            }
        };
        let payload = json!({
            "id":id, "share":share, "model":model, "finished_at":finished.trunc() as i64,
            "input_tokens":tokens("input_tokens"),
            "cached_input_tokens":tokens("cached_input_tokens"),
            "output_tokens":tokens("output_tokens"),
            "estimated_usd_nanos":facts["team_estimated_usd_nanos"],
            "actual_usd_nanos":null,
        });
        transaction.execute(
            "INSERT INTO team_outbox (scope,event_id,payload) VALUES (?,?,?)
             ON CONFLICT(scope,event_id) DO NOTHING",
            params![scope, id, payload.to_string()],
        )?;
        Ok(())
    }

    pub fn team_events(&self, scope: &str) -> Result<Vec<(String, Value)>> {
        self.pending_team_events(&[scope.to_owned()], None)
    }

    pub fn team_tail(&self, scopes: &[String]) -> Result<Option<String>> {
        let mut writer = self.writer.lock().map_err(|_| UsageError)?;
        let db = self.database(&mut writer)?.reader()?;
        Ok(db
            .query_row(
                "SELECT event_id FROM team_outbox WHERE scope IN (SELECT value FROM json_each(?))
             ORDER BY rowid DESC LIMIT 1",
                [json!(scopes).to_string()],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn pending_team_events(
        &self,
        scopes: &[String],
        through: Option<&str>,
    ) -> Result<Vec<(String, Value)>> {
        let mut writer = self.writer.lock().map_err(|_| UsageError)?;
        let db = self.database(&mut writer)?.reader()?;
        let mut statement = db.prepare(
            "WITH authorized AS (SELECT value FROM json_each(?1))
             SELECT event_id,payload FROM team_outbox WHERE scope IN authorized
             AND (?2 IS NULL OR rowid <= (
                 SELECT rowid FROM team_outbox WHERE scope IN authorized AND event_id=?2
             )) ORDER BY rowid LIMIT 100",
        )?;
        let events = statement.query_map(params![json!(scopes).to_string(), through], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        events
            .map(|event| {
                let (id, payload) = event?;
                let mut payload: Value = serde_json::from_str(&payload).map_err(|_| UsageError)?;
                if let Some(model) = payload["model"].as_str()
                    && model.len() > MAX_USAGE_MODEL_BYTES
                {
                    payload["model"] = json!(report_model(model));
                }
                Ok((id, payload))
            })
            .collect()
    }

    pub fn ack_team_events(&self, scopes: &[String], ids: &[&str]) -> Result<()> {
        self.write(|connection| {
            connection.execute(
                "DELETE FROM team_outbox WHERE scope IN (SELECT value FROM json_each(?))
                 AND event_id IN (SELECT value FROM json_each(?))",
                params![json!(scopes).to_string(), json!(ids).to_string()],
            )?;
            Ok(())
        })
    }
}
