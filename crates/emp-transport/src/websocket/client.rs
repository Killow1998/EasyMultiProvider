use super::compression::{DecompressionError, PerMessageDeflate};
use super::frame::{
    FrameDecodeError, FrameDecoder, FramePoll, WebSocketEvent, close_payload, write_frame,
};
use super::network::{
    HandshakeIo, HandshakeStage, Socket, http_response_status, read_http_head, websocket_connection,
};
use super::{ClientWebSocketError, WebSocketHandshake, WebSocketTraffic, websocket_accept};
use crate::MAX_PROXY_REQUEST_BYTES;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use url::Url;

pub struct AsyncClientWebSocket {
    pub(super) stream: Box<dyn Socket>,
    closed: bool,
    peer_close: Option<WebSocketPeerClose>,
    response_headers: BTreeMap<String, String>,
    pub(super) compression: Option<PerMessageDeflate>,
    pub(super) max_message_bytes: usize,
    pub(super) frame_decoder: FrameDecoder,
    deferred: VecDeque<(FramePoll, usize)>,
    deferred_bytes: usize,
    upload_replies: VecDeque<Result<WebSocketEvent, ClientWebSocketError>>,
    traffic: WebSocketTraffic,
    write_timeout: Duration,
    protocol_close: Option<(u16, &'static str)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UploadReply {
    Control,
    Response,
    Terminal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebSocketUpload {
    Complete,
    Interrupted,
    ClosedBeforeWrite,
}

#[derive(Clone, Copy)]
pub struct WebSocketPeerClose {
    pub code: u16,
    pub has_reason: bool,
}

impl AsyncClientWebSocket {
    pub async fn connect_with_proxy(
        url: &str,
        headers: &BTreeMap<String, String>,
        timeout: Duration,
        proxy: Option<&str>,
    ) -> Result<Self, ClientWebSocketError> {
        Self::connect_with_proxy_observed(
            url,
            headers,
            timeout,
            proxy,
            &mut WebSocketHandshake::default(),
        )
        .await
    }

    pub async fn connect_with_proxy_observed(
        url: &str,
        headers: &BTreeMap<String, String>,
        timeout: Duration,
        proxy: Option<&str>,
        observation: &mut WebSocketHandshake,
    ) -> Result<Self, ClientWebSocketError> {
        *observation = WebSocketHandshake::default();
        let (parsed, proxy) = observation
            .measure(HandshakeStage::Setup, async {
                let invalid_endpoint = || {
                    ClientWebSocketError::new(502, "native upstream websocket endpoint is invalid")
                };
                let parsed = Url::parse(url).map_err(|_| invalid_endpoint())?;
                if !matches!(parsed.scheme(), "ws" | "wss") {
                    return Err(invalid_endpoint());
                }
                let proxy = proxy.map(Url::parse).transpose().map_err(|_| {
                    ClientWebSocketError::new(502, "native websocket proxy is invalid")
                })?;
                if proxy.as_ref().is_some_and(|url| {
                    !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
                }) {
                    return Err(ClientWebSocketError::new(
                        502,
                        "native websocket proxy is unsupported",
                    ));
                }
                Ok((parsed, proxy))
            })
            .await?;
        let (mut stream, absolute_form, proxy_authorization) =
            websocket_connection(&parsed, proxy.as_ref(), timeout, observation).await?;
        let (response_headers, compression) = observation
            .measure(HandshakeStage::Upgrade, async {
                let (request, key) =
                    upgrade_request(&parsed, headers, absolute_form, proxy_authorization, true)?;
                let mut handshake = HandshakeIo::new(stream.as_mut(), timeout);
                handshake
                    .write_flushed(request.as_bytes())
                    .await
                    .map_err(|error| {
                        ClientWebSocketError::new(503, "native upstream websocket handshake failed")
                            .with_handshake_io(error)
                    })?;
                let head = read_http_head(&mut handshake).await?;
                let response_headers = upgrade_response(&head, &key)?;
                let compression = response_headers
                    .get("sec-websocket-extensions")
                    .map(|value| PerMessageDeflate::negotiated(value))
                    .transpose()?;
                Ok((response_headers, compression))
            })
            .await?;
        Ok(Self::new(stream, response_headers, compression, timeout))
    }

    pub(super) fn new(
        stream: Box<dyn Socket>,
        response_headers: BTreeMap<String, String>,
        compression: Option<PerMessageDeflate>,
        write_timeout: Duration,
    ) -> Self {
        Self {
            stream,
            closed: false,
            peer_close: None,
            response_headers,
            compression,
            max_message_bytes: MAX_PROXY_REQUEST_BYTES,
            frame_decoder: FrameDecoder::new(MAX_PROXY_REQUEST_BYTES),
            deferred: VecDeque::new(),
            deferred_bytes: 0,
            upload_replies: VecDeque::new(),
            traffic: Default::default(),
            write_timeout,
            protocol_close: None,
        }
    }

    pub fn response_headers(&self) -> &BTreeMap<String, String> {
        &self.response_headers
    }
    pub const fn peer_close_code(&self) -> Option<u16> {
        match self.peer_close {
            Some(close) => Some(close.code),
            None => None,
        }
    }

    pub const fn peer_close(&self) -> Option<WebSocketPeerClose> {
        self.peer_close
    }

    pub const fn traffic(&self) -> super::WebSocketTraffic {
        self.traffic
    }

    pub fn compression_enabled(&self) -> bool {
        self.compression.is_some()
    }

    pub fn set_max_message_bytes(&mut self, maximum: usize) -> Result<(), ClientWebSocketError> {
        if maximum == 0 || maximum > super::MAX_RESPONSES_WEBSOCKET_BYTES {
            return Err(ClientWebSocketError::new(
                413,
                "native websocket message limit is invalid",
            ));
        }
        self.max_message_bytes = maximum;
        self.frame_decoder.set_max_message_bytes(maximum);
        Ok(())
    }

    async fn send_frame(
        &mut self,
        opcode: u8,
        payload: &[u8],
        compressed: bool,
        timeout: Option<Duration>,
    ) -> Result<(), ClientWebSocketError> {
        if self.closed {
            return Err(ClientWebSocketError::new(
                502,
                "native upstream websocket write failed",
            ));
        }
        let mask = client_mask()?;
        let first = 0x80 | if compressed { 0x40 } else { 0 } | opcode;
        let result = write_frame(&mut *self.stream, first, payload, Some(mask), timeout).await;
        self.closed = opcode == 8 || result.is_err();
        result.map_err(client_write_error)
    }

    pub async fn send_json(&mut self, value: &Value) -> Result<(), ClientWebSocketError> {
        self.send_json_with_timeout(value, Some(self.write_timeout))
            .await
    }

    pub async fn send_json_with_timeout(
        &mut self,
        value: &Value,
        timeout: Option<Duration>,
    ) -> Result<(), ClientWebSocketError> {
        let payload = serde_json::to_string(value).map_err(|_| {
            ClientWebSocketError::new(500, "native websocket request serialization failed")
        })?;
        self.send_text_with_timeout(&payload, timeout).await
    }

    pub async fn send_text(&mut self, text: &str) -> Result<(), ClientWebSocketError> {
        self.send_text_with_timeout(text, Some(self.write_timeout))
            .await
    }

    pub async fn send_json_reading_replies(
        &mut self,
        value: &Value,
        classify: impl FnMut(&str) -> UploadReply,
    ) -> Result<WebSocketUpload, ClientWebSocketError> {
        let text = serde_json::to_string(value).map_err(|_| {
            ClientWebSocketError::new(500, "native websocket request serialization failed")
        })?;
        if self.closed {
            return Err(ClientWebSocketError::new(
                502,
                "native upstream websocket write failed",
            ));
        }
        if text.len() > self.max_message_bytes {
            return Err(ClientWebSocketError::new(
                413,
                "native websocket request is too large",
            ));
        }
        let compressed = self
            .compression
            .as_mut()
            .map(|compression| compression.compress(text.as_bytes(), self.max_message_bytes))
            .transpose()?;
        self.send_text_reading_replies(
            text.len(),
            compressed.as_deref().unwrap_or(text.as_bytes()),
            compressed.is_some(),
            classify,
        )
        .await
    }

    async fn send_text_reading_replies(
        &mut self,
        decoded_bytes: usize,
        payload: &[u8],
        compressed: bool,
        mut classify: impl FnMut(&str) -> UploadReply,
    ) -> Result<WebSocketUpload, ClientWebSocketError> {
        let result = {
            let mut read_bytes = 0usize;
            let mut pongs = Vec::new();
            let write_polled = AtomicBool::new(false);
            const FRAGMENT_BYTES: usize = 1024 * 1024;
            let mut fragments = payload.chunks(FRAGMENT_BYTES).enumerate().peekable();
            'upload: loop {
                let Some((index, fragment)) = fragments.next() else {
                    break Ok(WebSocketUpload::Complete);
                };
                let first = if index == 0 {
                    1 | if compressed { 0x40 } else { 0 }
                } else {
                    0
                };
                let last = fragments.peek().is_none();
                let first = first | if last { 0x80 } else { 0 };
                let mask = match client_mask() {
                    Ok(mask) => mask,
                    Err(error) => break Err(error),
                };
                {
                    let (mut reader, mut writer) = tokio::io::split(&mut *self.stream);
                    let send = async {
                        write_polled.store(true, Ordering::Relaxed);
                        write_frame(&mut writer, first, fragment, Some(mask), None).await
                    };
                    tokio::pin!(send);
                    loop {
                        tokio::select! {
                            biased;
                            frame = self.frame_decoder.read(&mut reader, false, compressed), if read_bytes < self.max_message_bytes => {
                                let already_polled = write_polled.load(Ordering::Relaxed);
                                let event = match frame {
                                    Ok(frame) => decode_event(
                                        frame, &mut self.compression, self.max_message_bytes, &mut self.traffic,
                                        &mut self.peer_close, &mut self.protocol_close,
                                    ),
                                    Err(error) => Err(map_frame_error(error, &mut self.traffic, &mut self.protocol_close)),
                                };
                                let stop = match &event {
                                    Ok(WebSocketEvent::Text(text)) => {
                                        let reply = classify(text);
                                        if !already_polled && reply != UploadReply::Control {
                                            break 'upload Ok(WebSocketUpload::ClosedBeforeWrite);
                                        }
                                        read_bytes += text.len();
                                        reply == UploadReply::Terminal
                                    }
                                    Ok(WebSocketEvent::Ping(payload)) => {
                                        read_bytes += payload.len() + std::mem::size_of::<Vec<u8>>();
                                        pongs.push(payload.clone());
                                        continue;
                                    }
                                    _ => true,
                                };
                                self.upload_replies.push_back(event);
                                read_bytes += std::mem::size_of::<WebSocketEvent>();
                                if stop {
                                    break 'upload Ok(if already_polled {
                                        WebSocketUpload::Interrupted
                                    } else {
                                        WebSocketUpload::ClosedBeforeWrite
                                    });
                                }
                            }
                            result = &mut send => {
                                if let Err(error) = result {
                                    break 'upload Err(client_write_error(error));
                                }
                                break;
                            }
                        }
                    }
                }
                for pong in pongs.drain(..) {
                    read_bytes -= pong.len() + std::mem::size_of::<Vec<u8>>();
                    if let Err(error) = self.send_pong(&pong).await {
                        if last {
                            self.upload_replies.push_back(Err(error));
                            break 'upload Ok(WebSocketUpload::Complete);
                        }
                        break 'upload Err(error);
                    }
                }
            }
        };
        let sent = matches!(result, Ok(WebSocketUpload::Complete));
        self.closed |= !sent;
        if matches!(result, Ok(WebSocketUpload::ClosedBeforeWrite)) {
            self.upload_replies.clear();
        } else {
            self.record_write(sent, decoded_bytes, payload.len());
        }
        match result {
            Err(error) if !self.upload_replies.is_empty() => {
                self.upload_replies.push_back(Err(error));
                Ok(WebSocketUpload::Interrupted)
            }
            result => result,
        }
    }

    async fn send_text_with_timeout(
        &mut self,
        text: &str,
        timeout: Option<Duration>,
    ) -> Result<(), ClientWebSocketError> {
        if text.len() > self.max_message_bytes {
            return Err(ClientWebSocketError::new(
                413,
                "native websocket request is too large",
            ));
        }
        let (result, encoded_bytes) = if let Some(compression) = self.compression.as_mut() {
            let payload = compression.compress(text.as_bytes(), self.max_message_bytes)?;
            (
                self.send_frame(1, &payload, true, timeout).await,
                payload.len(),
            )
        } else {
            (
                self.send_frame(1, text.as_bytes(), false, timeout).await,
                text.len(),
            )
        };
        self.record_write(result.is_ok(), text.len(), encoded_bytes);
        result
    }

    fn record_write(&mut self, sent: bool, decoded_bytes: usize, encoded_bytes: usize) {
        if sent {
            self.traffic.decoded_sent = self
                .traffic
                .decoded_sent
                .map(|n| n.saturating_add(decoded_bytes as u64));
            self.traffic.encoded_sent = self
                .traffic
                .encoded_sent
                .map(|n| n.saturating_add(encoded_bytes as u64));
        } else {
            self.traffic.decoded_sent = None;
            self.traffic.encoded_sent = None;
        }
    }

    pub async fn send_pong(&mut self, payload: &[u8]) -> Result<(), ClientWebSocketError> {
        if payload.len() > 125 {
            return Err(ClientWebSocketError::new(
                502,
                "invalid upstream websocket ping",
            ));
        }
        self.send_frame(10, payload, false, Some(self.write_timeout))
            .await
    }

    pub async fn close(&mut self, code: u16, reason: &str) {
        if !self.closed {
            let (code, reason) = self.protocol_close.take().unwrap_or((code, reason));
            let _ = self
                .send_frame(
                    8,
                    &close_payload(code, reason),
                    false,
                    Some(self.write_timeout),
                )
                .await;
        }
    }

    pub async fn read_idle(&mut self) -> Result<WebSocketEvent, ClientWebSocketError> {
        while self.deferred_bytes < self.max_message_bytes {
            let frame = self.read_frame().await?;
            let FramePoll::Message { payload, .. } = &frame else {
                return self.decode_event(frame);
            };
            let bytes = payload.capacity() + std::mem::size_of::<(FramePoll, usize)>();
            self.deferred.push_back((frame, bytes));
            self.deferred_bytes += bytes;
        }
        std::future::pending().await
    }

    pub async fn read_socket(&mut self) -> Result<WebSocketEvent, ClientWebSocketError> {
        let frame = self.read_frame().await?;
        self.decode_event(frame)
    }

    pub async fn read(&mut self) -> Result<WebSocketEvent, ClientWebSocketError> {
        if let Some(event) = self.upload_replies.pop_front() {
            return event;
        }
        let frame = if let Some((frame, bytes)) = self.deferred.pop_front() {
            self.deferred_bytes -= bytes;
            frame
        } else {
            self.read_frame().await?
        };
        self.decode_event(frame)
    }

    async fn read_frame(&mut self) -> Result<FramePoll, ClientWebSocketError> {
        if self.closed {
            return Ok(FramePoll::Closed {
                code: self.peer_close_code(),
                payload: Vec::new(),
            });
        }
        self.frame_decoder
            .read(&mut self.stream, false, self.compression.is_some())
            .await
            .map_err(|error| map_frame_error(error, &mut self.traffic, &mut self.protocol_close))
    }

    fn decode_event(&mut self, frame: FramePoll) -> Result<WebSocketEvent, ClientWebSocketError> {
        decode_event(
            frame,
            &mut self.compression,
            self.max_message_bytes,
            &mut self.traffic,
            &mut self.peer_close,
            &mut self.protocol_close,
        )
    }
}

