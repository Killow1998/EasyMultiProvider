use super::*;

pub async fn discover_generic_models(
    client: &HttpClient,
    provider: &Map<String, Value>,
    official_models: &OfficialModels,
) -> Result<Vec<Value>, RouterError> {
    discover_generic_models_for_client(client, provider, official_models, None).await
}

pub(super) async fn discover_generic_models_for_client(
    client: &HttpClient,
    provider: &Map<String, Value>,
    official_models: &OfficialModels,
    codex_client_version: Option<&str>,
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
    let host = Url::parse(base)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    if host.as_deref() == Some("openrouter.ai") {
        get_json(client, &format!("{base}/key"), headers.clone(), &mut budget).await?;
    }
    let list_url = format!("{base}/models");
    let codex_pool = provider.get("cpa").and_then(Value::as_str) == Some("codex");
    let value = if let Some(version) = codex_client_version.filter(|_| codex_pool) {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_version", version)
            .finish();
        let mut codex_headers = headers.clone();
        codex_headers.insert("User-Agent".into(), format!("codex_cli_rs/{version}"));
        match get_json(
            client,
            &format!("{list_url}?{query}"),
            codex_headers,
            &mut budget,
        )
        .await
        {
            Ok(value)
                if ["models", "data"]
                    .into_iter()
                    .any(|field| value.get(field).is_some_and(Value::is_array)) =>
            {
                value
            }
            Err(error)
                if error.kind() == RouterErrorKind::Protocol
                    || matches!(error.status(), 400 | 404 | 422) =>
            {
                get_json(client, &list_url, headers, &mut budget).await?
            }
            Err(error) => return Err(error),
            Ok(_) => get_json(client, &list_url, headers, &mut budget).await?,
        }
    } else {
        get_json(client, &list_url, headers, &mut budget).await?
    };
    project_models(&value, codex_pool)
        .map(|models| official_models.enrich_discovered_models(provider, models))
}

pub fn project_generic_models(value: &Map<String, Value>) -> Result<Vec<Value>, RouterError> {
    project_models(value, false)
}

fn project_models(value: &Map<String, Value>, codex_pool: bool) -> Result<Vec<Value>, RouterError> {
    let codex_catalog = value
        .get("models")
        .and_then(Value::as_array)
        .filter(|_| codex_pool);
    let items = codex_catalog.or_else(|| value.get("data").and_then(Value::as_array));
    let mut result = Vec::new();
    for item in items.into_iter().flatten() {
        if result.len() >= MAX_DISCOVERED_MODELS {
            return Err(model_count_error());
        }
        let Some(item) = item.as_object() else {
            continue;
        };
        let id = if codex_catalog.is_some() {
            item.get("slug")
                .and_then(Value::as_str)
                .filter(|slug| valid_model_id(slug))
                .map(str::to_owned)
        } else {
            model_id(item.get("id"))
        };
        let Some(model_id) = id else {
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
        let (mut supports_reasoning, mut reasoning_levels) = advertised_reasoning(item);
        if codex_pool
            && (item.get("supports_reasoning") == Some(&Value::Bool(false))
                || ["supported_reasoning_levels", "reasoning_levels"]
                    .into_iter()
                    .any(|field| {
                        item.get(field)
                            .and_then(Value::as_array)
                            .is_some_and(Vec::is_empty)
                    }))
        {
            supports_reasoning = Some(false);
            reasoning_levels.clear();
        }
        let supports_summaries = advertised_reasoning_summaries(item).or_else(|| {
            codex_pool
                .then(|| {
                    item.get("supports_reasoning_summary_parameter")
                        .and_then(Value::as_bool)
                })
                .flatten()
        });
        let parameters = item
            .get("supported_parameters")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|value| trim_whitespace(value).to_lowercase())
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
                declared_source(
                    !reasoning_levels.is_empty()
                        || (codex_pool && supports_reasoning == Some(false)),
                ),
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
        } else if context > 0 && codex_catalog.is_some() {
            capability_sources.insert("context_window".into(), source("catalog"));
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
        if codex_pool {
            let maximum = positive_int(item.get("max_context_window"));
            if maximum > 0 {
                entry["codex_max_context_window"] = maximum.into();
            }
            let declared_priority = item
                .get("service_tiers")
                .and_then(Value::as_array)
                .map(|tiers| {
                    tiers
                        .iter()
                        .any(|tier| tier == "priority" || tier["id"] == "priority")
                })
                .or_else(|| {
                    item.get("additional_speed_tiers")
                        .and_then(Value::as_array)
                        .map(|_| false)
                });
            if let Some(priority) = declared_priority {
                entry["codex_priority"] = priority.into();
            }
        }
        result.push(entry);
    }
    Ok(result)
}
