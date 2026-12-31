//! Content-free request facts. Names, arguments, text and attachments are omitted.
use crate::services::observation::diagnostics::schema;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
fn kind(value: &Value, default: &str) -> String {
    let value = schema::id(value);
    if value.is_empty() {
        default.into()
    } else {
        value
    }
}
pub(super) fn turn_metadata(body: &Value, from_header: Option<&str>) -> Value {
    body["client_metadata"]["x-codex-turn-metadata"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or(from_header)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or_default()
}

pub(super) fn facts(
    body: &Value,
    headers: &BTreeMap<String, String>,
    memory_kind: Option<&str>,
) -> Map<String, Value> {
    let input = match &body["input"] {
        Value::Array(items) => items.iter().take(256).collect::<Vec<_>>(),
        item @ Value::Object(_) => vec![item],
        _ => Vec::new(),
    };
    let mut types = Vec::new();
    let mut parts = Vec::new();
    let mut calls = BTreeSet::new();
    let mut outputs = BTreeSet::new();
    let mut invalid = false;
    let mut standalone = false;
    for item in &input {
        if !item.is_object() {
            types.push("unknown".to_owned());
            continue;
        }
        let item_type = kind(&item["type"], "message");
        types.push(item_type.clone());
        for part in item["content"].as_array().into_iter().flatten() {
            if parts.len() >= 256 {
                break;
            }
            parts.push(if part.is_object() {
                kind(&part["type"], "unknown")
            } else if part.is_string() {
                "text".into()
            } else {
                "unknown".into()
            });
        }
        if matches!(
            item_type.as_str(),
            "tool_search_call" | "tool_search_output"
        ) && item["execution"] == "server"
        {
            continue;
        }
        if matches!(
            item_type.as_str(),
            "function_call" | "custom_tool_call" | "tool_search_call"
        ) {
            if let Some(id) = item["call_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| item["id"].as_str().filter(|s| !s.is_empty()))
            {
                calls.insert(id);
            } else {
                invalid = true;
            }
        } else if matches!(
            item_type.as_str(),
            "function_call_output" | "custom_tool_call_output" | "tool_search_output"
        ) {
            if item_type == "function_call_output"
                && item["call_id"].is_null()
                && item["name"].as_str().is_some_and(|s| !s.is_empty())
            {
                standalone = true;
                continue;
            }
            if let Some(id) = item["call_id"].as_str().filter(|s| !s.is_empty()) {
                if !outputs.insert(id) || !calls.contains(id) {
                    invalid = true;
                }
            } else {
                invalid = true;
            }
        }
    }
    let pairing = if invalid {
        "invalid"
    } else if calls.is_empty() && outputs.is_empty() {
        if standalone { "standalone" } else { "none" }
    } else if calls == outputs {
        "paired"
    } else {
        "incomplete"
    };
    let header = |wanted: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.as_str())
    };
    let metadata = turn_metadata(body, header("x-codex-turn-metadata"));
    let text = |value: &Value| value.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let thread = header("thread-id")
        .map(str::to_owned)
        .or_else(|| text(&metadata["thread_id"]))
        .or_else(|| text(&metadata["threadId"]))
        .or_else(|| text(&body["metadata"]["thread_id"]))
        .or_else(|| text(&body["metadata"]["threadId"]));
    let bounded = |value: &str, limit: usize| {
        let value = value.trim();
        (!value.is_empty() && value.len() <= limit && !value.chars().any(char::is_control))
            .then(|| value.to_owned())
    };
    let session = ["session-id", "x-session-id", "session_id"]
        .into_iter()
        .find_map(|name| header(name).and_then(|value| bounded(value, 256)))
        .or_else(|| {
            body["metadata"]["session_id"]
                .as_str()
                .and_then(|value| bounded(value, 256))
        });
    let client = ["x-emp-client", "originator"]
        .into_iter()
        .find_map(|name| header(name).and_then(|value| bounded(value, 128)))
        .or_else(|| {
            header("user-agent")?
                .split_whitespace()
                .next()
                .and_then(|value| bounded(value, 128))
        });
    let turn = text(&metadata["turn_id"])
        .or_else(|| text(&metadata["turnId"]))
        .or_else(|| header("x-codex-image-turn-id").map(str::to_owned));
    let parent = header("x-codex-parent-thread-id")
        .map(str::to_owned)
        .or_else(|| text(&metadata["forked_from_thread_id"]));
    let model = body["model"].as_str().unwrap_or("");
    let session_kind = if memory_kind == Some("memory_consolidation") {
        json!("memory_consolidation")
    } else if super::auto_review::is_guardian_request(headers)
        || super::auto_review::is_auto_review_model(model)
    {
        json!("review")
    } else if metadata["thread_source"] == "composer_predictions"
        && (metadata["turn_trigger"] == "composer_predictions" || body["generate"] == false)
    {
        json!("composer_predictions")
    } else if metadata["thread_source"] == "sidechat" {
        json!("sidechat")
    } else if (thread.is_some() || session.is_some())
        && parent.is_none()
        && memory_kind.is_none()
        && !crate::services::events::codex_client(headers)
    {
        json!("conversation")
    } else {
        Value::Null
    };
    [
        ("request_item_count", json!(input.len())),
        ("request_item_types", json!(types)),
        ("content_part_types", json!(parts)),
        ("tool_pairing_status", json!(pairing)),
        ("request_id", json!(header("x-emp-request-id"))),
        (
            "has_previous_response",
            json!(
                body.get("previous_response_id")
                    .is_some_and(|id| !id.is_null())
            ),
        ),
        ("client_kind", json!(client)),
        ("caller_id", json!(header("x-emp-caller-id"))),
        ("caller_name", json!(header("x-emp-caller-name"))),
        ("peer_ip", json!(header("x-emp-peer-ip"))),
        ("session_id", json!(session)),
        ("thread_id", json!(thread)),
        ("turn_id", json!(turn)),
        ("parent_thread_id", json!(parent)),
        ("session_kind", session_kind),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

pub(super) fn memory_kind(
    body: &Value,
    headers: &BTreeMap<String, String>,
) -> Option<&'static str> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    match header("x-openai-subagent") {
        Some("memory_consolidation") => return Some("memory_consolidation"),
        Some("memory" | "memory_extraction") => return Some("memory_extraction"),
        _ => {}
    }
    let metadata = turn_metadata(body, header("x-codex-turn-metadata"));
    match metadata["request_kind"]
        .as_str()
        .or_else(|| metadata["kind"].as_str())
        .or_else(|| metadata["call_kind"].as_str())
    {
        Some("memory" | "memory_extraction") => Some("memory_extraction"),
        Some("memory_consolidation") => Some("memory_consolidation"),
        _ => None,
    }
}

