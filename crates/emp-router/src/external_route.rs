use super::*;

const MAX_ANTHROPIC_PASSTHROUGH_BYTES: usize = 12 * 1024 * 1024;

impl<'a> ExternalRouter<'a> {
    pub const fn new(
        client: &'a HttpClient,
        load_official_models: fn() -> emp_domain::official_models::OfficialModels,
    ) -> Self {
        Self {
            client,
            cancelled: None,
            load_official_models,
            gemini_signatures: None,
            deepseek_reasoning: None,
        }
    }

    pub fn with_gemini_signatures(
        mut self,
        store: std::sync::Arc<dyn emp_domain::SignatureStore>,
    ) -> Self {
        self.gemini_signatures = Some(store);
        self
    }

    pub fn with_cancellation(mut self, cancelled: &'a (dyn Fn() -> bool + Sync)) -> Self {
        self.cancelled = Some(cancelled);
        self
    }

    pub fn with_deepseek_reasoning(
        mut self,
        codec: std::sync::Arc<dyn DeepSeekReasoningCodec>,
    ) -> Self {
        self.deepseek_reasoning = Some(codec);
        self
    }

    fn deepseek_reasoning(
        &self,
        route: &ResolvedRoute,
        endpoint: &str,
        body: &Value,
        incoming: &BTreeMap<String, String>,
    ) -> (Option<deepseek::ReasoningContext>, BTreeMap<usize, Value>) {
        let context = deepseek::ReasoningContext::for_route(
            route,
            endpoint,
            body,
            incoming,
            self.deepseek_reasoning.as_ref(),
        );
        let reasoning = context
            .as_ref()
            .map(|context| context.restore(body))
            .unwrap_or_default();
        (context, reasoning)
    }

    pub fn project_payload(
        &self,
        route: &ResolvedRoute,
        body: &Value,
        incoming: &BTreeMap<String, String>,
    ) -> Result<Value, RouterError> {
        if !deepseek::preserves_deepseek_reasoning(route) {
            return project_external_payload(route, body);
        }
        let mut tools = external_tools(route);
        let prepared = tools.prepare_or_borrow(body).map_err(tool_request_error)?;
        let body = prepared.as_ref();
        let endpoint = external_endpoint(route)?;
        let (_, reasoning) = self.deepseek_reasoning(route, &endpoint, body, incoming);
        project_prepared_external_payload(route, body, reasoning)
    }

    fn check_cancelled(&self) -> Result<(), RouterError> {
        if self.cancelled.is_some_and(|cancelled| cancelled()) {
            return Err(RouterError::new(
                RouterErrorKind::Transport,
                499,
                FailureClass::ClientDisconnect,
                None,
                None,
                "client disconnected",
            ));
        }
        Ok(())
    }

