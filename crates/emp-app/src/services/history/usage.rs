use emp_domain::{Dialect, Protocol, ResolvedRoute};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;

type DigestKey = [u8; 32];

#[derive(Default)]
pub(crate) struct UsageWindows(Mutex<VecDeque<Completed>>);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    thread: DigestKey,
    signature: DigestKey,
}

#[derive(Clone, Copy)]
pub(crate) struct Prefix {
    scope: Scope,
    digest: DigestKey,
    len: usize,
    streamed: bool,
}

#[derive(Clone, Copy)]
struct Completed {
    prefix: Prefix,
    response_id: Option<DigestKey>,
    tokens: u64,
}

fn scope(
    route: &ResolvedRoute,
    body: &Value,
    headers: &BTreeMap<String, String>,
) -> Option<(Scope, emp_context::HistoryAnchor)> {
    if route.protocol != Protocol::Responses || super::has_trailing_compaction_trigger(body) {
        return None;
    }
    let anchor = emp_context::request_history_anchor(body.as_object()?, headers).ok()?;
    let thread = anchor.thread_id.as_deref().filter(|s| !s.is_empty())?;
    let codex = route.dialect == Dialect::CodexNative || route.can_try_cpa_websocket();
    let endpoint = (!codex).then_some((&route.endpoint_fingerprint, &route.deployment_identity));
    let mut hash = Sha256::new();
    serde_json::to_writer(
        &mut hash,
        &(
            thread,
            &anchor.window_id,
            &route.upstream_model,
            endpoint,
            &body["instructions"],
            &body["tools"],
            &body["text"],
            &body["response_format"],
            &body["tool_choice"],
        ),
    )
    .ok()?;
    let scope = Scope {
        thread: Sha256::digest(thread).into(),
        signature: hash.finalize().into(),
    };
    Some((scope, anchor))
}

impl Prefix {
    fn new(scope: Scope) -> Self {
        Self {
            scope,
            digest: scope.signature,
            len: 0,
            streamed: false,
        }
    }

    fn append(&mut self, item: &Value) {
        let mut hash = Sha256::new();
        hash.update(self.digest);
        serde_json::to_writer(&mut hash, item).expect("serialize history item");
        self.digest = hash.finalize().into();
        self.len += 1;
    }
}

impl UsageWindows {
    fn previous(&self, scope: Scope) -> Option<Completed> {
        self.0
            .lock()
            .expect("usage windows")
            .iter()
            .find(|old| old.prefix.scope == scope)
            .copied()
    }

    pub(crate) fn begin(
        &self,
        route: &ResolvedRoute,
        body: &Value,
        headers: &BTreeMap<String, String>,
    ) -> Option<Prefix> {
        let (scope, _) = scope(route, body, headers)?;
        let mut prefix = if let Some(id) = body["previous_response_id"].as_str() {
            let previous = self.previous(scope)?;
            if previous.response_id? != DigestKey::from(Sha256::digest(id.as_bytes())) {
                return None;
            }
            previous.prefix
        } else {
            Prefix::new(scope)
        };
        prefix.streamed = false;
        for item in body["input"].as_array()? {
            prefix.append(item);
        }
        Some(prefix)
    }

    pub(crate) fn estimate(
        &self,
        home: &Path,
        route: &ResolvedRoute,
        body: &Value,
        headers: &BTreeMap<String, String>,
    ) -> Option<u64> {
        if route.dialect == Dialect::CodexNative || !body["previous_response_id"].is_null() {
            return None;
        }
        let input = body["input"].as_array()?;
        if input.iter().any(emp_protocol::is_deepseek_reasoning_state) {
            return None;
        }
        let (scope, anchor) = scope(route, body, headers)?;
        let (tokens, covered) = if let Some(old) = self.previous(scope) {
            let mut prefix = Prefix::new(scope);
            for item in input.get(..old.prefix.len)? {
                prefix.append(item);
            }
            if prefix.digest != old.prefix.digest {
                return None;
            }
            (old.tokens, old.prefix.len)
        } else {
            if self
                .0
                .lock()
                .expect("usage windows")
                .iter()
                .any(|old| old.prefix.scope.thread == scope.thread)
            {
                return None;
            }
            emp_codex::sessions::read::window::prior_usage(
                home,
                &anchor,
                &route.upstream_model,
                input,
            )?
        };
        tokens.checked_add(emp_context::context::estimate_items(&input[covered..])?)
    }

