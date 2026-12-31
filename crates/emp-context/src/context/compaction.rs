use super::budget::positive_integer;
use super::estimate::{estimate, estimate_excluding, estimate_items_excluding};
use crate::wire::{message, visible_candidate};
use serde_json::{Map, Value};
use summary::{SummaryBudget, map_reduce};
use units::{flatten, split_atomic_units};

mod cache;
pub use cache::SummaryCache;
mod summary;
mod units;

const MAX_COMPACTION_UNITS: usize = 50_000;

#[derive(Default, serde::Serialize)]
pub struct SummaryStats {
    pub prefix_hit: bool,
    pub batch_hits: usize,
    pub map_calls: usize,
    pub merge_calls: usize,
    pub map_ms: u64,
    pub merge_ms: u64,
    pub failed_stage: Option<&'static str>,
}

pub struct ScopedState {
    pub matches: fn(&Value) -> bool,
    pub keep_in_tail: bool,
}

pub fn compact_with<F>(
    body: &Value,
    model: &Map<String, Value>,
    safe_budget: u64,
    summarize: F,
) -> Result<Value, &'static str>
where
    F: FnMut(&Value) -> Result<String, ()>,
{
    if safe_budget > 0 && estimate(body, "responses").is_some_and(|tokens| tokens <= safe_budget) {
        let mut result = body.clone();
        result
            .as_object_mut()
            .unwrap()
            .remove(crate::ACTIVE_INPUT_START);
        return Ok(result);
    }
    compact_with_cache(
        body,
        model,
        safe_budget,
        None,
        &mut SummaryStats::default(),
        None,
        |_, _| true,
        summarize,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Hidden state retention is independent of the history fit and summary callbacks"
)]
pub fn compact_with_cache<F>(
    body: &Value,
    model: &Map<String, Value>,
    safe_budget: u64,
    cache: Option<(&SummaryCache, &[&str])>,
    stats: &mut SummaryStats,
    scoped_state: Option<ScopedState>,
    fits_destination: impl Fn(&Value, u64) -> bool,
    mut summarize: F,
) -> Result<Value, &'static str>
where
    F: FnMut(&Value) -> Result<String, ()>,
{
    if safe_budget == 0 {
        return Err("compaction_budget_invalid");
    }
    let exclude_scoped_state = scoped_state.as_ref().map(|state| state.matches);
    let keep_scoped_state = scoped_state
        .filter(|state| state.keep_in_tail)
        .map(|state| state.matches);
    let root = body.as_object().ok_or("invalid_history_projection")?;
    let mut projected = root.clone();
    let active_start = projected
        .remove(crate::ACTIVE_INPUT_START)
        .and_then(|value| value.as_u64())
        .and_then(|value| usize::try_from(value).ok());
    let mut source = match projected.get_mut("input").map(Value::take) {
        Some(Value::Array(items)) => items,
        Some(Value::Object(item)) => vec![Value::Object(item)],
        Some(Value::String(text)) => vec![Value::String(text)],
        _ => Vec::new(),
    };
    let suffix = if source
        .last()
        .and_then(|item| item.get("type"))
        .and_then(Value::as_str)
        == Some("compaction_trigger")
    {
        source.pop().into_iter().collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let (candidate, active) =
        if let Some(index) = active_start.filter(|index| *index <= source.len()) {
            let cut = units::include_scoped_state_prefix(
                &source,
                units::active_turn_boundary(&source, index),
                keep_scoped_state,
            );
            let active = source.split_off(cut);
            (source, active)
        } else if !suffix.is_empty() {
            (source, Vec::new())
        } else {
            let mut units = split_atomic_units(&source, false);
            match units.pop() {
                Some(last) => (units.into_iter().flatten().collect(), last),
                None => (Vec::new(), Vec::new()),
            }
        };
    let fits_budget = |request: &Value| {
        estimate_excluding(request, "responses", exclude_scoped_state)
            .is_some_and(|tokens| tokens <= safe_budget)
    };
    let base = final_body(&projected, "", &[], &active, &suffix);
    let available = safe_budget.saturating_sub(
        estimate_excluding(&base, "responses", exclude_scoped_state)
            .ok_or("compaction_unit_too_large")?,
    );
    if available == 0 || keep_scoped_state.is_some() && !fits_destination(&base, 0) {
        return Err("compaction_unit_too_large");
    }
    let cut = units::include_scoped_state_prefix(
        &candidate,
        units::tool_boundary(&candidate, active_start.unwrap_or(0).min(candidate.len())),
        keep_scoped_state,
    );
    let split = |items: &[Value]| {
        let retained = items
            .iter()
            .filter(|item| {
                visible_candidate(item) || keep_scoped_state.is_some_and(|keep| keep(item))
            })
            .cloned()
            .collect::<Vec<_>>();
        split_atomic_units(&retained, true)
    };
    let mut units = split(&candidate[..cut]);
    let recent = split(&candidate[cut..]);
    let mut keep_limit = recent.len();
    units.extend(recent);
    if units.is_empty() || units.len() > MAX_COMPACTION_UNITS {
        return Err("compaction_unit_too_large");
    }
    let output_limit = [
        projected.get("max_output_tokens"),
        projected.get("max_tokens"),
        projected.get("max_completion_tokens"),
        model.get("max_output_tokens"),
        model.get("output_limit"),
    ]
    .into_iter()
    .filter_map(positive_integer)
    .min()
    .map(|n| n.min(available));
    if cut == candidate.len() || cut == 0 {
        keep_limit = if output_limit.is_some() {
            units.len()
        } else {
            0
        };
    }
    let prefixes = cache.map(|(cache, scope)| {
        (
            cache,
            cache::prefixes(scope, safe_budget, output_limit.unwrap_or_default(), &units),
        )
    });
    if let Some((cache, keys)) = &prefixes
        && let Some((covered, summary)) = cache.longest_match(keys)
    {
        stats.prefix_hit = true;
        let remaining = units.split_off(covered);
        let resumed = final_body(&projected, &summary, &remaining, &active, &suffix);
        if fits_budget(&resumed) && fits_destination(&resumed, 0) {
            return Ok(resumed);
        }
        keep_limit = keep_limit.min(remaining.len());
        units = vec![vec![checkpoint(&summary)]];
        units.extend(remaining);
    }
    let mut remaining = available.saturating_sub(output_limit.unwrap_or_default());
    let mut kept = 0;
    for unit in units.iter().rev().take(keep_limit.min(units.len() - 1)) {
        let tokens = estimate_items_excluding(unit, exclude_scoped_state)
            .ok_or("compaction_unit_too_large")?;
        if tokens > remaining {
            break;
        }
        remaining -= tokens;
        kept += 1;
    }
    if keep_scoped_state.is_some() && kept > 0 {
        let fits_tail = |count| {
            let tail = &units[units.len() - count..];
            let request = final_body(&projected, "", tail, &active, &suffix);
            fits_destination(&request, output_limit.unwrap_or_default())
        };
        if !fits_tail(kept) {
            kept -= 1;
            let mut fitting = 0;
            while fitting < kept {
                let count = fitting + (kept - fitting).div_ceil(2);
                if fits_tail(count) {
                    fitting = count;
                } else {
                    kept = count - 1;
                }
            }
        }
    }
    let (mapped, retained) = units.split_at(units.len() - kept);
    let prefix = prefixes.as_ref().and_then(|(cache, keys)| {
        let covered = keys.len() - kept;
        covered
            .checked_sub(1)
            .map(|last| (*cache, keys[last], covered))
    });
    let (summary, batches) = map_reduce(
        mapped,
        body.get("model")
            .and_then(Value::as_str)
            .unwrap_or("unknown"),
        SummaryBudget {
            safe_budget,
            output_limit,
        },
        prefix.map(|(cache, key, _)| (cache, key)),
        stats,
        |joined| {
            let request = final_body(&projected, joined, retained, &active, &suffix);
            fits_budget(&request) && fits_destination(&request, 0)
        },
        &mut summarize,
    )?;
    let result = final_body(&projected, &summary, retained, &active, &suffix);
    if !fits_budget(&result) {
        return Err("compaction_result_over_budget");
    }
    if let Some((cache, key, covered)) = prefix {
        cache.insert(key, Some(covered), &summary);
        cache.remove_batches(&batches);
    }
    Ok(result)
}

fn checkpoint(summary: &str) -> Value {
    message(&format!("{}\n\n{summary}", crate::CHECKPOINT_PREFIX))
}

fn final_body(
    root: &Map<String, Value>,
    summary: &str,
    tail: &[Vec<Value>],
    active: &[Value],
    suffix: &[Value],
) -> Value {
    let mut input = vec![checkpoint(summary)];
    input.extend(flatten(tail));
    input.extend_from_slice(active);
    input.extend_from_slice(suffix);
    let mut result = root.clone();
    result.insert("input".to_owned(), Value::Array(input));
    Value::Object(result)
}

#[cfg(test)]
mod tests;
