use super::*;
use emp_test_support::{fixture_dir, test_timeout};
use serde_json::{Value, json, value::RawValue};
use std::{future::Future, process::Command, task::Context, time::Duration};

#[test]
fn python_keys_use_default_separators_and_caller_scope() {
    // python3 -I -c 'import hashlib,json; a=[["session","aero/model"],["会话","aero/方案"],[" \tlegacy\n","aero/ plan "],["caller","session","aero/model"]]; print(*(hashlib.sha256(json.dumps(v,sort_keys=True,ensure_ascii=False).encode()).hexdigest() for v in a)); print(hashlib.sha256(json.dumps(a[0],separators=(",",":")).encode()).hexdigest())'
    for (caller, session, model, expected) in [
        (
            "local",
            "session",
            "aero/model",
            "92d378b9de6f28e1882b0a88b2d0042d3d58a3cd8b4af1b18b5fe5c38a7628c0",
        ),
        (
            "local",
            "会话",
            "aero/方案",
            "50f76d150cd3575409ef4acec444bc500b052b52900c0ed754a087cbd8d27457",
        ),
        (
            "local",
            " \tlegacy\n",
            "aero/ plan ",
            "2ba4ce830aecf4bb3d3dfb406220f558c50a9b55aca60bdb1e973f9ca5301818",
        ),
        (
            "caller",
            "session",
            "aero/model",
            "92c3814794a3f85290997848caec0f157492823f60360c2bb11985a0865cd7d1",
        ),
    ] {
        assert_eq!(session_key(caller, session, model), expected);
    }
    assert_ne!(
        session_key("local", "session", "aero/model"),
        "7404ac035ab6fc7a236e7bdefd24712c925443e8a047282b35c29b1809e54818"
    );
}

#[test]
fn python_json_sorts_nested_keys_and_formats_unicode_controls_and_numbers() {
    // python3 -I -c 'import hashlib,json,sys; s=json.dumps(json.loads(sys.argv[1]),sort_keys=True,ensure_ascii=False); print(repr(s)); print(hashlib.sha256(s.encode()).hexdigest())' '<input below>'
    for (input, expected) in [
        (
            r#"{"中":{"z":1,"a":"\u2028\u2029\u007f\b\f\n\r\t\u0000\u000b\\\"/😀"},"a":[null,true,false]}"#,
            "a86da874f9716134a7cbcdceb765480d8e08ce7de9ba0f700351fba82ca52bb7",
        ),
        (
            "[-0,-0.0,1.0,1E3,1e-4,1e-5,-1.234e-5,9.999999999999999e15,1e16,1e9,1e20,4.9406564584124654e-324,1.7976931348623157e308,9007199254740993,18446744073709551616,-9223372036854775809,1e400,-1e400,1e-400]",
            "00ec54ec4593680298a8b36e59a5a5aa69d1d405b102d7adfc0718adae5b7b81",
        ),
    ] {
        let raw: &RawValue = serde_json::from_str(input).unwrap();
        assert_eq!(
            digest(raw).unwrap(),
            expected,
            "{}",
            python_json(raw).unwrap()
        );
    }
}

