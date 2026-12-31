use crate::support::{Emp, PROVIDER_KEY, Upstream, Workspace};
use serde_json::{Value, json};

const SYNTHETIC_REASONING: &str = "fixture-private-reasoning";

fn request(emp: &Emp, model: &str, session: &str, input: &[Value], stream: bool) -> Value {
    let response = emp.responses(&json!({
        "model":model, "input":input, "stream":stream, "reasoning":{"effort":"high"},
        "metadata":{"session_id":session},
        "tools":[{"type":"function", "name":"lookup", "parameters":{"type":"object","properties":{}}}]
    }));
    assert_eq!(response.status, 200, "{}", response.text());
    assert!(!response.text().contains(SYNTHETIC_REASONING));
    if stream {
        let events = response.sse_events();
        assert!(events.iter().all(|event| !matches!(
            event["type"].as_str(),
            Some("response.reasoning_text.delta" | "response.reasoning_text.done")
        )));
        let terminal = events.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        for item in terminal["response"]["output"].as_array().unwrap() {
            if item["type"] == "reasoning" {
                let done = events
                    .iter()
                    .find(|event| {
                        event["type"] == "response.output_item.done"
                            && event["item"]["id"] == item["id"]
                    })
                    .unwrap();
                assert_eq!(done["item"]["encrypted_content"], item["encrypted_content"]);
            }
        }
        terminal["response"]["output"].clone()
    } else {
        response.json()["output"].clone()
    }
}

fn upstream_response(upstream: &Upstream, protocol: &str, turn: usize, tool: bool, stream: bool) {
    let call_id = format!("call_{turn}");
    let thought = format!("{SYNTHETIC_REASONING}-{turn}");
    let text = "Visible text.";
    if protocol == "chat_completions" {
        let mut message = json!({"reasoning_content":thought, "content":text});
        let finish = if tool {
            message["tool_calls"] = json!([{
                "index":0, "id":call_id, "type":"function", "function":{"name":"lookup","arguments":"{}"}
            }]);
            "tool_calls"
        } else {
            "stop"
        };
        if stream {
            message.as_object_mut().unwrap().remove("reasoning_content");
            upstream.reply_chat_stream(&[
                json!({"choices":[{"delta":{"reasoning_content":SYNTHETIC_REASONING}}]}),
                json!({"choices":[{"delta":message}]}),
                json!({"choices":[{"delta":{"reasoning_content":format!("-{turn}")}, "finish_reason":finish}]}),
            ]);
        } else {
            upstream.reply_json(&json!({"choices":[{"message":message, "finish_reason":finish}]}));
        }
    } else {
        let reasoning = json!({"type":"reasoning", "id":format!("rs_{turn}"),
            "content":[{"type":"reasoning_text","text":thought}]});
        let message = json!({"type":"message","id":format!("msg_{turn}"),"role":"assistant",
            "content":[{"type":"output_text","text":text}]});
        let mut output = vec![reasoning.clone(), message.clone()];
        if tool {
            output.push(
                json!({"type":"function_call","id":format!("fc_{turn}"),"call_id":call_id,
                "name":"lookup","arguments":"{}"}),
            );
        }
        let response = json!({"id":format!("resp_{turn}"),"status":"completed","output":output});
        if stream {
            let mut events = vec![
                json!({"type":"response.created","response":{"id":format!("resp_{turn}"),"status":"in_progress","output":[]}}),
                json!({"type":"response.output_item.added","item":{
                    "type":"reasoning","id":reasoning["id"],"encrypted_content":thought
                }}),
                json!({"type":"response.reasoning_text.delta","item_id":reasoning["id"],"delta":thought}),
            ];
            for item in response["output"].as_array().unwrap() {
                events.push(json!({"type":"response.output_item.done","item":item}));
            }
            events.push(json!({"type":"response.completed","response":response}));
            let wire: String = events
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect();
            upstream.configure(200, "text/event-stream", wire);
        } else {
            upstream.reply_json(&response);
        }
    }
}

