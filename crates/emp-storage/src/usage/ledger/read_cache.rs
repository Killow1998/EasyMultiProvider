//! Reusable timestamped report facts, independent of filters and chart buckets.
use super::*;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct ReadCache {
    pub calls: Mutex<Option<CachedRows>>,
    pub usage: Mutex<Option<CachedRows>>,
}

pub(super) struct CachedRows {
    connection: database::Database,
    range: Option<(f64, f64)>,
    hours: BTreeMap<i64, i64>,
}

impl CachedRows {
    pub fn select<'a, T>(
        slot: &'a mut Option<Self>,
        ledger: &UsageLedger,
        tables: &[(&str, &str)],
        timestamp: &str,
        range: std::ops::Range<f64>,
        cancelled: Option<Arc<AtomicBool>>,
        snapshot: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<(QueryConnection<'a>, T)> {
        let std::ops::Range { start, end } = range;
        {
            let mut writer = ledger.writer.lock().map_err(|_| UsageError)?;
            let database = ledger.database(&mut writer)?;
            if slot
                .as_ref()
                .is_none_or(|cached| cached.connection.files != database.files)
            {
                *slot = None;
                let connection = database.reader()?;
                connection.execute_batch("PRAGMA temp_store=FILE; PRAGMA temp.cache_size=-2048")?;
                *slot = Some(Self {
                    connection,
                    range: None,
                    hours: BTreeMap::new(),
                });
            }
        }
        let cached = slot.as_mut().unwrap();
        let connection = QueryConnection::new(&cached.connection, cancelled)?;
        let transaction = connection.unchecked_transaction()?;
        let previous = cached
            .range
            .filter(|(from, until)| start <= *until && *from <= end);
        let (from, until) = match previous {
            Some((from, until)) if from <= start && end <= until => (from, until),
            Some((from, until)) => {
                let width = (until - from).max(end - start);
                if end > until {
                    (end - width, end)
                } else {
                    (start, start + width)
                }
            }
            None => (start, end),
        };
        let hours = transaction
            .prepare("SELECT hour,revision FROM report_hours WHERE hour BETWEEN ?1 AND ?2")?
            .query_map(
                params![(from / 3600.) as i64, (until / 3600.) as i64],
                |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)),
            )?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        if let Some((left, right)) = previous {
            if left != from || right != until {
                for (table, _) in tables {
                    transaction.execute(
                        &format!(
                            "DELETE FROM temp.{table} WHERE {timestamp} < ? OR {timestamp} >= ?"
                        ),
                        params![from, until],
                    )?;
                }
            }
            let mut ranges = vec![(from, left), (right, until)];
            for (&hour, revision) in &hours {
                if cached.hours.get(&hour) != Some(revision) {
                    let at = hour as f64 * 3600.;
                    ranges.push((at.max(from), (at + 3600.).min(until)));
                }
            }
            ranges.retain(|(start, end)| start < end);
            ranges.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut ranges = ranges.into_iter().peekable();
            while let Some((start, mut end)) = ranges.next() {
                while let Some((_, next_end)) = ranges.next_if(|(next_start, _)| *next_start <= end)
                {
                    end = end.max(next_end);
                }
                for (table, source) in tables {
                    transaction.execute(
                        &format!("DELETE FROM temp.{table} WHERE {timestamp}>=? AND {timestamp}<?"),
                        params![start, end],
                    )?;
                    transaction.execute(
                        &format!("INSERT INTO temp.{table} {source}"),
                        params![start, end],
                    )?;
                }
            }
        } else {
            for (table, source) in tables {
                transaction.execute_batch(&format!("DROP TABLE IF EXISTS temp.{table}"))?;
                transaction.execute(
                    &format!("CREATE TEMP TABLE {table} AS {source}"),
                    params![from, until],
                )?;
                transaction.execute_batch(&format!(
                    "CREATE INDEX temp.{table}_time ON {table}({timestamp})"
                ))?;
            }
        }
        let result = snapshot(&transaction)?;
        transaction.commit()?;
        cached.range = Some((from, until));
        cached.hours = hours;
        Ok((connection, result))
    }
}

/// The socket owns the cancellation flag; a report only observes it while executing SQL.
pub(super) struct QueryConnection<'a>(&'a Connection);

impl<'a> QueryConnection<'a> {
    pub fn new(connection: &'a Connection, cancelled: Option<Arc<AtomicBool>>) -> Result<Self> {
        if let Some(cancelled) = cancelled {
            if cancelled.load(Ordering::Acquire) {
                return Err(UsageError);
            }
            connection.progress_handler(10_000, Some(move || cancelled.load(Ordering::Acquire)))?;
        }
        Ok(Self(connection))
    }
}

impl std::ops::Deref for QueryConnection<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.0
    }
}

