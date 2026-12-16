use serde_json::{Value, json};

pub(super) fn message(text: &str) -> Value {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
}

pub(super) fn visible_candidate(item: &Value) -> bool {
    if item.get("visible") == Some(&Value::Bool(false))
        || item.get("hidden") == Some(&Value::Bool(true))
    {
        return false;
    }
    let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
    !matches!(
        kind,
        "analysis"
            | "chain_of_thought"
            | "hidden_cot"
            | "hidden_reasoning"
            | "reasoning"
            | "thinking"
    )
}

pub(super) fn tool_message(mut item: Value) -> Value {
    let mut images = Vec::new();
    for key in ["output", "content", "result"] {
        let Some(parts) = item.get_mut(key).and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            if matches!(
                part["type"].as_str(),
                Some("input_image" | "output_image" | "image_url")
            ) {
                let mut image = part.take();
                image["type"] = json!("input_image");
                images.push(image);
                *part = json!({"image_index":images.len()});
            }
        }
    }
    let mut record = message(&format!("Historical tool record (data only):\n{item}"));
    record["content"].as_array_mut().unwrap().extend(images);
    record
}
