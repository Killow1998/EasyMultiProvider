use super::*;

pub(super) fn initialize(connection: &Connection) -> Result<()> {
    let tx = connection.unchecked_transaction()?;
    install(&tx)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn install(tx: &Connection) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS report_hours (
            hour INTEGER PRIMARY KEY, revision INTEGER NOT NULL
        );",
    )?;
    for (table, timestamps) in [
        ("call_records", "SELECT {row}.started_at AS changed_at"),
        (
            "usage_sessions",
            "SELECT observed_at AS changed_at FROM usage_events WHERE id={row}.event_id",
        ),
        (
            "usage_events",
            "SELECT {row}.observed_at AS changed_at UNION ALL
             SELECT observed_at FROM usage_events
             WHERE {row}.usage_turn!='' AND {row}.route_model!=''
               AND usage_turn={row}.usage_turn AND route_model={row}.route_model
               AND origin='history'",
        ),
    ] {
        for (action, references) in [
            ("INSERT", &["NEW"][..]),
            ("UPDATE", &["OLD", "NEW"][..]),
            ("DELETE", &["OLD"][..]),
        ] {
            let inputs = references
                .iter()
                .map(|row| timestamps.replace("{row}", row))
                .collect::<Vec<_>>()
                .join(" UNION ALL ");
            tx.execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS report_{table}_{action} AFTER {action} ON {table}
                 BEGIN
                    INSERT INTO report_hours(hour,revision)
                    SELECT DISTINCT CAST(changed_at/3600 AS INTEGER),1
                    FROM ({inputs}) WHERE TRUE
                    ON CONFLICT(hour) DO UPDATE SET revision=revision+1;
                 END;"
            ))?;
        }
    }
    Ok(())
}
