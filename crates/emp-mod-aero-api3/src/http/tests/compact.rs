use super::*;

fn checkpoint(content: &str) -> Value {
    json!({"id":"cmp","object":"response.compaction","output":[
        {"type":"compaction","encrypted_content":content}
    ],"usage":{"input_tokens":7,"output_tokens":1,"total_tokens":8}})
}

#[tokio::test]
async fn portable_compaction_retains_plan_without_executor_reasoning() {
    let compacted = checkpoint("emp1:c3VtbWFyeQ==");
    let call = tool("shell_command", json!({"command":"fixture"}));
    let mut core = FakeCore::start([
        reply(json!([exit_plan()])),
        reply(
            json!([call, {"type":"reasoning","summary":[{"text":"other thought"}],
            "encrypted_content":"other ciphertext","signature":"other signature"}]),
        ),
        Json(compacted.clone()).into_response(),
        reply(json!([call])),
    ])
    .await;
    let tools = json!([{"type":"function","name":"shell_command"}]);
    let first = request(json!({"model":MODEL,"input":"start","tools":tools}));
    let first = core.send(first, StatusCode::OK).await;
    let result =
        json!({"type":"function_call_output","call_id":"shell_command","output":"evidence"});
    let compact = request(json!({"model":MODEL,"previous_response_id":first["id"],
        "input":[result],"reasoning":{"effort":"max"}}));
    let saved = core.send_at(COMPACT, compact, StatusCode::OK).await;
    assert_eq!(
        saved,
        json!({ "model":MODEL,
            "id":compacted["id"],"object":compacted["object"],"output":compacted["output"],"usage":compacted["usage"]
        })
    );
    core.calls.try_recv().unwrap();
    core.calls.try_recv().unwrap();
    let (path, headers, body) = core.calls.try_recv().unwrap();
    assert_eq!(path, COMPACT);
    assert_eq!(body["model"], "plan");
    assert!(!headers.contains_key("x-emp-aero-role-session"));
    assert!(body.get("reasoning").is_none());
    assert!(body.get("tools").is_none());
    let history = body["input"].to_string();
    assert!(history.contains("Current role: executor") && history.contains("inspect"));
    assert!(
        history.contains("evidence") && !history.contains("other "),
        "{history}"
    );
    let next = request(json!({"model":MODEL,"input":saved["output"],"tools":tools}));
    core.send(next, StatusCode::OK).await;
    let (path, _, body) = core.calls.try_recv().unwrap();
    assert_eq!(path, RESPONSES);
    assert_eq!(body["model"], "exec");
    assert_eq!(body["input"][0]["content"][0]["text"], "summary");
    let history = body["input"].to_string();
    assert!(
        history.contains("inspect") && !history.contains("evidence"),
        "{history}"
    );
}

