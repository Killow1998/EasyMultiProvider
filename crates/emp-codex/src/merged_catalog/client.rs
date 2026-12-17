use serde_json::Value;

pub fn client_catalog(config: &Value, mut catalog: Value) -> Value {
    let mut malformed = Vec::new();
    for (index, model) in catalog["models"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if !model["slug"].is_string() {
            malformed.push((index, std::mem::replace(model, serde_json::json!({}))));
        }
    }
    let mut catalog = emp_state::config::client_catalog(config, catalog);
    for (index, model) in malformed {
        catalog["models"][index] = model;
    }
    catalog
}
