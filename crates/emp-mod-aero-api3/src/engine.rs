mod compact;
mod tools;

use crate::{
    http::{Error, RESPONSES, callback::RoleCallback, events::Output},
    profiles::Profile,
};
use emp_mod_aero_api3::store::digest;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json, value::to_raw_value};
use std::{collections::BTreeMap, fmt::Display, time::Instant};

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    Planner,
    Executor,
}

impl Display for Role {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Planner => "planner",
            Self::Executor => "executor",
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct State {
    pub public: Vec<Value>,
    history: Vec<Value>,
    users: String,
    role: Role,
    plan: String,
    executor_calls: u64,
    finished: bool,
    review_due: String,
    #[serde(default)]
    pending: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub response: Value,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub compact_response: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_request: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    direct_checkpoint: Option<String>,
}

pub enum Event {
    Items(Vec<(Option<u64>, Value)>, bool),
    Completed(Value),
}

pub fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub fn is_tool_call(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("function_call" | "custom_tool_call" | "tool_search_call")
    )
}

fn message(role: &str, text: &str) -> Value {
    json!({"type":"message","role":role,"content":[{"type":"input_text","text":text}]})
}

fn hosted_search(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("tool_search_call" | "tool_search_output")
    ) && item["execution"] == "server"
}

fn client_call(item: &Value) -> bool {
    is_tool_call(item) && !hosted_search(item)
}

pub fn normalize(value: Value) -> Vec<Value> {
    let items = match value {
        Value::String(text) => vec![message("user", &text)],
        Value::Array(items) => items,
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|mut item| {
            let object = item.as_object_mut()?;
            object.remove("internal_chat_message_metadata_passthrough");
            let kind = object.get("type").and_then(Value::as_str).unwrap_or(
                if object.contains_key("role") {
                    "message"
                } else {
                    ""
                },
            );
            match kind {
                "reasoning" | "compaction_trigger" => return None,
                "message" => {
                    let role = item["role"].as_str().unwrap_or_default();
                    let text_type = if role == "assistant" {
                        "output_text"
                    } else {
                        "input_text"
                    };
                    let content = match &item["content"] {
                        Value::String(text) => vec![json!({"type":text_type,"text":text})],
                        content => self::items(content)
                            .iter()
                            .map(|part| match part["type"].as_str() {
                                Some("text" | "input_text" | "output_text") => {
                                    let text = part["text"].as_str().unwrap_or_default();
                                    json!({"type":text_type,"text":text})
                                }
                                _ => part.clone(),
                            })
                            .collect(),
                    };
                    return Some(json!({"type":"message","role":role,"content":content}));
                }
                "function_call" | "custom_tool_call" => {
                    let payload = if kind == "function_call" {
                        "arguments"
                    } else {
                        "input"
                    };
                    object.retain(|key, value| match key.as_str() {
                        "type" | "call_id" | "name" => true,
                        "namespace" => emp_domain::json_truthy(value),
                        name => name == payload,
                    });
                }
                "function_call_output" | "custom_tool_call_output" => {
                    object.retain(|key, _| {
                        matches!(
                            key.as_str(),
                            "type" | "call_id" | "name" | "namespace" | "output"
                        )
                    });
                }
                _ => {
                    if kind != "tool_search_output" {
                        object.remove("status");
                    }
                    object.remove("id");
                }
            }
            Some(item)
        })
        .collect()
}

impl State {
    pub fn prepare_mode(&mut self, direct: bool) {
        let was_direct = self.direct_checkpoint.is_some()
            && self.direct_checkpoint.as_ref() == self.latest_checkpoint();
        if was_direct != direct {
            self.history = self.readable_public_history();
            self.role = Role::Planner;
            self.plan.clear();
            self.executor_calls = 0;
            self.review_due.clear();
            self.pending.clear();
        }
    }

