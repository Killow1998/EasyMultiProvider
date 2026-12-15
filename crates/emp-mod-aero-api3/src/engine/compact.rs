use super::{State, items, message, normalize, sum_usage, users_digest};
use crate::{
    http::{COMPACT, Error, RESPONSES, callback::RoleCallback},
    profiles::Profile,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::{Value, json};

impl State {
    pub(super) fn readable_public_history(&self) -> Vec<Value> {
        let compacted = normalize(self.compact_response["output"].clone());
        let checkpoint = |item: &Value| item["type"] == "compaction";
        let opaque = compacted.iter().any(|item| {
            checkpoint(item)
                && item["encrypted_content"]
                    .as_str()
                    .is_none_or(|content| !content.starts_with("emp1:"))
        });
        let at = compacted.iter().position(checkpoint).unwrap_or_default();
        let expanded = self.history.get(..at) == Some(&compacted[..at]);
        let summary = self
            .history
            .get(if expanded { at } else { 0 })
            .filter(|item| item["type"] == "message" && item["role"] == "developer");
        let Some(summary) = summary.filter(|_| {
            opaque && self.public.starts_with(&compacted) && !self.history.starts_with(&compacted)
        }) else {
            return self.public.clone();
        };
        let mut summary = Some(summary.clone());
        self.public
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                if index < compacted.len() && checkpoint(item) {
                    summary.take()
                } else {
                    Some(item.clone())
                }
            })
            .collect()
    }

    pub async fn compact(
        &mut self,
        mut body: Value,
        incoming: &[Value],
        profile: &Profile,
        backend: &RoleCallback,
        fingerprint: String,
    ) -> Result<Value, Error> {
        self.append(
            incoming,
            body.as_object_mut().unwrap().remove("_aero_visible_input"),
        )?;
        let planner = &profile.planner;
        let direct = profile.direct();
        let mut history: Vec<_> = self
            .history
            .iter()
            .filter(|item| item["type"] != "reasoning")
            .cloned()
            .collect();
        if !direct {
            let context = format!(
                "Current role: {}\nCurrent implementation plan:\n{}",
                self.role, self.plan
            );
            history.push(message("developer", &context));
        }
        let request = json!({
            "model":planner.model,"input":history,
            "instructions":body["instructions"].as_str().unwrap_or_default()
        });
        let mut response = backend.request(COMPACT, Some(request), None, None).await?;
        let output = response["output"]
            .as_array()
            .filter(|items| (!direct || !items.is_empty()) && items.iter().all(Value::is_object))
            .ok_or_else(|| Error::aero(502, "The compaction model returned no output"))?;
        let mut portable = Vec::new();
        for checkpoint in output
            .iter()
            .filter_map(|item| item["encrypted_content"].as_str()?.strip_prefix("emp1:"))
        {
            let summary = URL_SAFE
                .decode(checkpoint)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .ok_or_else(|| Error::aero(500, "Internal error"))?;
            portable.push(summary);
        }
        let mut summary = portable.join("\n");
        let mut usage = response["usage"]
            .as_object()
            .cloned()
            .unwrap_or_default()
            .into();
        if !direct && summary.is_empty() {
            let mut request = json!({
                "model":planner.model,"input":output,"tools":[],"stream":true,"store":false,
                "instructions":"Return a concise, readable checkpoint summary of the conversation. Preserve the task, current plan, progress, tool evidence, decisions, user constraints and remaining work. Return only the summary."
            });
            if let Some(effort) = &planner.effort {
                request["reasoning"] = json!({"effort":effort});
            }
            let readable = backend
                .request(RESPONSES, Some(request), None, None)
                .await?;
            summary = items(&readable["output"])
                .iter()
                .filter(|item| item["type"] == "message")
                .flat_map(|item| items(&item["content"]))
                .filter(|part| part["type"] == "output_text")
                .map(|part| part["text"].as_str().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n");
            sum_usage(&mut usage, &readable["usage"]);
        }
        if !direct && summary.trim().is_empty() {
            return Err(Error::aero(
                502,
                "The compaction model returned an empty summary",
            ));
        }
        response["model"] = body["model"].take();
        response["usage"] = usage;
        if emp_domain::json_truthy(&body["stream"]) {
            response["object"] = json!("response");
            response["status"] = json!("completed");
        }
        self.public = normalize(response["output"].clone());
        self.history = if summary.trim().is_empty() {
            self.public.clone()
        } else {
            vec![message("developer", &summary)]
        };
        self.users = users_digest(&self.public)?;
        self.compact_request = Some(fingerprint);
        self.compact_response = response.clone();
        self.request = None;
        Ok(response)
    }

    pub fn compacted_event(&self, direct: bool) -> Value {
        json!({
            "kind":"compacted","role":if direct { "direct".into() } else { self.role.to_string() },
            "summary_characters":self.history.first().and_then(|item| item.pointer("/content/0/text"))
                .and_then(Value::as_str).map_or(0, |text| text.chars().count())
        })
    }
}
