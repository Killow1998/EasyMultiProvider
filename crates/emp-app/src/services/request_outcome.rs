//! Upstream outcome/accounting for one routed operation. Each terminal outcome
//! updates existing routing feedback, usage and activity exactly once. Downstream
//! delivery belongs to the passive request receipt and cannot rewrite this result.
use super::request_facts;
use crate::app::ServerState;
use emp_core::ResolvedRoute;
use emp_state::usage::{account_owner, reported_usage};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Instant;
mod execution;
mod performance;
mod recording;

#[cfg(all(test, feature = "hotpath"))]
pub(crate) fn profile_request_bytes(body: &Value) -> usize {
    request_facts::request_bytes(body)
}

pub(crate) struct RequestOutcome<'a> {
    state: &'a ServerState,
    identity: Option<crate::services::activity::ActivityIdentity>,
    started: Instant,
    first_token: Option<Instant>,
    event: Value,
    aggregate_owner: Option<String>,
    models: emp_router::model_observation::ModelObservation,
    source_clock: bool,
    buffered: bool,
    finalized: bool,
}
impl<'a> RequestOutcome<'a> {
    pub(crate) fn native_credentials(
        &mut self,
        route: &ResolvedRoute,
        headers: &BTreeMap<String, String>,
        native_account: Option<&str>,
    ) {
        self.owner(&account_owner(headers));
        if route.provider_id == "codex-native" {
            self.event["team_usage"] = native_account
                .and_then(|identity| self.state.backend.team.native_usage_scope(identity))
                .unwrap_or(Value::Null);
        }
    }

