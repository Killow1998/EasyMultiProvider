use emp_codex::history::CodexHomeHistoryReader;
use emp_context::{HistoryAnchor, HistoryReader};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn cancellation_after_first_segment_stops_both_history_passes() {
    let home = emp_test_support::fixture_dir().unwrap();
    let sessions = home.path().join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    let parent = "01a00000-0000-7000-8000-000000000001";
    let child = "01a00000-0000-7000-8000-000000000002";
    let database = home.path().join("state_5.sqlite");
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, history_mode TEXT)",
            [],
        )
        .unwrap();
    let compaction = json!({"type":"compaction","encrypted_content":"opaque-fixture"});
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
        parent,
        Value::Null,
        json!({"ordinal":1,"type":"response_item","payload":{
        "type":"message","role":"user","content":[{"type":"input_text","text":"parent"}]}}),
    );
    write(
        child,
        json!({"thread_id":parent,"end_ordinal_exclusive":2}),
        json!({
        "ordinal":1,"type":"compacted","payload":{"message":"fixture summary","window_number":1,
        "replacement_history":[compaction]}}),
    );
    let anchor = HistoryAnchor {
        thread_id: Some(child.to_owned()),
        ..HistoryAnchor::default()
    };
    for cancel_after in [1, 3] {
        let completed = AtomicUsize::new(0);
        let cancelled = || completed.fetch_add(1, Ordering::Relaxed) + 1 >= cancel_after;
        let reader = CodexHomeHistoryReader::new(home.path()).with_cancellation(&cancelled);
        let error = reader
            .read_compaction_history(&anchor, compaction.as_object().unwrap())
            .unwrap_err();
        assert_eq!(
            error.reason(),
            "history_cancelled",
            "segment {cancel_after}"
        );
        assert_eq!(completed.load(Ordering::Relaxed), cancel_after);
    }
}

#[test]
fn cancellation_after_the_legacy_rollout_stops_before_checkpoint_lookup() {
    let home = emp_test_support::fixture_dir().unwrap();
    let sessions = home.path().join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    let thread = "01a00000-0000-7000-8000-000000000003";
    let path = sessions.join(format!("{thread}.jsonl"));
    let meta = json!({"type":"session_meta","payload":{"id":thread}});
    let record = json!({"type":"response_item","payload":{
        "type":"message","role":"user","content":[{"type":"input_text","text":"legacy"}]}});
    std::fs::write(&path, format!("{meta}\n{record}\n")).unwrap();
    let connection = rusqlite::Connection::open(home.path().join("state_5.sqlite")).unwrap();
    connection
        .execute(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO threads VALUES (?1, ?2)",
            [thread, path.to_str().unwrap()],
        )
        .unwrap();
    let anchor = HistoryAnchor {
        thread_id: Some(thread.to_owned()),
        ..HistoryAnchor::default()
    };
    assert_eq!(
        CodexHomeHistoryReader::new(home.path())
            .read_visible_history(&anchor)
            .unwrap()
            .items
            .len(),
        1
    );
    let checkpoint = json!({"type":"compaction","encrypted_content":"absent"});
    let completed = AtomicUsize::new(0);
    let cancelled = || {
        completed.fetch_add(1, Ordering::Relaxed);
        true
    };
    let reader = CodexHomeHistoryReader::new(home.path()).with_cancellation(&cancelled);
    assert_eq!(
        reader.read_visible_history(&anchor).unwrap_err().reason(),
        "history_cancelled"
    );
    assert_eq!(
        reader
            .read_compaction_history(&anchor, checkpoint.as_object().unwrap())
            .unwrap_err()
            .reason(),
        "history_cancelled"
    );
    assert_eq!(completed.load(Ordering::Relaxed), 2);
}
