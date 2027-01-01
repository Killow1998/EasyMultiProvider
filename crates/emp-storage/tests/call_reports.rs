use emp_storage::usage::{
    ledger::{CallFilter, UsageLedger},
    pricing::PriceCatalog,
};
use serde_json::{Value, json};
use std::sync::Arc;
fn filter() -> CallFilter {
    CallFilter {
        start: 0.0,
        end: 1000.0,
        category: None,
        provider: None,
        account: None,
        model: None,
        models: Vec::new(),
        session: None,
        state: None,
        request: None,
        offset: 0,
        limit: 50,
        models_offset: 0,
        models_sort: "calls".into(),
    }
}

#[test]
fn completed_history_recovery_links_its_rejection_without_double_counting_usage() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let ledger = UsageLedger::new(path.clone(), Arc::clone(&prices));
    for id in ["rejected", "unrelated"] {
        ledger
            .record_call(
                &json!({"request_id":id,"route":"responses","model_id":"demo/model",
            "success":false,"error_code":"previous_response_not_found","status":400,"attempts":0}),
                10.0,
                10.01,
            )
            .unwrap();
    }
    let retry = json!({"request_id":"retried","route":"responses","model_id":"demo/model",
        "success":true,"status":200,"attempts":1,"input_tokens":100,"output_tokens":5,
        "continuation_recovery_from":"rejected"});
    ledger.record_call(&retry, 10.1, 11.0).unwrap();
    let mut rewritten = retry;
    rewritten
        .as_object_mut()
        .unwrap()
        .remove("continuation_recovery_from");
    ledger.record_call(&rewritten, 10.1, 11.0).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    let saved_link: String = db
        .query_row(
            "SELECT json_extract(facts,'$.continuation_recovery_from') FROM call_records
             WHERE request_id='retried' AND operation='responses'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(saved_link, "rejected");
    drop(ledger);
    let ledger = UsageLedger::new(path, prices);
    let report = ledger.query_calls(&filter()).unwrap();
    assert_eq!(report["summary"]["completed"], 1);
    assert_eq!(report["summary"]["recovery_required"], 2);
    assert_eq!(report["summary"]["success_samples"], 1);
    assert_eq!(report["summary"]["input_tokens"], 100);
    assert_eq!(report["summary"]["output_tokens"], 5);
    let records = report["records"].as_array().unwrap();
    let rejected = records
        .iter()
        .find(|row| row["request_id"] == "rejected")
        .unwrap();
    assert_eq!(rejected["state"], "recovery_required");
    assert_eq!(rejected["recovery_request_id"], "retried");
    assert_eq!(rejected["attempts"], 0);
    assert!(
        records
            .iter()
            .find(|row| row["request_id"] == "unrelated")
            .unwrap()["recovery_request_id"]
            .is_null()
    );
    assert_eq!(
        records
            .iter()
            .find(|row| row["request_id"] == "retried")
            .unwrap()["continuation_recovery_from"],
        "rejected"
    );

    rewritten["continuation_recovery_from"] = json!("unrelated");
    ledger.record_call(&rewritten, 10.1, 11.0).unwrap();
    let report = ledger.query_calls(&filter()).unwrap();
    let records = report["records"].as_array().unwrap();
    for (id, expected) in [("rejected", Value::Null), ("unrelated", json!("retried"))] {
        let row = records.iter().find(|row| row["request_id"] == id).unwrap();
        assert_eq!(row["recovery_request_id"], expected, "{id}");
    }
}

#[test]
fn upgrading_call_receipts_indexes_recovery_without_changing_reports() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let ledger = UsageLedger::new(path.clone(), Arc::clone(&prices));
    for id in ["rejected", "legacy"] {
        ledger
            .record_call(
                &json!({"request_id":id,"route":"responses","error_code":"previous_response_not_found"}),
                10.0,
                11.0,
            )
            .unwrap();
    }
    ledger
        .record_call(
            &json!({"request_id":"retried","route":"responses","success":true,
                "continuation_recovery_from":"rejected"}),
            20.0,
            21.0,
        )
        .unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "DROP INDEX IF EXISTS call_recovery_from;
         UPDATE call_records SET facts=json_set(facts,'$.recovery_request_id','legacy-retry')
         WHERE request_id='legacy' AND operation='responses';",
    )
    .unwrap();
    let filter = CallFilter {
        end: 20.0,
        ..filter()
    };
    let before = ledger.query_calls(&filter).unwrap();
    assert_eq!(before["total"], 2);
    assert_eq!(before["records"][0]["recovery_request_id"], "retried");
    assert_eq!(before["records"][1]["recovery_request_id"], "legacy-retry");

    drop(ledger);
    let upgraded = UsageLedger::new(path, prices);
    assert_eq!(upgraded.query_calls(&filter).unwrap(), before);
    db.execute_batch(
        "CREATE TEMP TABLE cached_rows AS SELECT * FROM main.call_records;
         CREATE INDEX temp.cached_rows_time ON cached_rows(started_at);",
    )
    .unwrap();
    let plan = db
        .prepare(&format!(
            concat!(
                "EXPLAIN QUERY PLAN ",
                include_str!("../src/usage/ledger/calls/report_page.sql")
            ),
            predicate = "started_at<20",
            details = "main.call_records",
            recovery =
                include_str!("../src/usage/ledger/calls/recovery.sql").replace("{prior}", "source"),
        ))
        .unwrap()
        .query_map([50, 0], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        plan.iter().any(|step| step
            .contains("SEARCH retry USING INDEX call_recovery_from (operation=? AND <expr>=?)")),
        "{plan:?}"
    );
}