    pub async fn execute_complete(
        &self,
        route: &ResolvedRoute,
        body: &Value,
        incoming: &BTreeMap<String, String>,
        ids: &ProjectionIds,
    ) -> Result<CompleteResponse, RouterError> {
        request_policy::validate(route, body, false)?;
        let mut tools = external_tools(route);
        let prepared = tools.prepare_or_borrow(body).map_err(tool_request_error)?;
        let body = prepared.as_ref();
        let (endpoint, headers) = self.target(route, false).await?;
        let (mut deepseek_reasoning, retained_reasoning) =
            self.deepseek_reasoning(route, &endpoint, body, incoming);
        let mut payload = project_prepared_external_payload(route, body, retained_reasoning)?;
        let gemini = vertex::GeminiContext::for_route(route, self.gemini_signatures.as_ref())?;
        if let Some(context) = &gemini {
            context.restore(&mut payload)?;
        }
        let native_gemini = route.provider.value()["auth_mode"] == "vertex_api_key";
        if native_gemini {
            payload = vertex::gemini_request(
                &payload,
                Some(route.model.value()),
                self.load_official_models,
            )?;
        }
        let response = self.send(&endpoint, headers, payload, false).await?;
        let status = response.status();
        let content_type = response
            .header("content-type")
            .unwrap_or("application/json")
            .to_owned();
        let mut observation = crate::model_observation::ModelObservation::default();
        observation.observe_headers(response.headers());
        let retry_after_seconds = retry_after::parse(response.header("retry-after"));
        if !(200..300).contains(&status) {
            let raw = response
                .read_prefix(MAX_UPSTREAM_ERROR_BYTES)
                .await
                .map_err(transport_error)?;
            return Err(upstream_error(status, &raw, retry_after_seconds));
        }
        let raw = response
            .read_limited(MAX_UPSTREAM_BODY_BYTES)
            .await
            .map_err(transport_error)?;
        let mut upstream: Value = serde_json::from_slice(&raw).map_err(|_| {
            RouterError::new(
                RouterErrorKind::Protocol,
                502,
                FailureClass::ProtocolError,
                Some("invalid_upstream_json".to_owned()),
                None,
                "upstream response is not valid JSON",
            )
        })?;
        if route.protocol == Protocol::ChatCompletions && !native_gemini {
            errors::check_chat_error(&upstream)?;
        }
        if native_gemini {
            upstream = emp_protocol::gemini::complete(&upstream, ids.response_id())
                .map_err(gemini_error)?;
        }
        if let Some(context) = &gemini
            && let Some(calls) = upstream
                .pointer("/choices/0/message/tool_calls")
                .and_then(Value::as_array)
        {
            for call in calls {
                context.remember(call)?;
            }
        }
        let canonical_custom_names = custom_tool_names(body);
        let custom_name_refs = canonical_custom_names
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        observation.observe(&upstream, false);
        let mut projected = match route.protocol {
            Protocol::Auto => return Err(unresolved_protocol()),
            Protocol::ChatCompletions => response_from_chat(
                &upstream,
                &route.requested_model,
                &custom_name_refs,
                &ids.chat()?,
            )
            .map(|projection| projection.response)
            .map_err(protocol_error)?,
            Protocol::AnthropicMessages => response_from_anthropic(
                &upstream,
                &route.requested_model,
                &custom_name_refs,
                &mut ids.anthropic(),
            )
            .map_err(anthropic_error)?,
            Protocol::Responses => {
                validate_responses_body(&upstream, true).map_err(responses_validation_error)?;
                upstream
            }
        };
        if let Some(context) = &mut deepseek_reasoning {
            context.protect_response(&mut projected, true);
        }
        let names = if route.protocol == Protocol::Responses {
            portable_custom_tool_names(body).map_err(portable_request_error)?
        } else {
            Default::default()
        };
        let model = route.model.value();
        let projected = project_portable_response(
            &projected,
            &names,
            model
                .get("_emp_preserve_reasoning_summary")
                .and_then(Value::as_bool)
                == Some(true),
            deepseek_reasoning.is_some()
                || model
                    .get("_emp_preserve_reasoning_state")
                    .and_then(Value::as_bool)
                    == Some(true),
        )
        .map_err(portable_response_error)?;
        if route.protocol == Protocol::Responses {
            validate_responses_body(&projected, true).map_err(responses_validation_error)?;
        }
        Ok(CompleteResponse {
            observation,
            status,
            content_type,
            body: tools
                .restore_response(projected)
                .map_err(tool_response_error)?,
        })
    }

    /// Preserve native Anthropic request and response bytes through configured transport and credentials;
    /// EMP owns only the upstream model and routing/auth headers, and allow-lists caller protocol headers.
    pub async fn execute_anthropic_passthrough(
        &self,
        route: &ResolvedRoute,
        body: &Value,
        _incoming: &BTreeMap<String, String>,
        protocol_headers: &BTreeMap<String, String>,
        mut observe: impl FnMut(&Value),
    ) -> Result<PassthroughResponse, RouterError> {
        if route.protocol != Protocol::AnthropicMessages {
            return Err(RouterError::new(
                RouterErrorKind::UnsupportedProtocol,
                501,
                FailureClass::ProtocolRejection,
                Some("claude_cli_requires_anthropic_messages".to_owned()),
                None,
                "Claude Code CLI requires an Anthropic Messages provider route",
            ));
        }
        let source = body
            .as_object()
            .ok_or_else(|| invalid_request("Anthropic Messages body must be an object"))?;
        if source.get("stream").and_then(Value::as_bool) != Some(true) {
            return Err(invalid_request(
                "Claude Code CLI Messages request must stream",
            ));
        }
        if source
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(invalid_request("Anthropic Messages model is required"));
        }