impl Drop for QueryConnection<'_> {
    fn drop(&mut self) {
        let _ = self.0.progress_handler(0, None::<fn() -> bool>);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emp_test_support::{Deadline, Observation, test_timeout};
    use std::time::Duration;

    #[test]
    fn report_snapshot_does_not_block_receipts_and_refreshes_after_commit() {
        let root = emp_test_support::fixture_dir().unwrap();
        let ledger = Arc::new(UsageLedger::new(
            root.path().join("usage.db"),
            Arc::new(PriceCatalog::new(root.path().join("prices.json"), 0.0)),
        ));
        ledger
            .record_call(
                &json!({"request_id":"first", "route":"responses"}),
                1.0,
                2.0,
            )
            .unwrap();
        let tables = &[(
            "cached_rows",
            "SELECT started_at AS at FROM call_records WHERE started_at >= ?1 AND started_at < ?2",
        )];
        let count = |connection: &Connection| {
            Ok(
                connection.query_row("SELECT COUNT(*) FROM cached_rows", [], |row| {
                    row.get::<_, i64>(0)
                })?,
            )
        };
        let mut cache = None;
        let writer = Arc::clone(&ledger);
        let commit = Observation::spawn(move |probe| {
            probe.observe(|_| {
                writer.record_call(
                    &json!({"request_id":"second", "route":"responses"}),
                    3.0,
                    4.0,
                )
            });
        });
        let (_, snapshot_count) = CachedRows::select(
            &mut cache,
            &ledger,
            tables,
            "at",
            0.0..60.0,
            None,
            |snapshot| {
                commit
                    .begin(
                        Deadline::after(test_timeout(Duration::from_secs(5))),
                        "a report snapshot must not block the next receipt",
                    )
                    .wait()
                    .unwrap()?;
                let live_count =
                    snapshot.query_row("SELECT COUNT(*) FROM call_records", [], |row| {
                        row.get::<_, i64>(0)
                    })?;
                assert_eq!(live_count, 1);
                count(snapshot)
            },
        )
        .unwrap();
        assert_eq!(snapshot_count, 1);
        let (_, refreshed) =
            CachedRows::select(&mut cache, &ledger, tables, "at", 0.0..60.0, None, count).unwrap();
        assert_eq!(refreshed, 2);
    }

    #[test]
    fn cancelling_materialization_rolls_back_and_releases_the_cached_connection() {
        let root = emp_test_support::fixture_dir().unwrap();
        let ledger = UsageLedger::new(
            root.path().join("usage.db"),
            Arc::new(PriceCatalog::new(root.path().join("prices.json"), 0.0)),
        );
        let connection = ledger
            .database(&mut ledger.writer.lock().unwrap())
            .unwrap()
            .reader()
            .unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = cancelled.clone();
        let observed = reads.clone();
        connection
            .create_scalar_function(
                "read_row",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                move |_| {
                    if observed.fetch_add(1, Ordering::Relaxed) == 50 {
                        stop.store(true, Ordering::Release);
                    }
                    Ok(1)
                },
            )
            .unwrap();
        let mut cache = Some(CachedRows {
            connection,
            range: None,
            hours: BTreeMap::new(),
        });
        let source = &[(
            "cached_rows",
            "WITH RECURSIVE data(at) AS (VALUES(1) UNION ALL SELECT at+1 FROM data WHERE at<100000) SELECT at,read_row() AS value FROM data WHERE at>=?1 AND at<?2",
        )];
        assert!(
            CachedRows::select(
                &mut cache,
                &ledger,
                source,
                "at",
                0.0..100001.0,
                Some(cancelled),
                |_| Ok(()),
            )
            .is_err()
        );
        assert!(
            reads.load(Ordering::Relaxed) < 100000,
            "cancelled queries must stop reading, not just discard their result"
        );
        assert!(cache.as_ref().unwrap().range.is_none());
        let (connection, ()) = CachedRows::select(
            &mut cache,
            &ledger,
            source,
            "at",
            0.0..100001.0,
            None,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM cached_rows", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            100000
        );
    }

    #[test]
    fn narrower_windows_read_cached_facts_and_extensions_read_only_missing_rows() {
        let root = emp_test_support::fixture_dir().unwrap();
        let ledger = UsageLedger::new(
            root.path().join("usage.db"),
            Arc::new(PriceCatalog::new(root.path().join("prices.json"), 0.0)),
        );
        let connection = ledger
            .database(&mut ledger.writer.lock().unwrap())
            .unwrap()
            .reader()
            .unwrap();
        connection
            .execute_batch(
                "CREATE TABLE source(at REAL); INSERT INTO source VALUES (1),(10),(29),(30),(39)",
            )
            .unwrap();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let measured = reads.clone();
        connection
            .create_scalar_function(
                "read_row",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                move |_| {
                    measured.fetch_add(1, Ordering::Relaxed);
                    Ok(1)
                },
            )
            .unwrap();
        let mut cache = Some(CachedRows {
            connection,
            range: None,
            hours: BTreeMap::new(),
        });
        let source = &[(
            "cached_rows",
            "SELECT at,read_row() AS value FROM source WHERE at>=?1 AND at<?2",
        )];
        for (start, end, expected) in [
            (0.0, 30.0, 3),
            (23.0, 30.0, 3),
            (29.0, 30.0, 3),
            (29.9, 30.0, 3),
            (29.0, 40.0, 5),
            (0.0, 40.0, 6),
        ] {
            CachedRows::select(&mut cache, &ledger, source, "at", start..end, None, |_| {
                Ok(())
            })
            .unwrap();
            assert_eq!(reads.load(Ordering::Relaxed), expected);
        }
        for (time, expected) in [(7200_f64, 6), (10., 11)] {
            let receipt = json!({"request_id":time.to_string(),"route":"responses","success":true});
            ledger.record_call(&receipt, time, time + 1.).unwrap();
            CachedRows::select(&mut cache, &ledger, source, "at", 0.0..40.0, None, |_| {
                Ok(())
            })
            .unwrap();
            assert_eq!(reads.load(Ordering::Relaxed), expected);
        }
        let count: i64 = cache
            .as_ref()
            .unwrap()
            .connection
            .query_row("SELECT COUNT(*) FROM cached_rows", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 5);
    }
}
