use super::{CodexHomeHistoryReader, MAX_ROLLOUT_LINE_BYTES, records, uuid_shape};
use emp_context::HistoryAnchor;
use serde_json::Value;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub fn prior_usage(
    home: &Path,
    anchor: &HistoryAnchor,
    model: &str,
    input: &[Value],
) -> Option<(u64, usize)> {
    let thread = anchor.thread_id.as_deref().filter(|id| uuid_shape(id))?;
    let reader = CodexHomeHistoryReader::new(home);
    let location = records::locate(&reader.latest_state_database().ok()?, thread)?;
    let path = reader.contained_rollout_path(&location).ok()?;
    if path.extension()? != "jsonl" {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    let mut offset = end;
    let mut bytes = Vec::new();
    let mut suffix = Vec::new();
    let mut usage = None;
    loop {
        let chunk = (bytes.len() as u64).max(1024 * 1024);
        let start = offset
            .saturating_sub(chunk)
            .max(end.saturating_sub(MAX_ROLLOUT_LINE_BYTES as u64));
        if start == offset {
            return None;
        }
        let count = (offset - start) as usize;
        let fragment = bytes.len();
        bytes.resize(fragment + count, 0);
        bytes.copy_within(..fragment, count);
        file.seek(SeekFrom::Start(start)).ok()?;
        file.read_exact(&mut bytes[..count]).ok()?;
        offset = start;
        let mut lines = bytes.rsplit(|b| *b == b'\n');
        let partial = if start == 0 {
            0
        } else {
            lines.next_back()?.len()
        };
        for line in lines.filter(|line| !line.is_empty()) {
            let mut record: Value = serde_json::from_slice(line).ok()?;
            let payload = &record["payload"];
            match record["type"].as_str()? {
                "token_usage_record" if usage.is_none() => {
                    if payload["thread_id"] != thread || payload["model"] != model {
                        return None;
                    }
                    let tokens = payload["usage"]["total_tokens"]
                        .as_u64()
                        .filter(|n| *n > 0)?;
                    usage = Some(tokens);
                }
                "dynamic_tools_updated" if usage.is_none() => return None,
                "response_item" if usage.is_some() => {
                    if emp_context::take_effort_updates(&mut record["payload"]).is_some() {
                        continue;
                    }
                    if suffix.len() == input.len() {
                        return None;
                    }
                    suffix.push(record["payload"].take());
                }
                "event_msg" if payload["type"] == "thread_rolled_back" => return None,
                "compacted" | "session_meta" => {
                    let tokens = usage?;
                    if suffix.is_empty() {
                        return None;
                    }
                    let base = if record["type"] == "compacted" {
                        if anchor
                            .window_id
                            .as_ref()
                            .is_some_and(|id| payload["window_id"] != *id)
                        {
                            return None;
                        }
                        let history = &mut record["payload"]["replacement_history"];
                        emp_context::take_effort_updates(history);
                        let prefix = history.as_array()?;
                        if !input.starts_with(prefix) {
                            return None;
                        }
                        prefix.len()
                    } else {
                        if records::session_meta_id(record.as_object()?)? != thread
                            || !payload["history_base"].is_null()
                        {
                            return None;
                        }
                        0
                    };
                    let covered = base + suffix.len();
                    return suffix
                        .iter()
                        .rev()
                        .eq(input.get(base..covered)?)
                        .then_some((tokens, covered));
                }
                _ => {}
            }
        }
        bytes.truncate(partial);
    }
}
