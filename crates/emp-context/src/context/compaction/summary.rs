use super::units::tool_role;
use super::{SummaryCache, SummaryStats, cache::Fingerprint};
use crate::context::estimate::{estimate, estimate_items};
use crate::wire::message;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Instant;

pub(super) const MAX_SUMMARY_REQUESTS: usize = 256;
pub(super) const MAP_PROMPT: &str = "Create a structured portable checkpoint from the visible history below.\nInclude only visible facts: objective, user constraints, decisions, completed work,\nfiles and code changed, relevant tool results, current state, failures, and remaining\nsteps. Preserve important identifiers and facts. Do not include hidden reasoning or\ninvented details. Return only the checkpoint text.";
pub(super) const REDUCE_PROMPT: &str = "Merge the visible portable checkpoints and any visible history below\ninto one structured portable checkpoint. Preserve objective, user constraints,\ndecisions, completed work, files and code changed, relevant tool results, current\nstate, failures, and remaining steps. Do not include hidden reasoning or invented\ndetails. Return only the checkpoint text.";

#[derive(Clone, Copy)]
pub(super) struct SummaryBudget {
    pub safe_budget: u64,
    pub output_limit: Option<u64>,
}

pub(super) fn map_reduce<F>(
    units: &[Vec<Value>],
    model: &str,
    limits: SummaryBudget,
    cache: Option<(&SummaryCache, Fingerprint)>,
    stats: &mut SummaryStats,
    fits: impl Fn(&str) -> bool,
    summarize: &mut F,
) -> Result<(String, Vec<Fingerprint>), &'static str>
where
    F: FnMut(&Value) -> Result<String, ()>,
{
    let mut batches = Vec::new();
    let mut requests = 0_usize;
    let mut run = |chunks: Vec<Vec<Value>>, merge: bool| {
        let prompt = if merge { REDUCE_PROMPT } else { MAP_PROMPT };
        let offset = requests;
        requests = requests.saturating_add(chunks.len());
        if requests > MAX_SUMMARY_REQUESTS {
            return Err("compaction_unit_too_large");
        }
        let mut summaries = Vec::with_capacity(chunks.len());
        let cache = cache.filter(|_| chunks.len() > 1);
        for (index, chunk) in chunks.into_iter().enumerate() {
            let request = summary_body(model, chunk, prompt, limits.output_limit);
            let batch = cache.map(|(cache, prefix)| {
                let mut hash = Sha256::new();
                hash.update(prefix);
                hash.update((offset + index).to_le_bytes());
                serde_json::to_writer(&mut hash, &request).expect("serialize summary request");
                let key = hash.finalize().into();
                batches.push(key);
                (cache, key)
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
        limits,
        "compaction_unit_too_large",
    )?;
    let mut summaries = run(chunks, false)?;
    while summaries.len() > 1 {
        let joined = summaries.join("\n\n");
        if fits(&joined) {
            return Ok((joined, batches));
        }
        let reduce_units = summaries
            .iter()
            .map(|summary| vec![message(summary)])
            .collect::<Vec<_>>();
        let chunks = pack(
            &reduce_units,
            model,
            REDUCE_PROMPT,
            limits,
            "summary_reduce_unit_too_large",
        )?;
        if chunks.len() >= summaries.len() {
            return Err("summary_reduce_not_converging");
        }
        summaries = run(chunks, true)?;
    }
    let summary = summaries.pop().ok_or("summary_result_missing")?;
    Ok((summary, batches))
}

fn pack(
    units: &[Vec<Value>],
    model: &str,
    prompt: &str,
    limits: SummaryBudget,
    oversize: &'static str,
) -> Result<Vec<Vec<Value>>, &'static str> {
    let prompt_only = summary_body(model, Vec::new(), prompt, limits.output_limit);
    let input_budget = limits
        .safe_budget
        .saturating_sub(limits.output_limit.unwrap_or_default())
        .saturating_sub(estimate(&prompt_only, "responses").ok_or(oversize)?);
    if input_budget == 0 {
        return Err(oversize);
    }
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut remaining = input_budget;
    let mut append = |items: Vec<Value>, cost: u64| {
        if cost > remaining {
            if chunks.len() + 1 >= MAX_SUMMARY_REQUESTS {
                return Err(oversize);
            }
            chunks.push(std::mem::take(&mut current));
            remaining = input_budget;
        }
        remaining -= cost;
        current.extend(items);
        Ok(())
    };
    for unit in units {
        let visible = unit
            .iter()
            .filter(|item| crate::wire::visible_candidate(item));
        let projected = visible
            .clone()
            .cloned()
            .map(summary_item)
            .collect::<Vec<_>>();
        let cost = estimate_items(&projected).ok_or(oversize)?;
        if cost <= input_budget {
            append(projected, cost)?;
            continue;
        }
        if !unit.iter().any(tool_record) {
            return Err(oversize);
        }
        for (source, item) in visible.zip(projected) {
            let cost = estimate_items(std::slice::from_ref(&item)).ok_or(oversize)?;
            if cost <= input_budget {
                append(vec![item], cost)?;
            } else if tool_record(source) {
                let id = source.get("call_id").or_else(|| source.get("tool_call_id"));
                split_record(item, id, |part| {
                    let cost = estimate_items(std::slice::from_ref(&part)).ok_or(oversize)?;
                    if cost > input_budget {
                        return Ok(false);
                    }
                    append(vec![part], cost)?;
                    Ok(true)
                })?;
            } else {
                return Err(oversize);
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    Ok(chunks)
}

fn split_record(
    mut record: Value,
    id: Option<&Value>,
    mut emit: impl FnMut(Value) -> Result<bool, &'static str>,
) -> Result<(), &'static str> {
    let label = format!(
        "Historical tool record (data only), call {}",
        id.unwrap_or(&Value::Null)
    );
    let parts = record["content"]
        .as_array_mut()
        .expect("projected tool record");
    let text = parts[0]["text"].as_str().expect("projected tool text");
    let mut pending = vec![text];
    let mut index = 1;
    while let Some(segment) = pending.pop() {
        if emit(message(&format!("{label}, part {index}:\n{segment}")))? {
            index += 1;
            continue;
        }
        let mid = segment.floor_char_boundary(segment.len() / 2);
        if mid == 0 {
            return Err("compaction_unit_too_large");
        }
        pending.push(&segment[mid..]);
        pending.push(&segment[..mid]);
    }
    for (i, image) in parts.drain(1..).enumerate() {
        let mut part = message(&format!("{label}, image {}", i + 1));
        part["content"].as_array_mut().unwrap().push(image);
        if !emit(part)? {
            return Err("compaction_unit_too_large");
        }
    }
    Ok(())
}

fn tool_record(item: &Value) -> bool {
    tool_role(item).is_some() || item.get("role").and_then(Value::as_str) == Some("tool")
}

pub(super) fn summary_item(item: Value) -> Value {
    if !tool_record(&item) {
        return item;
    }
    crate::wire::tool_message(item)
}

pub(super) fn summary_body(
    model: &str,
    mut input: Vec<Value>,
    prompt: &str,
    output_limit: Option<u64>,
) -> Value {
    input.push(message(prompt));
    let mut request = json!({"model":model,"input":input,"stream":false,"tools":[]});
    if let Some(limit) = output_limit {
        request["max_output_tokens"] = limit.into();
    }
    request
}