fn decode_event(
    frame: FramePoll,
    compression: &mut Option<PerMessageDeflate>,
    max_message_bytes: usize,
    traffic: &mut WebSocketTraffic,
    peer_close: &mut Option<WebSocketPeerClose>,
    protocol_close: &mut Option<(u16, &'static str)>,
) -> Result<WebSocketEvent, ClientWebSocketError> {
    match frame {
        FramePoll::Pending => unreachable!("async frame reads wait for I/O"),
        FramePoll::Ping(payload) => Ok(WebSocketEvent::Ping(payload)),
        FramePoll::Closed { code, payload } => {
            if let Some(code) = code.filter(|_| payload.len() >= 2) {
                *peer_close = Some(WebSocketPeerClose {
                    code,
                    has_reason: payload.len() > 2,
                });
            } else if code.is_none() {
                *peer_close = None;
            }
            Ok(WebSocketEvent::Closed { code, payload })
        }
        FramePoll::Message {
            opcode: 1,
            payload,
            compressed,
        } => {
            traffic.encoded_received = traffic
                .encoded_received
                .map(|n| n.saturating_add(payload.len() as u64));
            let payload = if compressed {
                match compression
                    .as_mut()
                    .expect("compressed messages require negotiated compression")
                    .decompress(&payload, max_message_bytes)
                {
                    Ok(payload) => payload,
                    Err(DecompressionError::TooLarge) => {
                        traffic.decoded_received = None;
                        *protocol_close = Some((1009, "message too large"));
                        return Err(ClientWebSocketError::new(
                            502,
                            "native upstream websocket event is too large",
                        ));
                    }
                    Err(DecompressionError::Invalid) => {
                        traffic.decoded_received = None;
                        *protocol_close = Some((1002, "invalid compression"));
                        return Err(ClientWebSocketError::new(
                            502,
                            "native upstream websocket compression is invalid",
                        ));
                    }
                }
            } else {
                payload
            };
            traffic.decoded_received = traffic
                .decoded_received
                .map(|n| n.saturating_add(payload.len() as u64));
            match String::from_utf8(payload) {
                Ok(text) => Ok(WebSocketEvent::Text(text)),
                Err(_) => {
                    *protocol_close = Some((1007, "text must be UTF-8"));
                    Err(ClientWebSocketError::new(
                        502,
                        "native upstream websocket event is not UTF-8",
                    ))
                }
            }
        }
        FramePoll::Message { .. } => {
            *protocol_close = Some((1003, "unsupported data frame"));
            Err(ClientWebSocketError::new(
                502,
                "native upstream websocket frame type is unsupported",
            ))
        }
    }
}

fn map_frame_error(
    error: FrameDecodeError,
    traffic: &mut WebSocketTraffic,
    protocol_close: &mut Option<(u16, &'static str)>,
) -> ClientWebSocketError {
    traffic.decoded_received = None;
    traffic.encoded_received = None;
    match error {
        FrameDecodeError::Protocol => {
            *protocol_close = Some((1002, "invalid frame"));
            ClientWebSocketError::new(502, "native upstream websocket frame is invalid")
        }
        FrameDecodeError::TooLarge => {
            *protocol_close = Some((1009, "message too large"));
            ClientWebSocketError::new(502, "native upstream websocket event is too large")
        }
        FrameDecodeError::AtCapacity => {
            ClientWebSocketError::new(503, "not enough memory for websocket message")
        }
        FrameDecodeError::Io => ClientWebSocketError::new(502, "native upstream websocket closed"),
    }
}

pub(super) fn client_mask() -> Result<[u8; 4], ClientWebSocketError> {
    let mut mask = [0u8; 4];
    getrandom::getrandom(&mut mask).map_err(|_| {
        ClientWebSocketError::new(500, "native websocket randomness is unavailable")
    })?;
    Ok(mask)
}

pub(super) fn client_write_error(error: std::io::Error) -> ClientWebSocketError {
    ClientWebSocketError {
        io_kind: Some(error.kind()),
        ..ClientWebSocketError::new(502, "native upstream websocket write failed")
    }
}

pub(super) fn upgrade_request(
    parsed: &Url,
    headers: &BTreeMap<String, String>,
    absolute_form: bool,
    proxy_authorization: Option<String>,
    negotiate_compression: bool,
) -> Result<(String, String), ClientWebSocketError> {
    let host = parsed.host_str().ok_or_else(|| {
        ClientWebSocketError::new(502, "native upstream websocket endpoint is invalid")
    })?;
    let port = parsed.port_or_known_default().ok_or_else(|| {
        ClientWebSocketError::new(502, "native upstream websocket endpoint is invalid")
    })?;
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce).map_err(|_| {
        ClientWebSocketError::new(500, "native websocket randomness is unavailable")
    })?;
    let key = STANDARD.encode(nonce);
    let authority = if parsed.port().is_some() {
        format!("{host}:{port}")
    } else {
        host.to_owned()
    };
    let mut path = parsed.path().to_owned();
    if path.is_empty() {
        path.push('/');
    }
    if let Some(query) = parsed.query() {
        path.push('?');
        path.push_str(query);
    }
    if absolute_form {
        path = format!("{}://{authority}{path}", parsed.scheme());
    }
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n"
    );
    if negotiate_compression {
        request
            .push_str("Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n");
    }
    if let Some(authorization) = proxy_authorization {
        request.push_str("Proxy-Authorization: ");
        request.push_str(&authorization);
        request.push_str("\r\n");
    }
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host"
                | "upgrade"
                | "connection"
                | "sec-websocket-version"
                | "sec-websocket-key"
                | "sec-websocket-extensions"
        ) {
            continue;
        }
        if name
            .bytes()
            .any(|byte| byte == b'\r' || byte == b'\n' || byte == b':')
            || value.bytes().any(|byte| byte == b'\r' || byte == b'\n')
        {
            return Err(ClientWebSocketError::new(
                502,
                "native websocket header is invalid",
            ));
        }
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    Ok((request, key))
}

