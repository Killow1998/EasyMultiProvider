use serde_json::{Value, json};
use std::{collections::BTreeMap, fmt::Write, sync::Arc};

const RECORDS: &[&str] = &[
    "providers",
    "accounts",
    "models",
    "catalog_presentations",
    "catalog_family_presentations",
    "ultra_reasoning_efforts",
    "pricing_aliases",
    "native_model_context_windows",
];
const OBSERVATIONS: [&str; 5] = [
    "quota",
    "credential_status",
    "resolved_protocol",
    "protocol_observation",
    "context_calibrations",
];

#[derive(Clone, Default)]
struct LastEdit {
    fields: BTreeMap<String, u64>,
    rows: BTreeMap<&'static str, BTreeMap<String, u64>>,
}

fn records(value: &Value) -> Option<BTreeMap<&str, &Value>> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|row| Some((row.get("id")?.as_str()?, row)))
            .collect(),
        Value::Object(items) => Some(
            items
                .iter()
                .map(|(key, value)| (key.as_str(), value))
                .collect(),
        ),
        _ => None,
    }
}

fn same_settings(before: &Value, after: &Value) -> bool {
    match (before, after) {
        (Value::Object(left), Value::Object(right)) => left
            .iter()
            .filter(|(key, _)| !OBSERVATIONS.contains(&key.as_str()))
            .eq(right
                .iter()
                .filter(|(key, _)| !OBSERVATIONS.contains(&key.as_str()))),
        _ => before == after,
    }
}

impl LastEdit {
    fn record(&mut self, before: &Value, after: &Value, revision: u64) {
        for (key, value) in after.as_object().expect("normalized configuration") {
            if !RECORDS.contains(&key.as_str()) && before.get(key) != Some(value) {
                self.fields.insert(key.clone(), revision);
            }
        }
        for &key in RECORDS {
            if before[key] == after[key] {
                continue;
            }
            let old = records(&before[key]).unwrap_or_default();
            let versions = self.rows.entry(key).or_default();
            let mut retained = BTreeMap::new();
            for (id, row) in records(&after[key]).unwrap_or_default() {
                if old
                    .get(id)
                    .is_none_or(|previous| !same_settings(previous, row))
                {
                    retained.insert(id.to_owned(), revision);
                } else if let Some(version) = versions.get(id) {
                    retained.insert(id.to_owned(), *version);
                }
            }
            *versions = retained;
        }
    }

    fn changed_after(&self, table: &str, id: &str, base: u64) -> bool {
        self.rows
            .get(table)
            .and_then(|rows| rows.get(id))
            .is_some_and(|v| *v > base)
    }
}

#[derive(Clone)]
pub struct ConfigurationSnapshot {
    pub config: Arc<Value>,
    instance: Arc<str>,
    revision: u64,
    last_edit: Arc<LastEdit>,
}

impl ConfigurationSnapshot {
    pub fn new(config: Value) -> Result<Self, getrandom::Error> {
        let mut random = [0; 16];
        getrandom::getrandom(&mut random)?;
        let mut instance = String::with_capacity(32);
        for byte in random {
            write!(instance, "{byte:02x}").expect("writing to a string");
        }
        Ok(Self {
            config: Arc::new(config),
            instance: instance.into(),
            revision: 0,
            last_edit: Arc::default(),
        })
    }

    pub fn publish<'a>(&mut self, config: Value, replaced_keys: impl Iterator<Item = &'a str>) {
        self.revision += 1;
        let edits = Arc::make_mut(&mut self.last_edit);
        edits.record(&self.config, &config, self.revision);
        for provider in replaced_keys {
            edits
                .rows
                .entry("providers")
                .or_default()
                .insert(provider.to_owned(), self.revision);
        }
        self.config = Arc::new(config);
    }

    pub fn web_update(&self, mut payload: Value) -> Option<Value> {
        let base = payload["revision"].as_u64()?;
        if payload["instance"].as_str()? != &*self.instance || base > self.revision {
            return None;
        }
        let changes = payload.as_object_mut()?.remove("draft_changes");
        if base == self.revision {
            return Some(payload);
        }
        let Value::Object(changes) = changes? else {
            return None;
        };
        let mut updated = (*self.config).clone();
        for (key, change) in changes {
            if !RECORDS.contains(&key.as_str()) {
                if change != true || self.last_edit.fields.get(&key).is_some_and(|v| *v > base) {
                    return None;
                }
                updated[&key] = payload.get(&key)?.clone();
                continue;
            }
            if updated[&key].is_array() != payload[&key].is_array() {
                return None;
            }
            let proposed = records(&payload[&key])?;
            for (id, action) in change.as_object()? {
                if self.last_edit.changed_after(&key, id, base) {
                    return None;
                }
                let next = proposed.get(id.as_str()).copied();
                match &mut updated[&key] {
                    Value::Object(map) => match (action.as_str()?, map.contains_key(id), next) {
                        ("add", false, Some(value)) | ("edit", true, Some(value)) => {
                            map.insert(id.clone(), value.clone());
                        }
                        ("remove", true, None) => {
                            map.remove(id);
                        }
                        _ => return None,
                    },
                    Value::Array(rows) => {
                        let index = rows.iter().position(|row| row["id"] == *id);
                        if key == "models" {
                            let model = next.or_else(|| index.map(|i| &rows[i]))?;
                            let provider = model["provider"].as_str()?;
                            if self.last_edit.changed_after("providers", provider, base)
                                || !self.config["providers"]
                                    .as_array()?
                                    .iter()
                                    .any(|row| row["id"] == provider)
                            {
                                return None;
                            }
                        }
                        match (action.as_str()?, index, next) {
                            ("add", None, Some(record)) => rows.push(record.clone()),
                            ("remove", Some(i), None) => {
                                rows.remove(i);
                            }
                            ("edit", Some(i), Some(record)) => {
                                let mut edited = record.as_object()?.clone();
                                for field in OBSERVATIONS {
                                    if let Some(value) = rows[i].get(field) {
                                        edited.insert(field.into(), value.clone());
                                    } else {
                                        edited.remove(field);
                                    }
                                }
                                rows[i] = Value::Object(edited);
                            }
                            _ => return None,
                        }
                    }
                    _ => return None,
                }
            }
        }
        Some(updated)
    }

    pub fn stamp(&self, mut payload: Value) -> Value {
        payload["instance"] = json!(&*self.instance);
        payload["revision"] = json!(self.revision);
        payload
    }
}
