mod attachments;
mod session;
mod terminal;
mod transcript;

use super::{
    Cancellation, ClaudeCliCompletion, ClaudeCliError, process::CancellationReason, projection,
    stop_reason,
};
use crate::{
    app::ServerState,
    modules::callbacks::CallbackCancel,
    services::disconnect::{DisconnectRace, UpstreamCancel},
};
use emp_domain::{Protocol, ResolvedRoute};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
    time::Duration,
};

type TurnKey = (String, String, bool);
type SharedTurn = Arc<tokio::sync::Mutex<Option<Turn>>>;

#[derive(Default)]
pub(crate) struct TurnPool(Mutex<BTreeMap<TurnKey, SharedTurn>>);

struct TurnSlot<'a> {
    pool: &'a TurnPool,
    key: TurnKey,
    turn: SharedTurn,
}

impl Drop for TurnSlot<'_> {
    fn drop(&mut self) {
        let mut pool = self.pool.0.lock().expect("Claude turn pool");
        if Arc::strong_count(&self.turn) == 2
            && self.turn.try_lock().is_ok_and(|turn| turn.is_none())
            && pool
                .get(&self.key)
                .is_some_and(|turn| Arc::ptr_eq(turn, &self.turn))
        {
            pool.remove(&self.key);
        }
    }
}

enum Reply {
    Dispatched,
    Text(String, String),
    Complete(Value, Result<(), ClaudeCliError>),
}

struct ToolResults {
    callback: Option<CallbackCancel>,
    input: Vec<Value>,
    tools: Value,
}