#[test]
fn call_receipts_omit_optional_nulls_without_erasing_meaningful_nulls_or_details() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let ledger = UsageLedger::new(
        path.clone(),
        Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0)),
    );
    let event = json!({
        "request_id": "image", "route": "image_generation", "provider_id": "fixture",
        "reported_effort": null, "caller_name": null, "parent_thread_id": null,
        "requested_service_tier": null, "image_credit_cost_nanos": null,
        "retries": [], "attempt_routes": [{"protocol": "openai_images"}], "success": true
    });
    ledger.record_call(&event, 10.0, 11.0).unwrap();
    let report = ledger.query_calls(&filter()).unwrap();
    let call = &report["records"][0];
    for field in ["reported_effort", "caller_name", "parent_thread_id"] {
        assert!(call.get(field).is_none(), "{field}");
    }
    assert_eq!(call.get("requested_service_tier"), Some(&Value::Null));
    assert_eq!(call.get("image_credit_cost_nanos"), Some(&Value::Null));
    assert_eq!(call["retries"], event["retries"]);
    assert_eq!(call["attempt_routes"], event["attempt_routes"]);
    assert_eq!(ledger.image_credit_cost("fixture", 0).unwrap(), (0, 1));
}

#[test]
fn upgrading_call_receipts_keeps_malformed_facts_reportable_as_an_error() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let ledger = UsageLedger::new(path.clone(), Arc::clone(&prices));
    let event = json!({"request_id":"legacy","route":"memory_extraction","success":true,
        "thread_id":"legacy-session"});
    ledger.record_call(&event, 10.0, 11.0).unwrap();
    let filter = filter();
    let healthy = ledger.query_calls(&filter).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "DROP INDEX IF EXISTS call_recovery_from;
         UPDATE call_records SET facts='invalid JSON' WHERE request_id='legacy';",
    )
    .unwrap();
    assert!(ledger.query_calls(&filter).is_err());
    drop(ledger);

    let upgraded = UsageLedger::new(path, prices);
    assert!(upgraded.query_calls(&filter).is_err());
    assert!(
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND name='call_recovery_from')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    );
    upgraded.record_call(&event, 10.0, 11.0).unwrap();
    assert_eq!(upgraded.query_calls(&filter).unwrap(), healthy);
}

#[test]
fn team_completion_commits_usage_receipt_and_pending_together() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let model = "team-shared-fixture-model";
    prices.replace(
        json!({(model): {
            "input_cost_per_token":"0.000001", "output_cost_per_token":"0.000002"
        }}),
        1.0,
    );
    let ledger = UsageLedger::new(path.clone(), prices);
    let scope = "workspace-member-device";
    let account = "team-shared-account";
    let response = "resp_m03_offline";
    let event = json!({
        "request_id":"offline-completion", "route":"responses", "transport":"sse",
        "provider_id":account, "account_id":account, "model_id":format!("{account}/{model}"),
        "usage_category":"subscription", "usage_owner":"account:shared-identity",
        "upstream_model":model, "response_model":model,
        "session_id":response, "usage_response_id":response,
        "success":true, "status":200, "response_status":"completed", "attempts":1,
        "input_tokens":7, "output_tokens":3, "team_usage":{"scope":scope,"share":"shared-account"},
        "continuation_recovery_from":"rejected"
    });
    ledger
        .record_call(
            &json!({"request_id":"rejected","route":"responses","error_code":"previous_response_not_found"}),
            90.0,
            91.0,
        )
        .unwrap();
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_pending BEFORE INSERT ON team_outbox
         BEGIN SELECT RAISE(ABORT, 'fixture rejected pending'); END;",
    )
    .unwrap();

    assert!(
        ledger
            .record_completion(&event, 100.0, 98.0, 100.0)
            .is_err()
    );
    let after_failure: (i64, i64, i64, i64, Option<String>) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM usage_events), (SELECT COUNT(*) FROM usage_sessions),
                    (SELECT COUNT(*) FROM call_records WHERE request_id='offline-completion'),
                    (SELECT COUNT(*) FROM team_outbox), json_extract(facts,'$.recovery_request_id')
             FROM call_records WHERE request_id='rejected' AND operation='responses'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(after_failure, (0, 0, 0, 0, None));
    let report = ledger.query(0.0, 1000.0, "all", 1000.0, None).unwrap();
    assert_eq!(report["write_error"], true);

    db.execute_batch("DROP TRIGGER reject_pending").unwrap();
    ledger
        .record_completion(&event, 100.0, 98.0, 100.0)
        .unwrap();
    let (id, owner, input, output, cost): (String, String, i64, i64, i64) = db
        .query_row(
            "SELECT u.id,u.owner,u.input_tokens,u.output_tokens,u.cost_nanos
             FROM usage_events u
             JOIN call_records c ON u.id=json_extract(c.facts,'$.usage_event_id')
             JOIN usage_sessions s ON u.id=s.event_id AND s.session_id=c.session_id
             JOIN call_records prior ON prior.request_id=json_extract(c.facts,'$.continuation_recovery_from')
             WHERE c.request_id='offline-completion' AND c.operation='responses'
               AND c.state='completed' AND c.account_id=?1 AND s.session_id=?2
               AND prior.request_id='rejected' AND prior.operation='responses'
               AND json_type(prior.facts,'$.recovery_request_id') IS NULL",
            [account, response],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .unwrap();
    assert_eq!(
        (owner.as_str(), input, output, cost),
        ("account:shared-identity", 7, 3, 13_000)
    );
    assert_eq!(
        ledger.team_events(scope).unwrap(),
        [(
            id.clone(),
            json!({
                "id":id, "share":"shared-account", "model":model, "finished_at":100,
                "input_tokens":7, "cached_input_tokens":null, "output_tokens":3,
                "estimated_usd_nanos":cost, "actual_usd_nanos":null,
            })
        )]
    );
}