#[tokio::test]
async fn legacy_python_state_survives_rust_writeback() {
    let root = fixture_dir().unwrap();
    let path = root.path().join(DATABASE);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../modules/aero/fixtures/legacy-compacted-session.json");
    let data: Value = serde_json::from_slice(&fs::read(&fixture).unwrap()).unwrap();
    let key = session_key(
        "local",
        data["session"].as_str().unwrap(),
        data["model"].as_str().unwrap(),
    );
    assert_eq!(key, data["key"]);

    let script = r#"
import json, sqlite3, sys
with open(sys.argv[1], encoding="utf-8") as source:
    fixture = json.load(source)
conn = sqlite3.connect(sys.argv[2])
if sys.argv[3] == "seed":
    conn.execute("CREATE TABLE sessions (id TEXT PRIMARY KEY, state TEXT NOT NULL)")
    conn.execute("INSERT INTO sessions VALUES (?, ?)", (fixture["key"], json.dumps(fixture["state"], ensure_ascii=False)))
    conn.commit()
else:
    key, state = conn.execute("SELECT id, state FROM sessions").fetchone()
    assert key == fixture["key"]
    assert json.loads(state) == fixture["state"]
    assert state == json.dumps(fixture["state"], ensure_ascii=False) + "\n"
conn.close()
"#;
    let python = |mode| {
        Command::new("python3")
            .args(["-I", "-c", script])
            .arg(&fixture)
            .arg(&path)
            .arg(mode)
            .output()
    };
    match python("seed") {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipping Python SQLite round trip: python3 not found");
            return;
        }
        result => {
            let output = result.unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    let store = Store::check(root.path()).unwrap();
    let session = store.session(key, &CancellationToken::new()).await.unwrap();
    let state = session.load().await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&state).unwrap(),
        data["state"]
    );
    session.commit(format!("{state}\n"), ()).await.unwrap();
    drop(store);
    let output = python("read").unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn bad_databases_are_rejected_without_changes() {
    let root = fixture_dir().unwrap();
    for (index, schema) in [
        None,
        None,
        Some("CREATE TABLE sessions(id TEXT PRIMARY KEY, payload TEXT)"),
        Some("CREATE TABLE sessions(id TEXT, state TEXT NOT NULL)"),
        Some("CREATE TABLE sessions(id TEXT UNIQUE, state TEXT NOT NULL)"),
    ]
    .into_iter()
    .enumerate()
    {
        let directory = root.path().join(index.to_string());
        fs::create_dir(&directory).unwrap();
        let path = directory.join(DATABASE);
        match schema {
            Some(sql) => Connection::open(&path).unwrap().execute_batch(sql).unwrap(),
            None => fs::write(&path, if index == 0 { &[][..] } else { &[b'x'; 512] }).unwrap(),
        }
        let before = fs::read(&path).unwrap();
        assert_eq!(
            Store::check(&directory).err().unwrap().activation_code(),
            -32010
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
    }
    assert_eq!(
        Store::check(&root.path().join("0").join(DATABASE))
            .err()
            .unwrap()
            .activation_code(),
        -32011
    );
}

#[tokio::test]
async fn failed_sqlite_commit_rolls_back_and_preserves_the_old_row() {
    let root = fixture_dir().unwrap();
    let directory = root.path().join("state #会话%");
    let store = Store::check(&directory).unwrap();
    let token = CancellationToken::new();
    let key = "key".to_owned();
    let session = store.session(key.clone(), &token).await.unwrap();
    assert_eq!(session.load().await.unwrap(), None);
    assert!(!directory.exists());
    session.commit("1".into(), ()).await.unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(directory.join(DATABASE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    Store::check(&directory).unwrap();
    store
        .0
        .db
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .busy_timeout(Duration::ZERO)
        .unwrap();
    let mut reader = Connection::open(directory.join(DATABASE)).unwrap();
    let transaction = reader.transaction().unwrap();
    let original: String = transaction
        .query_row(LOAD, [&key], |row| row.get(0))
        .unwrap();
    assert_eq!(original, "1");
    let session = store.session(key.clone(), &token).await.unwrap();
    assert!(matches!(
        session.commit("2".into(), ()).await,
        Err(StoreError::Sqlite(error)) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
    ));
    transaction.rollback().unwrap();
    let session = store.session(key.clone(), &token).await.unwrap();
    assert_eq!(session.load().await.unwrap().as_deref(), Some("1"));
    session.commit("3".into(), ()).await.unwrap();
    let latest = store.session(key, &token).await.unwrap();
    assert_eq!(latest.load().await.unwrap().as_deref(), Some("3"));
}

#[tokio::test]
async fn first_read_recovers_a_hot_journal_left_by_a_crash() {
    let root = fixture_dir().unwrap();
    let (live, crashed) = (root.path().join("live"), root.path().join("crashed"));
    fs::create_dir_all(&live).unwrap();
    fs::create_dir_all(&crashed).unwrap();
    let journal = "sessions.sqlite3-journal";
    let mut writer = Connection::open(live.join(DATABASE)).unwrap();
    writer
        .execute_batch(&format!(
            "PRAGMA journal_mode=DELETE; PRAGMA cache_size=1; {CREATE}"
        ))
        .unwrap();
    writer.execute(SAVE, ["key", "committed"]).unwrap();
    let transaction = writer.transaction().unwrap();
    let filler = "x".repeat(4096);
    for index in 0..64 {
        transaction
            .execute(SAVE, [index.to_string(), filler.clone()])
            .unwrap();
    }
    transaction.execute(SAVE, ["key", "uncommitted"]).unwrap();
    for name in [DATABASE, journal] {
        fs::copy(live.join(name), crashed.join(name)).unwrap();
    }
    drop(transaction);
    let read_only = Connection::open_with_flags(crashed.join(DATABASE), READ).unwrap();
    assert!(
        read_only
            .query_row(LOAD, ["key"], |row| row.get::<_, String>(0))
            .is_err()
    );
    drop(read_only);
    let store = Store::check(&crashed).unwrap();
    let token = CancellationToken::new();
    let session = store.session("key".into(), &token).await.unwrap();
    assert_eq!(session.load().await.unwrap().as_deref(), Some("committed"));
    assert!(!crashed.join(journal).exists());
}

#[tokio::test]
async fn same_session_serializes_other_sessions_progress_and_waiters_can_cancel() {
    let root = fixture_dir().unwrap();
    let store = Store::check(root.path()).unwrap();
    let token = CancellationToken::new();
    let cancelled = CancellationToken::new();
    let key = "same".to_owned();
    let first = store.session(key.clone(), &token).await.unwrap();
    let mut waiter = std::pin::pin!(store.session(key.clone(), &cancelled));
    let mut second = std::pin::pin!(store.session(key, &token));
    let mut context = Context::from_waker(std::task::Waker::noop());
    assert!(waiter.as_mut().poll(&mut context).is_pending());
    assert!(second.as_mut().poll(&mut context).is_pending());
    let budget = test_timeout(Duration::from_secs(5)).duration();
    cancelled.cancel();
    let result = tokio::time::timeout(budget, waiter).await.unwrap();
    assert!(matches!(result, Err(StoreError::Cancelled)));
    assert!(second.as_mut().poll(&mut context).is_pending());
    tokio::time::timeout(budget, async {
        let other = store.session("other".into(), &token).await.unwrap();
        other.commit("2".into(), ()).await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(first.load().await.unwrap(), None);
    first.commit("1".into(), ()).await.unwrap();
    let second = tokio::time::timeout(budget, second).await.unwrap().unwrap();
    assert_eq!(second.load().await.unwrap().as_deref(), Some("1"));
    second.commit("3".into(), ()).await.unwrap();
}

#[tokio::test]
async fn rotates_existing_python_event_files_at_the_same_limit() {
    let root = fixture_dir().unwrap();
    let path = root.path().join("events.jsonl");
    let current = fs::File::create(&path).unwrap();
    current.set_len(9_999_998).unwrap();
    drop(current);
    fs::write(path.with_extension("jsonl.8"), b"keep").unwrap();
    fs::write(path.with_extension("jsonl.9"), b"discard").unwrap();
    Store::check(root.path())
        .unwrap()
        .record_event(&json!(1))
        .await
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"1\n");
    assert_eq!(
        fs::metadata(path.with_extension("jsonl.1")).unwrap().len(),
        9_999_998
    );
    assert_eq!(fs::read(path.with_extension("jsonl.9")).unwrap(), b"keep");
    assert!(!root.path().join(DATABASE).exists());
}
