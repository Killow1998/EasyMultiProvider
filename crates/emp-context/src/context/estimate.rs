use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::Value;
use std::io::{self, Write};

const RESIZED_IMAGE_BYTES: u64 = 7373;
const MAX_PATCHES: u64 = 10_000;

pub(super) fn estimate(payload: &Value, protocol: &str) -> Option<u64> {
    estimate_excluding(payload, protocol, None)
}

pub(super) fn estimate_excluding(
    payload: &Value,
    protocol: &str,
    exclude: Option<fn(&Value) -> bool>,
) -> Option<u64> {
    let root = payload.as_object()?;
    protocol_fields(protocol)?
        .iter()
        .filter_map(|field| root.get(*field))
        .try_fold(0_u64, |total, value| {
            let tokens = match value {
                Value::Array(items) => estimate_items_excluding(items, exclude)?,
                _ => estimate_json_tokens(value)?,
            };
            total.checked_add(tokens)
        })
}

pub(super) fn estimate_wire(payload: &Value, protocol: &str) -> Option<u64> {
    let estimate = estimate(payload, protocol)?;
    if protocol != "responses" {
        return Some(estimate);
    }
    payload["input"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "reasoning" && item["encrypted_content"].is_null())
        .filter_map(|item| item["content"].as_array())
        .try_fold(estimate, |total, parts| {
            let bytes: u64 = parts
                .iter()
                .filter(|part| part["type"] == "reasoning_text")
                .filter_map(|part| part["text"].as_str())
                .map(|text| text.len() as u64)
                .sum();
            total.checked_add(bytes.div_ceil(4))
        })
}

pub fn estimate_json_tokens(value: &Value) -> Option<u64> {
    match value {
        Value::Array(items) => estimate_items(items),
        _ => Some(visible_bytes(value, 0)?.div_ceil(4)),
    }
}

pub fn estimate_items(items: &[Value]) -> Option<u64> {
    estimate_items_excluding(items, None)
}

pub(super) fn estimate_items_excluding(
    items: &[Value],
    exclude: Option<fn(&Value) -> bool>,
) -> Option<u64> {
    items
        .iter()
        .filter(|item| !exclude.is_some_and(|exclude| exclude(item)))
        .try_fold(0_u64, |tokens, item| {
            tokens.checked_add(visible_bytes(item, 1)?.div_ceil(4))
        })
}

fn visible_bytes(value: &Value, depth: usize) -> Option<u64> {
    if depth > 128 {
        return None;
    }
    match value {
        Value::String(text) => return Some(text.len() as u64),
        Value::Array(parts) => {
            return parts.iter().try_fold(0, |total, part| {
                Some(total + visible_bytes(part, depth + 1)?)
            });
        }
        Value::Object(_) => {}
        _ => return serialized_json_bytes(value),
    }
    let text = |field: &str| value[field].as_str().unwrap_or_default().len() as u64;
    let content = |field: &str| {
        value
            .get(field)
            .map_or(Some(0), |part| visible_bytes(part, depth + 1))
    };
    match value["type"].as_str() {
        Some("input_text" | "output_text" | "text") => Some(text("text")),
        Some("input_image" | "output_image" | "image" | "image_url") => Some(image_bytes(value)),
        Some("function_call" | "custom_tool_call") => {
            let namespace = value["namespace"].as_str().unwrap_or("functions");
            Some(text("name") + namespace.len() as u64 + content("arguments")? + content("input")?)
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            Some(text("call_id") + text("name") + text("namespace") + content("output")?)
        }
        Some("additional_tools" | "tool_search_output") => serialized_json_bytes(&value["tools"]),
        Some("tool_search_call") => serialized_json_bytes(&value["arguments"]),
        Some("local_shell_call" | "web_search_call") => serialized_json_bytes(&value["action"]),
        Some("image_generation_call") => {
            Some(text("revised_prompt") + u64::from(text("result") != 0) * RESIZED_IMAGE_BYTES)
        }
        Some("configuration_update" | "compaction_trigger") => Some(0),
        Some("reasoning") if value["encrypted_content"].is_null() => Some(0),
        Some("agent_message") => Some(text("author") + text("recipient") + content("content")?),
        Some("message") | None if value.get("role").is_some() => Some(
            content("content")?
                + content("tool_calls")?
                + text("tool_call_id")
                + content("reasoning_content")?,
        ),
        Some("message" | "tool_result") => content("content"),
        _ => serialized_json_bytes(value),
    }
}

fn image_bytes(value: &Value) -> u64 {
    let image = &value["image_url"];
    if value["detail"] != "original" && image["detail"] != "original" {
        return RESIZED_IMAGE_BYTES;
    }
    if value["file_id"].is_string() {
        return MAX_PATCHES * 4;
    }
    let dimensions = image
        .as_str()
        .or_else(|| image["url"].as_str())
        .and_then(|url| url.strip_prefix("data:image/"))
        .and_then(|url| url.split_once(";base64,"))
        .and_then(|(_, data)| STANDARD.decode(data).ok())
        .and_then(|data| imagesize::blob_size(&data).ok());
    let Some(size) = dimensions else {
        return RESIZED_IMAGE_BYTES;
    };
    let patches = size
        .width
        .div_ceil(32)
        .saturating_mul(size.height.div_ceil(32));
    4 * (patches as u64).min(MAX_PATCHES)
}

fn serialized_json_bytes(value: &impl Serialize) -> Option<u64> {
    let mut writer = CountingWriter::default();
    serde_json::to_writer(&mut writer, value).ok()?;
    u64::try_from(writer.bytes).ok()
}

#[derive(Default)]
struct CountingWriter {
    bytes: usize,
}

impl Write for CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes = self
            .bytes
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("serialized JSON length overflow"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn protocol_fields(protocol: &str) -> Option<&'static [&'static str]> {
    Some(match protocol {
        "responses" => &["input", "instructions", "tools", "text", "response_format"],
        "chat_completions" => &["messages", "tools", "response_format"],
        "anthropic_messages" => &["system", "messages", "tools"],
        _ => return None,
    })
}