struct Turn {
    callback: Option<CallbackCancel>,
    sender: mpsc::Sender<ToolResults>,
    receiver: mpsc::Receiver<Reply>,
    cancelled: Arc<Cancellation>,
    worker: Option<JoinHandle<()>>,
    pending: Vec<String>,
    /// Count and digest of the normalized assistant output a continuation
    /// must replay before its tool results; the items themselves are not kept.
    output: (usize, u64),
    turn_id: Option<String>,
    input_len: usize,
    history: u64,
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.cancelled.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "The turn executor needs routing, child identity, cancellation, accounting and streamed output"
)]
pub(super) fn execute<'request, Output: AsMut<super::RequestGuard<'request>>>(
    state: &ServerState,
    route: &ResolvedRoute,
    body: &Value,
    incoming: &BTreeMap<String, String>,
    executable: &emp_codex::installed_cli::InstalledClaudeCli,
    mut monitor: Option<&mut UpstreamCancel<'_>>,
    output: &mut Output,
    mut text: impl FnMut(&mut Output, &str, &str) -> std::io::Result<()>,
) -> Result<ClaudeCliCompletion, ClaudeCliError> {
    let candidate = route
        .with_protocol(Protocol::AnthropicMessages)
        .map_err(|_| ClaudeCliError::Failure("unsupported_provider_protocol"))?;
    output.as_mut().candidate(&candidate);
    let callback = monitor
        .as_deref()
        .and_then(UpstreamCancel::callback)
        .cloned();
    let identity = identity(body, incoming, callback.is_some());
    let stateless = identity.is_none();
    let (key, turn_id) = identity.unwrap_or_else(|| {
        (
            (
                String::new(),
                crate::util::random_hex(16).expect("request identity"),
                false,
            ),
            None,
        )
    });
    let items = body["input"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let (items, role_context) = match items.split_last() {
        Some((context, items)) if callback.is_some() && context["role"] == "developer" => {
            (items, Some(context))
        }
        _ => (items, None),
    };
    let history = |items: &[Value]| history(body, items, route, role_context);
    let after_user = items
        .iter()
        .rposition(|item| item["role"] == "user")
        .map_or(0, |index| index + 1);
    let tool_outputs = items[after_user..]
        .iter()
        .filter(|item| {
            matches!(
                item["type"].as_str(),
                Some("function_call_output" | "custom_tool_call_output" | "tool_search_output")
            )
        })
        .collect::<Vec<_>>();
    let slot = state.backend.claude_turns.slot(key);
    let mut current = if callback.is_some() {
        match UpstreamCancel::raced(
            &state.backend.transport.runtime,
            monitor.as_deref_mut(),
            slot.turn.lock(),
        ) {
            DisconnectRace::Ready(turn) => turn,
            DisconnectRace::Disconnected => return Err(ClaudeCliError::Disconnected),
        }
    } else {
        slot.turn.blocking_lock()
    };
    let stop = || stop_reason(&state.lifecycle.shutdown, callback.as_ref());
    if callback.is_some()
        && let Some(reason) = stop()
    {
        return Err(reason.into());
    }
    let reuse = current.as_ref().is_some_and(|turn| {
        !turn.cancelled.is_cancelled()
            && callback.as_ref().is_none_or(|callback| {
                turn.callback
                    .as_ref()
                    .is_some_and(|prior| prior.same_generation(callback))
            })
            && !turn.pending.is_empty()
            && turn.input_len <= items.len()
            && turn.history == history(&items[..turn.input_len])
            && (callback.is_none() || {
                let (count, replayed) = turn.output;
                let rest = &items[turn.input_len..];
                rest.len() == count + turn.pending.len()
                    && digest(&rest[..count]) == replayed
                    && rest[count..]
                        .iter()
                        .all(|item| tool_outputs.contains(&item))
            })
            && (turn_id.is_none() || turn.turn_id.is_none() || turn_id == turn.turn_id)
            && turn
                .pending
                .iter()
                .all(|id| tool_outputs.iter().any(|item| item["call_id"] == *id))
    });
    if !reuse {
        drop(current.take());
        let cancelled = Arc::new(Cancellation::new());
        let (sender, input) = mpsc::channel();
        let (result, receiver) = mpsc::channel();
        let context = session::Context::prepare(
            state,
            &candidate,
            body,
            incoming,
            executable,
            Arc::clone(&cancelled),
            callback.clone(),
        )?;
        let worker = std::thread::Builder::new()
            .name("emp-claude-turn".into())
            .spawn(move || {
                let mut metrics = transcript::Metrics::default();
                if let Err(error) = session::run(context, input, &result, &mut metrics) {
                    let _ = result.send(Reply::Complete(
                        metrics.output(json!({"answer":"","tool_calls":[]})),
                        Err(error),
                    ));
                }
            })
            .map_err(|_| ClaudeCliError::Failure("claude_cli_spawn_failed"))?;
        *current = Some(Turn {
            callback: callback.clone(),
            sender,
            receiver,
            cancelled,
            worker: Some(worker),
            pending: Vec::new(),
            output: (0, digest(&[])),
            turn_id,
            input_len: items.len(),
            history: history(items),
        });
    }
    let turn = current.as_mut().expect("Claude turn");
    if !turn.pending.is_empty() {
        turn.input_len = items.len();
        turn.history = history(items);
        let selected = tool_outputs
            .into_iter()
            .filter(|item| turn.pending.iter().any(|id| item["call_id"] == *id))
            .cloned()
            .collect::<Vec<_>>();
        let results = ToolResults {
            callback: callback.clone(),
            input: selected,
            tools: body["tools"].clone(),
        };
        if callback.as_ref().is_some_and(CallbackCancel::is_cancelled) {
            drop(current.take());
            return Err(ClaudeCliError::Disconnected);
        }
        if turn.sender.send(results).is_err() {
            drop(current.take());
            return Err(ClaudeCliError::Failure("claude_cli_process_failed"));
        }
    }
    let mut cancelled = None;
    let (transcript, completed) = loop {
        if cancelled.is_none() {
            let reason = stop().or_else(|| {
                monitor
                    .as_deref_mut()
                    .and_then(UpstreamCancel::peer)
                    .and_then(|monitor| {
                        let race = state.backend.transport.runtime.block_on(async {
                            monitor
                                .race(tokio::time::sleep(Duration::from_millis(25)))
                                .await
                        });
                        matches!(race, DisconnectRace::Disconnected).then(|| {
                            if monitor.is_interrupted() {
                                CancellationReason::Steering
                            } else {
                                CancellationReason::DownstreamDisconnected
                            }
                        })
                    })
            });
            if let Some(reason) = reason {
                turn.cancelled.cancel();
                cancelled = Some(reason.into());
            }
        }
        match turn.receiver.recv_timeout(Duration::from_millis(25)) {
            Ok(Reply::Dispatched) => output.as_mut().dispatch(),
            Ok(Reply::Text(id, delta)) => {
                if cancelled.is_none() && text(output, &id, &delta).is_err() {
                    turn.cancelled.cancel();
                    cancelled = Some(ClaudeCliError::Disconnected);
                }
            }
            Ok(Reply::Complete(output, result)) => {
                break (output, cancelled.take().map_or(result, Err));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break (
                    Value::Null,
                    Err(ClaudeCliError::Failure("claude_cli_process_failed")),
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    let result = completed.and_then(|()| {
        if callback.as_ref().is_some_and(CallbackCancel::is_cancelled) {
            return Err(ClaudeCliError::Disconnected);
        }
        projection::response_from_cli(&transcript, &candidate, body, 200)
    });
    if result.is_err() && transcript["usage"].is_object() {
        output.as_mut().observe_upstream(
            &json!({"usage":emp_protocol::anthropic_projection::anthropic_usage(&transcript["usage"])}),
        );
    }
    let output = result
        .as_ref()
        .ok()
        .map(|response| &response.body["output"]);
    let items = output
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    turn.pending = items
        .iter()
        .filter(|item| match item["name"].as_str() {
            Some("exit_plan_mode" | "enter_plan_mode") => callback.is_none(),
            _ => true,
        })
        .filter_map(|item| item["call_id"].as_str().map(str::to_owned))
        .collect();
    if stateless || turn.pending.is_empty() {
        drop(current.take());
    } else if callback.is_some() {
        let normalized = items
            .iter()
            .cloned()
            .map(|mut item| {
                let fields = item.as_object_mut().expect("projected response item");
                fields.retain(|key, value| match key.as_str() {
                    "id" | "status" => false,
                    "namespace" => value != "",
                    _ => true,
                });
                if item["type"] == "message" {
                    item["content"][0] =
                        json!({"type":"output_text","text":item["content"][0]["text"]});
                }
                item
            })
            .collect::<Vec<_>>();
        turn.output = (normalized.len(), digest(&normalized));
    }
    result.map(|response| ClaudeCliCompletion {
        response,
        route: candidate,
    })
}

fn digest(items: &[Value]) -> u64 {
    let mut hash = DefaultHasher::new();
    items.hash(&mut hash);
    hash.finish()
}

fn history(
    body: &Value,
    items: &[Value],
    route: &ResolvedRoute,
    role_context: Option<&Value>,
) -> u64 {
    let mut hash = DefaultHasher::new();
    (
        items,
        role_context,
        &body["instructions"],
        &body["reasoning"],
        &body["max_output_tokens"],
        &body["tool_choice"],
        &route.provider_id,
        &route.upstream_model,
        &route.endpoint_fingerprint,
        &route.provider.value()["api_key"],
    )
        .hash(&mut hash);
    hash.finish()
}

fn identity(
    body: &Value,
    incoming: &BTreeMap<String, String>,
    private: bool,
) -> Option<(TurnKey, Option<String>)> {
    let header = |name: &str| {
        incoming
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    let anchor = body
        .as_object()
        .and_then(|body| emp_context::request_history_anchor(body, incoming).ok());
    let thread = if private {
        header("x-emp-aero-role-session").or_else(|| header("session-id"))
    } else {
        anchor
            .as_ref()
            .and_then(|anchor| anchor.thread_id.as_deref())
            .or_else(|| header("session-id"))
    }?;
    let caller = header("x-emp-caller-id").unwrap_or("local");
    let key = (caller.into(), thread.into(), private);
    Some((key, anchor.and_then(|anchor| anchor.turn_id)))
}

impl TurnPool {
    fn slot(&self, key: TurnKey) -> TurnSlot<'_> {
        let turn = self
            .0
            .lock()
            .expect("Claude turn pool")
            .entry(key.clone())
            .or_default()
            .clone();
        TurnSlot {
            pool: self,
            key,
            turn,
        }
    }

    pub(crate) fn selected(
        &self,
        route: &ResolvedRoute,
        body: &Value,
        incoming: &BTreeMap<String, String>,
        callback: Option<&CallbackCancel>,
    ) {
        if super::selected(route)
            || callback.is_some_and(|cancel| !cancel.claude_cli)
            || body["generate"] == false
            || route.upstream_model == "codex-auto-review"
            || crate::services::request_facts::memory_kind(body, incoming).is_some()
        {
            return;
        }
        if let Some((key, _)) = identity(body, incoming, callback.is_some()) {
            let mut pool = self.0.lock().expect("Claude turn pool");
            let idle = pool.get(&key).map(Arc::strong_count) == Some(1);
            if callback.is_none() || idle {
                let old = pool.remove(&key);
                drop(pool);
                drop(old);
            }
        }
    }
}
