use emp_codex::history::CodexHomeHistoryReader;
use emp_context::{HistoryAnchor, HistoryError, HistoryReader, HistorySnapshot};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

type Read =
    fn(&CodexHomeHistoryReader<'_>, &HistoryAnchor) -> Result<HistorySnapshot, HistoryError>;

/// Cancels at each cancellation check in turn. The rollouts are deleted when
/// the check fires, so a rollout read after it fails with another reason:
/// dropping any check that guards a later read, or the final one, fails here.
fn stops_at_every_check(
    fixture: fn(&Path) -> HistoryAnchor,
    read: Read,
    verify: impl FnOnce(Result<HistorySnapshot, HistoryError>),
    minimum_checks: usize,
) {
    let checks = {
        let home = emp_test_support::fixture_dir().unwrap();
        let anchor = fixture(home.path());
        let count = AtomicUsize::new(0);
        let never = || {
            count.fetch_add(1, Ordering::Relaxed);
            false
        };
        verify(read(
            &CodexHomeHistoryReader::new(home.path()).with_cancellation(&never),
            &anchor,
        ));
        count.into_inner()
    };
    assert!(
        checks >= minimum_checks,
        "expected at least {minimum_checks} cancellation checks, reached {checks}"
    );
    for cancel_at in 1..=checks {
        let home = emp_test_support::fixture_dir().unwrap();
        let anchor = fixture(home.path());
        let count = AtomicUsize::new(0);
        let cancelled = || {
            let fired = count.fetch_add(1, Ordering::Relaxed) + 1 >= cancel_at;
            if fired {
                for entry in std::fs::read_dir(home.path().join("sessions")).unwrap() {
                    let _ = std::fs::remove_file(entry.unwrap().path());
                }
            }
            fired
        };
        let reader = CodexHomeHistoryReader::new(home.path()).with_cancellation(&cancelled);
        let error = read(&reader, &anchor).map(|_| ()).unwrap_err();
        assert_eq!(
            error.reason(),
            "history_cancelled",
            "check {cancel_at} of {checks}"
        );
        assert_eq!(
            count.into_inner(),
            cancel_at,
            "check {cancel_at} of {checks}"
        );
    }
}

fn threads_table(home: &Path, mode_column: bool) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    let columns = if mode_column {
        ", history_mode TEXT"
    } else {
        ""
    };
    connection
        .execute(
            &format!("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT{columns})"),
            [],
        )
        .unwrap();
    connection
}

const PARENT: &str = "01a00000-0000-7000-8000-000000000001";
const CHILD: &str = "01a00000-0000-7000-8000-000000000002";
const LEGACY: &str = "01a00000-0000-7000-8000-000000000003";

fn compaction() -> Value {
    json!({"type":"compaction","encrypted_content":"opaque-fixture"})
}

/// A paginated child whose checkpoint is in the child segment, so the parent
/// segment misses the exact checkpoint and is reread.
fn paginated(home: &Path) -> HistoryAnchor {
    let sessions = home.join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    let connection = threads_table(home, true);
    let write = |thread: &str, base: Value, records: &[Value]| {
        let meta = json!({"ordinal":0,"type":"session_meta","payload":{
            "id":thread,"history_mode":"paginated","history_base":base}});
        let path = sessions.join(format!("{thread}.jsonl"));
        let lines = std::iter::once(meta.to_string())
            .chain(records.iter().map(Value::to_string))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, format!("{lines}\n")).unwrap();
        connection
            .execute(
                "INSERT INTO threads VALUES (?1, ?2, 'paginated')",
                [thread, path.to_str().unwrap()],
            )
            .unwrap();
    };
    write(
        PARENT,
        Value::Null,
        &[json!({"ordinal":1,"type":"response_item","payload":{
        "type":"message","role":"user","content":[{"type":"input_text","text":"parent"}]}})],
    );
    write(
        CHILD,
        json!({"thread_id":PARENT,"end_ordinal_exclusive":2}),
        &[
            json!({"ordinal":1,"type":"compacted","payload":{"message":"fixture summary","window_number":1,
                "replacement_history":[compaction(),{"type":"compaction_summary","text":"fixture summary"}]}}),
            json!({"ordinal":2,"type":"response_item","payload":{
                "type":"message","role":"user","content":[{"type":"input_text","text":"after checkpoint"}]}}),
        ],
    );
    HistoryAnchor {
        thread_id: Some(CHILD.to_owned()),
        ..HistoryAnchor::default()
    }
}