        let provider = route.provider.value();
        let target = endpoint(provider, Protocol::AnthropicMessages)?;
        let mut headers = upstream_headers(provider, Protocol::AnthropicMessages)?;
        headers.insert("Accept".to_owned(), "text/event-stream".to_owned());
        for name in ["anthropic-beta", "anthropic-version"] {
            if headers.contains_key(name) {
                continue;
            }
            let Some((_, value)) = protocol_headers
                .iter()
                .find(|(header, _)| header.eq_ignore_ascii_case(name))
            else {
                continue;
            };
            if value.len() > 8192
                || value
                    .bytes()
                    .any(|byte| byte.is_ascii_control() || byte == b'\r' || byte == b'\n')
            {
                return Err(invalid_request("invalid Anthropic protocol header"));
            }
            headers.insert(name.to_owned(), value.clone());
        }

        let mut upstream_body = body.clone();
        let model = route.upstream_model.as_str();
        let suffix = model.len().saturating_sub(4);
        let model = if model
            .get(suffix..)
            .is_some_and(|tag| tag.eq_ignore_ascii_case("[1m]"))
        {
            &model[..suffix]
        } else {
            model
        };
        if model.is_empty() {
            return Err(invalid_request("Anthropic upstream model is required"));
        }
        upstream_body["model"] = Value::String(model.to_owned());
        let encoded = request_encoding::encode_projected_request(&upstream_body);
        let mut response = self
            .client
            .open(HttpMethod::Post, &target, headers, Some(encoded), true)
            .await
            .map_err(transport_error)?;
        let status = response.status();
        let content_type = response
            .header("content-type")
            .unwrap_or("text/event-stream")
            .to_owned();
        let retry_after_seconds = retry_after::parse(response.header("retry-after"));
        if !(200..300).contains(&status) {
            let raw = response
                .read_prefix(MAX_UPSTREAM_ERROR_BYTES)
                .await
                .map_err(transport_error)?;
            return Err(upstream_error(status, &raw, retry_after_seconds));
        }
        let mut raw = Vec::new();
        let mut parser = SseJsonParser::new();
        let streaming = content_type.contains("text/event-stream");
        while let Some(chunk) = response.next_chunk().await.map_err(transport_error)? {
            if raw.len() + chunk.len() > MAX_ANTHROPIC_PASSTHROUGH_BYTES {
                return Err(upstream_body_too_large());
            }
            if streaming {
                for event in parser.push(&chunk).map_err(sse_transport_error)? {
                    observe(&Value::Object(event));
                }
            }
            raw.extend_from_slice(&chunk);
        }
        if streaming {
            for event in parser.finish().map_err(sse_transport_error)? {
                observe(&Value::Object(event));
            }
        }
        Ok(PassthroughResponse {
            status,
            content_type,
            body: raw,
        })
    }

    pub async fn open_stream(
        &self,
        route: &ResolvedRoute,
        body: &Value,
        incoming: &BTreeMap<String, String>,
        ids: &ProjectionIds,
    ) -> Result<ExternalStream, RouterError> {
        let request_started = std::time::Instant::now();
        request_policy::validate(route, body, true)?;
        let mut tools = external_tools(route);
        let prepared = tools.prepare_or_borrow(body).map_err(tool_request_error)?;
        let body = prepared.as_ref();
        let (endpoint, mut headers) = self.target(route, true).await?;
        headers.insert("Accept".to_owned(), "text/event-stream".to_owned());
        let (deepseek_reasoning, retained_reasoning) =
            self.deepseek_reasoning(route, &endpoint, body, incoming);
        let mut payload = project_prepared_external_payload(route, body, retained_reasoning)?;
        let gemini = vertex::GeminiContext::for_route(route, self.gemini_signatures.as_ref())?;
        if let Some(context) = &gemini {
            context.restore(&mut payload)?;
        }
        let native_gemini = route.provider.value()["auth_mode"] == "vertex_api_key";
        if native_gemini {
            payload = vertex::gemini_request(
                &payload,
                Some(route.model.value()),
                self.load_official_models,
            )?;
        } else {
            payload["stream"] = Value::Bool(true);
        }
        let canonical_custom_names = custom_tool_names(body);
        let custom_name_refs = canonical_custom_names
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let model = route.model.value();
        let preserve_summary = model
            .get("_emp_preserve_reasoning_summary")
            .and_then(Value::as_bool)
            == Some(true);
        let preserve_state = deepseek_reasoning.is_some()
            || model
                .get("_emp_preserve_reasoning_state")
                .and_then(Value::as_bool)
                == Some(true);
        let names = if route.protocol == Protocol::Responses {
            portable_custom_tool_names(body).map_err(portable_request_error)?
        } else {
            Default::default()
        };
        let projection = match route.protocol {
            Protocol::Auto => return Err(unresolved_protocol()),
            Protocol::ChatCompletions => {
                if !native_gemini {
                    payload["stream_options"] = serde_json::json!({"include_usage": true});
                }
                let stream = ChatStream::new(&route.requested_model, ids.chat()?)
                    .with_custom_names(&custom_name_refs);
                if native_gemini {
                    StreamProjection::Gemini {
                        source: emp_protocol::gemini::Stream::new(ids.response_id()),
                        chat: stream,
                    }
                } else {
                    StreamProjection::Chat(stream)
                }
            }
            Protocol::AnthropicMessages => {
                let stream = AnthropicStream::new(
                    &route.requested_model,
                    ids.anthropic(),
                    &custom_name_refs,
                );
                StreamProjection::Anthropic(stream)
            }
            Protocol::Responses => StreamProjection::Responses {
                saw_terminal: false,
            },
        };
        let response = self.send(&endpoint, headers, payload, true).await?;
        let status = response.status();
        let retry_after_seconds = retry_after::parse(response.header("retry-after"));
        if !(200..300).contains(&status) {
            let raw = response
                .read_prefix(MAX_UPSTREAM_ERROR_BYTES)
                .await
                .map_err(transport_error)?;
            return Err(upstream_error(status, &raw, retry_after_seconds));
        }
        let declared_sse = response
            .header("content-type")
            .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
        if let Some(length) = response.header("content-length") {
            let length = length.parse::<usize>().map_err(|_| {
                RouterError::new(
                    RouterErrorKind::Protocol,
                    502,
                    FailureClass::ProtocolError,
                    Some("invalid_content_length".to_owned()),
                    None,
                    "upstream stream has invalid Content-Length",
                )
            })?;
            if length > MAX_UPSTREAM_BODY_BYTES {
                return Err(upstream_body_too_large());
            }
        }
        let mut observation = crate::model_observation::ModelObservation::default();
        observation.observe_headers(response.headers());
        let mut stream = ExternalStream {
            request_started,
            observation,
            response: Some(response),
            parser: Some(SseJsonParser::new()),
            projection,
            output: PortableStreamProjector::new(names, preserve_summary, preserve_state),
            tools,
            pending: VecDeque::new(),
            generated: None,
            raw_body: Vec::new(),
            stream_bytes: 0,
            saw_sse: false,
            declared_sse,
            finished: false,
            failure: None,
            ids: ids.clone(),
            gemini,
            deepseek_reasoning,
        };
        match &mut stream.projection {
            StreamProjection::Chat(projector)
            | StreamProjection::Gemini {
                chat: projector, ..
            } => {
                stream
                    .pending
                    .push_back(projector.start_event().map_err(protocol_error)?.into());
            }
            StreamProjection::Anthropic(projector) => {
                stream
                    .pending
                    .push_back(projector.start_event().map_err(anthropic_error)?.into());
            }
            StreamProjection::Responses { .. } => {}
        }
        Ok(stream)
    }

    async fn send(
        &self,
        endpoint: &str,
        headers: BTreeMap<String, String>,
        payload: Value,
        stream: bool,
    ) -> Result<emp_transport::HttpResponse, RouterError> {
        let encoded = request_encoding::encode_projected_request(&payload);
        drop(payload);
        self.check_cancelled()?;
        self.client
            .open(HttpMethod::Post, endpoint, headers, Some(encoded), stream)
            .await
            .map_err(transport_error)
    }

    async fn target(
        &self,
        route: &ResolvedRoute,
        stream: bool,
    ) -> Result<(String, BTreeMap<String, String>), RouterError> {
        let provider = route.provider.value();
        if provider.contains_key("vertex") {
            self.check_cancelled()?;
            Ok((
                vertex::endpoint(route, stream)?,
                vertex::headers(self.client, provider).await?,
            ))
        } else {
            Ok((
                external_endpoint(route)?,
                upstream_headers(provider, route.protocol)?,
            ))
        }
    }
}