/// Fixed vocabulary only; never record unknown user text.
pub(super) fn reasoning_effort(
    root: Option<&Value>,
    input: Option<&Value>,
    metadata: Option<&Value>,
) -> &'static str {
    let metadata = metadata
        .and_then(|metadata| metadata["x-codex-turn-metadata"].as_str())
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or_default();
    let effort = metadata
        .get("reasoning_effort")
        .or_else(|| {
            input
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .rev()
                .filter(|item| item["type"] == "configuration_update")
                .find_map(|item| item.get("reasoning")?.get("effort"))
        })
        .or_else(|| root.and_then(|reasoning| reasoning.get("effort")));
    if let Some(effort) = effort {
        return match effort {
            Value::Null => "null",
            Value::String(value) => match value.as_str() {
                "none" => "none",
                "minimal" => "minimal",
                "low" => "low",
                "medium" => "medium",
                "high" => "high",
                "xhigh" => "xhigh",
                "max" => "max",
                "ultra" => "ultra",
                _ => "unknown",
            },
            _ => "invalid_type",
        };
    }
    match root {
        None | Some(Value::Object(_)) => "missing",
        Some(Value::Null) => "null",
        _ => "invalid_type",
    }
}
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(super) fn request_bytes(body: &Value) -> usize {
    let mut counter = RequestJsonCounter::default();
    crate::util::spaced_json::write(&mut counter, body)
        .expect("JSON Value serialization is infallible");
    counter.serialized_bytes
}

pub(super) fn compact_bytes(value: &Value) -> u64 {
    let mut counter = RequestJsonCounter::default();
    serde_json::to_writer(&mut counter, value).expect("JSON Value serialization is infallible");
    counter.serialized_bytes as u64
}

#[derive(Default)]
struct RequestJsonCounter {
    serialized_bytes: usize,
}

