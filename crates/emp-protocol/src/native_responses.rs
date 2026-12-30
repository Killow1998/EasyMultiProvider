//! Preserve opaque native state and unknown fields; adapt only complete foreign tool pairs,
//! EMP summaries and plaintext reasoning.

use crate::portable_responses::{
    COMPACTION_PREFIX, COMPACTION_SUMMARY_PREFIX, PortableProjectionError, decode_compaction,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeProjectionError {
    Projection(PortableProjectionError),
    /// Unhashable item types remain generic HTTP 500 failures, never retryable projection errors.
    UnhashableItemType,
}

impl From<PortableProjectionError> for NativeProjectionError {
    fn from(error: PortableProjectionError) -> Self {
        Self::Projection(error)
    }
}

impl fmt::Display for NativeProjectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Projection(error) => error.fmt(formatter),
            Self::UnhashableItemType => {
                formatter.write_str("native input item type is not hashable")
            }
        }
    }
}

impl std::error::Error for NativeProjectionError {}

fn foreign_tool_indices(source: &[Value]) -> Result<BTreeSet<usize>, NativeProjectionError> {
    let mut pairs: BTreeMap<&str, Vec<(usize, &str)>> = BTreeMap::new();
    let mut foreign = Vec::new();
    for (index, item) in source.iter().enumerate() {
        if matches!(item.get("type"), Some(Value::Array(_) | Value::Object(_))) {
            return Err(NativeProjectionError::UnhashableItemType);
        }
        let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
        if !matches!(
            kind,
            "function_call"
                | "custom_tool_call"
                | "function_call_output"
                | "custom_tool_call_output"
        ) {
            continue;
        }
        let Some(call_id) = item
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        pairs.entry(call_id).or_default().push((index, kind));
        if matches!(kind, "function_call" | "custom_tool_call") && item["id"] == call_id {
            foreign.push((index, kind, call_id));
        }
    }
    let mut stripped = BTreeSet::new();
    for (index, kind, call_id) in foreign {
        let pair = pairs.get(call_id);
        match pair.map(Vec::as_slice) {
            Some([(call_index, call_kind), (output_index, output_kind)])
                if *call_index == index
                    && *call_kind == kind
                    && *output_kind == format!("{kind}_output") =>
            {
                stripped.extend([index, *output_index]);
            }
            _ => {
                return Err(PortableProjectionError::new(
                    index,
                    kind,
                    Vec::new(),
                    "incompatible_tool_history",
                )
                .into());
            }
        }
    }
    Ok(stripped)
}

fn native_input(source: &Value) -> Result<Value, NativeProjectionError> {
    let Some(items) = source.as_array() else {
        return Ok(source.clone());
    };
    let foreign = foreign_tool_indices(items)?;
    let mut result = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        if foreign.contains(&index) {
            let mut projected = item
                .as_object()
                .expect("validated foreign tool item")
                .clone();
            projected.remove("id");
            result.push(Value::Object(projected));
            continue;
        }
        let kind = item.get("type").and_then(Value::as_str);
        if crate::is_deepseek_reasoning_state(item) {
            continue;
        }
        if kind == Some("compaction")
            && let Some(encoded) = item.get("encrypted_content").and_then(Value::as_str)
            && encoded.starts_with(COMPACTION_PREFIX)
        {
            let summary = decode_compaction(encoded).ok_or_else(|| {
                PortableProjectionError::new(index, "compaction", Vec::new(), "invalid_compaction")
            })?;
            result.push(json!({"type": "message", "role": "user", "content": [{
                "type": "input_text", "text": format!("{COMPACTION_SUMMARY_PREFIX}\n\n{summary}")
            }]}));
        } else if kind == Some("reasoning")
            && item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            && (["text", "reasoning_text", "thinking"]
                .iter()
                .any(|key| item.get(key).is_some())
                || item["content"]
                    .as_array()
                    .is_some_and(|parts| parts.iter().any(|part| part["type"] == "reasoning_text")))
        {
            continue;
        } else {
            result.push(item.clone());
        }
    }
    Ok(Value::Array(result))
}

/// Project a native body without resolving its model or collaboration namespace.
/// Unlike portable Responses, native incremental IDs and extension fields survive.
pub fn project_request(body: &Map<String, Value>) -> Result<Value, NativeProjectionError> {
    let mut projected = body
        .iter()
        .filter(|(key, _)| key.as_str() != "input" && !key.starts_with("_emp_"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<Map<String, Value>>();
    projected.insert(
        "input".to_owned(),
        native_input(body.get("input").unwrap_or(&Value::Null))?,
    );
    Ok(Value::Object(projected))
}