    pub fn remember_mode(&mut self, direct: bool) {
        self.direct_checkpoint = if direct {
            self.latest_checkpoint().cloned()
        } else {
            None
        };
    }

    fn latest_checkpoint(&self) -> Option<&String> {
        self.request.as_ref().or(self.compact_request.as_ref())
    }

    fn append(&mut self, incoming: &[Value], visible: Option<Value>) -> Result<(), Error> {
        if let Some(visible) = visible {
            self.history = normalize(visible);
            self.public = incoming.to_vec();
            self.pending.clear();
            self.finished = false;
        }
        let Some(delta) = incoming.strip_prefix(self.public.as_slice()) else {
            return Err(Error::aero(
                409,
                "The conversation history changed without a matching checkpoint",
            ));
        };
        for mut item in delta.iter().cloned() {
            if item["type"]
                .as_str()
                .is_some_and(|kind| kind.ends_with("_output"))
                && !hosted_search(&item)
                && let Some(kind) = item["call_id"]
                    .as_str()
                    .and_then(|id| self.pending.remove(id))
            {
                item["type"] = json!(kind);
            }
            self.history.push(item);
        }
        let users = users_digest(incoming)?;
        if users != self.users {
            if self.role == Role::Executor {
                self.review_due = "A new user message arrived. Report the previous work before the planner processes it.".into();
            }
            self.finished = false;
            self.users = users;
        }
        Ok(())
    }

    fn handoff(&mut self, call: &Value) -> Result<(), Error> {
        let (name, field, next) = match self.role {
            Role::Planner => (tools::EXIT, "plan", Role::Executor),
            Role::Executor => (tools::ENTER, "reason", Role::Planner),
        };
        let args = tools::arguments(call);
        let value = args[field]
            .as_str()
            .filter(|value| !value.trim().is_empty());
        let Some(value) =
            value.filter(|_| call["type"] == "function_call" && tools::call_name(call) == name)
        else {
            return Err(Error::aero(502, "invalid handoff for the current phase"));
        };
        if self.role == Role::Planner {
            self.plan = value.into();
            self.executor_calls = 0;
        }
        self.history.push(
            json!({"type":"function_call_output","call_id":call["call_id"],
            "output":format!("Control handed to the {next}")}),
        );
        self.role = next;
        self.review_due.clear();
        Ok(())
    }
}