fn legacy(home: &Path) -> HistoryAnchor {
    let sessions = home.join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    let path = sessions.join(format!("{LEGACY}.jsonl"));
    let meta = json!({"type":"session_meta","payload":{"id":LEGACY}});
    let record = json!({"type":"response_item","payload":{
        "type":"message","role":"user","content":[{"type":"input_text","text":"legacy"}]}});
    std::fs::write(&path, format!("{meta}\n{record}\n")).unwrap();
    threads_table(home, false)
        .execute(
            "INSERT INTO threads VALUES (?1, ?2)",
            [LEGACY, path.to_str().unwrap()],
        )
        .unwrap();
    HistoryAnchor {
        thread_id: Some(LEGACY.to_owned()),
        ..HistoryAnchor::default()
    }
}

#[test]
fn paginated_replay_stops_at_every_segment_and_checkpoint_check() {
    stops_at_every_check(
        paginated,
        |reader, anchor| reader.read_visible_history(anchor),
        |result| {
            let snapshot = result.unwrap();
            assert!(
                snapshot
                    .items
                    .last()
                    .unwrap()
                    .content
                    .to_string()
                    .contains("after checkpoint")
            );
        },
        2,
    );
    stops_at_every_check(
        paginated,
        |reader, anchor| reader.read_compaction_history(anchor, compaction().as_object().unwrap()),
        |result| {
            let snapshot = result.unwrap();
            assert_eq!(snapshot.thread_id, CHILD);
            assert!(snapshot.items.iter().any(|item| {
                item.kind == "compaction_summary" && item.content == "fixture summary"
            }));
            assert!(
                !snapshot
                    .items
                    .iter()
                    .any(|item| { item.content.to_string().contains("after checkpoint") })
            );
        },
        3,
    );
}

#[test]
fn legacy_replay_stops_before_checkpoint_lookup_and_reread() {
    stops_at_every_check(
        legacy,
        |reader, anchor| reader.read_visible_history(anchor),
        |result| assert_eq!(result.unwrap().items.len(), 1),
        1,
    );
    stops_at_every_check(
        legacy,
        |reader, anchor| {
            let absent = json!({"type":"compaction","encrypted_content":"absent"});
            reader.read_compaction_history(anchor, absent.as_object().unwrap())
        },
        |result| assert_eq!(result.unwrap_err().reason(), "compaction_identity_missing"),
        2,
    );
}

/// The rollouts disappear at the second check, which still answers "not
/// cancelled"; the third check is the checkpoint-scan entry. Without that
/// check the scan reads the removed rollouts and fails with another reason.
#[test]
fn checkpoint_scan_entry_checks_cancellation_before_reading() {
    let home = emp_test_support::fixture_dir().unwrap();
    let anchor = paginated(home.path());
    let count = AtomicUsize::new(0);
    let cancelled = || match count.fetch_add(1, Ordering::Relaxed) + 1 {
        2 => {
            for entry in std::fs::read_dir(home.path().join("sessions")).unwrap() {
                std::fs::remove_file(entry.unwrap().path()).unwrap();
            }
            false
        }
        check => check >= 3,
    };
    let reader = CodexHomeHistoryReader::new(home.path()).with_cancellation(&cancelled);
    let error = reader
        .read_compaction_history(&anchor, compaction().as_object().unwrap())
        .unwrap_err();
    assert_eq!(error.reason(), "history_cancelled");
    assert_eq!(count.into_inner(), 3);
}