#[tokio::test]
async fn opaque_compaction_trigger_uses_planner_summary_and_replays() {
    let mut compacted = checkpoint("opaque");
    let kept = json!({"type":"message","role":"assistant",
        "content":[{"type":"output_text","text":"kept"}]});
    compacted["output"].as_array_mut().unwrap().insert(0, kept);
    let mut core = FakeCore::start([
        Json(compacted.clone()).into_response(),
        stream(
            json!({"type":"response.completed","response":completed(json!([text("readable")]))}),
        ),
        reply(json!([text("continued")])),
    ])
    .await;
    let input = request(
        json!({"model":MODEL,"stream":true,"input":[{"role":"user","content":"start"},{"type":"compaction_trigger"}]}),
    );
    let collect = async |core: &FakeCore| {
        let response = core.respond(input.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), BODY_LIMIT).await.unwrap();
        let events: Vec<_> = emp_transport::SseJsonParser::new()
            .push(&bytes)
            .unwrap()
            .into_iter()
            .map(Value::Object)
            .collect();
        let (created, terminal) = (&events[0], events.last().unwrap());
        let items: Vec<_> = events
            .iter()
            .filter(|event| {
                event["type"]
                    .as_str()
                    .unwrap()
                    .starts_with("response.output_item.")
            })
            .collect();
        let [message, kept, added, done] = items.as_slice() else {
            panic!("expected two compaction items: {events:?}");
        };
        assert_eq!(created["type"], "response.created");
        assert_eq!(message["type"], "response.output_item.added");
        assert_eq!(kept["type"], "response.output_item.done");
        assert_eq!(kept["item"]["phase"], message["item"]["phase"]);
        assert_eq!(kept["item"]["phase"], "commentary");
        assert_eq!(kept["item"]["content"][0]["annotations"], json!([]));
        assert_eq!(added["type"], "response.output_item.added");
        assert_eq!(done["type"], "response.output_item.done");
        assert_eq!(terminal["type"], "response.completed");
        assert!(
            added["item"]["id"]
                .as_str()
                .unwrap()
                .starts_with("item_aero_")
        );
        assert_eq!(added["item"]["id"], done["item"]["id"]);
        assert_eq!(done["item"]["status"], "completed");
        terminal["response"].clone()
    };
    let first = collect(&core).await;
    assert_eq!(first["object"], "response");
    assert_eq!(first["status"], "completed");
    assert_eq!(first["output"], compacted["output"]);
    assert_eq!(first["usage"]["input_tokens"], 12);
    assert_eq!(first["usage"]["total_tokens"], 13);
    assert_eq!(core.calls.try_recv().unwrap().0, COMPACT);
    let (path, headers, body) = core.calls.try_recv().unwrap();
    assert_eq!(path, RESPONSES);
    assert!(!headers.contains_key("x-emp-aero-role-session"));
    assert_eq!(body["model"], "plan");
    assert_eq!(body["input"], compacted["output"]);
    assert_eq!(body["reasoning"], json!({"effort":"high"}));
    assert_eq!(body["tools"], json!([]));
    assert_eq!(collect(&core).await, first);
    assert!(core.calls.try_recv().is_err());
    let next = request(json!({"model":MODEL,"previous_response_id":first["id"],"input":"next"}));
    core.send(next, StatusCode::OK).await;
    let (path, _, body) = core.calls.try_recv().unwrap();
    assert_eq!(path, RESPONSES);
    assert_eq!(body["input"][0]["content"][0]["text"], "readable");
}

#[tokio::test]
async fn empty_summary_does_not_publish_a_checkpoint() {
    let core = FakeCore::start([
        Json(checkpoint("opaque")).into_response(),
        reply(json!([text("  ")])),
    ])
    .await;
    let input = request(json!({"model":MODEL,"input":"start"}));
    let error = core.send_at(COMPACT, input, StatusCode::BAD_GATEWAY).await;
    assert_eq!(
        error["error"]["message"],
        "The compaction model returned an empty summary"
    );
    assert!(!core.database().exists());
}

#[tokio::test]
async fn direct_resumes_opaque_compaction_with_only_the_saved_summary_and_public_input() {
    let mut compacted = checkpoint("native-ciphertext");
    compacted["output"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"compaction","encrypted_content":"second-native-ciphertext"}));
    let mut core = FakeCore::start([
        reply(json!([exit_plan()])),
        reply(json!([tool("lookup", json!({}))])),
        Json(compacted).into_response(),
        reply(json!([text("readable checkpoint")])),
        reply(json!([text("continued")])),
    ])
    .await;
    let first = request(json!({"model":MODEL,"input":"start",
        "tools":[{"type":"function","name":"lookup"}]}));
    let first = core.send(first, StatusCode::OK).await;
    let compact = request(json!({"model":MODEL,"previous_response_id":first["id"],
        "input":[{"type":"function_call_output","call_id":"lookup","output":"found"}]}));
    let saved = core.send_at(COMPACT, compact, StatusCode::OK).await;
    for _ in 0..4 {
        core.calls.try_recv().unwrap();
    }
    let mut input = saved["output"].as_array().unwrap().clone();
    input.push(json!({"role":"user","content":"continue"}));
    let mut next = request(json!({"model":MODEL,"input":input}));
    next["settings"][0]["planner"]["model"] = json!("external/model");
    next["settings"][0]["executor"] = next["settings"][0]["planner"].clone();
    core.send(next, StatusCode::OK).await;
    let (path, headers, forwarded) = core.calls.try_recv().unwrap();
    assert_eq!(path, RESPONSES);
    assert!(!headers.contains_key("x-emp-aero-role-session"));
    assert_eq!(forwarded["model"], "external/model");
    assert_eq!(
        forwarded["input"],
        json!([
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"readable checkpoint"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
        ])
    );
    assert!(core.calls.try_recv().is_err());
}