    pub(crate) fn observe(&self, prefix: &mut Prefix, event: &Value) {
        if event["type"] == "response.output_item.done" {
            prefix.append(&event["item"]);
            prefix.streamed = true;
            return;
        }
        let response = event.get("response").unwrap_or(event);
        if !matches!(response["status"].as_str(), Some("completed") | None)
            || (response["status"].is_null() && event["type"] != "response.completed")
            || !response["error"].is_null()
        {
            return;
        }
        let Some(tokens) = response["usage"]["total_tokens"]
            .as_u64()
            .filter(|n| *n > 0)
        else {
            return;
        };
        if !prefix.streamed {
            let Some(output) = response["output"].as_array().filter(|o| !o.is_empty()) else {
                return;
            };
            for item in output {
                prefix.append(item);
            }
        }
        let response_id = response["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|id| Sha256::digest(id.as_bytes()).into());
        let mut windows = self.0.lock().expect("usage windows");
        windows.retain(|old| old.prefix.scope != prefix.scope);
        windows.push_front(Completed {
            prefix: *prefix,
            response_id,
            tokens,
        });
        windows.truncate(64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn history_reuses_completed_usage_only_for_the_matching_continuation() {
        let route = |mode: &str| {
            emp_domain::resolved_route_from_parts(
                "pool/m",
                json!({"id":"pool","auth_mode":mode,"protocol":"responses","cpa":"codex"})
                    .as_object()
                    .unwrap()
                    .clone(),
                json!({"id":"pool/m","provider":"pool","upstream_id":"m"})
                    .as_object()
                    .unwrap()
                    .clone(),
                emp_domain::RouteSource::ExplicitModel,
            )
            .unwrap()
        };
        let native = route("forward");
        let pool = route("api_key");
        let windows = UsageWindows::default();
        let directory = emp_test_support::fixture_dir().unwrap();
        let home = directory.path();
        let thread = "11111111-1111-4111-8111-111111111111";
        let headers = BTreeMap::from([("thread-id".into(), thread.into())]);
        let request = json!({"input":["question"]});
        let mut first = windows.begin(&native, &request, &headers).unwrap();
        windows.observe(
            &mut first,
            &json!({"type":"response.output_item.done","item":"first"}),
        );
        windows.observe(
            &mut first,
            &json!({
                "type":"response.completed",
                "response":{"id":"a","usage":{"total_tokens":100},"output":["first"]}
            }),
        );
        let mut follow = json!({"previous_response_id":"other","input":["next"]});
        assert!(windows.begin(&native, &follow, &headers).is_none());
        follow["previous_response_id"] = json!("a");
        let mut second = windows.begin(&native, &follow, &headers).unwrap();
        windows.observe(
            &mut second,
            &json!({"status":"completed","usage":{"total_tokens":180},"output":["second"]}),
        );
        let mut switched = json!({"input":["question","first","next","second","more"]});
        assert_eq!(
            windows.estimate(home, &pool, &switched, &headers),
            Some(181)
        );
        assert_eq!(
            windows.estimate(home, &pool, &switched, &BTreeMap::new()),
            None
        );
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads(id TEXT,rollout_path TEXT);")
            .unwrap();
        db.execute("INSERT INTO threads VALUES(?, 'active.jsonl')", [thread])
            .unwrap();
        let records = [
            json!({"type":"compacted","payload":{"window_id":"current","replacement_history":["question","first"]}}),
            json!({"type":"response_item","payload":"next"}),
            json!({"type":"response_item","payload":"second"}),
            json!({"type":"token_usage_record","payload":{"thread_id":thread,"model":"m","usage":{"total_tokens":180}}}),
            json!({"type":"response_item","payload":"more"}),
            json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":10000}}}}),
            json!({"type":"response_item","payload":{"type":"configuration_update","reasoning":{"effort":"high"}}}),
        ];
        let path = home.join("active.jsonl");
        let rollout = records.iter().map(|r| format!("{r}\n")).collect::<String>();
        std::fs::write(&path, &rollout).unwrap();
        let restarted = UsageWindows::default();
        assert_eq!(
            restarted.estimate(home, &pool, &switched, &headers),
            Some(181)
        );
        let mut changed_window = headers.clone();
        changed_window.insert("x-codex-window-id".into(), "unrelated".into());
        assert_eq!(
            restarted.estimate(home, &pool, &switched, &changed_window),
            None
        );
        let mut different = pool.clone();
        different.upstream_model = "other".to_owned();
        assert_eq!(
            restarted.estimate(home, &different, &switched, &headers),
            None
        );
        switched["tools"] = json!([{"type":"web_search"}]);
        assert_eq!(windows.estimate(home, &pool, &switched, &headers), None);
        switched["tools"] = Value::Null;
        switched["input"][0] = json!("edited");
        assert_eq!(windows.estimate(home, &pool, &switched, &headers), None);
        assert_eq!(restarted.estimate(home, &pool, &switched, &headers), None);
        assert_eq!(std::fs::read_to_string(path).unwrap(), rollout);
    }
}