#[test]
fn history_summary_and_answer_are_charged_once_locally_and_in_team_after_restart() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    prices.replace(
        json!({"fixture": {
            "input_cost_per_token":"0.000001", "output_cost_per_token":"0.000002"
        }}),
        1.0,
    );
    let ledger = UsageLedger::new(path.clone(), Arc::clone(&prices));
    for (operation, input, output) in [("history_summary", 7, 3), ("responses", 19, 5)] {
        let event = json!({
            "request_id":operation,"route":operation,"usage_category":"subscription",
            "usage_owner":"account:shared","upstream_model":"fixture","usage_turn":"turn",
            "usage_response_id":operation,"attempts":1,"success":true,
            "input_tokens":input,"output_tokens":output,
            "team_usage":{"scope":"member","share":"shared"}
        });
        for _ in 0..2 {
            ledger
                .record_completion(&event, 100.0, 98.0, 100.0)
                .unwrap();
        }
    }
    let assert_totals = |ledger: &UsageLedger| {
        let totals = &ledger
            .query_owner(0.0, 200.0, "account:shared", 200.0, None)
            .unwrap()["totals"];
        let team = ledger.team_events("member").unwrap();
        assert_eq!(team.len(), 2);
        for (field, expected) in [
            ("input_tokens", 26),
            ("output_tokens", 8),
            ("estimated_usd_nanos", 42000),
        ] {
            assert_eq!(
                team.iter()
                    .map(|(_, e)| e[field].as_u64().unwrap())
                    .sum::<u64>(),
                expected
            );
        }
        assert_eq!(totals["requests"], 2, "{totals}");
        assert_eq!(totals["input_tokens"], 26);
        assert_eq!(totals["output_tokens"], 8);
        assert_eq!(totals["cost_nanos"], 42000);
    };
    assert_totals(&ledger);
    drop(ledger);
    assert_totals(&UsageLedger::new(path, prices));
}

