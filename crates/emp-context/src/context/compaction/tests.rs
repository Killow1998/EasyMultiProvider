use super::summary::{MAP_PROMPT, MAX_SUMMARY_REQUESTS, summary_body, summary_item};
use super::*;
use crate::context::assess;
use serde_json::json;

#[test]
fn summaries_reserve_more_output_by_default_and_keep_configured_and_context_caps() {
    for (model, budget, expected) in [
        (Map::new(), 40_000, 4096),
        (
            Map::from_iter([("output_limit".to_owned(), json!(200))]),
            40_000,
            200,
        ),
        (Map::new(), 2_400, 300),
    ] {
        let mut input = vec![message(&"history ".repeat(100)); budget as usize / 100];
        input.push(message("active"));
        let body = json!({"model":"m","input":input});
        let mut requests = 0;
        compact_with(&body, &model, budget, |summary| {
            requests += 1;
            assert_eq!(summary["max_output_tokens"], expected);
            Ok("checkpoint".into())
        })
        .expect("compaction succeeds");
        assert!(requests > 0, "compaction must request a summary");
    }
}

#[test]
fn assessment_and_compaction_preserve_the_active_turn() {
    let provider = Map::from_iter([
        ("context_window".to_owned(), json!(1200)),
        (
            "capability_sources".to_owned(),
            json!({"context_window":{"source":"manual","confidence":1.0}}),
        ),
    ]);
    let model = Map::from_iter([("output_limit".to_owned(), json!(64))]);
    let body = json!({"model":"external/model","input":[
            message(&"x".repeat(500)), message(&"y".repeat(500)),
            message(&"z".repeat(500)), message(&"w".repeat(500)),
            message("active request")
        ],"max_output_tokens":64});
    let payload = json!({"messages":body["input"],"max_tokens":64});
    let assessment = assess(&provider, &model, "chat_completions", &payload);
    assert!(assessment.blocked());
    let compacted = compact_with(&body, &model, assessment.safe_input_limit.unwrap(), |_| {
        Ok("checkpoint".to_owned())
    })
    .unwrap();
    assert!(compacted.to_string().contains("checkpoint"));
    assert!(compacted.to_string().contains("active request"));
    assert!(!compacted.to_string().contains(&"x".repeat(500)));
}

#[test]
fn incremental_estimate_matches_materialized_request_estimates() {
    let root = Map::from_iter([
        ("instructions".to_owned(), json!("be brief ☃")),
        ("tools".to_owned(), json!([{"type":"function","name":"f"}])),
    ]);
    let items = [
        message("plain \"quoted\" text\n"),
        json!({"type":"function_call","call_id":"c","arguments":"{}"}),
        json!({"type":"input_image","image_url":{"url":"data:private","detail":"high"}}),
        json!({"type":"message","content":[{"type":"output_image","image_data":"private"}]}),
        message(&"🌎".repeat(33)),
    ];
    let active = [message("active")];
    let mut estimate = IncrementalEstimate::new(
        &input_view_value(&final_body(&root, Some("xx"), &[], &active, &[])),
        2,
    );
    let mut summary = IncrementalEstimate::new(&summary_body("m", vec![], MAP_PROMPT, 7), 1);
    let mut retained = Vec::new();
    for item in items {
        let cost = [json_cost(&item, 2).unwrap()];
        let summary_cost = [json_cost(&summary_item(item.clone()), 2).unwrap()];
        retained.insert(0, vec![item]);
        let direct = estimate_json_tokens(&input_view_value(&final_body(
            &root,
            Some("xx"),
            &retained,
            &active,
            &[],
        )));
        assert_eq!(estimate.tokens_with(&cost), direct);
        assert_eq!(
            summary.tokens_with(&summary_cost),
            estimate_json_tokens(&summary_body(
                "m",
                flatten(&retained).into_iter().map(summary_item).collect(),
                MAP_PROMPT,
                7
            ))
        );
        estimate.extend(&cost);
        summary.extend(&summary_cost);
    }
}

#[test]
fn compaction_of_many_messages_preserves_active_turn_and_bounds_calls() {
    let mut input = (0..20_000)
        .map(|index| message(&format!("small message {index}")))
        .collect::<Vec<_>>();
    input.push(message("active request"));
    let body = json!({"model":"external/model","max_output_tokens":64,"input":input});
    let mut calls = 0;
    let compacted = compact_with(&body, &Map::new(), 400_000, |_| {
        calls += 1;
        Ok("checkpoint".to_owned())
    })
    .unwrap();
    assert!((1..=4).contains(&calls));
    assert!(compacted.to_string().contains("active request"));
}