pub async fn run<Recorded: Future<Output = ()> + Send>(
    state: &mut State,
    mut upstream: Map<String, Value>,
    incoming: &[Value],
    profile: &Profile,
    backend: &RoleCallback,
    events: &mut Output,
    observe: impl Fn(Value) -> Recorded,
) -> Result<(), Error> {
    upstream.remove("reasoning");
    upstream.remove("previous_response_id");
    upstream.insert("stream".into(), json!(true));
    upstream.insert("store".into(), json!(false));
    let direct = profile.direct();
    let client_tools = if direct {
        Vec::new()
    } else {
        let tools = tools::filtered(upstream.get("tools").map_or(&[], items));
        let names = tools::names(&tools, &[]);
        if names.contains(tools::EXIT) || names.contains(tools::ENTER) {
            return Err(Error::aero(400, "handoff tool names are reserved by aero"));
        }
        tools
    };
    state.append(incoming, upstream.remove("_aero_visible_input"))?;
    if state.finished {
        return Err(Error::aero(
            409,
            "the previous turn is complete; a new user message is required",
        ));
    }
    if direct {
        upstream.insert("model".into(), json!(profile.planner.model));
        upstream.insert("input".into(), json!(state.history));
        if let Some(effort) = &profile.planner.effort {
            upstream.insert("reasoning".into(), json!({"effort":effort}));
        }
        let (output, normalized, model_usage) =
            model_turn(upstream, None, false, backend, events, &observe).await?;
        let final_answer = !normalized.iter().any(client_call);
        state.finished = final_answer;
        state.history.extend(normalized);
        let mut usage = json!({});
        sum_usage(&mut usage, &model_usage);
        let (mut visible, calls): (Vec<_>, Vec<_>) =
            visible_items(&output).partition(|(_, item)| !is_tool_call(item));
        visible.extend(calls);
        events.accept(Event::Items(visible, final_answer)).await;
        events.accept(Event::Completed(usage)).await;
        return Ok(());
    }
    for field in ["include", "tool_choice", "metadata"] {
        upstream.remove(field);
    }
    upstream.insert("parallel_tool_calls".into(), json!(false));
    let instructions = upstream.remove("instructions").unwrap_or_default();
    let mut usage = json!({});
    loop {
        let planner = state.role == Role::Planner;
        let review = !state.review_due.is_empty();
        let (role, protocol) = if planner {
            (&profile.planner, include_str!("planner.txt"))
        } else {
            (&profile.executor, include_str!("executor.txt"))
        };
        let offered = tools::offered(state.role, review, &client_tools);
        let mut request = upstream.clone();
        request.insert("model".into(), json!(role.model));
        request.insert("tools".into(), json!(offered));
        request.insert(
            "instructions".into(),
            json!(format!(
                "{}\n\n<aero_protocol>\n{}\n</aero_protocol>",
                instructions.as_str().unwrap_or_default(),
                protocol.trim_end()
            )),
        );
        if let Some(effort) = &role.effort {
            request.insert("reasoning".into(), json!({"effort":effort}));
        }
        let mut context = format!("Current role: {}", state.role);
        if !state.plan.is_empty() {
            context += &format!("\nLatest implementation plan:\n{}", state.plan);
        }
        if review {
            context += &format!(
                "\n[plan review due] {} Only enter_plan_mode is allowed.",
                state.review_due
            );
        }
        let mut history = state.history.clone();
        history.push(message("developer", &context));
        request.insert("input".into(), Value::Array(history));

        let active_role = state.role;
        let (output, normalized, model_usage) = model_turn(
            request,
            Some(active_role),
            review,
            backend,
            events,
            &observe,
        )
        .await?;
        let calls: Vec<_> = normalized
            .iter()
            .filter(|item| is_tool_call(item))
            .collect();
        let visible = visible_items(&output).filter(|(_, item)| !is_tool_call(item));
        state.history.extend(normalized.iter().cloned());
        state.executor_calls += u64::from(!planner);
        sum_usage(&mut usage, &model_usage);

        if let Some(handoff) = calls
            .iter()
            .find(|call| matches!(call["name"].as_str(), Some(tools::ENTER | tools::EXIT)))
        {
            if calls.len() != 1 {
                return Err(Error::aero(
                    502,
                    "handoff must be the only tool call in its response",
                ));
            }
            state.handoff(handoff)?;
            observe(json!({"kind":"handoff","from":active_role,"to":state.role})).await;
        } else if !calls.is_empty() {
            let allowed = tools::names(&offered, if !planner && !review { incoming } else { &[] });
            let denied: Vec<_> = calls
                .iter()
                .filter(|call| !allowed.contains(&tools::call_name(call)))
                .map(|call| &call["name"])
                .collect();
            if !denied.is_empty() {
                state.history.extend(calls.iter().filter(|call| !hosted_search(call)).map(|call| json!({
                    "type":format!("{}_output",call["type"].as_str().unwrap()),"call_id":call["call_id"],
                    "output":"Tool blocked in this phase. Use the offered tools; hand back when review is due."
                })));
                observe(json!({"kind":"tool_gate","role":active_role,"denied":denied})).await;
                continue;
            }
            let mut visible: Vec<_> = visible.collect();
            for call in calls {
                let actual = if planner {
                    tools::translate(call, &tools::names(&client_tools, incoming))?
                } else {
                    call.clone()
                };
                if actual["type"] != call["type"] {
                    state.pending.insert(
                        call["call_id"].as_str().unwrap().into(),
                        format!("{}_output", call["type"].as_str().unwrap()),
                    );
                }
                visible.push((None, actual));
            }
            if !planner && state.executor_calls >= 30 {
                state.review_due = "Scheduled progress review. Report done, verified, failures, drift and remaining work.".into();
            }
            events.accept(Event::Items(visible, false)).await;
            break;
        } else if planner {
            state.finished = true;
            events.accept(Event::Items(visible.collect(), true)).await;
            break;
        } else {
            state.role = Role::Planner;
            state.review_due.clear();
            state.history.push(message("developer",
                "[plan review] The executor ended without a tool handback. Review its report and evidence; finish or revise the plan."));
            observe(json!({
                "kind":"handoff","from":active_role,"to":state.role,"automatic":true
            }))
            .await;
        }
        events.accept(Event::Items(visible.collect(), false)).await;
    }
    events.accept(Event::Completed(usage)).await;
    Ok(())
}