impl Write for RequestJsonCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.serialized_bytes = self.serialized_bytes.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{facts, reasoning_effort, request_bytes};
    use serde_json::{Value, json};

    #[test]
    fn native_turn_purpose_does_not_follow_parentage_or_model_names() {
        let parent = "parent";
        for (source, trigger, expected) in [
            ("", "", Value::Null),
            ("prediction", "", Value::Null),
            ("composer_predictions", "", Value::Null),
            ("", "composer_predictions", Value::Null),
            (
                "final_answer_resampling",
                "final_answer_resampling",
                Value::Null,
            ),
            ("sidechat", "", json!("sidechat")),
            (
                "composer_predictions",
                "composer_predictions",
                json!("composer_predictions"),
            ),
        ] {
            let metadata = json!({"thread_id":"child","forked_from_thread_id":parent,
                "thread_source":source,"turn_trigger":trigger,"sampling_request_id":"sample"});
            let headers = [("x-codex-turn-metadata".into(), metadata.to_string())].into();
            let body = json!({"model":"example/composer_predictions"});
            let from_header = facts(&body, &headers, None);
            assert_eq!(from_header["session_kind"], expected);
            assert_eq!(from_header["parent_thread_id"], parent);
            let body = json!({"model":"example/model", "client_metadata":{"x-codex-turn-metadata": metadata.to_string()}});
            assert_eq!(
                facts(&body, &Default::default(), None)["session_kind"],
                expected
            );
        }
    }

    #[test]
    fn effort_is_a_fact_with_no_default_or_content_retention() {
        for (body, expected) in [
            (json!({}), "missing"),
            (json!({"reasoning":null}), "null"),
            (json!({"reasoning":{"effort":null}}), "null"),
            (json!({"reasoning":{"effort":"none"}}), "none"),
            (json!({"reasoning":{"effort":"low"}}), "low"),
            (json!({"reasoning":{"effort":"medium"}}), "medium"),
            (
                json!({"reasoning":{"effort":"high"}, "input":[],
                    "client_metadata":{"x-codex-turn-metadata":"{\"reasoning_effort\":\"low\"}"}}),
                "low",
            ),
            (json!({"reasoning":{"effort":"private-effort"}}), "unknown"),
            (
                json!({"reasoning":{"effort":"high"},"input":[
                    {"type":"configuration_update","reasoning":{"effort":"high"}},
                    {"type":"configuration_update","reasoning":{"effort":"low"}},
                    {"type":"configuration_update","reasoning":{"summary":"auto"}}
                ]}),
                "low",
            ),
            (
                json!({"reasoning":{"effort":"high"},"input":[
                    {"type":"configuration_update","reasoning":{"effort":null}}
                ]}),
                "null",
            ),
            (
                json!({"reasoning":{"effort":{"secret":"private-value"}}}),
                "invalid_type",
            ),
        ] {
            assert_eq!(
                reasoning_effort(
                    body.get("reasoning"),
                    body.get("input"),
                    body.get("client_metadata")
                ),
                expected
            );
        }
    }

    #[test]
    fn request_bytes_and_tool_pairs_preserve_content_free_wire_facts() {
        let large = "quote \" slash \\ snow 雪, :".repeat(16_384);
        for body in [
            json!({"input":large}),
            json!({"input":[{"type":"tool_search_output","execution":"server","tools":[]}]}),
            json!({"input":[
                {"type":"tool_search_call","execution":"client","call_id":"s","arguments":{}},
                {"type":"tool_search_output","execution":"client","call_id":"s","tools":[]}
            ]}),
            json!({"input":[
                {"type":"tool_search_call","execution":"client","call_id":"s","arguments":{"query":"private-search"}},
                {"type":"tool_search_output","execution":"client","call_id":"s","tools":[]},
                {"type":"function_call","call_id":"f","name":"private-tool","arguments":"{}"},
                {"type":"function_call_output","call_id":"f","output":"private-output"}
            ]}),
        ] {
            let mut wire = Vec::new();
            crate::util::spaced_json::write(&mut wire, &body).unwrap();
            assert_eq!(request_bytes(&body), wire.len());
            let facts = super::facts(&body, &Default::default(), None);
            assert_eq!(
                facts["tool_pairing_status"],
                if body["input"].is_array() && body["input"][0]["execution"] != "server" {
                    "paired"
                } else {
                    "none"
                }
            );
            let encoded = Value::Object(facts).to_string();
            for private in ["private-search", "private-tool", "private-output"] {
                assert!(!encoded.contains(private));
            }
        }
    }
}
