use crate::services::request_facts::compact_bytes;
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContinuationReason {
    UnsupportedDialect,
    ScopeMismatch,
    RouteMismatch,
    IdentityMismatch,
    PriorResponseMismatch,
    UpstreamDisconnected,
    UpstreamRecoveryRequired,
    IncrementalFallbackUnavailable,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpstreamClosePhase {
    BeforeUpload,
    DuringUpload,
    AwaitingResponseEvent,
    AfterResponseEvent,
}

pub(crate) enum UpstreamControl {
    ResponseMetadata,
    CodexResponseMetadata,
    RateLimits,
    Keepalive,
}

impl UpstreamControl {
    pub(crate) fn from_kind(kind: &str) -> Option<Self> {
        match kind {
            "response.metadata" => Some(Self::ResponseMetadata),
            "codex.response.metadata" => Some(Self::CodexResponseMetadata),
            "codex.rate_limits" => Some(Self::RateLimits),
            "keepalive" => Some(Self::Keepalive),
            _ => None,
        }
    }
}

#[derive(Default, Serialize)]
pub(crate) struct UpstreamControls {
    response_metadata: u32,
    codex_response_metadata: u32,
    rate_limits: u32,
    keepalive: u32,
}

impl UpstreamControls {
    pub(crate) fn record(&mut self, event: UpstreamControl) {
        let count = match event {
            UpstreamControl::ResponseMetadata => &mut self.response_metadata,
            UpstreamControl::CodexResponseMetadata => &mut self.codex_response_metadata,
            UpstreamControl::RateLimits => &mut self.rate_limits,
            UpstreamControl::Keepalive => &mut self.keepalive,
        };
        *count = count.saturating_add(1);
    }

    fn is_empty(&self) -> bool {
        self.response_metadata == 0
            && self.codex_response_metadata == 0
            && self.rate_limits == 0
            && self.keepalive == 0
    }
}

#[derive(Default, Serialize)]
pub(crate) struct NativeContinuation {
    pub(crate) reason: Option<ContinuationReason>,
    pub(crate) has_prior: bool,
    pub(crate) local_prior_matches: Option<bool>,
    pub(crate) prior_was_prewarm: Option<bool>,
    pub(crate) upstream_connection_available: Option<bool>,
    pub(crate) scope_matches: Option<bool>,
    pub(crate) thread_matches: Option<bool>,
    pub(crate) window_matches: Option<bool>,
    pub(crate) route_matches: Option<bool>,
    pub(crate) identity_matches: Option<bool>,
    pub(crate) connect_attempts: u32,
    pub(crate) connections_opened: u32,
    pub(crate) connection_reused: Option<bool>,
    pub(crate) handshake_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) upstream_handshake: Option<emp_transport::WebSocketHandshake>,
    pub(crate) peer_close_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) upstream_close_phase: Option<UpstreamClosePhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) peer_close_has_reason: Option<bool>,
    pub(crate) transport_error: Option<String>,
    pub(crate) upstream_control_events: u32,
    #[serde(skip_serializing_if = "UpstreamControls::is_empty")]
    pub(crate) upstream_control_types: UpstreamControls,
    #[serde(skip_serializing_if = "UpstreamControls::is_empty")]
    pub(crate) upstream_controls_during_upload: UpstreamControls,
    pub(crate) upstream_response_event_seen: Option<bool>,
    pub(crate) http_fallback: bool,
    pub(crate) upload_ms: Option<u64>,
    pub(crate) downstream_decoded_bytes: Option<u64>,
    pub(crate) upstream_decoded_bytes_sent: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_bytes_by_kind: Option<PayloadBytes>,
    pub(crate) upstream_encoded_bytes_sent: Option<u64>,
    pub(crate) upstream_decoded_bytes_received: Option<u64>,
    pub(crate) upstream_encoded_bytes_received: Option<u64>,
    pub(crate) permessage_deflate: Option<bool>,
}

impl NativeContinuation {
    pub(crate) fn peer_close(&mut self, close: Option<emp_transport::WebSocketPeerClose>) {
        self.peer_close_code = close.map(|close| close.code);
        self.peer_close_has_reason = close.map(|close| close.has_reason);
    }

    pub(crate) fn measure_payload(
        &mut self,
        payload: &Value,
        before: emp_transport::WebSocketTraffic,
        after: emp_transport::WebSocketTraffic,
    ) {
        self.request_bytes_by_kind = delta(before.decoded_sent, after.decoded_sent)
            .filter(|sent| *sent != 0)
            .map(|sent| PayloadBytes::measure(payload, sent));
    }

    pub(crate) fn traffic(
        &mut self,
        before: emp_transport::WebSocketTraffic,
        after: emp_transport::WebSocketTraffic,
        compression: bool,
    ) {
        self.upstream_decoded_bytes_sent = delta(before.decoded_sent, after.decoded_sent);
        self.upstream_encoded_bytes_sent = delta(before.encoded_sent, after.encoded_sent);
        self.upstream_decoded_bytes_received =
            delta(before.decoded_received, after.decoded_received);
        self.upstream_encoded_bytes_received =
            delta(before.encoded_received, after.encoded_received);
        self.permessage_deflate = Some(compression);
    }
}
fn delta(before: Option<u64>, after: Option<u64>) -> Option<u64> {
    after?.checked_sub(before?)
}

#[derive(Default, Serialize)]
struct PayloadBytes {
    images: u64,
    encrypted_content: u64,
    tool_definitions: u64,
    tool_inputs: u64,
    tool_outputs: u64,
    messages: u64,
    other: u64,
}

impl PayloadBytes {
    fn measure(payload: &Value, sent: u64) -> Self {
        let mut bytes = Self::default();
        if let Some(tools) = payload.get("tools") {
            bytes.tool_definitions = compact_bytes(tools);
        }
        if let Some(instructions) = payload.get("instructions") {
            bytes.messages = compact_bytes(instructions);
        }
        for item in payload["input"].as_array().into_iter().flatten() {
            let kind = item["type"].as_str().unwrap_or("message");
            match kind {
                "additional_tools" => bytes.tool_definitions += compact_bytes(item),
                "function_call" | "custom_tool_call" | "tool_search_call" | "computer_call" => {
                    bytes.tool_inputs += compact_bytes(item);
                }
                "function_call_output" | "custom_tool_call_output" | "computer_call_output" => {
                    if let Some(output) = item.get("output") {
                        bytes.tool_outputs += content_bytes(output, &mut bytes.images);
                    }
                }
                "tool_search_output" => bytes.tool_outputs += compact_bytes(item),
                "message" => {
                    if let Some(content) = item.get("content") {
                        bytes.messages += content_bytes(content, &mut bytes.images);
                    }
                }
                "input_image" => bytes.images += compact_bytes(item),
                _ => {
                    if let Some(encrypted) = item.get("encrypted_content") {
                        bytes.encrypted_content += compact_bytes(encrypted);
                    }
                }
            }
        }
        bytes.other = sent
            - bytes.images
            - bytes.encrypted_content
            - bytes.tool_definitions
            - bytes.tool_inputs
            - bytes.tool_outputs
            - bytes.messages;
        bytes
    }
}

fn content_bytes(content: &Value, images: &mut u64) -> u64 {
    let mut bytes = 0;
    for part in content
        .as_array()
        .map_or(std::slice::from_ref(content), Vec::as_slice)
    {
        if matches!(
            part["type"].as_str(),
            Some("input_image" | "computer_screenshot")
        ) {
            *images += compact_bytes(part);
        } else {
            bytes += compact_bytes(part);
        }
    }
    bytes
}