#[test]
fn team_receipt_only_uses_the_persisted_receipt_and_original_event_id() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let model = "team-shared-fixture-model";
    prices.replace(
        json!({(model): {
            "input_cost_per_token":"0.000001", "output_cost_per_token":"0.000002"
        }}),
        1.0,
    );
    let ledger = UsageLedger::new(path.clone(), Arc::clone(&prices));
    ledger.query_calls(&filter()).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER adjust_receipt AFTER INSERT ON call_records
         WHEN NEW.operation='history_summary'
            AND json_extract(NEW.facts,'$.team_estimated_usd_nanos')=13000
         BEGIN
            UPDATE call_records SET facts=json_set(facts,
                '$.input_tokens',11,'$.cached_input_tokens',4,'$.output_tokens',8,
                '$.team_estimated_usd_nanos',25000)
            WHERE request_id=NEW.request_id AND operation=NEW.operation;
         END;",
    )
    .unwrap();
    let event = json!({
        "request_id":"summary", "route":"history_summary", "usage_category":"subscription",
        "usage_owner":"account:shared-identity", "upstream_model":model,
        "usage_response_id":"resp_summary", "attempts":1, "success":true,
        "input_tokens":7, "output_tokens":3,
        "team_usage":{"scope":"workspace-member-device","share":"shared-account"}
    });
    ledger.record_call(&event, 98.0, 100.0).unwrap();
    let (count, id): (i64, String) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM usage_events),json_extract(facts,'$.usage_event_id')
             FROM call_records WHERE request_id='summary' AND operation='history_summary'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let expected_id = "ede15c5aadb95157255d233f825cd2ab2c6d98b4325321b66db8a0d238c1deef";
    assert_eq!((count, id.as_str()), (0, expected_id));
    assert_eq!(
        ledger.team_events("workspace-member-device").unwrap(),
        [(
            expected_id.into(),
            json!({
                "id":expected_id, "share":"shared-account", "model":model, "finished_at":100,
                "input_tokens":11, "cached_input_tokens":4, "output_tokens":8,
                "estimated_usd_nanos":25_000, "actual_usd_nanos":null,
            })
        )]
    );
    let report = ledger.query_calls(&filter()).unwrap();
    assert!(
        report["records"][0]
            .get("team_estimated_usd_nanos")
            .is_none()
    );
    drop(ledger);
    let reopened = UsageLedger::new(path, prices);
    let totals = &reopened
        .query_owner(0.0, 200.0, "account:shared-identity", 200.0, None)
        .unwrap()["totals"];
    assert_eq!(totals["input_tokens"], 11);
    assert_eq!(totals["output_tokens"], 8);
    assert_eq!(totals["cost_nanos"], 25_000);
    assert_eq!(
        reopened
            .team_events("workspace-member-device")
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn team_replay_backfills_pending_from_the_existing_usage() {
    for (prior_issue, prior_cost, estimate) in [
        (None, 13_000, Some(13_000)),
        (Some("unknown_model"), 0, None),
    ] {
        let root = emp_test_support::fixture_dir().unwrap();
        let path = root.path().join("usage.sqlite3");
        let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
        let ledger = UsageLedger::new(path.clone(), Arc::clone(&prices));
        let model = "team-shared-fixture-model";
        if prior_issue.is_none() {
            prices.replace(
                json!({(model): {
                    "input_cost_per_token":"0.000001", "output_cost_per_token":"0.000002"
                }}),
                1.0,
            );
        }
        let scope = "workspace-member-device";
        let mut event = json!({
            "request_id":"original", "route":"responses", "usage_category":"subscription",
            "usage_owner":"account:shared-identity", "upstream_model":model,
            "usage_response_id":"resp_replay", "attempts":1, "success":true,
            "input_tokens":7, "output_tokens":3, "team_usage":{"scope":scope,"share":"shared-account"}
        });
        ledger.record(&event, 100.0);
        assert!(ledger.team_events(scope).unwrap().is_empty());

        prices.replace(
            json!({(model): {
                "input_cost_per_token":"0.000003", "output_cost_per_token":"0.000004"
            }}),
            2.0,
        );
        event["request_id"] = json!("replay");
        event["input_tokens"] = json!(9);
        event["cached_input_tokens"] = json!(0);
        event["output_tokens"] = json!(4);
        ledger
            .record_completion(&event, 200.0, 198.0, 200.0)
            .unwrap();

        let db = rusqlite::Connection::open(path).unwrap();
        let (count, id, cost, issue): (i64, String, i64, Option<String>) = db
            .query_row(
                "SELECT COUNT(*) OVER (),id,cost_nanos,price_issue FROM usage_events",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (count, cost, issue.as_deref()),
            (1, prior_cost, prior_issue)
        );
        assert_eq!(
            ledger.team_events(scope).unwrap(),
            [(
                id.clone(),
                json!({
                    "id":id, "share":"shared-account", "model":model, "finished_at":200,
                    "input_tokens":7, "cached_input_tokens":null, "output_tokens":3,
                    "estimated_usd_nanos":estimate, "actual_usd_nanos":null,
                })
            )],
            "stored price issue: {prior_issue:?}"
        );
    }
}

#[test]
fn delivery_during_aggregation_is_visible_on_the_next_report_only() {
    let root = emp_test_support::fixture_dir().unwrap();
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 0.));
    let ledger = Arc::new(UsageLedger::new(root.path().join("usage.sqlite3"), prices));
    ledger
        .record_call(
            &json!({"request_id":"late","route":"responses","model_id":"model"}),
            1.,
            2.,
        )
        .unwrap();
    let before = ledger.query_calls(&filter()).unwrap();
    let writer = Arc::clone(&ledger);
    let during = ledger
        .query_calls_with_progress(
            &filter(),
            move |completed, total| {
                if completed == total {
                    writer
                        .record_call_delivery(
                            "late",
                            "responses",
                            &json!({"downstream_terminal":"failed"}),
                        )
                        .unwrap();
                }
                Ok(())
            },
            None,
        )
        .unwrap();
    assert_eq!(during["records"], before["records"]);
    let after = ledger.query_calls(&filter()).unwrap();
    assert_eq!(after["summary"]["failed"], 1);
    assert_eq!(after["records"][0]["state"], "failed");
    assert_eq!(
        after["records"][0]["delivery"]["downstream_terminal"],
        "failed"
    );
}

#[test]
fn report_progress_counts_filtered_work_and_stops_when_the_reader_leaves() {
    let root = emp_test_support::fixture_dir().unwrap();
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let ledger = UsageLedger::new(root.path().join("usage.sqlite3"), prices);
    for index in 0..6 {
        ledger
            .record_call(
                &json!({"request_id":format!("request-{index}"),
            "route":"responses", "model_id":if index % 2 == 0 { "selected" } else { "other" },
            "success":true}),
                10.0,
                11.0,
            )
            .unwrap();
    }
    let mut selected = filter();
    selected.model = Some("selected".into());
    selected.offset = 1;
    selected.limit = 1;
    let expected = ledger.query_calls(&selected).unwrap();
    let updates = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&updates);
    let actual = ledger
        .query_calls_with_progress(
            &selected,
            move |completed, total| {
                sink.lock().unwrap().push((completed, total));
                Ok(())
            },
            None,
        )
        .unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual["total"], 3);
    assert_eq!(actual["records"].as_array().unwrap().len(), 1);
    let updates = updates.lock().unwrap();
    assert_eq!(updates.first(), Some(&(0, 12)));
    assert_eq!(updates.last(), Some(&(12, 12)));
    assert!(
        updates
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0 && pair[0].1 == pair[1].1)
    );
    assert!(
        ledger
            .query_calls_with_progress(
                &selected,
                |completed, _| {
                    if completed > 0 {
                        Err(std::io::ErrorKind::BrokenPipe.into())
                    } else {
                        Ok(())
                    }
                },
                None
            )
            .is_err()
    );
    assert_eq!(ledger.query_calls(&selected).unwrap(), expected);
    selected.model = Some("missing".into());
    let empty = ledger
        .query_calls_with_progress(
            &selected,
            |completed, total| {
                assert_eq!((completed, total), (0, 0));
                Ok(())
            },
            None,
        )
        .unwrap();
    assert_eq!(empty["total"], 0);
}

