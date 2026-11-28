use serde_json::{Value, json};
use std::{fmt::Write, sync::Arc};

#[derive(Clone)]
pub struct ConfigurationSnapshot {
    pub config: Arc<Value>,
    instance: Arc<str>,
    revision: u64,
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
        })
    }

    pub fn publish(&mut self, config: Value) {
        self.config = Arc::new(config);
        self.revision += 1;
    }

    pub fn matches(&self, payload: &Value) -> bool {
        payload["instance"].as_str() == Some(&self.instance)
            && payload["revision"].as_u64() == Some(self.revision)
    }

    pub fn stamp(&self, mut payload: Value) -> Value {
        payload["instance"] = json!(&*self.instance);
        payload["revision"] = json!(self.revision);
        payload
    }
}