    pub(crate) fn new(
        state: &'a ServerState,
        route: &ResolvedRoute,
        body: &Value,
        incoming: &BTreeMap<String, String>,
        owner: Option<&str>,
        operation: &str,
    ) -> Self {
        // Codex startup prewarm tokenizes its input but does not run inference.
        // Use the explicit wire flag, never output_tokens == 0 as a heuristic.
        let memory_kind = request_facts::memory_kind(body, incoming);
        let operation = if operation == "responses" && body["generate"] == false {
            "prewarm"
        } else if operation == "responses" {
            incoming
                .get("X-EMP-Probe")
                .map(String::as_str)
                .or(memory_kind)
                .unwrap_or(operation)
        } else {
            operation
        };
        if operation == "responses" && !super::auto_review::is_guardian_request(incoming) {
            state
                .backend
                .transport
                .image_routes
                .remember(route, body, incoming);
        }
        let category = match route
            .provider
            .value()
            .get("auth_mode")
            .and_then(Value::as_str)
        {
            Some("account") => "subscription",
            Some("forward" | "native") => "native",
            _ => "external",
        };
        let owner = if category == "external" {
            route.provider_id.clone()
        } else {
            owner
                .map(str::to_owned)
                .unwrap_or_else(|| account_owner(incoming))
        };
        let owner = if owner.is_empty() {
            format!("unconfirmed:{}", route.provider_id)
        } else {
            owner
        };
        let turn = body
            .as_object()
            .and_then(|body| emp_history::request_history_anchor(body, incoming).ok())
            .and_then(|anchor| anchor.turn_id)
            .unwrap_or_default();
        let mut event = json!({"route":operation,"usage_category":category,"usage_owner":owner,"upstream_model":route.upstream_model,"route_model":route.requested_model,"usage_turn":turn,"service_tier":body["service_tier"].as_str().filter(|s|!s.is_empty()).unwrap_or("default"),
            "provider_id":route.provider_id,"model_id":route.requested_model,"client_model":body["model"],"resolved_protocol":route.protocol,"dialect":route.dialect,"route_source":route.source,"endpoint_fingerprint":route.endpoint_fingerprint,"deployment_identity":route.deployment_identity,
            "transport":if body["stream"]==true{"sse"}else{"http"},"protocol_decision":"explicit","fallback_reason":"none","model_trace_source":"emp_dispatch","request_bytes":request_facts::request_bytes(body),"performance_schema":5,
            "requested_service_tier":body["service_tier"].as_str().filter(|value|!value.is_empty() && value.chars().count()<=32),
            "reported_service_tier":null,"reported_effort":null,"speed_mode":"unknown"});
        event
            .as_object_mut()
            .unwrap()
            .extend(request_facts::facts(body, incoming, memory_kind));
        if let Some(source) = route.model.value().get("_emp_aggregate_source") {
            event["aggregate_model"] = json!(route.requested_model);
            event["aggregate_source"] = source.clone();
        }
        if operation == "decisions" {
            event["parent_thread_id"] = event["thread_id"].clone();
            event["session_id"] = Value::Null;
            event["thread_id"] = Value::Null;
            event["session_kind"] = json!("decision");
        }
        if emp_state::diagnostics::MODEL_TEST_OPERATIONS.contains(&operation) {
            event["session_id"] = Value::Null;
            event["thread_id"] = Value::Null;
            event["parent_thread_id"] = Value::Null;
            event["session_kind"] = json!("probe");
        }
        if event["request_id"].is_null() {
            event["request_id"] = json!(crate::util::random_hex(8).ok());
        }
        event["attempts"] = json!(0);
        event["retries"] = json!([]);
        event["attempt_routes"] = json!([]);
        event["requested_effort"] = json!(request_facts::reasoning_effort(
            body.get("reasoning"),
            body.get("input"),
            if memory_kind.is_some() {
                None
            } else {
                body.get("client_metadata")
            }
        ));
        if let Some(team) = state.backend.team.usage_scope(state, route) {
            event["team_usage"] = team;
        }
        event["selected_name"] = route
            .model
            .value()
            .get("display_name")
            .cloned()
            .unwrap_or(Value::Null);
        event["provider_name"] = route
            .provider
            .value()
            .get("name")
            .cloned()
            .unwrap_or(Value::Null);
        let record = emp_state::diagnostics::schema::route_record(
            &event,
            &state.backend.diagnostics.journal,
        );
        if let Some(prior) = state
            .backend
            .diagnostics
            .continuation_recovery_from(&record)
        {
            event["continuation_recovery_from"] = json!(prior);
        }
        let started_event = if operation == "prewarm" {
            "model_prewarm_started"
        } else {
            "model_operation_started"
        };
        state.backend.diagnostics.journal.event("info", started_event, &json!({
            "request_id":record["request_id"], "protocol":record["protocol"], "transport":record["transport"],
            "provider_id":record["provider_id"], "model_id":record["model_id"], "route":operation,
        }));
        let identity = crate::services::activity::ActivityIdentity::from_route(route);
        let result = Self {
            aggregate_owner: route
                .model
                .value()
                .get("_emp_aggregate_owner")
                .and_then(Value::as_str)
                .map(str::to_owned),
            state,
            identity,
            started: Instant::now(),
            first_token: None,
            finalized: false,
            event,
            models: Default::default(),
            source_clock: false,
            buffered: crate::services::claude_cli::selected(route),
        };
        result.publish(false);
        result
    }
    pub(crate) fn observe(&mut self, event: &Value) {
        self.observe_event(event, None);
    }
    pub(crate) fn image_credit(&mut self, cost_nanos: Option<i64>) {
        self.event["image_credit_cost_nanos"] = json!(cost_nanos);
    }
    pub(crate) fn observe_upstream(&mut self, event: &Value) {
        self.observe_event(event, Some("upstream"));
    }
    fn observe_event(&mut self, event: &Value, origin: Option<&str>) {
        if self.finalized {
            return;
        }
        let now = Instant::now();
        let response = event
            .get("response")
            .filter(|value| value.is_object())
            .unwrap_or(event);
        let kind = event["type"].as_str().unwrap_or("");
        if let Some(status) = response["status"]
            .as_str()
            .filter(|status| matches!(*status, "completed" | "failed" | "incomplete"))
        {
            self.event["response_status"] = json!(status);
        }
        let (output, tool) = crate::services::events::stream_event_activity(event);
        if output {
            self.event["output_emitted"] = json!(true);
        }
        if tool {
            self.event["tool_activity"] = json!(true);
        }
        if !self.source_clock {
            self.models
                .observe(event, !self.buffered && self.event["transport"] != "http");
            self.first_token = self.models.first_output;
            if self.event["dialect"] == "codex_native" {
                self.update_model_facts();
            }
        }
        if !kind.is_empty() && self.event.get("upstream_first_event_ms").is_none() {
            self.event["upstream_first_event_ms"] =
                json!(now.duration_since(self.started).as_millis() as u64);
        }
        self.event
            .as_object_mut()
            .unwrap()
            .extend(reported_usage(event));
        if kind.is_empty() && self.event["dialect"] == "codex_native" {
            // Native complete responses retain their HTTP boundary verbatim.
        } else if response["status"] == "completed" || kind == "response.completed" {
            self.status(200, "none");
        } else if response["status"] == "incomplete" || kind == "response.incomplete" {
            self.event["error_origin"] = json!(if response["incomplete_details"]["reason"]
                == "interrupted"
            {
                "client"
            } else {
                "upstream"
            });
            self.status(
                200,
                match response["incomplete_details"]["reason"].as_str() {
                    Some("max_output_tokens") => "output_limit",
                    Some("content_filter") => "content_filter",
                    Some("interrupted") => "client_cancelled",
                    _ => "stream_incomplete",
                },
            );
        } else if response["status"] == "failed" || matches!(kind, "response.failed" | "error") {
            let error = &response["error"];
            self.event["error_origin"] = json!(
                origin
                    .or_else(|| error["origin"].as_str().filter(|origin| matches!(
                        *origin,
                        "emp" | "upstream" | "transport" | "claude_cli" | "client"
                    )))
                    .unwrap_or(if self.buffered {
                        "claude_cli"
                    } else {
                        "upstream"
                    })
            );
            self.event["error_code"] = json!(emp_state::diagnostics::schema::id(&error["code"]));
            self.event["failure_reason"] =
                json!(emp_state::diagnostics::schema::id(&error["failure_reason"]));
            self.status(
                event["status"]
                    .as_u64()
                    .or_else(|| error["status"].as_u64())
                    .filter(|status| (400..=599).contains(status))
                    .unwrap_or(502) as u16,
                emp_transport::normalize_error_class(
                    error.get("error_class").and_then(Value::as_str),
                    emp_transport::FailureClass::StreamError,
                )
                .as_str(),
            );
        }
        if matches!(
            event["type"].as_str(),
            Some("response.completed" | "response.incomplete" | "response.failed" | "error")
        ) {
            self.event["terminal_event_observed"] = json!(true);
            self.event["phase"] = json!("terminal_validation");
            self.finish();
        }
    }
    pub(crate) fn started_at(mut self, started: Instant) -> Self {
        self.started = started;
        self
    }
    pub(crate) fn raw_event(&mut self, event: &Value) {
        if self.finalized {
            return;
        }
        self.source_clock = true;
        self.models.observe(event, !self.buffered);
        self.first_token = self.models.first_output;
        self.update_model_facts();
    }
    pub(crate) fn upstream_observation(
        &mut self,
        observation: &emp_router::model_observation::ModelObservation,
    ) {
        if self.finalized {
            return;
        }
        self.source_clock = true;
        self.first_token = observation.first_output;
        // Content timing changes per delta without changing model declarations.
        self.models.last_content = observation.last_content;
        if self.models != *observation {
            self.models = observation.clone();
            self.update_model_facts();
        }
    }
    fn update_model_facts(&mut self) {
        let mut projected = self
            .models
            .project(self.event["upstream_model"].as_str().unwrap_or_default());
        if projected["model_name_status"] == "same"
            && self.event["client_model"].as_str().is_some_and(|selected| {
                !selected.is_empty() && Some(selected) != self.event["upstream_model"].as_str()
            })
        {
            projected["model_name_status"] = json!("mapped");
        }
        self.event
            .as_object_mut()
            .unwrap()
            .extend(projected.as_object().unwrap().clone());
        self.publish(false);
    }
    pub(crate) fn transport(mut self, transport: &str) -> Self {
        self.event["transport"] = json!(transport);
        self.publish(false);
        self
    }
    pub(crate) fn status(&mut self, status: u16, error: &str) {
        self.event["status"] = json!(status);
        self.event["error_class"] = json!(error);
        self.event["success"] = json!((200..300).contains(&status) && error == "none");
    }
    pub(crate) fn http_status(&mut self, status: u16) {
        self.status(
            status,
            if (200..300).contains(&status) {
                "none"
            } else {
                emp_transport::status_error_class(Some(status)).as_str()
            },
        );
    }
    pub(crate) fn router_error(&mut self, error: &emp_router::RouterError) {
        self.event["error_origin"] = json!(crate::services::error_origin::router(error));
        self.status(error.status(), error.error_class().as_str());
        self.event["failure_reason"] = json!(error.failure_reason());
        self.event["retry_after_seconds"] = json!(error.retry_after_seconds());
        if error.kind() == emp_router::RouterErrorKind::Upstream {
            self.upstream_error_detail(&error.to_string());
        }
    }
    fn upstream_error_detail(&self, message: &str) {
        self.state.backend.diagnostics.journal.event("warn", "upstream_request_rejected", &json!({
            "request_id": self.event["request_id"], "provider_id": self.event["provider_id"],
            "upstream_model": self.event["upstream_model"], "status": self.event["status"],
            "error_code": self.event["error_code"], "failure_reason": self.event["failure_reason"],
            "upstream_message": message,
        }));
    }
    pub(crate) fn native_error(&mut self, error: &emp_router::native_http::NativeHttpError) {
        self.event["error_origin"] = error.body["error"]["origin"].clone();
        self.status(
            error.status,
            error.body["error"]["type"]
                .as_str()
                .unwrap_or_else(|| emp_transport::status_error_class(Some(error.status)).as_str()),
        );
        self.event["failure_reason"] = error.body["error"]["failure_reason"].clone();
        self.event["retry_after_seconds"] =
            json!(error.body["error"]["retry_after_seconds"].as_u64());
        self.event["error_code"] = error.body["error"]
            .get("upstream_code")
            .unwrap_or(&error.body["error"]["code"])
            .clone();
        if self.event["error_origin"] == "upstream" {
            self.upstream_error_detail(error.body["error"]["message"].as_str().unwrap_or_default());
        }
    }
    pub(crate) fn disconnected(&mut self) {
        self.event["error_origin"] = json!("client");
        self.event["status"] = Value::Null;
        self.event["error_class"] = json!("client_disconnect");
        self.event["success"] = json!(false);
    }
    pub(crate) fn interrupted(&mut self) {
        self.event["error_origin"] = json!("client");
        self.event["status"] = json!(200);
        self.event["error_class"] = json!("client_cancelled");
        self.event["failure_reason"] = json!("interrupted");
        self.event["response_status"] = json!("incomplete");
        self.event["success"] = json!(false);
        self.finish();
    }
    pub(crate) fn finish(&mut self) {
        if !self.finalized {
            let duration_ms = self.started.elapsed().as_millis() as u64;
            self.event["duration_ms"] = json!(duration_ms);
            if self.event["route"] == "prewarm" {
                self.state.backend.diagnostics.journal.event(
                    "info",
                    "model_prewarm_finished",
                    &json!({"request_id":self.event["request_id"],"model_id":self.event["model_id"],
                        "duration_ms":duration_ms,"success":self.event["success"],
                        "error_class":self.event["error_class"],"generate":false}),
                );
                self.finalized = true;
                return;
            }
            self.record_performance(duration_ms);
            if let Some(owner) = &self.aggregate_owner {
                self.state
                    .backend
                    .aggregate_availability
                    .record_source_result(
                        owner,
                        self.event["success"] == true,
                        self.event["failure_reason"].as_str().unwrap_or_default(),
                        self.event["error_class"].as_str().unwrap_or_default(),
                    );
            }
            if matches!(
                emp_state::usage::call_state(&self.event),
                "completed" | "failed"
            ) {
                self.state.backend.auto_review.record_result(
                    self.event["client_model"].as_str().unwrap_or_default(),
                    self.event["provider_id"].as_str().unwrap_or_default(),
                    self.event["success"] == true,
                    self.event["failure_reason"].as_str().unwrap_or_default(),
                    self.event["error_class"].as_str().unwrap_or_default(),
                );
            }
            self.update_model_facts();
            if let Some(identity) = &self.identity {
                self.event["account_id"] = json!(identity.account_id);
            }
            crate::services::memory_routing::observe(self.state, &self.event);
            crate::services::observation::record_completion(self.state, &self.event);
            self.persist_call();
            self.publish(true);
            self.finalized = true;
        }
    }

    fn publish(&self, finished: bool) {
        if self.event["route"] == "prewarm" {
            return;
        }
        self.state
            .backend
            .activity
            .observe_request(&self.event, self.identity.as_ref(), finished);
    }
}
impl Drop for RequestOutcome<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}