#[test]
fn reported_tiers_and_effort_survive_restart_without_relabeling_legacy_requests() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let ledger = UsageLedger::new(path.clone(), Arc::clone(&prices));
    for (id, response, expected) in [
        ("standard", json!({"service_tier":"default"}), "standard"),
        ("fast", json!({"service_tier":"priority"}), "fast"),
        (
            "ultrafast",
            json!({"service_tier":"ultrafast"}),
            "ultrafast",
        ),
        ("flex", json!({"service_tier":"flex"}), "flex"),
        ("unconfirmed", json!({}), "unknown"),
    ] {
        let mut event = json!({"request_id":id,"route":"responses","model_id":"demo/model",
            "requested_service_tier":"priority","reported_service_tier":null,"service_tier":"priority",
            "requested_effort":"ultra","reported_effort":"xhigh","speed_mode":"unknown","success":true});
        event
            .as_object_mut()
            .unwrap()
            .extend(emp_storage::usage::reported_usage(
                &json!({"type":"response.completed","response":response}),
            ));
        assert_eq!(event["speed_mode"], expected);
        ledger.record_call(&event, 10.0, 11.0).unwrap();
    }
    ledger
        .record_call(
            &json!({"request_id":"legacy","route":"responses","model_id":"demo/model",
        "service_tier":"default","speed_mode":"fast","success":true}),
            10.0,
            11.0,
        )
        .unwrap();
    drop(ledger);
    let ledger = UsageLedger::new(path.clone(), prices);
    let report = ledger.query_calls(&filter()).unwrap();
    let records = report["records"].as_array().unwrap();
    for row in records {
        if row["request_id"] == "legacy" {
            assert_eq!(row["speed_mode"], "unknown");
            assert!(row["requested_service_tier"].is_null());
        } else {
            assert_eq!(row["requested_service_tier"], "priority");
            assert_eq!(row["requested_effort"], "ultra");
            assert_eq!(row["reported_effort"], "xhigh");
        }
    }
    assert_eq!(report["models"].as_array().unwrap().len(), 6);
    let connection = rusqlite::Connection::open(path).unwrap();
    let saved: String = connection
        .query_row(
            "SELECT json_extract(facts,'$.speed_mode') FROM call_records WHERE request_id='legacy'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(saved, "fast");
}