#[test]
fn compaction_keeps_recent_tool_pairs_and_preserves_summary_shape() {
    let body = json!({
        "model":"m","max_output_tokens":64,"instructions":"keep these instructions",
        "tools":[{"type":"function","name":"lookup"}],
        "input":[
            {"type":"message","role":"user","turn_id":"old-1",
                "content":[{"type":"input_text","text":"old ".repeat(330)}]},
            {"type":"message","role":"user","turn_id":"old-2",
                "content":[{"type":"input_text","text":"old ".repeat(330)}]},
            {"type":"message","role":"user","turn_id":"old-3",
                "content":[{"type":"input_text","text":"old ".repeat(330)}]},
            {"type":"message","role":"user","turn_id":"old-4",
                "content":[{"type":"input_text","text":"old ".repeat(330)}]},
            {"type":"function_call","call_id":"c1","turn_id":"tool",
                "name":"lookup","arguments":"{\"query\":\"weather\"}"},
            {"type":"function_call_output","call_id":"c1","turn_id":"tool",
                "output":"r".repeat(180)},
            {"type":"message","role":"user","turn_id":"active",
                "content":[{"type":"input_text","text":"active request"}]},
            {"type":"compaction_trigger"}
        ],
        "_emp_active_input_start":6
    });
    let mut requests = Vec::new();
    let result = compact_with(&body, &Map::new(), 1_200, |request| {
        requests.push(request.clone());
        Ok(format!("summary {}", requests.len()))
    })
    .expect("compaction succeeds");

    let input = result["input"].as_array().expect("compacted input");
    assert!(requests.len() > 1);
    assert!(
        requests
            .iter()
            .all(|request| !request.to_string().contains("Merge the visible"))
    );
    assert!(
        input[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("summary 1\n\nsummary 2")
    );
    assert!(requests.iter().all(|request| {
        request["stream"] == false
            && request["tools"] == json!([])
            && request["max_output_tokens"].as_u64().unwrap() > 0
            && !request.to_string().contains("c1")
    }));
    assert!(
        requests
            .iter()
            .any(|request| request.to_string().contains("old "))
    );
    assert!(result.to_string().contains("keep these instructions"));
    assert!(result.to_string().contains("summary "));
    assert!(result.to_string().contains("active request"));
    assert_eq!(
        input.iter().filter(|item| item["call_id"] == "c1").count(),
        2
    );
    assert_eq!(
        input
            .iter()
            .filter(|item| item["turn_id"]
                .as_str()
                .is_some_and(|turn| turn.starts_with("old-")))
            .count(),
        1
    );
    assert_eq!(input.last().unwrap()["type"], "compaction_trigger");
}

#[test]
fn completed_turns_after_a_checkpoint_can_be_summarized() {
    let final_answer =
        json!({"type":"message","role":"assistant","phase":"final_answer","content":"done"});
    let mut input = vec![message("checkpoint history")];
    for n in 0..12 {
        input.push(message(&format!("older turn {n} {}", "x".repeat(500))));
        input.push(final_answer.clone());
    }
    let active = vec![
        json!({"type":"message","role":"developer","content":"side conversation instructions"}),
        message("current question"),
        json!({"type":"message","role":"assistant","phase":"commentary","content":"in progress"}),
        json!({"type":"function_call","name":"lookup","call_id":"active","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"active","output":"current result"}),
        message("additional instructions"),
    ];
    input.extend_from_slice(&active);
    let request = json!({"input":input,"_emp_active_input_start":1,"max_output_tokens":32});
    let mut summaries = 0;
    let compacted = compact_with(&request, &Map::new(), 1_200, |request| {
        summaries += 1;
        assert!(
            !request
                .to_string()
                .contains("side conversation instructions")
        );
        Ok("older turns summarized".into())
    })
    .unwrap();
    assert!(summaries > 0);
    assert!(compacted["input"].as_array().unwrap().ends_with(&active));
}

#[test]
fn interrupted_compaction_reuses_only_successful_batches() {
    let mut input: Vec<_> = (0..32)
        .map(|i| message(&format!("item {i}: {}", "x".repeat(420))))
        .collect();
    input.push(json!({"role":"user","content":"final turn"}));
    let body = json!({"model":"fixture","input":input,"_emp_active_input_start":32,"max_output_tokens":32});
    let mut cache = SummaryCache::default();
    let mut successful = Vec::new();
    for failure in [Some("map"), Some("merge"), Some("oversized"), None] {
        let mut stats = SummaryStats::default();
        let result = compact_with_cache(
            &body,
            &Map::new(),
            1200,
            Some((&cache, &["thread", "route", "model"])),
            &mut stats,
            |_| false,
            |request| {
                assert!(!successful.contains(request));
                let prompt =
                    request["input"].as_array().unwrap().last().unwrap()["content"][0]["text"]
                        .as_str()
                        .unwrap();
                if (failure == Some("map") && successful.len() == 2)
                    || (failure == Some("merge") && prompt == super::summary::REDUCE_PROMPT)
                {
                    return Err(());
                }
                if failure == Some("oversized") && prompt == super::summary::REDUCE_PROMPT {
                    return Ok("x".repeat(6000));
                }
                successful.push(request.clone());
                Ok(format!("checkpoint {}", successful.len()))
            },
        );
        match failure {
            Some("oversized") => {
                assert_eq!(result.unwrap_err(), "compaction_result_over_budget");
                assert_eq!(stats.map_calls, 0);
            }
            Some(stage) => {
                assert_eq!(stats.failed_stage, Some(stage));
                assert_eq!(result.unwrap_err(), "summary_call_failed");
            }
            None => {
                assert!(stats.batch_hits > 2);
                assert_eq!(stats.map_calls, 0);
                assert_eq!(
                    result.unwrap()["input"].as_array().unwrap().last().unwrap()["content"],
                    "final turn"
                );
            }
        }
        cache = SummaryCache::from_checkpoints(&cache.encode_checkpoints());
    }
}

#[test]
fn shared_prefix_is_reused_and_extended_without_mixing_branch_history() {
    let cache = SummaryCache::default();
    let compact = |history: &[Value], question: &str, route: &str, answer: &str| {
        let mut input = history.to_vec();
        input.push(message(question));
        let mut calls = Vec::new();
        let request =
            json!({"input":input, "_emp_active_input_start":history.len(), "max_output_tokens":32});
        let result = compact_with_cache(
            &request,
            &Map::new(),
            1200,
            Some((&cache, &["parent", route])),
            &mut SummaryStats::default(),
            |_| true,
            |body| {
                calls.push(body.to_string());
                Ok(answer.to_owned())
            },
        )
        .unwrap();
        (result, calls)
    };
    let history: Vec<_> = (0..20)
        .map(|n| message(&format!("parent item {n}: {}", "x".repeat(420))))
        .collect();
    let (first, calls) = compact(&history, "first question", "model", "parent summary");
    assert!(calls.len() > 1);
    assert!(first["input"][0].to_string().contains("parent summary"));

    let mut extended = history.clone();
    extended.extend((0..12).map(|_| message(&format!("private history {}", "y".repeat(420)))));
    let (later, calls) = compact(&extended, "follow-up", "model", "private summary");
    assert!(!calls.is_empty());
    assert!(calls.iter().any(|call| call.contains("parent summary")));
    assert!(calls.iter().all(|call| !call.contains("parent item 0:")));
    assert!(later["input"][0].to_string().contains("private summary"));
    assert!(
        compact(&extended, "next question", "model", "unused")
            .1
            .is_empty()
    );

    let (sibling, calls) = compact(&history, "sibling question", "model", "unused");
    assert!(calls.is_empty());
    assert!(sibling["input"][0].to_string().contains("parent summary"));
    assert!(!sibling.to_string().contains("private"));

    let mut changed = history.clone();
    changed[0] = message("edited parent item");
    assert!(
        !compact(&changed, "sibling question", "model", "new summary")
            .1
            .is_empty()
    );
    assert!(
        !compact(&history, "first question", "another model", "new summary")
            .1
            .is_empty()
    );
}

#[test]
fn explicit_active_start_cannot_split_a_tool_exchange_during_compaction() {
    let body = json!({
        "input":[
            message(&"p".repeat(1400)),
            {"type":"function_call","name":"lookup","call_id":"crossing","arguments":"{}"},
            {"type":"function_call_output","call_id":"crossing","output":"r".repeat(1000)},
            message("continue")
        ],
        "_emp_active_input_start":2, "max_output_tokens":32
    });
    let result = compact_with(&body, &Map::new(), 1200, |request| {
        assert!(
            !request.to_string().contains("crossing"),
            "active tool entered summary"
        );
        Ok("older context".to_owned())
    })
    .unwrap();
    let input = result["input"].as_array().unwrap();
    assert_eq!(input[1..], body["input"].as_array().unwrap()[1..]);
    assert!(input[0].to_string().contains("older context"));
}

#[test]
fn historical_tool_media_and_large_text_survive_summary_packing() {
    let url = format!("data:image/png;base64,{}", "abcd".repeat(6000));
    let text = "答🌎".repeat(4800);
    let call = json!({"type":"function_call","call_id":"one","name":"read","arguments":"{}"});
    let output = json!({"type":"function_call_output","call_id":"one","output":[
        {"type":"input_text","text":text},
        {"type":"input_image","image_url":url}
    ]});
    let active = message("continue");
    let body = json!({"model":"m","input":[call,output,active],"_emp_active_input_start":2});
    let mut images = Vec::new();
    let mut records = String::new();
    let result = compact_with(&body, &Map::new(), 6200, |request| {
        assert!(
            estimate_json_tokens(request).unwrap() + request["max_output_tokens"].as_u64().unwrap()
                <= 6200
        );
        for item in request["input"].as_array().unwrap() {
            for part in item["content"].as_array().unwrap() {
                if let Some(url) = part["image_url"].as_str() {
                    images.push(url.to_owned());
                }
                if let Some(record) = part["text"].as_str() {
                    assert!(!record.contains("base64,"));
                    if let Some((_, fragment)) = record.split_once(":\n") {
                        records.push_str(fragment);
                    }
                }
            }
        }
        Ok("summary".to_owned())
    })
    .unwrap();
    assert!(records.contains(&text));
    assert_eq!(images, [url]);
    assert_eq!(result["input"].as_array().unwrap().last(), Some(&active));
}

#[test]
fn compaction_keeps_summary_and_unit_failure_reasons() {
    let history = (0..20)
        .map(|index| message(&format!("history {index} {}", "x".repeat(300))))
        .collect::<Vec<_>>();
    let mut input = history;
    input.push(message("active request"));
    let body = json!({
        "model":"m","max_output_tokens":64,
        "input":input,
        "_emp_active_input_start":20
    });
    assert_eq!(
        compact_with(&body, &Map::new(), 1_000, |_| Err(())),
        Err("summary_call_failed")
    );

    let oversized = json!({
        "model":"m","max_output_tokens":64,
        "input":[message(&"large ".repeat(2_000)), message("active request")],
        "_emp_active_input_start":1
    });
    let mut calls = 0;
    assert_eq!(
        compact_with(&oversized, &Map::new(), 1_000, |_| {
            calls += 1;
            Ok("checkpoint".to_owned())
        }),
        Err("compaction_unit_too_large")
    );
    assert_eq!(calls, 0);
}

#[test]
fn invalid_budget_input_and_oversized_summary_have_precise_reasons() {
    assert_eq!(
        compact_with(&json!({}), &Map::new(), 0, |_| unreachable!()),
        Err("compaction_budget_invalid")
    );
    assert_eq!(
        compact_with(&Value::Null, &Map::new(), 1000, |_| unreachable!()),
        Err("invalid_history_projection")
    );
    // Several small units exceed the final budget while each map request still
    // fits with the summary prompt. A single oversized unit fails earlier.
    let mut input = vec![message(&"x".repeat(500)); 5];
    input.push(message("active"));
    let body = json!({"model":"m", "max_output_tokens":64,
        "input":input, "_emp_active_input_start":5});
    let budget = estimate_json_tokens(&input_view_value(&body)).unwrap() - 1;
    let mut calls = 0;
    let error = compact_with(&body, &Map::new(), budget, |_| {
        calls += 1;
        Ok("summary ".repeat(1000))
    })
    .unwrap_err();
    assert_eq!(error, "compaction_result_over_budget");
    assert_eq!(calls, 1);
}

#[test]
fn compaction_rejects_unbounded_work() {
    let mut input = (0..MAX_COMPACTION_UNITS + 1)
        .map(|_| message("u"))
        .collect::<Vec<_>>();
    input.push(message("active request"));
    let body = json!({"model":"external/model","input":input});
    assert_eq!(
        compact_with(&body, &Map::new(), 4096, |_| Ok("checkpoint".to_owned())),
        Err("compaction_unit_too_large")
    );
    let mut input = (0..2_000)
        .map(|index| message(&format!("{index} {}", "m".repeat(200))))
        .collect::<Vec<_>>();
    input.push(message("active request"));
    let body = json!({"model":"external/model","max_output_tokens":64,"input":input});
    let mut calls = 0;
    assert_eq!(
        compact_with(&body, &Map::new(), 600, |_| {
            calls += 1;
            Ok("checkpoint".to_owned())
        }),
        Err("compaction_unit_too_large")
    );
    assert!(calls <= MAX_SUMMARY_REQUESTS);
}
