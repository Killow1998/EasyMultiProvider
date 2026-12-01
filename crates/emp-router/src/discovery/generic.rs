//! Generic provider model discovery and projection.

use super::*;

pub async fn discover_generic_models(
    client: &HttpClient,
    provider: &Map<String, Value>,
) -> Result<Vec<Value>, RouterError> {
    if provider.get("auth_mode").and_then(Value::as_str) != Some("api_key") {
        return Err(discovery_error(
            RouterErrorKind::InvalidRequest,
            400,
            FailureClass::RouterError,
            "provider discovery requires an API key",
        ));
    }
    let key = provider
        .get("api_key")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if key.is_empty() {
        return Err(discovery_error(
            RouterErrorKind::MissingCredential,
            503,
            FailureClass::Auth,
            "provider API key is not configured",
        ));
    }
    let base = provider
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_end_matches('/');
    if base.is_empty() {
        return Err(discovery_error(
            RouterErrorKind::InvalidRequest,
            400,
            FailureClass::RouterError,
            "provider base URL is missing",
        ));
    }
    let base = ["/chat/completions", "/responses"]
        .into_iter()
        .find_map(|suffix| base.strip_suffix(suffix))
        .unwrap_or(base);
    let headers = bearer_discovery_headers(key);
    let mut budget = DiscoveryBudget::new();
    // OpenRouter lists models without checking the key, so ask about the key first.
    let host = Url::parse(base)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    if host.as_deref() == Some("openrouter.ai") {
        get_json(client, &format!("{base}/key"), headers.clone(), &mut budget).await?;
    }
    let value = get_json(client, &format!("{base}/models"), headers, &mut budget).await?;
    project_generic_models(&value).map(|models| enrich_discovered_models(provider, models))
}

pub fn project_generic_models(value: &Map<String, Value>) -> Result<Vec<Value>, RouterError> {
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut result = Vec::new();
    for item in items {
        if result.len() >= MAX_DISCOVERED_MODELS {
            return Err(model_count_error());
        }
        let Some(item) = item.as_object() else {
            continue;
        };
        let Some(model_id) = model_id(item.get("id")) else {
            continue;
        };
        let total_context = positive_int(first_truthy(item, &["context_window", "context_length"]));
        let max_input = positive_int(first_truthy(item, &["max_input_tokens", "inputTokenLimit"]));
        let context = if total_context > 0 {
            total_context
        } else {
            max_input
        };
        let architecture = item.get("architecture");
        let mut flag_modalities = vec![json!("text")];
        let mut has_modality_flags = false;
        for (field, modality) in [
            ("supports_image_in", "image"),
            ("supports_video_in", "video"),
        ] {
            if let Some(supported) = item.get(field).and_then(Value::as_bool) {
                has_modality_flags |= modality == "image";
                if supported {
                    flag_modalities.push(json!(modality));
                }
            }
        }
        let flag_modalities = has_modality_flags.then_some(Value::Array(flag_modalities));
        let raw_input = non_null(item.get("input_modalities"))
            .or_else(|| non_null(item.get("inputModalities")))
            .or_else(|| non_null(architecture.and_then(|value| value.get("input_modalities"))))
            .or(flag_modalities.as_ref());
        let raw_output = non_null(item.get("output_modalities"))
            .or_else(|| non_null(item.get("outputModalities")))
            .or_else(|| architecture.and_then(|value| value.get("output_modalities")));
        let (input_modalities, input_source) = discovered_modalities(raw_input);
        let (output_modalities, output_source) = discovered_modalities(raw_output);
        let raw_image_detail = item
            .get("supports_image_detail_original")
            .or_else(|| architecture.and_then(|value| value.get("supports_image_detail_original")));
        let supports_image_detail = raw_image_detail.and_then(Value::as_bool).unwrap_or(false);
        let (supports_reasoning, reasoning_levels) = advertised_reasoning(item);
        let supports_summaries = advertised_reasoning_summaries(item);
        let parameters = item
            .get("supported_parameters")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|value| trim_model_field(value).to_lowercase())
            .collect::<BTreeSet<_>>();
        let mut capabilities = Map::new();
        let mut extra_sources = Map::new();
        for (parameter, field) in [
            ("tools", "structured_tools"),
            ("parallel_tool_calls", "parallel_tools"),
        ] {
            if parameters.contains(parameter) {
                capabilities.insert(field.to_owned(), Value::Bool(true));
                extra_sources.insert(field.to_owned(), source("advertised"));
            }
        }
        if parameters.contains("structured_outputs") || parameters.contains("response_format") {
            capabilities.insert("structured_output".to_owned(), Value::Bool(true));
            extra_sources.insert("structured_output".to_owned(), source("advertised"));
        }
        if let Some(streaming) = item.get("streaming").and_then(Value::as_bool) {
            capabilities.insert("streaming".to_owned(), Value::Bool(streaming));
            extra_sources.insert("streaming".to_owned(), source("advertised"));
        }
        let output_limit = ["output_limit", "max_output_tokens", "max_tokens"]
            .into_iter()
            .find_map(|field| {
                let value = positive_int(item.get(field));
                (value > 0).then_some(value)
            })
            .unwrap_or_else(|| {
                item.get("top_provider")
                    .and_then(Value::as_object)
                    .map(|provider| positive_int(provider.get("max_completion_tokens")))
                    .unwrap_or(0)
            });
        let display_value = first_truthy(item, &["display_name", "name"]);
        let display_name = model_text(display_value, &model_id)?;
        let description = model_text(item.get("description"), "")?;

        let mut capability_sources = Map::from_iter([
            (
                "supports_reasoning".to_owned(),
                declared_source(supports_reasoning.is_some()),
            ),
            (
                "supports_reasoning_summaries".to_owned(),
                declared_source(supports_summaries.is_some()),
            ),
            (
                "reasoning_levels".to_owned(),
                declared_source(!reasoning_levels.is_empty()),
            ),
            ("input_modalities".to_owned(), input_source),
            ("output_modalities".to_owned(), output_source),
            (
                "supports_image_detail_original".to_owned(),
                declared_source(raw_image_detail.is_some_and(Value::is_boolean)),
            ),
            ("context_window".to_owned(), declared_source(context > 0)),
            (
                "max_input_tokens".to_owned(),
                declared_source(max_input > 0),
            ),
            ("output_limit".to_owned(), declared_source(output_limit > 0)),
        ]);
        if context > 0 && total_context == 0 {
            capability_sources.get_mut("context_window").unwrap()["input_only"] = true.into();
        }
        capability_sources.extend(extra_sources);
        let mut entry = json!({
            "upstream_id": model_id,
            "display_name": display_name,
            "description": description,
            "context_window": context,
            "max_input_tokens": max_input,
            "output_limit": output_limit,
            "supports_reasoning": supports_reasoning,
            "supports_reasoning_summaries": supports_summaries,
            "reasoning_levels": reasoning_levels,
            "input_modalities": input_modalities,
            "output_modalities": output_modalities,
            "supports_image_detail_original": supports_image_detail,
            "capability_sources": capability_sources,
            "created_at": created_timestamp(first_truthy(item, &["created", "created_at", "updated_at"])),
        });
        if !capabilities.is_empty() {
            entry["capabilities"] = Value::Object(capabilities);
        }
        result.push(entry);
    }
    Ok(result)
}