#[test]
fn legacy_ws_errors_and_recovery_are_not_client_interruptions() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let ledger = UsageLedger::new(
        path.clone(),
        Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0)),
    );
    for (id, extra) in [
        ("complete", json!({"success":true,"status":200})),
        ("disconnect", json!({"error_class":"client_disconnect"})),
        ("interrupt", json!({"error_class":"client_cancelled"})),
        ("legacy_failure", json!({})),
        ("legacy_recovery", json!({})),
        ("unknown", json!({})),
    ] {
        let mut event = json!({"request_id":id,"route":"responses","model_id":"demo/model"});
        event
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        ledger.record_call(&event, 10.0, 11.0).unwrap();
    }
    // Simulate the old classifier. Projection must use actual delivery evidence,
    // not mutate old rows or infer success from a nearby unrelated request.
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "UPDATE call_records SET state='interrupted' WHERE request_id LIKE 'legacy_%'",
            [],
        )
        .unwrap();
    ledger.record_call_delivery("legacy_failure","responses",&json!({"downstream_terminal":"failed","error_origin":"transport","error_code":"upstream_error"})).unwrap();
    ledger.record_call_delivery("legacy_recovery","responses",&json!({"downstream_terminal":"error","error_origin":"emp","error_code":"previous_response_not_found"})).unwrap();
    let report = ledger.query_calls(&filter()).unwrap();
    for key in [
        "completed",
        "failed",
        "interrupted",
        "cancelled",
        "recovery_required",
        "unknown",
    ] {
        assert_eq!(report["summary"][key], 1, "{key}: {report}");
    }
    assert_eq!(report["summary"]["success_samples"], 2);
    assert_eq!(
        report["summary"]["failure_breakdown"],
        json!([
            {"origin":"transport","code":"upstream_error","status":null,"count":1}
        ])
    );
    let mut paged = filter();
    paged.limit = 1;
    paged.offset = 5;
    assert_eq!(
        ledger.query_calls(&paged).unwrap()["summary"]["failure_breakdown"],
        report["summary"]["failure_breakdown"]
    );
    let mut completed = filter();
    completed.state = Some("completed".into());
    assert_eq!(
        ledger.query_calls(&completed).unwrap()["summary"]["failure_breakdown"],
        json!([])
    );
    for expected in ["failed", "recovery_required", "unknown"] {
        let mut selected = filter();
        selected.state = Some(expected.into());
        let subset = ledger.query_calls(&selected).unwrap();
        assert_eq!(subset["total"], 1);
        assert_eq!(subset["records"][0]["state"], expected);
    }
    let unchanged: String = connection
        .query_row(
            "SELECT state FROM call_records WHERE request_id='legacy_failure'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unchanged, "interrupted");
}
#[test]
fn legacy_rates_remain_in_call_details_without_polluting_generation_averages() {
    let root = emp_test_support::fixture_dir().unwrap();
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let ledger = UsageLedger::new(root.path().join("usage.sqlite3"), prices);
    ledger
        .record_call(
            &json!({"request_id":"legacy","route":"responses",
        "model_id":"model","success":true,"performance_schema":4,
        "ttft_ms":10,"tokens_per_second":25.0}),
            98.0,
            100.0,
        )
        .unwrap();
    let report = ledger.query_calls(&filter()).unwrap();
    assert_eq!(report["summary"]["completed"], 1);
    assert_eq!(report["summary"]["tokens_per_second"], Value::Null);
    assert_eq!(report["summary"]["tps_samples"], 0);
    assert_eq!(report["summary"]["ttft_ms"], Value::Null);
    assert_eq!(report["records"][0]["tokens_per_second"], 25.0);
    ledger
        .record_call(
            &json!({"request_id":"burst","route":"responses","model_id":"model",
        "success":true,"performance_schema":5,"first_content_ms":11916,"duration_ms":11966,
        "output_tokens":100,"reasoning_tokens":31,"tokens_per_second":8.36,
        "generation_ms":6,"generation_tokens_per_second":11500.0}),
            98.0,
            100.0,
        )
        .unwrap();
    let report = ledger.query_calls(&filter()).unwrap();
    assert_eq!(report["summary"]["tps_samples"], 0);
    assert!(report["summary"]["tokens_per_second"].is_null());
    assert!(report["models"][0]["tokens_per_second"].is_null());
    assert!(report["periods"][0]["tokens_per_second"].is_null());
    let burst = report["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["request_id"] == "burst")
        .unwrap();
    assert_eq!(burst["tokens_per_second"], 8.36);
    assert!(burst["generation_tokens_per_second"].is_null());
    let db = rusqlite::Connection::open(root.path().join("usage.sqlite3")).unwrap();
    let saved:f64=db.query_row("SELECT json_extract(facts,'$.generation_tokens_per_second') FROM call_records WHERE request_id='burst'",[],|row|row.get(0)).unwrap();
    assert_eq!(saved, 11500.0);
}

#[test]
fn durable_reports_share_accounting_and_keep_delivery_distinct() {
    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let ledger = UsageLedger::new(path.clone(), Arc::clone(&prices));
    let first = json!({"request_id":"one","route":"responses","usage_category":"external","usage_owner":"demo",
        "provider_id":"demo","model_id":"demo/model","upstream_model":"model","client_model":"alias",
        "response_model":"model-revision","model_name_status":"different","thread_id":"thread-one",
        "usage_response_id":"response-one","input_tokens":100,"output_tokens":20,"cached_input_tokens":50,
        "duration_ms":2000,"ttft_ms":10,"first_content_ms":100,"performance_schema":5,
        "tokens_per_second":1.0,"generation_tokens_per_second":10.0,"generation_ms":1000,
        "success":true,"status":200,"prompt":"PRIVATE","api_key":"PRIVATE","parent_thread_id":{"text":"PRIVATE"}});
    ledger.record(&first, 100.0);
    ledger.record_call(&first, 98.0, 100.0).unwrap();
    ledger.record_call(&first, 98.0, 100.0).unwrap(); // Repeated finish never creates a second call.
    ledger
        .record_call_delivery(
            "one",
            "responses",
            &json!({"delivery":"write_failed","downstream_terminal":"unknown","error_origin":"client","error_code":"write_failed","last_phase":"execute_and_relay","output":"PRIVATE"}),
        )
        .unwrap();
    let mut second = first.clone();
    second["request_id"] = json!("two");
    second["usage_response_id"] = json!("response-two");
    second["thread_id"] = json!("thread-two");
    second["upstream_model"] = json!("other-model");
    second["first_content_ms"] = json!(300);
    second["generation_tokens_per_second"] = json!(30.0);
    ledger.record(&second, 200.0);
    ledger.record_call(&second, 198.0, 200.0).unwrap();
    let mut cancelled = first.clone();
    cancelled["request_id"] = json!("three");
    cancelled["success"] = json!(false);
    cancelled["error_class"] = json!("client_disconnect");
    cancelled["error_origin"] = json!("client");
    cancelled["usage_response_id"] = Value::Null;
    ledger.record_call(&cancelled, 299.0, 300.0).unwrap();
    drop(ledger);
    let ledger = UsageLedger::new(path, prices);
    let report = ledger.query_calls(&filter()).unwrap();
    assert_eq!(report["total"], 3);
    assert_eq!(report["summary"]["completed"], 2);
    assert_eq!(report["summary"]["tokens_per_second"], 20.0);
    assert_eq!(report["summary"]["ttft_ms"], 200.0);
    assert_eq!(report["summary"]["tps_samples"], 2);
    assert_eq!(report["models"][0]["tokens_per_second"], 10.0);
    assert_eq!(report["periods"][0]["tokens_per_second"], 20.0);
    assert_eq!(report["models_total"], 2);
    assert_eq!(report["records"][0]["state"], "cancelled");
    assert_eq!(report["records"][0]["error_origin"], "client");
    assert!(!report.to_string().contains("PRIVATE"));
    let one = &report["records"][2];
    assert_eq!(one["response_model"], "model-revision");
    assert_eq!(one["delivery"]["delivery"], "write_failed");
    assert_eq!(one["delivery"]["error_origin"], "client");
    assert_eq!(one["delivery"]["error_code"], "write_failed");
    assert_eq!(one["delivery"]["last_phase"], "execute_and_relay");
    assert_eq!(one["state"], "completed");
    assert_eq!(one["tokens_per_second"], 1.0);
    assert_eq!(one["generation_tokens_per_second"], 10.0);
    assert!(one["pricing"].is_object());
    assert_eq!(
        ledger.query(0.0, 1000.0, "all", 1000.0, None).unwrap()["totals"]["requests"],
        2
    );
    let mut selected = filter();
    selected.session = Some("thread-one".into());
    assert_eq!(ledger.query_calls(&selected).unwrap()["total"], 2);
    selected = filter();
    selected.models = vec!["absent".into()];
    assert_eq!(ledger.query_calls(&selected).unwrap()["total"], 0);
    selected = filter();
    selected.models_offset = 1;
    assert_eq!(
        ledger.query_calls(&selected).unwrap()["models"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    selected.models_offset = 2;
    assert!(
        ledger.query_calls(&selected).unwrap()["models"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    selected = filter();
    selected.category = Some("native".into());
    assert_eq!(ledger.query_calls(&selected).unwrap()["total"], 0);
    selected = filter();
    selected.offset = 1;
    selected.limit = 1;
    assert_eq!(
        ledger.query_calls(&selected).unwrap()["records"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn review_filter_separates_calls_before_paging_without_changing_the_selected_model() {
    let root = emp_test_support::fixture_dir().unwrap();
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let ledger = UsageLedger::new(root.path().join("usage.sqlite3"), prices);
    for (kind, upstream, started) in [
        ("review", "codex-auto-review", 10.0),
        ("conversation", "chat", 20.0),
    ] {
        ledger
            .record_call(
                &json!({
                    "request_id":kind, "session_kind":kind, "route":"responses",
                    "model_id":"selected/chat", "upstream_model":upstream,
                    "success":true, "status":200, "attempts":1,
                }),
                started,
                started + 1.0,
            )
            .unwrap();
    }
    for (model, kind) in [
        ("codex-auto-review", "review"),
        ("selected/chat", "conversation"),
    ] {
        let report = ledger
            .query_calls(&CallFilter {
                model: Some(model.into()),
                limit: 1,
                ..filter()
            })
            .unwrap();
        assert_eq!(report["summary"]["completed"], 1);
        assert_eq!(report["records"][0]["session_kind"], kind);
        assert_eq!(report["records"][0]["model_id"], "selected/chat");
    }
}

#[cfg(unix)]
#[test]
fn relocated_ledger_does_not_reuse_the_old_writer_or_report_rows() {
    use std::fs;

    let root = emp_test_support::fixture_dir().unwrap();
    let active = root.path().join("active");
    let replacement = root.path().join("replacement");
    let prior = root.path().join("prior");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let open = |directory: &std::path::Path| {
        UsageLedger::new(directory.join("usage.sqlite3"), prices.clone())
    };
    let record = |ledger: &UsageLedger, id: &str, input: i64| {
        let event = json!({"request_id":id,"route":"responses","usage_category":"external",
            "usage_owner":"fixture","upstream_model":"fixture","usage_response_id":id,
            "input_tokens":input,"output_tokens":2,"success":true,"status":200});
        ledger.record_completion(&event, 100.0, 99.0, 100.0)
    };
    let report = |ledger: &UsageLedger| ledger.query_calls(&filter()).unwrap();

    let ledger = open(&active);
    record(&ledger, "prior", 10).unwrap();
    assert_eq!(report(&ledger)["records"][0]["request_id"], "prior");
    assert!(active.join("usage.sqlite3-wal").exists());

    let empty_path = active.join("usage.sqlite3");
    let displaced_main = active.join("displaced");
    fs::rename(&empty_path, &displaced_main).unwrap();
    drop(rusqlite::Connection::open(&empty_path).unwrap());
    assert!(record(&ledger, "must-not-save", 900).is_err());
    assert!(ledger.query_calls(&filter()).is_err());
    fs::rename(displaced_main, empty_path).unwrap();

    let next = open(&replacement);
    record(&next, "replacement", 20).unwrap();
    drop(next);
    fs::rename(&active, &prior).unwrap();
    fs::rename(&replacement, &active).unwrap();
    record(&ledger, "new", 30).unwrap();
    let current = report(&ledger);
    assert_eq!(current["total"], 2);
    assert_eq!(current["summary"]["input_tokens"], 50);
    drop(ledger);

    let original = report(&open(&prior));
    assert_eq!(original["total"], 1);
    assert_eq!(original["records"][0]["request_id"], "prior");
    assert_eq!(original["summary"]["input_tokens"], 10);
}

#[cfg(unix)]
#[test]
fn unsafe_ledger_companions_do_not_replace_or_change_their_targets() {
    use std::{fs, os::unix::fs::symlink};

    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let sentinel = root.path().join("outside");
    fs::write(&sentinel, b"unchanged").unwrap();
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.0));
    let ledger = UsageLedger::new(path, prices);
    let event = json!({"request_id":"fixture","route":"responses","success":true});

    for file in emp_storage::usage::ledger::USAGE_DATABASE_COMPANIONS {
        let companion = root.path().join(file);
        symlink(&sentinel, &companion).unwrap();
        assert!(ledger.record_call(&event, 99.0, 100.0).is_err());
        assert!(companion.is_symlink());
        assert_eq!(fs::read(&sentinel).unwrap(), b"unchanged");
        fs::remove_file(companion).unwrap();
    }
    ledger.record_call(&event, 99.0, 100.0).unwrap();
    let companion = root.path().join("usage.sqlite3-wal");
    let captured = root.path().join("captured-wal");
    fs::rename(&companion, &captured).unwrap();
    fs::hard_link(&sentinel, &companion).unwrap();
    assert!(ledger.record_call(&event, 99.0, 100.0).is_err());
    drop(ledger);
    assert_eq!(fs::read(&companion).unwrap(), b"unchanged");
    assert_eq!(fs::read(&sentinel).unwrap(), b"unchanged");
    fs::rename(captured, companion).unwrap();
}

#[test]
fn automatic_legacy_compaction_preserves_bills_receipts_and_team_queue() {
    use emp_storage::usage::ledger::{SessionBillPage, UsageSeriesFilter};

    let root = emp_test_support::fixture_dir().unwrap();
    let path = root.path().join("usage.sqlite3");
    let prices = Arc::new(PriceCatalog::new(root.path().join("prices.json"), 1000.));
    prices.replace(
        json!({"model":{"input_cost_per_token":"0.000001","output_cost_per_token":"0.000002"}}),
        1.,
    );
    let ledger = UsageLedger::new(path.clone(), Arc::clone(&prices));
    ledger
        .record_completion(
            &json!({"request_id":"example","route":"responses","success":true,"observation_id":"event",
                "usage_category":"external","usage_owner":"fixture","upstream_model":"model",
                "model_id":"demo/model","session_id":"one","input_tokens":120,"output_tokens":50,"status":200}),
            15.,
            12.,
            15.,
        )
        .unwrap();
    ledger
        .record_call_delivery(
            "example",
            "responses",
            &json!({"downstream_terminal":"completed"}),
        )
        .unwrap();
    drop(ledger);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("DROP TABLE usage_sessions;
        CREATE TABLE usage_sessions(event_id TEXT NOT NULL, session_id TEXT NOT NULL,PRIMARY KEY(event_id,session_id));
        CREATE INDEX usage_session ON usage_sessions(session_id,event_id);
        INSERT INTO usage_sessions VALUES ('event','one');
        WITH RECURSIVE history(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM history WHERE n<1000)
        INSERT INTO usage_sessions SELECT printf('fixture-%064d',n),'shared-session' FROM history;
        INSERT INTO team_outbox VALUES ('scope','z','{}'),('scope','a','{}');
        VACUUM;").unwrap();
    let free: u32 = db
        .pragma_query_value(None, "freelist_count", |row| row.get(0))
        .unwrap();
    assert_eq!(free, 0);
    drop(db);

    let ledger = UsageLedger::new(path.clone(), prices);
    let history = ledger.query_calls(&filter()).unwrap();
    let bills = |ledger: &UsageLedger| {
        ledger
            .query_sessions(
                &UsageSeriesFilter {
                    start: 0.,
                    end: 1000.,
                    category: "all".into(),
                    owner: None,
                    provider: None,
                    model: None,
                    session: None,
                    state: None,
                },
                &SessionBillPage {
                    limit: 10,
                    offset: 0,
                    sort: "recent".into(),
                    matching_sessions: None,
                },
                None,
                1000.,
                None,
            )
            .unwrap()
    };
    let before = bills(&ledger);
    assert_eq!(before["records"][0]["session_id"], "one");
    assert_eq!(before["records"][0]["cost_nanos"], 220_000);
    let result = ledger.maintain_after_shutdown().unwrap().unwrap();
    assert!(result.reclaimed_bytes > 0);
    assert_eq!(result.after_bytes, std::fs::metadata(&path).unwrap().len());
    let status = || serde_json::to_value(UsageLedger::maintenance_status(&path).unwrap()).unwrap();
    let expected = json!({"state":"current","last_reclaimed_bytes":result.reclaimed_bytes});
    assert_eq!(status(), expected);
    assert!(ledger.maintain_after_shutdown().unwrap().is_none());
    assert_eq!(status(), expected);
    assert_eq!(ledger.query_calls(&filter()).unwrap(), history);
    assert_eq!(bills(&ledger), before);
    drop(ledger);

    let db = rusqlite::Connection::open(&path).unwrap();
    let query = |s| db.query_row(s, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(
        query("SELECT wr FROM pragma_table_list('usage_sessions') WHERE schema='main'"),
        1
    );
    assert_eq!(
        query("SELECT COUNT(*) FROM pragma_index_list('usage_sessions') WHERE origin='c'"),
        0
    );
    assert_eq!(query("SELECT COUNT(*) FROM usage_sessions"), 1001);
    let version = query("SELECT revision FROM report_hours WHERE hour=0");
    db.execute("INSERT INTO usage_sessions VALUES('event','two')", [])
        .unwrap();
    assert!(query("SELECT revision FROM report_hours WHERE hour=0") > version);
    let order: String = db
        .query_row(
            "SELECT group_concat(event_id,',' ORDER BY rowid) FROM team_outbox",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(order, "z,a");
    assert_eq!(
        db.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
}
