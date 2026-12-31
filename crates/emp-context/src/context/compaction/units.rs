use crate::tool_pairs::Endpoint;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn active_turn_boundary(items: &[Value], checkpoint_end: usize) -> usize {
    let tail = &items[checkpoint_end..];
    let cut = tail
        .iter()
        .rposition(is_user_item)
        .and_then(|user| {
            tail[..user].iter().rposition(|item| {
                item.get("role").and_then(Value::as_str) == Some("assistant")
                    && item.get("phase").and_then(Value::as_str) == Some("final_answer")
            })
        })
        .map_or(checkpoint_end, |answer| checkpoint_end + answer + 1);
    tool_boundary(items, cut)
}

pub(super) fn tool_boundary(items: &[Value], mut cut: usize) -> usize {
    if cut == 0 || cut == items.len() {
        return cut;
    }
    let mut outputs = BTreeMap::new();
    for (index, item) in items.iter().enumerate().rev() {
        match Endpoint::from_wire(item) {
            Some(Endpoint::Output(kind, id)) => {
                outputs.insert((kind, id), index);
            }
            Some(Endpoint::Call(kind, id)) => {
                if outputs
                    .remove(&(kind, id))
                    .is_some_and(|output| index < cut && cut <= output)
                {
                    cut = index;
                }
            }
            None => {}
        }
    }
    cut
}

pub(super) fn include_scoped_state_prefix(
    items: &[Value],
    cut: usize,
    keep_scoped_state: Option<fn(&Value) -> bool>,
) -> usize {
    let Some(keep) = keep_scoped_state else {
        return cut;
    };
    if !items
        .get(cut)
        .is_some_and(|item| item["role"] == "assistant" || tool_role(item) == Some("call"))
    {
        return cut;
    }
    let preceding = &items[..cut];
    let length = preceding
        .iter()
        .rev()
        .take_while(|item| item["role"] == "assistant" || keep(item))
        .count();
    let start = cut - length;
    if preceding[start..].iter().any(keep) {
        start
    } else {
        cut
    }
}

pub(super) fn split_atomic_units(items: &[Value], tool_exchanges: bool) -> Vec<Vec<Value>> {
    let mut result = Vec::new();
    let mut current = Vec::new();
    let mut current_turn = None::<String>;
    let mut open_calls = BTreeSet::new();
    let mut completed_batch = false;
    for item in items {
        let item_turn = item
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let boundary = !current.is_empty()
            && open_calls.is_empty()
            && ((tool_exchanges && completed_batch)
                || match (&item_turn, &current_turn) {
                    (Some(item_turn), Some(current_turn)) => item_turn != current_turn,
                    _ => is_user_item(item) && current.iter().any(is_user_item),
                });
        if boundary {
            result.push(std::mem::take(&mut current));
            current_turn = None;
            completed_batch = false;
        }
        if current_turn.is_none() {
            current_turn = item_turn;
        }
        current.push(item.clone());
        let call_id = item.get("call_id").and_then(Value::as_str);
        match (tool_role(item), call_id) {
            (Some("call"), Some(call_id)) => {
                open_calls.insert(call_id.to_owned());
            }
            (Some("result"), Some(call_id)) => {
                let matched = open_calls.remove(call_id);
                completed_batch = matched && open_calls.is_empty();
            }
            _ => {}
        }
    }
    if !current.is_empty() {
        result.push(current);
    }
    result
}

pub(super) fn flatten(units: &[Vec<Value>]) -> Vec<Value> {
    units.iter().flatten().cloned().collect()
}

fn is_user_item(item: &Value) -> bool {
    item.get("role").and_then(Value::as_str) == Some("user")
        || matches!(
            item.get("type").and_then(Value::as_str),
            Some("user_message" | "user_input")
        )
}

pub(super) fn tool_role(item: &Value) -> Option<&'static str> {
    let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
    match kind {
        _ if kind.ends_with("_call") => Some("call"),
        _ if kind.ends_with("_result")
            || matches!(
                kind,
                "tool_output"
                    | "tool_return"
                    | "function_call_output"
                    | "custom_tool_call_output"
                    | "tool_search_output"
            ) =>
        {
            Some("result")
        }
        _ => None,
    }
}
