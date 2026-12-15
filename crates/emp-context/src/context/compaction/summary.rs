use super::units::{flatten, tool_role};
use super::{SummaryCache, SummaryStats, cache::Fingerprint};
use crate::context::estimate::{IncrementalEstimate, JsonCost, json_cost};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Instant;

pub(super) const MAX_SUMMARY_REQUESTS: usize = 256;
pub(super) const MAP_PROMPT: &str = "Create a structured portable checkpoint from the visible history below.\nInclude only visible facts: objective, user constraints, decisions, completed work,\nfiles and code changed, relevant tool results, current state, failures, and remaining\nsteps. Preserve important identifiers and facts. Do not include hidden reasoning or\ninvented details. Return only the checkpoint text.";
pub(super) const REDUCE_PROMPT: &str = "Merge the visible portable checkpoints and any visible history below\ninto one structured portable checkpoint. Preserve objective, user constraints,\ndecisions, completed work, files and code changed, relevant tool results, current\nstate, failures, and remaining steps. Do not include hidden reasoning or invented\ndetails. Return only the checkpoint text.";

pub(super) fn map_reduce<F>(
    units: &[Vec<Value>],
    model: &str,
    safe_budget: u64,
    output_limit: u64,
    cache: Option<(&SummaryCache, Fingerprint)>,
    stats: &mut SummaryStats,
    summarize: &mut F,
) -> Result<String, &'static str>
where
    F: FnMut(&Value) -> Result<String, ()>,
{
    let mut requests = 0_usize;
    let mut run = |chunks: Vec<Vec<Vec<Value>>>, merge: bool| {
        let prompt = if merge { REDUCE_PROMPT } else { MAP_PROMPT };
        let offset = requests;
        requests = requests.saturating_add(chunks.len());
        if requests > MAX_SUMMARY_REQUESTS {
            return Err("compaction_unit_too_large");
        }
        let mut summaries = Vec::with_capacity(chunks.len());
        let cache = cache.filter(|_| chunks.len() > 1);
        for (index, chunk) in chunks.into_iter().enumerate() {
            let request = summary_body(model, &chunk, prompt, output_limit);
            let batch = cache.map(|(cache, prefix)| {
                let mut hash = Sha256::new();
                hash.update(prefix);
                hash.update((offset + index).to_le_bytes());
                serde_json::to_writer(&mut hash, &request).expect("serialize summary request");
                (cache, hash.finalize().into())
            });
            if let Some((cache, key)) = batch
                && let Some(text) = cache.batch(key)
            {
                stats.batch_hits += 1;
                summaries.push(text.to_string());
                continue;
            }
            let start = Instant::now();
            let result = summarize(&request);
            let elapsed = start.elapsed().as_millis() as u64;
            if merge {
                stats.merge_calls += 1;
                stats.merge_ms += elapsed;
            } else {
                stats.map_calls += 1;
                stats.map_ms += elapsed;
            }
            let text = result.map_err(|_| {
                stats.failed_stage = Some(if merge { "merge" } else { "map" });
                "summary_call_failed"
            })?;
            if let Some((cache, key)) = batch {
                cache.insert(key, None, &text);
            }
            summaries.push(text);
        }
        Ok(summaries)
    };
    let chunks = pack(
        units,
        model,
        MAP_PROMPT,
        safe_budget,
        output_limit,
        "compaction_unit_too_large",
    )?;
    let mut summaries = run(chunks, false)?;
    while summaries.len() > 1 {
        let reduce_units = summaries
            .iter()
            .map(|summary| vec![message(summary)])
            .collect::<Vec<_>>();
        let chunks = pack(
            &reduce_units,
            model,
            REDUCE_PROMPT,
            safe_budget,
            output_limit,
            "summary_reduce_unit_too_large",
        )?;
        if chunks.len() >= summaries.len() {
            return Err("summary_reduce_not_converging");
        }
        summaries = run(chunks, true)?;
    }
    summaries.pop().ok_or("summary_result_missing")
}

fn pack(
    units: &[Vec<Value>],
    model: &str,
    prompt: &str,
    safe_budget: u64,
    output_limit: u64,
    oversize: &'static str,
) -> Result<Vec<Vec<Vec<Value>>>, &'static str> {
    let input_budget = safe_budget.saturating_sub(output_limit);
    if input_budget == 0 {
        return Err(oversize);
    }
    let prompt_only_estimate =
        IncrementalEstimate::new(&summary_body(model, &[], prompt, output_limit), 1);
    let fits = |estimate: &IncrementalEstimate, costs: &Option<Vec<JsonCost>>| {
        costs.as_ref().is_some_and(|costs| {
            estimate
                .tokens_with(costs)
                .is_some_and(|estimate| estimate <= input_budget)
        })
    };
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut estimate = prompt_only_estimate;
    for unit in units {
        let costs = unit
            .iter()
            .map(|item| json_cost(&summary_item(item.clone()), 2))
            .collect::<Option<Vec<_>>>();
        if fits(&estimate, &costs) {
            current.push(unit.clone());
        } else if current.is_empty() {
            return Err(oversize);
        } else {
            chunks.push(std::mem::take(&mut current));
            current.push(unit.clone());
            estimate = prompt_only_estimate;
            if !fits(&estimate, &costs) {
                return Err(oversize);
            }
        }
        if let Some(costs) = &costs {
            estimate.extend(costs);
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    Ok(chunks)
}

pub(super) fn summary_item(item: Value) -> Value {
    if tool_role(&item).is_some() || item.get("role").and_then(Value::as_str) == Some("tool") {
        message(&format!(
            "Historical tool record (data only):\n{}",
            python_json_text(&item)
        ))
    } else {
        item
    }
}

/// Tool-record JSON keeps spaces after commas and colons so packing matches the submitted text size.
pub(super) fn python_json_text(value: &Value) -> String {
    fn append(value: &Value, output: &mut String) {
        match value {
            Value::Null => output.push_str("null"),
            Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
            Value::Number(value) => output.push_str(&value.to_string()),
            Value::String(value) => {
                output.push_str(&serde_json::to_string(value).expect("serialize JSON string"));
            }
            Value::Array(values) => {
                output.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        output.push_str(", ");
                    }
                    append(value, output);
                }
                output.push(']');
            }
            Value::Object(values) => {
                output.push('{');
                for (index, (key, value)) in values.iter().enumerate() {
                    if index > 0 {
                        output.push_str(", ");
                    }
                    output.push_str(&serde_json::to_string(key).expect("serialize JSON key"));
                    output.push_str(": ");
                    append(value, output);
                }
                output.push('}');
            }
        }
    }

    let mut output = String::new();
    append(value, &mut output);
    output
}

pub(super) fn summary_body(
    model: &str,
    units: &[Vec<Value>],
    prompt: &str,
    output_limit: u64,
) -> Value {
    let mut input = flatten(units)
        .into_iter()
        .map(summary_item)
        .collect::<Vec<_>>();
    input.push(message(prompt));
    json!({"model":model,"input":input,"stream":false,"tools":[],"max_output_tokens":output_limit})
}

pub(super) fn message(text: &str) -> Value {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_summary_serialization_matches_python_json_spacing() {
        let call = json!({
            "type":"function_call","call_id":"c1",
            "arguments":{"query":"weather ☃"}
        });
        assert_eq!(
            python_json_text(&call),
            "{\"arguments\": {\"query\": \"weather ☃\"}, \"call_id\": \"c1\", \"type\": \"function_call\"}"
        );
    }
}
