use super::*;
use serde_json::json;
use std::collections::BTreeMap;

#[test]
fn owned_prepare_preserves_large_ordinary_body_allocations() {
    for native_destination in [false, true] {
        let body = json!({"input":[{
            "type":"message","role":"user","content":[{
                "type":"input_text","text":"x".repeat(1024 * 1024)
            }]
        }]});
        let original_ptr = body["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .as_ptr();
        let prepared = prepare_window(body, &BTreeMap::new(), native_destination)
            .expect("ordinary input preparation");
        let prepared_ptr = prepared["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .as_ptr();
        assert_eq!(prepared_ptr, original_ptr);
    }
}

#[test]
fn previous_response_fast_path_precedes_compaction_decoding() {
    let body = json!({
        "previous_response_id":"resp_previous",
        "input":[{"type":"compaction","encrypted_content":"emp1:invalid"}]
    });
    let original_ptr = body["input"][0]["encrypted_content"]
        .as_str()
        .unwrap()
        .as_ptr();
    let prepared = prepare_window(body, &BTreeMap::new(), false)
        .expect("previous response body is passed through");
    assert_eq!(
        prepared["input"][0]["encrypted_content"]
            .as_str()
            .unwrap()
            .as_ptr(),
        original_ptr
    );
}
