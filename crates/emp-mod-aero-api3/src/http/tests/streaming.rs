use super::*;
use emp_test_support::test_timeout;
use emp_transport::SseJsonParser;
use futures_util::stream::poll_fn;
use std::{convert::Infallible, time::Duration};

fn frame(event: Value) -> String {
    format!("data: {event}\n\n")
}

fn gated(initial: String) -> (mpsc::Sender<String>, Response) {
    let (sender, mut receiver) = mpsc::channel(1);
    sender.try_send(initial).unwrap();
    let body = Body::from_stream(poll_fn(move |cx| {
        receiver
            .poll_recv(cx)
            .map(|chunk| chunk.map(Ok::<_, Infallible>))
    }));
    (
        sender,
        ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response(),
    )
}

struct Stream {
    response: reqwest::Response,
    parser: SseJsonParser,
    ready: VecDeque<Value>,
}

impl Stream {
    async fn open(core: &FakeCore, input: &Value) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = core.app.clone();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(test_timeout(Duration::from_secs(10)).duration())
            .build()
            .unwrap()
            .post(format!("http://{address}{RESPONSES}"))
            .header(header::AUTHORIZATION, "Bearer module")
            .header("x-emp-operation", "operation")
            .body(input.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONNECTION], "close");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        Self {
            response,
            parser: SseJsonParser::new(),
            ready: VecDeque::new(),
        }
    }

    async fn next(&mut self) -> Option<Value> {
        while self.ready.is_empty() {
            let chunk = self.response.chunk().await.unwrap()?;
            self.ready.extend(
                self.parser
                    .push(&chunk)
                    .unwrap()
                    .into_iter()
                    .map(Value::Object),
            );
        }
        self.ready.pop_front()
    }

    async fn rest(&mut self) -> Vec<Value> {
        let mut events = Vec::new();
        while let Some(event) = self.next().await {
            events.push(event);
        }
        events
    }
}

fn saved(db: &Connection) -> Value {
    let state: String = db
        .query_row("SELECT state FROM sessions", [], |row| row.get(0))
        .unwrap();
    serde_json::from_str(&state).unwrap()
}

#[tokio::test]
async fn sse_relays_live_text_and_media_with_one_sequence_across_roles() {
    let mut planner = text("first segment");
    planner["id"] = json!("shared-id");
    let media = json!({"id":"image","type":"image_generation_call","status":"completed"});
    let first = [
        json!({"type":"response.output_item.added","output_index":0,"item":planner}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":"first"}),
        json!({"type":"response.output_item.added","output_index":1,
            "item":{"id":"hidden","type":"reasoning"}}),
        json!({"type":"response.output_item.added","output_index":2,"item":media}),
        json!({"type":"response.image_generation_call.partial_image","output_index":2,
            "item_id":"image","partial_image_b64":"fixture"}),
    ]
    .into_iter()
    .map(frame)
    .collect::<String>();
    let (gate, upstream) = gated(first);
    let mut executor = text("executor report");
    executor["id"] = planner["id"].clone();
    let core = FakeCore::start([
        upstream,
        reply(json!([executor])),
        reply(json!([text("final answer")])),
    ])
    .await;
    let input = request(json!({"model":MODEL,"input":"run","stream":true}));
    let mut client = Stream::open(&core, &input).await;
    let hello = client.response.chunk().await.unwrap().unwrap();
    assert!(hello.starts_with(b": aero connected\n\n"));
    client.ready.extend(
        client
            .parser
            .push(&hello)
            .unwrap()
            .into_iter()
            .map(Value::Object),
    );
    let mut events = Vec::new();
    loop {
        let event = client.next().await.unwrap();
        let kind = event["type"].as_str().unwrap();
        assert_ne!(kind, "response.completed");
        if kind == "response.output_text.delta" {
            assert_eq!(event["delta"], "first");
        }
        let media_received = kind == "response.image_generation_call.partial_image";
        events.push(event);
        if media_received {
            break;
        }
    }
    assert_eq!(core.calls.len(), 1);
    assert!(events.iter().any(|event| event["delta"] == "first"));
    gate.send(format!(
        "data: {}",
        json!({"type":"response.completed",
        "response":completed(json!([planner,media,exit_plan()]))})
    ))
    .await
    .unwrap();
    drop(gate);
    events.extend(client.rest().await);
    for (sequence, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], sequence);
    }
    let response = &events.last().unwrap()["response"];
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    assert_eq!(events[0]["response"]["id"], response["id"]);
    let output = response["output"].as_array().unwrap();
    assert_eq!(output.len(), 4);
    let added = events
        .iter()
        .filter(|event| event["type"] == "response.output_item.added");
    assert_eq!(added.clone().count(), output.len());
    for (index, (event, item)) in added.zip(output).enumerate() {
        assert_eq!(event["output_index"], index);
        assert_eq!(event["item"]["id"], item["id"]);
    }
    assert_ne!(output[0]["id"], output[2]["id"]);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "response.completed")
            .count(),
        1
    );
    assert!(events.iter().any(|event| event["delta"] == " segment"));
    assert!(
        !events
            .iter()
            .any(|event| event["item"]["type"] == "reasoning"
                || event["item"]["name"] == "exit_plan_mode")
    );
}

