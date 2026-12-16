use super::Error;
use crate::engine::Event;
use axum::response::{
    IntoResponse, Response, Sse,
    sse::{Event as Frame, KeepAlive},
};
use futures_util::stream::poll_fn;
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;
use uuid::Uuid;

pub(super) fn stream<F: Future<Output = ()> + Send + 'static>(
    run: impl FnOnce(Frames) -> F,
) -> Response {
    let (sender, mut receiver) = mpsc::channel(1);
    let mut work = Some(Box::pin(run(Frames {
        sender,
        sequence: 0,
        next_index: 0,
    })));
    let mut connected = Some(Frame::default().comment("aero connected"));
    Sse::new(poll_fn(move |cx| {
        if let Some(frame) = connected.take() {
            return std::task::Poll::Ready(Some(Ok::<_, Infallible>(frame)));
        }
        if let Some(future) = &mut work
            && future.as_mut().poll(cx).is_ready()
        {
            work = None;
        }
        receiver.poll_recv(cx).map(|frame| frame.map(Ok))
    }))
    .keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(1))
            .text("aero working"),
    )
    .into_response()
}

pub(super) struct Frames {
    sender: mpsc::Sender<Frame>,
    sequence: usize,
    next_index: usize,
}

impl Frames {
    async fn emit(&mut self, kind: &str, mut fields: Value) {
        fields["type"] = json!(kind);
        fields["sequence_number"] = json!(self.sequence);
        self.sequence += 1;
        let _ = self
            .sender
            .send(Frame::default().event(kind).data(fields.to_string()))
            .await;
    }

    async fn added(&mut self, item: &Value, upstream_index: Option<u64>) -> Slot {
        let mut initial = item.clone();
        initial["status"] = json!("in_progress");
        match initial["type"].as_str() {
            Some("message") => {
                initial["content"] = json!([]);
                initial["phase"] = json!("commentary");
            }
            Some("function_call") => initial["arguments"] = json!(""),
            Some("custom_tool_call") => initial["input"] = json!(""),
            _ => {}
        }
        let index = self.next_index;
        self.next_index += 1;
        self.emit(
            "response.output_item.added",
            json!({"output_index":index,"item":initial}),
        )
        .await;
        Slot {
            index,
            upstream_index,
            id: item["id"].clone(),
            parts: BTreeMap::new(),
        }
    }