pub(super) fn upgrade_response(
    head: &[u8],
    key: &str,
) -> Result<BTreeMap<String, String>, ClientWebSocketError> {
    let text = std::str::from_utf8(head)
        .map_err(|_| ClientWebSocketError::new(502, "native websocket handshake is invalid"))?;
    let mut lines = text.split("\r\n");
    let status = lines
        .next()
        .and_then(http_response_status)
        .ok_or_else(|| ClientWebSocketError::new(502, "native websocket handshake is invalid"))?;
    if status != 101 {
        return Err(ClientWebSocketError::upgrade_rejected(
            status,
            "native upstream websocket upgrade was rejected",
        ));
    }
    let response_headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect::<std::collections::BTreeMap<_, _>>();
    if response_headers
        .get("upgrade")
        .is_none_or(|value| !value.eq_ignore_ascii_case("websocket"))
        || response_headers.get("connection").is_none_or(|value| {
            !value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        })
        || response_headers.get("sec-websocket-accept")
            != Some(
                &websocket_accept(key).map_err(|_| {
                    ClientWebSocketError::new(500, "native websocket accept failed")
                })?,
            )
    {
        return Err(ClientWebSocketError::new(
            502,
            "native websocket handshake is invalid",
        ));
    }
    Ok(response_headers)
}
