use super::MAX_ROLLOUT_SCAN_BYTES;
use emp_context::HistoryError;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub(super) fn locate(database: &Path, thread: &str) -> Option<PathBuf> {
    let connection =
        Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let mut statement = connection
        .prepare("SELECT rollout_path FROM threads WHERE id = ?1 LIMIT 2")
        .ok()?;
    let mut rows = statement.query([thread]).ok()?;
    let raw: String = rows.next().ok()??.get(0).ok()?;
    if raw.trim().is_empty() || rows.next().ok()?.is_some() {
        return None;
    }
    Some(database.parent()?.join(raw.trim()))
}

pub(crate) fn session_meta_id(record: &Map<String, Value>) -> Option<String> {
    let payload = record.get("payload").and_then(Value::as_object);
    string_from(
        payload.unwrap_or(record),
        &["id", "thread_id", "threadId", "session_id", "sessionId"],
    )
}

pub(crate) fn session_meta_history_mode(
    record: &Map<String, Value>,
) -> Result<Option<String>, HistoryError> {
    let payload = record.get("payload").and_then(Value::as_object);
    let mode = payload.unwrap_or(record).get("history_mode");
    match mode {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(mode)) if matches!(mode.as_str(), "legacy" | "paginated") => {
            Ok(Some(mode.clone()))
        }
        Some(_) => Err(HistoryError::new("invalid_history_mode")),
    }
}

/// Inherited prefix: `(parent rollout id, end_ordinal_exclusive, end_byte_offset)`;
/// the byte offset freezes the fork point, while 0 or absent leaves only the ordinal cutoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HistoryBase {
    pub(crate) thread_id: String,
    pub(crate) end_ordinal_exclusive: u64,
    pub(crate) end_byte_offset: u64,
}

pub(crate) fn session_meta_history_base(
    record: &Map<String, Value>,
) -> Result<Option<HistoryBase>, HistoryError> {
    let Some(payload) = record.get("payload").and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(raw_base) = payload.get("history_base") else {
        return Ok(None);
    };
    if raw_base.is_null() {
        return Ok(None);
    }
    let base = raw_base
        .as_object()
        .ok_or_else(|| HistoryError::new("invalid_history_base"))?;
    let thread_id = string_from(base, &["thread_id", "threadId", "rollout_id", "rolloutId"])
        .filter(|value| uuid_shape(value))
        .ok_or_else(|| HistoryError::new("invalid_history_base"))?;
    let end_ordinal_exclusive = base
        .get("end_ordinal_exclusive")
        .or_else(|| base.get("endOrdinalExclusive"))
        .and_then(Value::as_u64)
        .ok_or_else(|| HistoryError::new("invalid_history_base"))?;
    let end_byte_offset = match base
        .get("end_byte_offset")
        .or_else(|| base.get("endByteOffset"))
    {
        Some(value) => value
            .as_u64()
            .ok_or_else(|| HistoryError::new("invalid_history_base"))?,
        None => 0,
    };
    if end_byte_offset > MAX_ROLLOUT_SCAN_BYTES {
        return Err(HistoryError::new("invalid_history_base"));
    }
    Ok(Some(HistoryBase {
        thread_id,
        end_ordinal_exclusive,
        end_byte_offset,
    }))
}

fn string_from(raw: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        raw.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

pub(crate) fn token(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .chars()
        .enumerate()
        .flat_map(|(index, character)| {
            let separator = index > 0 && character.is_ascii_uppercase();
            std::iter::once(separator.then_some('_'))
                .flatten()
                .chain(std::iter::once(character.to_ascii_lowercase()))
        })
        .map(|character| {
            if matches!(character, '-' | ' ') {
                '_'
            } else {
                character
            }
        })
        .collect()
}

pub(crate) fn uuid_shape(value: &str) -> bool {
    value.len() == 36
        && value.chars().enumerate().all(|(index, character)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                character == '-'
            } else {
                character.is_ascii_hexdigit()
            }
        })
}
