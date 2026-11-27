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
fn stops_at_every_check(fixture: fn(&Path) -> HistoryAnchor, read: Read) {
    let checks = {
        let home = emp_test_support::fixture_dir().unwrap();
        let anchor = fixture(home.path());
        let count = AtomicUsize::new(0);
        let never = || {
            count.fetch_add(1, Ordering::Relaxed);
            false
        };
        let _ = read(
            &CodexHomeHistoryReader::new(home.path()).with_cancellation(&never),
            &anchor,
        );
        count.into_inner()
    };
    assert!(checks >= 1, "fixture reaches no cancellation check");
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
    let write = |thread: &str, base: Value, record: Value| {
        let meta = json!({"ordinal":0,"type":"session_meta","payload":{
            "id":thread,"history_mode":"paginated","history_base":base}});
        let path = sessions.join(format!("{thread}.jsonl"));
        std::fs::write(&path, format!("{meta}\n{record}\n")).unwrap();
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
        json!({"ordinal":1,"type":"response_item","payload":{
        "type":"message","role":"user","content":[{"type":"input_text","text":"parent"}]}}),
    );
    write(
        CHILD,
        json!({"thread_id":PARENT,"end_ordinal_exclusive":2}),
        json!({
        "ordinal":1,"type":"compacted","payload":{"message":"fixture summary","window_number":1,
        "replacement_history":[compaction()]}}),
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
    stops_at_every_check(paginated, |reader, anchor| {
        reader.read_visible_history(anchor)
    });
    stops_at_every_check(paginated, |reader, anchor| {
        reader.read_compaction_history(anchor, compaction().as_object().unwrap())
    });
}

#[test]
fn legacy_replay_stops_before_checkpoint_lookup_and_reread() {
    let home = emp_test_support::fixture_dir().unwrap();
    let anchor = legacy(home.path());
    let visible = CodexHomeHistoryReader::new(home.path()).read_visible_history(&anchor);
    assert_eq!(visible.unwrap().items.len(), 1);
    stops_at_every_check(legacy, |reader, anchor| reader.read_visible_history(anchor));
    stops_at_every_check(legacy, |reader, anchor| {
        let absent = json!({"type":"compaction","encrypted_content":"absent"});
        reader.read_compaction_history(anchor, absent.as_object().unwrap())
    });
}
