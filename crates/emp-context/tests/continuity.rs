use emp_context::{prepare_window, request_history_anchor};
use serde_json::json;
use std::collections::BTreeMap;

fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[test]
fn anchors_take_headers_first_and_refuse_conflicting_identity() {
    let metadata = r#"{"thread_id":"thread","turn_id":"turn","window_id":"new"}"#;
    // Header thread wins over metadata; window falls back to metadata.
    let anchor = request_history_anchor(
        json!({}).as_object().unwrap(),
        &headers(&[("thread-id", "thread"), ("x-codex-turn-metadata", metadata)]),
    )
    .expect("anchor");
    assert_eq!(anchor.thread_id.as_deref(), Some("thread"));
    assert_eq!(anchor.window_id.as_deref(), Some("new"));

    // A stale window header conflicting with fresh metadata fails closed.
    let error = request_history_anchor(
        json!({}).as_object().unwrap(),
        &headers(&[
            ("x-codex-turn-metadata", metadata),
            ("x-codex-window-id", "stale"),
        ]),
    )
    .expect_err("window conflict");
    assert_eq!(error.reason(), "conflicting_window_identity");

    // Conflicting thread identity cannot silently fork the history.
    let error = request_history_anchor(
        json!({}).as_object().unwrap(),
        &headers(&[
            ("thread-id", "different"),
            ("x-codex-turn-metadata", metadata),
        ]),
    )
    .expect_err("thread conflict");
    assert_eq!(error.reason(), "conflicting_thread_identity");

    // Malformed metadata is rejected instead of silently ignored.
    let error = request_history_anchor(
        json!({}).as_object().unwrap(),
        &headers(&[("x-codex-turn-metadata", "not json")]),
    )
    .expect_err("malformed metadata");
    assert_eq!(error.reason(), "invalid_turn_metadata");
}

#[test]
fn external_window_keeps_pairs_and_projects_unpaired_tools_as_data() {
    let body = json!({"input":[
        {"type":"message","role":"user","content":"keep this"},
        {"type":"function_call","call_id":"one","name":"read","arguments":"{}"},
        {"type":"compaction","encrypted_content":"private-checkpoint"},
        {"type":"reasoning","encrypted_content":"private-reasoning"},
        {"type":"function_call_output","call_id":"one","output":"visible"},
        {"type":"custom_tool_call_output","call_id":"two","output":"unpaired result"},
        {"type":"message","role":"user","content":"continue"}
    ]});
    let projected = prepare_window(body.clone(), &BTreeMap::new(), false).unwrap();
    let input = &projected["input"];
    assert_eq!(projected[emp_context::ACTIVE_INPUT_START], 2);
    assert_eq!(input[0], body["input"][0]);
    assert_eq!(input[1], body["input"][1]);
    assert_eq!(input[2], body["input"][4]);
    assert_eq!(input[3]["type"], "message");
    assert!(input[3].to_string().contains("unpaired result"));
    assert_eq!(input[4], body["input"][6]);
    assert!(!projected.to_string().contains("private-"));
}

#[test]
fn portable_compaction_decodes_without_a_reader_and_native_passes_opaque() {
    // Portable summaries are self-contained: no SQLite access needed.
    let body = json!({"input": [
        {"type": "compaction", "encrypted_content": "emp1:U3VtbWFyeSB0ZXh0Lg=="}
    ]});
    let projected = prepare_window(body, &BTreeMap::new(), false).expect("portable decode");
    assert!(projected.to_string().contains("Summary text."));

    // Native destinations keep the opaque item for the provider itself.
    let opaque = json!({"input": [
        {"type": "compaction", "encrypted_content": "opaque"}
    ]});
    let projected = prepare_window(opaque, &BTreeMap::new(), true).expect("native pass");
    assert_eq!(projected["input"][0]["encrypted_content"], "opaque");

    // Corrupt portable summaries fail instead of replaying garbage.
    let corrupt = json!({"input": [
        {"type": "compaction", "encrypted_content": "emp1:!!!not base64!!!"}
    ]});
    let error =
        prepare_window(corrupt, &BTreeMap::new(), true).expect_err("corrupt portable summary");
    assert_eq!(error.reason(), "portable_checkpoint_encoding_invalid");
}

#[test]
fn invalid_portable_checkpoints_fail_before_projection() {
    for (encoded, reason) in [
        ("!!!", "portable_checkpoint_encoding_invalid"),
        ("_w==", "portable_checkpoint_utf8_invalid"),
        ("ICA=", "portable_checkpoint_empty"),
    ] {
        for native in [false, true] {
            let body = json!({"input":[{"type":"compaction", "encrypted_content":format!("emp1:{encoded}")}]});
            let error = prepare_window(body, &BTreeMap::new(), native).unwrap_err();
            assert_eq!(error.reason(), reason);
            assert_eq!(error.diagnostic().category, "checkpoint");
        }
    }
}