fn assert_forwarded(upstream: &Upstream, protocol: &str, count: usize) {
    let forwarded = upstream.next_request();
    let input = forwarded.body.expect("forwarded body");
    let restored: Vec<&str> = if protocol == "chat_completions" {
        assert_eq!(forwarded.path, "/v1/chat/completions");
        let assistant: Vec<_> = input["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["role"] == "assistant")
            .collect();
        if count > 0 {
            assert_eq!(assistant.len(), count);
            assert!(assistant.iter().take(count.min(2)).all(|item| {
                item["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| calls.len() == 1)
                    && item["content"] == "Visible text."
            }));
        }
        assistant
            .iter()
            .filter_map(|item| item["reasoning_content"].as_str())
            .collect()
    } else {
        assert_eq!(forwarded.path, "/v1/responses");
        assert!(input.get("previous_response_id").is_none());
        input["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .map(|item| item["content"][0]["text"].as_str().unwrap())
            .collect()
    };
    assert!(!input.to_string().contains("emp-ds1:"));
    assert_eq!(
        restored,
        (0..count)
            .map(|turn| format!("{SYNTHETIC_REASONING}-{turn}"))
            .collect::<Vec<_>>()
    );
    assert!(!input["tools"].as_array().unwrap().is_empty());
}

fn continuation(protocol: &str) {
    let upstream = Upstream::start();
    let workspace = Workspace::new();
    let models = ["deepseek", "different", "native"].map(|provider| {
        json!({"id":format!("{provider}/model"),"provider":provider,"upstream_id":"deepseek-v4-pro",
            "enabled":true,"supports_reasoning":true,"reasoning_levels":["high"]})
    });
    workspace.write_config(json!({
        "providers": [
            {"id":"deepseek","protocol":protocol,"base_url":upstream.base_url(),"api_key":PROVIDER_KEY},
            {"id":"different","protocol":protocol,"base_url":upstream.base_url(),"api_key":"different"},
            {"id":"native","protocol":"responses","base_url":upstream.base_url(),"auth_mode":"forward"}
        ],
        "models": models
    }));
    let model = "deepseek/model";
    let mut emp = workspace.start();
    let mut history = vec![json!({"role":"user","content":"Find an answer."})];
    for turn in 0..3 {
        let stream = turn == 1;
        upstream_response(&upstream, protocol, turn, turn < 2, stream);
        let output = request(&emp, model, "session-one", &history, stream);
        assert!(output.as_array().unwrap().iter().any(|item| {
            item["type"] == "reasoning"
                && item["content"].is_null()
                && item["encrypted_content"]
                    .as_str()
                    .is_some_and(|value| value.starts_with("emp-ds1:"))
        }));
        assert_forwarded(&upstream, protocol, turn);
        history.extend(output.as_array().unwrap().iter().cloned());
        if turn < 2 {
            history.push(json!({"type":"function_call_output","call_id":format!("call_{turn}"),"output":"42"}));
        }
    }
    drop(emp);
    emp = workspace.start();
    history.push(json!({"role":"user","content":"Follow up."}));
    upstream_response(&upstream, protocol, 3, false, false);
    request(&emp, model, "session-one", &history, false);
    assert_forwarded(&upstream, protocol, 3);
    for (selected_model, session) in [(model, "session-two"), ("different/model", "session-one")] {
        request(&emp, selected_model, session, &history, false);
        assert_forwarded(&upstream, protocol, 0);
    }
    let legacy: Vec<_> = history
        .iter()
        .filter(|item| item["type"] != "reasoning")
        .cloned()
        .collect();
    request(&emp, model, "session-one", &legacy, false);
    assert_forwarded(&upstream, protocol, 0);
    let mut invalid = history.clone();
    for item in invalid
        .iter_mut()
        .filter(|item| item["type"] == "reasoning")
    {
        item["encrypted_content"] = json!("emp-ds1:modified");
    }
    request(&emp, model, "session-one", &invalid, false);
    assert_forwarded(&upstream, protocol, 0);
    upstream.reply_json(&json!({"status":"completed","output":[]}));
    request(&emp, "native/model", "session-one", &history, false);
    let native = upstream.next_request().body.unwrap();
    assert!(
        native["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] != "reasoning")
    );
    assert!(!native.to_string().contains("emp-ds1:"));
}

#[test]
fn deepseek_chat_keeps_thinking_through_tools_plain_followups_and_restart() {
    continuation("chat_completions");
}

#[test]
fn deepseek_responses_keeps_thinking_in_stateless_history_without_returning_plaintext() {
    continuation("responses");
}

#[test]
fn deepseek_budget_and_calibration_count_only_restored_reasoning() {
    for protocol in ["chat_completions", "responses"] {
        let upstream = Upstream::start();
        let workspace = Workspace::new();
        workspace.write_config(json!({
            "providers":[{"id":"deepseek","protocol":protocol,"base_url":upstream.base_url(),"api_key":PROVIDER_KEY}],
            "models":[{"id":"deepseek/model","provider":"deepseek","upstream_id":"deepseek-v4-pro",
                "enabled":true,"context_window":65536,"output_limit":1024,
                "capability_sources":{"context_window":{"source":"manual","confidence":1.0}}}]
        }));
        let emp = workspace.start();
        let send = |input: &[Value], session| {
            emp.responses(&json!({
                "model":"deepseek/model","input":input,"stream":false,"max_output_tokens":1024,
                "metadata":{"session_id":session},
                "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]
            }))
        };
        for size in [192 * 1024, 320 * 1024] {
            let thought = SYNTHETIC_REASONING.repeat(size / SYNTHETIC_REASONING.len());
            if protocol == "chat_completions" {
                upstream.reply_json(&json!({"choices":[{"finish_reason":"tool_calls","message":{
                    "content":null,"reasoning_content":thought,
                    "tool_calls":[{"id":"call_budget","type":"function","function":{"name":"lookup","arguments":"{}"}}]
                }}]}));
            } else {
                upstream.reply_json(&json!({"id":"resp_budget","status":"completed","output":[
                    {"type":"reasoning","id":"rs_budget","content":[{"type":"reasoning_text","text":thought}]},
                    {"type":"function_call","id":"fc_budget","call_id":"call_budget","name":"lookup","arguments":"{}"}
                ]}));
            }
            let mut history = vec![json!({"role":"user","content":"Look up a value."})];
            let first = send(&history, "same-session");
            assert_eq!(first.status, 200, "{}", first.text());
            assert!(!first.text().contains(SYNTHETIC_REASONING));
            upstream.next_request();
            history.extend(first.json()["output"].as_array().unwrap().iter().cloned());
            history
                .push(json!({"type":"function_call_output","call_id":"call_budget","output":"42"}));
            upstream_response(&upstream, protocol, 9, false, false);

            let continued = send(&history, "same-session");
            if size < 256 * 1024 {
                assert_eq!(continued.status, 200, "{}", continued.text());
                assert!(
                    upstream
                        .next_request()
                        .body
                        .unwrap()
                        .to_string()
                        .contains(&thought)
                );
                let config: Value =
                    serde_json::from_slice(&std::fs::read(&workspace.config_path).unwrap())
                        .unwrap();
                let recorded =
                    config["models"][0]["context_calibrations"][0]["largest_success_estimate"]
                        .as_u64()
                        .unwrap();
                assert!(
                    (49_000..50_000).contains(&recorded),
                    "{protocol}: {recorded}"
                );
                assert!(!config.to_string().contains(SYNTHETIC_REASONING));
            } else {
                assert_eq!(continued.status, 413, "{}", continued.text());
                assert_eq!(continued.json()["error"]["code"], "context_length_exceeded");
                assert!(!continued.text().contains(SYNTHETIC_REASONING));
                upstream.assert_idle();
                let different = send(&history, "other-session");
                assert_eq!(different.status, 200, "{}", different.text());
                let forwarded = upstream.next_request().body.unwrap().to_string();
                assert!(!forwarded.contains(SYNTHETIC_REASONING));
                assert!(!forwarded.contains("emp-ds1:"));
            }
        }
    }
}

#[test]
fn deepseek_compacts_completed_turns_with_oversized_restored_reasoning() {
    for protocol in ["chat_completions", "responses"] {
        let upstream = Upstream::start();
        let workspace = Workspace::new();
        workspace.write_config(json!({
            "providers":[{"id":"deepseek","protocol":protocol,"base_url":upstream.base_url(),"api_key":PROVIDER_KEY}],
            "models":[{"id":"deepseek/model","provider":"deepseek","upstream_id":"deepseek-v4-pro",
                "enabled":true,"context_window":8192,"output_limit":256,
                "capability_sources":{"context_window":{"source":"manual","confidence":1.0}}}]
        }));
        let emp = workspace.start();
        let send = |input: &[Value], session| {
            emp.responses(&json!({
                "model":"deepseek/model","input":input,"stream":false,"max_output_tokens":256,
                "metadata":{"session_id":session}
            }))
        };
        let reply = |id: &str, text: &str, thought: Option<&str>| {
            let wire = if protocol == "chat_completions" {
                json!({"choices":[{"message":{"content":text,"reasoning_content":thought},"finish_reason":"stop"}]})
            } else {
                let mut output = Vec::new();
                if let Some(thought) = thought {
                    output.push(json!({"type":"reasoning","id":format!("rs_{id}"),
                        "content":[{"type":"reasoning_text","text":thought}]}));
                }
                output.push(
                    json!({"type":"message","id":format!("msg_{id}"),"role":"assistant",
                    "content":[{"type":"output_text","text":text}]}),
                );
                json!({"status":"completed","output":output})
            };
            upstream.reply_json(&wire);
        };
        let thought = SYNTHETIC_REASONING.repeat(1800);
        let mut history = vec![
            json!({"role":"user","content":"Earlier background."}),
            json!({"role":"user","content":"Completed question."}),
        ];
        reply("completed", "Small visible answer.", Some(&thought));
        let first = send(&history, "same-session");
        assert_eq!(first.status, 200, "{protocol}: {}", first.text());
        upstream.next_request();
        let output = first.json()["output"].as_array().unwrap().clone();
        assert!(output.iter().any(emp_protocol::is_deepseek_reasoning_state));
        history.extend(output);
        let recent = json!({"role":"user","content":"Recent turn."});
        reply("recent", "Recent answer.", Some(&thought));
        let different = send(std::slice::from_ref(&recent), "other-session");
        assert_eq!(different.status, 200, "{protocol}: {}", different.text());
        upstream.next_request();
        let output = different.json()["output"].as_array().unwrap().clone();
        assert!(output.iter().any(emp_protocol::is_deepseek_reasoning_state));
        history.push(recent);
        history.extend(output);
        history.extend([
            json!({"role":"user","content":"Current question."}),
            json!({"type":"function_call","name":"lookup","call_id":"call_current","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":"call_current","output":"Current tool result."}),
        ]);
        reply("result", "Fixture checkpoint or answer.", None);
        let foreign = send(&history, "foreign-session");
        assert_eq!(foreign.status, 200, "{protocol}: {}", foreign.text());
        let wire = upstream.next_request().body.unwrap().to_string();
        assert!(wire.contains("Small visible answer."));
        assert!(!wire.contains(SYNTHETIC_REASONING));
        upstream.assert_no_request();

        let same = send(&history, "same-session");
        assert_eq!(same.status, 200, "{protocol}: {}", same.text());
        let summary = upstream.next_request().body.unwrap().to_string();
        assert!(summary.contains("Small visible answer."));
        assert!(!summary.contains("Current question."));
        assert!(!summary.contains(SYNTHETIC_REASONING));
        let answer = upstream.next_request().body.unwrap().to_string();
        assert!(answer.contains("Fixture checkpoint or answer."));
        assert!(answer.contains("Recent answer."));
        assert!(answer.contains("Current question."));
        assert_eq!(answer.matches("call_current").count(), 2, "{protocol}");
        assert!(answer.contains("Current tool result."));
        assert!(!answer.contains("Small visible answer."));
        assert!(!answer.contains(SYNTHETIC_REASONING));
        upstream.assert_no_request();
    }
}
