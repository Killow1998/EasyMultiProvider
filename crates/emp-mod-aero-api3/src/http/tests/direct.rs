use super::*;

pub(super) fn same_route(mut envelope: Value) -> Value {
    let profile = &mut envelope["settings"][0];
    profile["executor"] = profile["planner"].clone();
    envelope
}

#[tokio::test]
async fn direct_forwards_client_tools_once_and_replays_without_core() {
    let call = tool("lookup", json!({"id":"fixture"}));
    let core = FakeCore::start([reply(json!([call]))]).await;
    let tools = json!([{"type":"function","name":"lookup","parameters":{"type":"object"}}]);
    let choice = json!({"type":"function","name":"lookup"});
    let input = same_route(request(
        json!({"model":MODEL,"input":"start","instructions":"client",
        "tools":tools,"tool_choice":choice}),
    ));
    let response = core.send(input.clone(), StatusCode::OK).await;
    assert_eq!(response["model"], MODEL);
    assert_eq!(response["usage"]["total_tokens"], 5);
    let forwarded = &response["output"][0];
    for field in ["name", "call_id", "arguments"] {
        assert_eq!(forwarded[field], call[field]);
    }
    let mut core = core;
    let (path, headers, body) = core.calls.try_recv().unwrap();
    assert_eq!(path, RESPONSES);
    assert_eq!(headers["x-emp-operation"], "operation");
    assert!(!headers.contains_key("x-emp-aero-role-session"));
    assert_eq!(body["model"], "plan");
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(body["instructions"], "client");
    assert_eq!(body["tools"], tools);
    assert_eq!(body["tool_choice"], choice);
    assert_eq!(core.send(input, StatusCode::OK).await, response);
    assert!(core.calls.try_recv().is_err());
}

#[tokio::test]
async fn direct_compares_route_ids_and_configured_efforts() {
    for (route, effort, direct) in [
        ("account-a/shared", None, true),
        ("account-a/shared", Some("high"), false),
        ("account-a/shared", Some("none"), false),
        ("account-b/shared", None, false),
    ] {
        let mut core = FakeCore::start([reply(json!([text("done")]))]).await;
        let mut input = request(json!({"model":MODEL,"input":"start"}));
        input["settings"][0]["planner"] = json!({"model":"account-a/shared"});
        let mut executor = json!({"model":route});
        if let Some(effort) = effort {
            executor["effort"] = json!(effort);
        }
        input["settings"][0]["executor"] = executor;
        core.send(input, StatusCode::OK).await;
        let (_, headers, body) = core.calls.try_recv().unwrap();
        assert_eq!(!headers.contains_key("x-emp-aero-role-session"), direct);
        assert_eq!(body.to_string().contains("exit_plan_mode"), !direct);
        assert!(body["reasoning"].is_null());
        assert!(core.calls.try_recv().is_err());
    }
}

#[tokio::test]
async fn changing_mode_continues_only_public_history_and_restarts_at_planner() {
    let call = tool("lookup", json!({"id":"fixture"}));
    let mut core = FakeCore::start([
        reply(json!([exit_plan()])),
        reply(json!([call])),
        reply(json!([text("direct answer")])),
        reply(json!([text("planner answer")])),
    ])
    .await;
    let first = core
        .send(
            request(json!({"model":MODEL,"input":"start",
        "tools":[{"type":"function","name":"lookup"}]})),
            StatusCode::OK,
        )
        .await;
    core.calls.try_recv().unwrap();
    assert!(
        core.calls.try_recv().unwrap().2["input"]
            .to_string()
            .contains("exit_plan_mode")
    );
    let direct = core
        .send(
            same_route(request(
                json!({"model":MODEL,"previous_response_id":first["id"],
        "input":[{"type":"function_call_output","call_id":"lookup","output":"public result"}]}),
            )),
            StatusCode::OK,
        )
        .await;
    let (_, _, single) = core.calls.try_recv().unwrap();
    assert_eq!(
        single["input"],
        json!([
            {"type":"message","role":"user","content":[{"type":"input_text","text":"start"}]},
            call,
            {"type":"function_call_output","call_id":"lookup","output":"public result"}
        ])
    );
    core.send(
        request(json!({"model":MODEL,"input":"another turn","previous_response_id":direct["id"]})),
        StatusCode::OK,
    )
    .await;
    let (_, _, planner) = core.calls.try_recv().unwrap();
    assert_eq!(planner["model"], "plan");
    let history = planner["input"].to_string();
    assert!(history.contains("Current role: planner") && history.contains("direct answer"));
    assert!(!history.contains("exit_plan_mode") && !history.contains("implementation plan"));
    assert!(core.calls.try_recv().is_err());
}