#[tokio::test]
async fn sse_keeps_upstream_citations_but_json_clears_them_on_replay_too() {
    let citation = json!([{"type":"url_citation","url":"https://example.com/",
        "title":"Example","start_index":0,"end_index":5}]);
    let mut cited = text("cited");
    cited["content"][0]["annotations"] = citation.clone();
    let core = FakeCore::start([reply(json!([cited.clone()]))]).await;
    let input = request(json!({"model":MODEL,"stream":true,"input":"cite"}));
    let cites = |part: &Value| part["annotations"] == citation;
    let events = Stream::open(&core, &input).await.rest().await;
    assert!(
        events.iter().any(|event| {
            event["type"] == "response.content_part.done" && cites(&event["part"])
        })
    );
    let completed = events.last().unwrap();
    assert_eq!(completed["type"], "response.completed");
    assert!(cites(&completed["response"]["output"][0]["content"][0]));
    let replayed = Stream::open(&core, &input).await.rest().await;
    assert!(cites(
        &replayed.last().unwrap()["response"]["output"][0]["content"][0]
    ));
    assert_eq!(core.calls.len(), 1);
    let core = FakeCore::start([reply(json!([cited]))]).await;
    let input = request(json!({"model":MODEL,"input":"cite"}));
    for _ in 0..2 {
        let output = core.send(input.clone(), StatusCode::OK).await;
        assert_eq!(output["output"][0]["content"][0]["annotations"], json!([]));
    }
    assert_eq!(core.calls.len(), 1);
}

#[tokio::test]
async fn sse_only_exposes_committed_tools_and_replays_if_completion_is_lost() {
    for fail_commit in [true, false] {
        let allowed = tool("exec_command", json!({"cmd":"pwd"}));
        let core = FakeCore::start([
            reply(json!([text("saved")])),
            reply(json!([exit_plan()])),
            reply(json!([allowed])),
        ])
        .await;
        let previous = core
            .send(
                request(json!({"model":MODEL,"input":"first"})),
                StatusCode::OK,
            )
            .await;
        let db = Connection::open(core.database()).unwrap();
        if fail_commit {
            db.execute_batch(
                "CREATE TRIGGER reject_update BEFORE UPDATE ON sessions BEGIN
                SELECT RAISE(ABORT, 'fixture rejects the write');
                END;",
            )
            .unwrap();
        }
        let input = request(json!({"model":MODEL,"stream":true,
            "input":[{"role":"user","content":"first"},text("saved"),{"role":"user","content":"next"}],
            "tools":[{"type":"function","name":"exec_command"}]}));
        let mut client = Stream::open(&core, &input).await;
        if fail_commit {
            let events = client.rest().await;
            assert_eq!(events.last().unwrap()["type"], "response.failed");
            assert!(!events.iter().any(|event| {
                event["item"]["type"] == "function_call"
                    || event["type"]
                        .as_str()
                        .unwrap()
                        .starts_with("response.function_call_arguments.")
            }));
            assert_eq!(saved(&db)["response"], previous);
        } else {
            let exposed = loop {
                let event = client.next().await.unwrap();
                if event["type"] == "response.output_item.added" {
                    break event;
                }
            };
            let committed = saved(&db)["response"].clone();
            assert_eq!(exposed["item"]["call_id"], "exec_command");
            assert_eq!(exposed["item"]["id"], committed["output"][0]["id"]);
            drop(client);
            let events = Stream::open(&core, &input).await.rest().await;
            assert_eq!(events.last().unwrap()["type"], "response.completed");
            assert_eq!(events.last().unwrap()["response"], committed);
        }
        assert_eq!(core.calls.len(), 3);
    }
}

#[tokio::test]
async fn sse_upstream_eof_or_client_disconnect_leaves_the_last_completed_row() {
    for disconnect in [false, true] {
        let (gate, upstream) = gated(r#"data: {"type":"response.comp"#.into());
        let mut core = FakeCore::start([reply(json!([text("saved")])), upstream]).await;
        let previous = core
            .send(
                request(json!({"model":MODEL,"input":"first"})),
                StatusCode::OK,
            )
            .await;
        let db = Connection::open(core.database()).unwrap();
        let before = saved(&db);
        let input = request(json!({"model":MODEL,"stream":true,
            "previous_response_id":previous["id"],"input":"next"}));
        let mut client = Stream::open(&core, &input).await;
        assert_eq!(client.next().await.unwrap()["type"], "response.created");
        core.calls.try_recv().unwrap();
        let timeout = test_timeout(Duration::from_secs(5)).duration();
        tokio::time::timeout(timeout, core.calls.recv())
            .await
            .unwrap()
            .unwrap();
        if disconnect {
            drop(client);
            tokio::time::timeout(timeout, gate.closed()).await.unwrap();
        } else {
            drop(gate);
            let events = client.rest().await;
            assert_eq!(events.last().unwrap()["type"], "response.failed");
            assert!(
                events
                    .iter()
                    .all(|event| event["type"] != "response.completed")
            );
        }
        assert_eq!(saved(&db), before);
    }
}

#[tokio::test]
async fn direct_hosted_search_stream_indexes_match_the_completed_output() {
    let search =
        json!({"type":"tool_search_call","execution":"server","arguments":{"query":"weather"}});
    let result = json!({"type":"tool_search_output","execution":"server","status":"completed",
        "tools":[{"type":"function","name":"weather"}]});
    let core = FakeCore::start([reply(json!([search, result, text("found")]))]).await;
    let input = super::direct::same_route(request(json!({"model":MODEL,"stream":true,
        "input":"find a tool","tools":[{"type":"tool_search"}]})));
    for _ in 0..2 {
        let events = Stream::open(&core, &input).await.rest().await;
        let output = events.last().unwrap()["response"]["output"].clone();
        let done: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .collect();
        assert_eq!(done.len(), engine::items(&output).len());
        for event in done {
            let index = event["output_index"].as_u64().unwrap() as usize;
            assert_eq!(event["item"]["id"], output[index]["id"]);
        }
    }
    assert_eq!(core.calls.len(), 1);
}