    pub(super) async fn replay(&mut self, response: &Value, compact: bool) {
        self.created(response, compact).await;
        for item in crate::engine::items(&response["output"]) {
            let mut wire;
            let item = if compact {
                wire = item.clone();
                if !wire["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("item_aero_"))
                {
                    wire["id"] = item_id();
                }
                wire["status"] = json!("completed");
                if wire["type"] == "message" {
                    if wire["phase"] != "final_answer" {
                        wire["phase"] = json!("commentary");
                    }
                    if let Some(parts) = wire["content"].as_array_mut() {
                        for part in parts
                            .iter_mut()
                            .filter(|part| part["type"] == "output_text")
                        {
                            default_annotations(part);
                        }
                    }
                }
                &wire
            } else {
                item
            };
            let slot = self.added(item, None).await;
            self.done(slot, item).await;
        }
    }

    async fn created(&mut self, response: &Value, compact: bool) {
        let mut initial = response.clone();
        initial["output"] = json!([]);
        initial["usage"] = Value::Null;
        initial["status"] = json!("in_progress");
        if compact && initial.get("created_at").is_none() {
            initial["created_at"] = json!(timestamp());
        }
        self.emit("response.created", json!({"response":initial}))
            .await;
    }

    pub(super) async fn terminal(&mut self, result: &Result<Value, Error>) {
        match result {
            Ok(response) => {
                self.emit("response.completed", json!({"response":response}))
                    .await
            }
            Err(Error(_, payload)) => {
                let mut error = payload["error"].clone();
                if error["code"] == "aero_error"
                    && let Some(fields) = error.as_object_mut()
                {
                    fields.remove("type");
                }
                self.emit(
                    "response.failed",
                    json!({"response":{
                        "id":"resp_aero_failed","status":"failed","error":error
                    }}),
                )
                .await;
            }
        }
    }

    async fn done(&mut self, mut slot: Slot, item: &Value) {
        if item["type"] == "message" {
            for (index, part) in crate::engine::items(&item["content"]).iter().enumerate() {
                let index = index as u64;
                self.part(&mut slot, index, part.clone()).await;
                let mut fields = slot.fields(index);
                if part["type"] == "output_text" {
                    let text = part["text"].as_str().unwrap_or_default();
                    if let Some(tail) = text.strip_prefix(slot.parts[&index].as_str())
                        && !tail.is_empty()
                    {
                        fields["delta"] = json!(tail);
                        self.emit("response.output_text.delta", fields.clone())
                            .await;
                        fields.as_object_mut().unwrap().remove("delta");
                    }
                    fields["text"] = json!(text);
                    self.emit("response.output_text.done", fields).await;
                }
                let mut fields = slot.fields(index);
                fields["part"] = part.clone();
                self.emit("response.content_part.done", fields).await;
            }
        }
        if let Some((kind, field)) = match item["type"].as_str() {
            Some("function_call") => Some(("function_call_arguments", "arguments")),
            Some("custom_tool_call") => Some(("custom_tool_call_input", "input")),
            _ => None,
        } {
            let mut fields = json!({"item_id":slot.id,"output_index":slot.index});
            if field == "input" {
                fields["call_id"] = item["call_id"].clone();
            }
            fields["delta"] = item[field].clone();
            self.emit(&format!("response.{kind}.delta"), fields.clone())
                .await;
            fields.as_object_mut().unwrap().remove("delta");
            fields[field] = item[field].clone();
            self.emit(&format!("response.{kind}.done"), fields).await;
        }
        self.emit(
            "response.output_item.done",
            json!({"output_index":slot.index,"item":item}),
        )
        .await;
    }

    async fn part(&mut self, slot: &mut Slot, index: u64, mut part: Value) {
        if let std::collections::btree_map::Entry::Vacant(entry) = slot.parts.entry(index) {
            entry.insert(String::new());
            if part["type"] == "output_text" {
                part["text"] = json!("");
                default_annotations(&mut part);
            }
            let mut fields = slot.fields(index);
            fields["part"] = part;
            self.emit("response.content_part.added", fields).await;
        }
    }
}

struct Slot {
    index: usize,
    upstream_index: Option<u64>,
    id: Value,
    parts: BTreeMap<u64, String>,
}

impl Slot {
    fn fields(&self, index: u64) -> Value {
        json!({"item_id":self.id,"output_index":self.index,"content_index":index})
    }
}

pub(crate) struct Output {
    pub(super) frames: Option<Frames>,
    slots: Vec<(Value, Slot)>,
    pub(super) response: Value,
}

impl Output {
    pub(super) fn new(model: &str, frames: Option<Frames>) -> Self {
        Self {
            frames,
            slots: Vec::new(),
            response: json!({
                "id":format!("resp_aero_{}", Uuid::new_v4().simple()), "object":"response",
                "created_at":timestamp(),
                "status":"completed","model":model,"output":[],"usage":null,
                "error":null,"incomplete_details":null,"parallel_tool_calls":false
            }),
        }
    }

    pub(crate) async fn begin_model(&mut self) {
        self.slots.clear();
        if let Some(frames) = &mut self.frames
            && frames.sequence == 0
        {
            frames.created(&self.response, false).await;
        }
    }

