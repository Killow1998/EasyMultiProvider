use super::*;
use rusqlite::OptionalExtension;

pub struct AggregateBinding {
    pub owner: String,
    pub source: Option<String>,
}

fn binding(
    connection: &Connection,
    caller: &str,
    thread: &str,
    model: &str,
) -> Result<Option<AggregateBinding>> {
    Ok(connection
        .query_row(
            "SELECT owner, source FROM aggregate_bindings WHERE caller=? AND thread=? AND model=?",
            params![caller, thread, model],
            |row| {
                Ok(AggregateBinding {
                    owner: row.get(0)?,
                    source: row.get(1)?,
                })
            },
        )
        .optional()?)
}

impl UsageLedger {
    pub fn aggregate_binding(
        &self,
        caller: &str,
        thread: &str,
        model: &str,
    ) -> Result<Option<AggregateBinding>> {
        let mut writer = self.writer.lock().map_err(|_| UsageError)?;
        let connection = self.database(&mut writer)?.reader()?;
        binding(&connection, caller, thread, model)
    }

    pub fn bind_aggregate(
        &self,
        caller: &str,
        thread: &str,
        model: &str,
        candidates: &[(&str, &str)],
        rotate: bool,
    ) -> Result<usize> {
        if candidates.is_empty() {
            return Err(UsageError);
        }
        self.write(|connection| {
            let tx = connection.transaction()?;
            let prior = binding(&tx, caller, thread, model)?;
            let index = if let Some(prior) = prior
                && let Some(index) = candidates
                    .iter()
                    .position(|(owner, _)| *owner == prior.owner)
            {
                if prior.source.as_deref() == Some(candidates[index].1) {
                    return Ok(index);
                }
                index
            } else if rotate {
                let cursor: i64 = tx
                    .query_row(
                        "SELECT next FROM aggregate_cursors WHERE model=?",
                        [model],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                let index = (cursor % candidates.len() as i64) as usize;
                tx.execute("INSERT INTO aggregate_cursors(model,next) VALUES (?,?) ON CONFLICT(model) DO UPDATE SET next=excluded.next",
                    params![model,((index + 1) % candidates.len()) as i64])?;
                index
            } else {
                0
            };
            let (owner, source) = candidates[index];
            tx.execute(
                "INSERT INTO aggregate_bindings(caller,thread,model,owner,source) VALUES (?,?,?,?,?)
                 ON CONFLICT(caller,thread,model) DO UPDATE SET owner=excluded.owner, source=excluded.source",
                params![caller,thread,model,owner,source],
            )?;
            tx.commit()?;
            Ok(index)
        })
    }
}
