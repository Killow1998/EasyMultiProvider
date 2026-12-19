use crate::tool_pairs::project_unpaired_tools;
use crate::wire::{message, visible_candidate};
use crate::{
    ACTIVE_INPUT_START, CHECKPOINT_PREFIX, COMPACTION_PREFIX, HistoryError, request_history_anchor,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::Value;
use std::collections::BTreeMap;

pub fn prepare_window(
    mut body: Value,
    incoming: &BTreeMap<String, String>,
    native_destination: bool,
) -> Result<Value, HistoryError> {
    let root = body
        .as_object_mut()
        .ok_or_else(|| HistoryError::new("invalid_history_projection"))?;
    if root
        .get("previous_response_id")
        .is_some_and(|id| !id.is_null())
    {
        return Ok(body);
    }
    let Some(input) = root.get_mut("input") else {
        return Ok(body);
    };
    let items = match input {
        Value::Array(items) => items.as_mut_slice(),
        Value::Object(_) => std::slice::from_mut(input),
        _ => return Ok(body),
    };
    let mut boundary = None;
    let mut opaque = false;
    for (index, item) in items.iter_mut().enumerate() {
        if item["type"] != "compaction" {
            continue;
        }
        let encoded = item["encrypted_content"].as_str().unwrap_or_default();
        if let Some(value) = encoded.strip_prefix(COMPACTION_PREFIX) {
            let bytes = URL_SAFE
                .decode(value)
                .map_err(|_| HistoryError::new("portable_checkpoint_encoding_invalid"))?;
            let summary = String::from_utf8(bytes)
                .map_err(|_| HistoryError::new("portable_checkpoint_utf8_invalid"))?;
            if summary.trim().is_empty() {
                return Err(HistoryError::new("portable_checkpoint_empty"));
            }
            *item = message(&format!("{CHECKPOINT_PREFIX}\n\n{summary}"));
            boundary = Some(index + 1);
        } else if !native_destination {
            opaque = true;
            boundary = Some(index + 1);
        }
    }
    let Some(mut end) = boundary else {
        return Ok(body);
    };
    if input.is_object() {
        *input = Value::Array(vec![input.take()]);
    }
    if opaque {
        let items = input.as_array_mut().expect("checkpoint array");
        let visible = |item: &Value| item["type"] != "compaction" && visible_candidate(item);
        end = items[..end].iter().filter(|item| visible(item)).count();
        items.retain(visible);
        if items.iter().all(|item| {
            matches!(
                item["type"].as_str(),
                Some("configuration_update" | "additional_tools" | "compaction_trigger")
            )
        }) {
            return Err(HistoryError::new("opaque_replacement_unavailable"));
        }
        project_unpaired_tools(items);
        request_history_anchor(root, incoming)?;
    }
    root.insert(ACTIVE_INPUT_START.to_owned(), Value::from(end));
    Ok(body)
}

pub fn take_effort_updates(input: &mut Value) -> Option<Value> {
    let mut latest = None;
    let mut keep = |item: &mut Value| {
        if item["type"] == "configuration_update"
            && let Some(effort) = item.pointer_mut("/reasoning/effort")
            && (effort.is_string() || effort.is_number())
        {
            latest = Some(effort.take());
            return false;
        }
        true
    };
    if let Some(items) = input.as_array_mut() {
        items.retain_mut(keep);
    } else if input.is_object() && !keep(input) {
        *input = Value::Array(Vec::new());
    }
    latest
}