#[tokio::test]
async fn direct_compaction_keeps_single_route_checkpoint_without_a_summary_call() {
    let checkpoint = json!({"id":"checkpoint","object":"response.compaction",
        "output":[
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"keep me"}]},
            {"type":"compaction","encrypted_content":"opaque"}
        ],"usage":{"total_tokens":9}});
    let mut core = FakeCore::start([
        Json(checkpoint.clone()).into_response(),
        reply(json!([text("planner resumed")])),
    ])
    .await;
    let input = same_route(request(
        json!({"model":MODEL,"input":"compact me","instructions":"client"}),
    ));
    let response = core.send_at(COMPACT, input, StatusCode::OK).await;
    assert_eq!(response["model"], MODEL);
    assert_eq!(response["output"], checkpoint["output"]);
    assert_eq!(response["usage"], checkpoint["usage"]);
    let (path, _, body) = core.calls.try_recv().unwrap();
    assert_eq!(path, COMPACT);
    assert_eq!(body["model"], "plan");
    assert_eq!(body["instructions"], "client");
    assert_eq!(
        body["input"],
        json!([{"type":"message","role":"user",
        "content":[{"type":"input_text","text":"compact me"}]}])
    );
    assert!(body["reasoning"].is_null());
    assert!(core.calls.try_recv().is_err());
    let next = request(json!({"model":MODEL,"input":response["output"]}));
    core.send(next, StatusCode::OK).await;
    let (path, headers, body) = core.calls.try_recv().unwrap();
    assert_eq!(path, RESPONSES);
    assert!(headers.contains_key("x-emp-aero-role-session"));
    assert_eq!(body["model"], "plan");
    assert_eq!(
        &engine::items(&body["input"])[..2],
        engine::items(&checkpoint["output"])
    );
    assert_eq!(
        body["input"][2]["content"][0]["text"],
        "Current role: planner"
    );
    assert!(core.calls.try_recv().is_err());
}

#[tokio::test]
async fn direct_requires_a_new_user_after_final_answer_but_accepts_tool_output() {
    let mut core = FakeCore::start([
        reply(json!([text("first answer")])),
        reply(json!([tool("lookup", json!({}))])),
        reply(json!([text("answer after tool")])),
    ])
    .await;
    let first = same_route(request(json!({"model":MODEL,"input":"start"})));
    let first = core.send(first, StatusCode::OK).await;
    core.calls.try_recv().unwrap();
    let next =
        |id: &Value, input| request(json!({"model":MODEL,"previous_response_id":id,"input":input}));
    let empty = next(&first["id"], json!([]));
    for envelope in [same_route(empty.clone()), empty] {
        let error = core.send(envelope, StatusCode::CONFLICT).await;
        assert_eq!(error["error"]["code"], "aero_error");
        assert_eq!(
            error["error"]["message"],
            "the previous turn is complete; a new user message is required"
        );
        assert!(core.calls.try_recv().is_err());
    }
    let next_turn = same_route(next(&first["id"], json!("next user message")));
    let called = core.send(next_turn, StatusCode::OK).await;
    core.calls.try_recv().unwrap();
    assert_eq!(called["output"][0]["call_id"], "lookup");
    let result = json!({"type":"function_call_output","call_id":"lookup","output":"found"});
    core.send(
        same_route(next(&called["id"], json!([result]))),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        engine::items(&core.calls.try_recv().unwrap().2["input"]).last(),
        Some(&result)
    );
}

#[tokio::test]
async fn direct_hosted_search_with_a_final_answer_closes_the_turn() {
    let search =
        json!({"type":"tool_search_call","execution":"server","arguments":{"query":"weather"}});
    let result = json!({"type":"tool_search_output","execution":"server","status":"completed",
        "tools":[{"type":"function","name":"weather"}]});
    let mut core = FakeCore::start([reply(json!([search, result, text("found")]))]).await;
    let first = same_route(request(json!({"model":MODEL,"input":"find a tool",
        "tools":[{"type":"tool_search"}]})));
    let first = core.send(first, StatusCode::OK).await;
    core.calls.try_recv().unwrap();
    let empty = request(json!({"model":MODEL,"previous_response_id":first["id"],"input":[]}));
    let error = core.send(same_route(empty), StatusCode::CONFLICT).await;
    assert_eq!(error["error"]["code"], "aero_error");
    assert!(core.calls.try_recv().is_err());
}