#[tokio::test]
async fn kept_messages_do_not_hide_the_summary_when_switching_mode_twice() {
    let mut compacted = checkpoint("native-ciphertext");
    let kept = json!({"type":"message","role":"user",
        "content":[{"type":"input_text","text":"kept request"}]});
    compacted["output"].as_array_mut().unwrap().insert(0, kept);
    let mut core = FakeCore::start([
        reply(json!([exit_plan()])),
        reply(json!([tool("lookup", json!({}))])),
        Json(compacted).into_response(),
        reply(json!([text("readable checkpoint")])),
        reply(json!([text("direct answer")])),
        reply(json!([text("planner answer")])),
    ])
    .await;
    let first = request(json!({"model":MODEL,"input":"start",
        "tools":[{"type":"function","name":"lookup"}]}));
    let first = core.send(first, StatusCode::OK).await;
    let compact = request(json!({"model":MODEL,"previous_response_id":first["id"],
        "input":[{"type":"function_call_output","call_id":"lookup","output":"found"}]}));
    let saved = core.send_at(COMPACT, compact, StatusCode::OK).await;
    for _ in 0..4 {
        core.calls.try_recv().unwrap();
    }
    let external = |mut envelope: Value, effort: &str| {
        let profile = &mut envelope["settings"][0];
        profile["planner"] = json!({"model":"external/model"});
        profile["executor"] = json!({"model":"external/model","effort":effort});
        profile["planner"]["effort"] = json!("high");
        envelope
    };
    let mut input = saved["output"].as_array().unwrap().clone();
    input.push(json!({"role":"user","content":"continue"}));
    let direct = external(request(json!({"model":MODEL,"input":input})), "high");
    let direct = core.send(direct, StatusCode::OK).await;
    core.calls.try_recv().unwrap();
    let staged =
        request(json!({"model":MODEL,"previous_response_id":direct["id"],"input":"again"}));
    core.send(external(staged, "low"), StatusCode::OK).await;
    let (_, _, forwarded) = core.calls.try_recv().unwrap();
    let history = forwarded["input"].to_string();
    assert!(
        history.contains("kept request") && history.contains("readable checkpoint"),
        "{history}"
    );
    assert!(!history.contains("native-ciphertext"), "{history}");
}

#[tokio::test]
async fn materialize_cold_history_and_forward_structured_failure_before_sse() {
    let error = json!({"error":{"code":"history_reconstruction_failed",
        "message":"No transcript","reason":"transcript_missing","origin":"emp"}});
    let mut core = FakeCore::start([
        Json(json!({"input":[{"role":"user","content":"Restored transcript"}]})).into_response(),
        reply(json!([text("done")])),
        (StatusCode::CONFLICT, Json(error.clone())).into_response(),
    ])
    .await;
    let input = super::direct::same_route(request(
        json!({"model":MODEL,"input":checkpoint("opaque")["output"]}),
    ));
    core.send(input.clone(), StatusCode::OK).await;
    let (path, headers, body) = core.calls.try_recv().unwrap();
    assert_eq!(path, MATERIALIZE);
    assert_eq!(headers["x-emp-operation"], "operation");
    assert!(body.is_null() && !headers.contains_key("session-id"));
    let (path, _, body) = core.calls.try_recv().unwrap();
    assert_eq!(path, RESPONSES);
    assert_eq!(
        body["input"][0]["content"][0]["text"],
        "Restored transcript"
    );
    assert!(!body.to_string().contains("opaque"));
    let mut cold = input;
    cold["thread_id"] = json!("another-session");
    cold["body"]["stream"] = json!(true);
    let (parts, body) = core.respond(cold).await.into_parts();
    assert_eq!(parts.status, StatusCode::CONFLICT);
    assert_eq!(parts.headers["x-aero-history"], "transcript_missing");
    assert_eq!(
        serde_json::from_slice::<Value>(&to_bytes(body, BODY_LIMIT).await.unwrap()).unwrap(),
        error
    );
    assert_eq!(core.calls.try_recv().unwrap().0, MATERIALIZE);
    assert!(core.calls.try_recv().is_err());
}