fn visible_items(output: &Value) -> impl Iterator<Item = (Option<u64>, Value)> + '_ {
    items(output)
        .iter()
        .enumerate()
        .filter(|(_, item)| item["type"] != "reasoning")
        .map(|(index, item)| (Some(index as u64), item.clone()))
}

async fn model_turn<Recorded: Future<Output = ()> + Send>(
    request: Map<String, Value>,
    role: Option<Role>,
    review: bool,
    backend: &RoleCallback,
    events: &mut Output,
    observe: &impl Fn(Value) -> Recorded,
) -> Result<(Value, Vec<Value>, Value), Error> {
    let model = request["model"].clone();
    let role_name = role.map_or_else(|| "direct".into(), |role| role.to_string());
    observe(json!({
        "kind":"model_start","role":role_name,"model":model,"review_due":review
    }))
    .await;
    let started = Instant::now();
    events.begin_model().await;
    let mut response = backend
        .request(RESPONSES, Some(Value::Object(request)), role, Some(events))
        .await?;
    let seconds = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
    let mut observed_usage = response["usage"].as_object().cloned().unwrap_or_default();
    observed_usage.remove("attribution");
    observe(json!({
        "kind":"model_done","role":role_name,"model":response.get("model").unwrap_or(&model),
        "seconds":seconds,"usage":observed_usage
    }))
    .await;
    let output = response["output"].take();
    let normalized = normalize(output.clone());
    if normalized.is_empty() {
        return Err(Error::aero(502, "upstream returned no usable output"));
    }
    for call in normalized.iter().filter(|item| client_call(item)) {
        if call["call_id"].as_str().is_none_or(str::is_empty) {
            return Err(Error::aero(502, "upstream tool call has no call_id"));
        }
        let required = match call["type"].as_str() {
            Some("function_call") => ["name", "arguments"].as_slice(),
            Some("custom_tool_call") => ["name", "input"].as_slice(),
            _ => &[],
        };
        if let Some(field) = required.iter().find(|&&field| !call[field].is_string()) {
            return Err(Error::aero(
                502,
                &format!("upstream tool call has no {field}"),
            ));
        }
    }
    Ok((output, normalized, response["usage"].take()))
}

fn sum_usage(total: &mut Value, usage: &Value) {
    let add = |total: &mut Value, usage: &Value| {
        *total = json!(total.as_u64().unwrap_or_default() + usage.as_u64().unwrap_or_default());
    };
    for key in ["input_tokens", "output_tokens", "total_tokens"] {
        add(&mut total[key], &usage[key]);
    }
    for (key, field) in [
        ("input_tokens_details", "cached_tokens"),
        ("output_tokens_details", "reasoning_tokens"),
    ] {
        add(&mut total[key][field], &usage[key][field]);
    }
}

fn users_digest(incoming: &[Value]) -> Result<String, Error> {
    let users: Vec<_> = incoming
        .iter()
        .filter(|item| item["role"] == "user")
        .collect();
    Ok(digest(&to_raw_value(&users)?)?)
}
