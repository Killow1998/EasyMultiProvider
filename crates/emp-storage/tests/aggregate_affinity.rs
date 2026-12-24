use emp_storage::usage::{ledger::UsageLedger, pricing::PriceCatalog};
use std::sync::Arc;

#[test]
fn account_affinity_survives_reordering_revocation_and_restart_without_stealing_existing_turns() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    rusqlite::Connection::open(&path).unwrap().execute_batch(
        "CREATE TABLE aggregate_bindings (caller TEXT, thread TEXT, model TEXT, owner TEXT, PRIMARY KEY(caller,thread,model));
         INSERT INTO aggregate_bindings VALUES ('desktop', 'legacy', 'auto/model', 'account-b');",
    ).unwrap();
    let original = vec![
        ("account-a", "a/model"),
        ("account-b", "b/model"),
        ("account-c", "c/model"),
    ];
    let reordered = vec![
        ("account-c", "c/model"),
        ("account-a", "a/model"),
        ("account-b", "b/model"),
    ];
    let ledger = UsageLedger::new(path.clone(), Arc::clone(&prices));
    assert_eq!(
        ledger
            .bind_aggregate("desktop", "legacy", "auto/model", &original, true)
            .unwrap(),
        1
    );
    assert_eq!(
        ledger
            .aggregate_binding("desktop", "legacy", "auto/model")
            .unwrap()
            .unwrap()
            .source
            .as_deref(),
        Some("b/model")
    );
    assert_eq!(
        ledger
            .bind_aggregate("desktop", "first", "auto/model", &original, true)
            .unwrap(),
        0
    );
    assert_eq!(
        ledger
            .bind_aggregate("desktop", "first", "auto/model", &reordered, true)
            .unwrap(),
        1
    );
    assert_eq!(
        ledger
            .bind_aggregate("desktop", "second", "auto/model", &original, true)
            .unwrap(),
        1
    );
    drop(ledger);
    let ledger = UsageLedger::new(path, prices);
    assert_eq!(
        ledger
            .bind_aggregate("desktop", "third", "auto/model", &original, true)
            .unwrap(),
        2
    );
    assert_eq!(
        ledger
            .bind_aggregate("desktop", "first", "auto/model", &reordered, false)
            .unwrap(),
        1
    );
    // A different caller using the same conversation identifier gets its own binding.
    assert_eq!(
        ledger
            .bind_aggregate("laptop", "first", "auto/model", &reordered, false)
            .unwrap(),
        0
    );
    // Exhausted/unavailable owners are omitted by routing; only that conversation moves.
    let available = vec![("account-b", "b/model"), ("account-c", "c/model")];
    assert_eq!(
        ledger
            .bind_aggregate("desktop", "first", "auto/model", &available, false)
            .unwrap(),
        0
    );
    assert_eq!(
        ledger
            .bind_aggregate("desktop", "first", "auto/model", &original, false)
            .unwrap(),
        1
    );
    assert_eq!(
        ledger
            .bind_aggregate("desktop", "third", "auto/model", &original, false)
            .unwrap(),
        2
    );
}