    pub(crate) async fn upstream(&mut self, mut event: Map<String, Value>) {
        let Some(frames) = &mut self.frames else {
            return;
        };
        let kind = event.remove("type").unwrap_or_default();
        let kind = kind.as_str().unwrap_or_default();
        let index = event.get("output_index").and_then(Value::as_u64);
        if kind == "response.output_item.added" {
            let Some(mut item) = event.remove("item").filter(Value::is_object) else {
                return;
            };
            if crate::engine::is_tool_call(&item) || item["type"] == "reasoning" {
                return;
            }
            let original_id = std::mem::replace(&mut item["id"], item_id());
            let slot = frames.added(&item, index).await;
            self.slots.push((original_id, slot));
            return;
        }
        let Some((_, slot)) = self.slots.iter_mut().find(|(id, slot)| {
            index.zip(slot.upstream_index).is_some_and(|(a, b)| a == b)
                || (!id.is_null() && event.get("item_id") == Some(id))
        }) else {
            return;
        };
        let content_index = event
            .get("content_index")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        match kind {
            "response.content_part.added" => {
                if let Some(part) = event.remove("part").filter(Value::is_object) {
                    frames.part(slot, content_index, part).await;
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                    frames
                        .part(slot, content_index, json!({"type":"output_text"}))
                        .await;
                    slot.parts.get_mut(&content_index).unwrap().push_str(delta);
                    let mut fields = slot.fields(content_index);
                    fields["delta"] = json!(delta);
                    frames.emit(kind, fields).await;
                }
            }
            kind if [
                "response.image_generation_call.",
                "response.audio.",
                "response.output_audio.",
            ]
            .iter()
            .any(|prefix| kind.starts_with(prefix))
                && !kind.contains(['\r', '\n']) =>
            {
                event.insert("item_id".into(), slot.id.clone());
                event.insert("output_index".into(), json!(slot.index));
                frames.emit(kind, Value::Object(event)).await;
            }
            _ => {}
        }
    }

    pub(crate) async fn accept(&mut self, event: Event) {
        let (items, final_answer) = match event {
            Event::Items(items, final_answer) => (items, final_answer),
            Event::Completed(usage) => {
                self.response["usage"] = usage;
                if self.frames.is_none() {
                    self.response["created_at"] = json!(timestamp());
                }
                return;
            }
        };
        for (upstream_index, mut item) in items {
            let slot = self
                .slots
                .iter()
                .position(|(id, slot)| {
                    if id.is_null() || item["id"].is_null() {
                        upstream_index.is_some() && upstream_index == slot.upstream_index
                    } else {
                        id == &item["id"]
                    }
                })
                .map(|p| self.slots.swap_remove(p).1);
            item["id"] = slot.as_ref().map_or_else(item_id, |slot| slot.id.clone());
            item["status"] = json!("completed");
            if item["type"] == "message" {
                item["phase"] = json!(if final_answer {
                    "final_answer"
                } else {
                    "commentary"
                });
                if let Some(parts) = item["content"].as_array_mut() {
                    for part in parts
                        .iter_mut()
                        .filter(|part| part["type"] == "output_text")
                    {
                        if self.frames.is_some() {
                            default_annotations(part);
                        } else {
                            part["annotations"] = json!([]);
                        }
                    }
                }
            }
            if let Some(frames) = &mut self.frames
                && !crate::engine::is_tool_call(&item)
            {
                let slot = match slot {
                    Some(slot) => slot,
                    None => frames.added(&item, None).await,
                };
                frames.done(slot, &item).await;
            }
            self.response["output"].as_array_mut().unwrap().push(item);
        }
    }

    pub(super) async fn committed(&mut self) {
        if let Some(frames) = &mut self.frames {
            for item in crate::engine::items(&self.response["output"])
                .iter()
                .filter(|item| crate::engine::is_tool_call(item))
            {
                let slot = frames.added(item, None).await;
                frames.done(slot, item).await;
            }
        }
    }
}

fn item_id() -> Value {
    json!(format!("item_aero_{}", Uuid::new_v4().simple()))
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn default_annotations(part: &mut Value) {
    if let Some(part) = part.as_object_mut() {
        part.entry("annotations").or_insert_with(|| json!([]));
    }
}
