//! Compare-and-restore ownership of Codex's optional standalone search fields.
use super::{IntegrationError, absolute, files::CodexToml};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item};
const SCHEMA: &str = "easy-multi-provider.search-lease";
const ROOT: &str = "web_search";
const FEATURE: &str = "standalone_web_search";
const DOTTED: &str = "features.standalone_web_search";

pub struct SearchFeatureManager {
    config: PathBuf,
    lease: PathBuf,
}
impl SearchFeatureManager {
    pub fn new(config: PathBuf, lease: PathBuf) -> Self {
        Self { config, lease }
    }
    fn read_lease(&self) -> Result<Option<Value>, IntegrationError> {
        reject_link(&self.lease)?;
        let raw = match emp_state::read_file_limited(&self.lease, super::MAX_LEASE_BYTES) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(IntegrationError("unable to read search integration lease")),
        };
        let value: Value = serde_json::from_slice(&raw)
            .map_err(|_| IntegrationError("unable to read search integration lease"))?;
        if value["schema"] != SCHEMA || value["version"] != 1 {
            return Err(IntegrationError("unsupported search integration lease"));
        }
        if value["status"] == "restored" {
            return Ok(None);
        }
        if !super::files::targets_config(
            value["config_path"].as_str().unwrap_or_default(),
            &self.config,
        )? {
            return Err(IntegrationError(
                "search integration lease targets another config",
            ));
        }
        if value["status"] != "active" {
            return Err(IntegrationError("invalid search integration lease status"));
        }
        for side in ["original", "applied"] {
            let states = &value[side];
            if !states["features_table_present"].is_boolean() {
                return Err(IntegrationError("invalid search integration lease"));
            }
            for field in [ROOT, DOTTED] {
                let record = &states[field];
                if record.as_object().is_none_or(|object| object.len() != 2)
                    || !record["present"].is_boolean()
                    || !record
                        .as_object()
                        .is_some_and(|object| object.contains_key("value"))
                {
                    return Err(IntegrationError("invalid search integration lease"));
                }
                if (record["present"] == false && !record["value"].is_null())
                    || (record["present"] == true
                        && if field == ROOT {
                            !record["value"].is_string()
                        } else {
                            !record["value"].is_boolean()
                        })
                {
                    return Err(IntegrationError("invalid search integration lease"));
                }
            }
        }
        Ok(Some(value))
    }
    fn write_lease(&self, lease: &Value) -> Result<(), IntegrationError> {
        let bytes = serde_json::to_vec_pretty(lease)
            .map_err(|_| IntegrationError("unable to write search integration lease"))?;
        emp_state::filesystem::atomic_write_private_state(&self.lease, &bytes)
            .map_err(|_| IntegrationError("unable to write search integration lease"))
    }
    /// The application holds the integration operation lock around this call.
    pub fn apply(&self, enabled: bool) -> Result<(), IntegrationError> {
        if !enabled {
            return self.restore();
        }
        let mut config = CodexToml::read(&self.config)?;
        let current = states(&config.body)?;
        let original = if let Some(lease) = self.read_lease()? {
            if same_search_fields(&current, &lease["applied"]) {
                return Ok(());
            }
            original_fields(&current, &lease)?
        } else {
            current
        };
        let desired = json!({ROOT:field(Some(json!("live"))),DOTTED:field(Some(json!(true)))});
        apply_states(&mut config.body, &desired)?;
        self.write_lease(&json!({"schema":SCHEMA,"version":1,"config_path":absolute(&self.config)?.to_string_lossy(),"status":"active","original":original,"applied":states(&config.body)?}))?;
        config.save(&self.config)?;
        let applied = states(&CodexToml::read(&self.config)?.body)?;
        if !same_search_fields(&applied, &desired) {
            return Err(IntegrationError("unable to apply Codex standalone search"));
        }
        Ok(())
    }
    pub fn restore(&self) -> Result<(), IntegrationError> {
        let Some(mut lease) = self.read_lease()? else {
            return Ok(());
        };
        let mut config = CodexToml::read(&self.config)?;
        let current = states(&config.body)?;
        let original = original_fields(&current, &lease)?;
        if !same_search_fields(&current, &original) {
            apply_states(&mut config.body, &original)?;
            config.save(&self.config)?;
            if !same_search_fields(&states(&CodexToml::read(&self.config)?.body)?, &original) {
                return Err(IntegrationError("unable to restore Codex search fields"));
            }
        }
        lease["status"] = json!("restored");
        self.write_lease(&lease)
    }
}
fn reject_link(path: &Path) -> Result<(), IntegrationError> {
    if path.is_symlink() {
        Err(IntegrationError(
            "search integration path must not be a symlink",
        ))
    } else {
        Ok(())
    }
}
fn field(value: Option<Value>) -> Value {
    json!({"present":value.is_some(),"value":value})
}
fn same_search_fields(left: &Value, right: &Value) -> bool {
    left[ROOT] == right[ROOT] && left[DOTTED] == right[DOTTED]
}
fn original_fields(current: &Value, lease: &Value) -> Result<Value, IntegrationError> {
    let mut original = lease["original"].clone();
    for key in [ROOT, DOTTED] {
        let applied = &lease["applied"][key];
        if original[key] == *applied {
            original[key] = current[key].clone();
        } else if current[key] != original[key] && current[key] != *applied {
            return Err(IntegrationError("Codex search fields changed outside EMP"));
        }
    }
    Ok(original)
}
fn states(parsed: &DocumentMut) -> Result<Value, IntegrationError> {
    let root = parsed
        .get(ROOT)
        .map(|item| {
            item.as_str()
                .map(|value| json!(value))
                .ok_or(IntegrationError("Codex web_search must be a string"))
        })
        .transpose()?;
    let feature = match parsed.get("features") {
        None => None,
        Some(item) => item
            .as_table_like()
            .ok_or(IntegrationError("Codex features must be a table"))?
            .get(FEATURE)
            .map(|item| {
                item.as_bool()
                    .map(|value| json!(value))
                    .ok_or(IntegrationError(
                        "Codex standalone_web_search must be boolean",
                    ))
            })
            .transpose()?,
    };
    Ok(
        json!({ROOT:field(root),DOTTED:field(feature),"features_table_present":parsed.contains_key("features")}),
    )
}
fn replace(item: Option<&Item>, mut value: toml_edit::Value) -> Item {
    if let Some(old) = item.and_then(Item::as_value) {
        *value.decor_mut() = old.decor().clone();
    }
    Item::Value(value)
}
fn apply_states(parsed: &mut DocumentMut, states: &Value) -> Result<(), IntegrationError> {
    if states[ROOT]["present"] == true {
        let replacement = replace(
            parsed.get(ROOT),
            toml_edit::Value::from(states[ROOT]["value"].as_str().unwrap_or_default()),
        );
        parsed[ROOT] = replacement;
    } else {
        parsed.as_table_mut().remove(ROOT);
    }
    if states[DOTTED]["present"] == true {
        if !parsed.contains_key("features") {
            parsed["features"] = Item::Table(toml_edit::Table::new());
        }
        let table = parsed
            .get_mut("features")
            .and_then(Item::as_table_like_mut)
            .ok_or(IntegrationError("Codex features must be a table"))?;
        let replacement = replace(
            table.get(FEATURE),
            toml_edit::Value::from(states[DOTTED]["value"].as_bool().unwrap_or(false)),
        );
        table.insert(FEATURE, replacement);
    } else if let Some(table) = parsed.get_mut("features").and_then(Item::as_table_like_mut) {
        table.remove(FEATURE);
    }
    if states["features_table_present"] == false
        && parsed
            .get("features")
            .and_then(Item::as_table_like)
            .is_some_and(|table| table.is_empty())
    {
        parsed.as_table_mut().remove("features");
    }
    Ok(())
}
