//! Upstream WebSocket client lifecycle and frame I/O.

use super::compression::{DecompressionError, PerMessageDeflate};
use super::network::{ReadWrite, ReadyReader, read_http_head, websocket_connection};
use super::{
    ClientWebSocket, ClientWebSocketError, frame_length_prefix, local_socket_error,
    websocket_accept,
};
use crate::{
    MAX_PROXY_REQUEST_BYTES,
    websocket_pump::{FrameDecodeError, FrameDecoder, FramePoll, WebSocketPoll},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::io::Write;
use std::time::Duration;
use url::Url;

impl ClientWebSocket {
    pub fn connect(
        url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<Self, ClientWebSocketError> {
        Self::connect_with_proxy(url, headers, timeout, None)
    }

    pub fn connect_with_proxy(
        url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        timeout: Duration,
        proxy: Option<&str>,
    ) -> Result<Self, ClientWebSocketError> {
        let parsed = Url::parse(url).map_err(|_| {
            ClientWebSocketError::new(502, "native upstream websocket endpoint is invalid")
        })?;
        if !matches!(parsed.scheme(), "ws" | "wss") {
            return Err(ClientWebSocketError::new(
                502,
                "native upstream websocket endpoint is invalid",
            ));
        }
        let (stream, absolute_form, proxy_authorization) =
            websocket_connection(&parsed, proxy, timeout)?;
        Self::handshake(
            stream,
            &parsed,
            headers,
            absolute_form,
            proxy_authorization,
            true,
            Duration::from_secs(300),
        )
    }

    /// Read-only Codex control transport. It never consults proxy settings.
    pub fn connect_local(
        path: &std::path::Path,
        timeout: Duration,
    ) -> Result<Self, ClientWebSocketError> {
        std::fs::metadata(path).map_err(local_socket_error)?;
        let address = socket2::SockAddr::unix(path).map_err(local_socket_error)?;
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)
            .map_err(local_socket_error)?;
        socket
            .connect_timeout(&address, timeout)
            .map_err(local_socket_error)?;
        socket
            .set_read_timeout(Some(timeout))
            .map_err(local_socket_error)?;
        socket
            .set_write_timeout(Some(timeout))
            .map_err(local_socket_error)?;
        let url = Url::parse("ws://localhost/").expect("constant local WebSocket URL");
        let mut client = Self::handshake(
            Box::new(socket),
            &url,
            &std::collections::BTreeMap::new(),
            false,
            None,
            false,
            timeout,
        )?;
        client.set_max_message_bytes(2 * 1024 * 1024)?;
        client.local_control = true;
        Ok(client)
    }

    fn handshake(
        mut stream: Box<dyn ReadWrite>,
        parsed: &Url,
        headers: &std::collections::BTreeMap<String, String>,
        absolute_form: bool,
        proxy_authorization: Option<String>,
        negotiate_compression: bool,
        read_timeout: Duration,
    ) -> Result<Self, ClientWebSocketError> {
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
            request.push_str(
                "Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n",
            );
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
        stream
            .write_all(request.as_bytes())
            .and_then(|_| stream.flush())
            .map_err(|_| {
                ClientWebSocketError::new(503, "native upstream websocket handshake failed")
            })?;
        let head = read_http_head(stream.as_mut())?;
        let text = std::str::from_utf8(&head)
            .map_err(|_| ClientWebSocketError::new(502, "native websocket handshake is invalid"))?;
        let mut lines = text.split("\r\n");
        let status = lines
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|value| value.parse::<u16>().ok())
            .ok_or_else(|| {
                ClientWebSocketError::new(502, "native websocket handshake is invalid")
            })?;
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
                != Some(&websocket_accept(&key).map_err(|_| {
                    ClientWebSocketError::new(500, "native websocket accept failed")
                })?)
        {
            return Err(ClientWebSocketError::new(
                502,
                "native websocket handshake is invalid",
            ));
        }
        let compression = match response_headers.get("sec-websocket-extensions") {
            Some(_) if !negotiate_compression => {
                return Err(ClientWebSocketError::new(
                    502,
                    "local control websocket returned an unsolicited extension",
                ));
            }
            Some(value) => Some(PerMessageDeflate::negotiated(value)?),
            None => None,
        };
        stream.set_read_timeout(Some(read_timeout)).map_err(|_| {
            ClientWebSocketError::new(503, "native upstream websocket timeout setup failed")
        })?;
        Ok(Self {
            stream,
            closed: false,
            peer_close_code: None,
            response_headers,
            compression,
            max_message_bytes: MAX_PROXY_REQUEST_BYTES,
            frame_decoder: FrameDecoder::new(MAX_PROXY_REQUEST_BYTES),
            local_control: false,
            traffic: Default::default(),
        })
    }
    pub fn response_headers(&self) -> &std::collections::BTreeMap<String, String> {
        &self.response_headers
    }
    pub const fn peer_close_code(&self) -> Option<u16> {
        self.peer_close_code
    }

    pub const fn traffic(&self) -> super::WebSocketTraffic {
        self.traffic
    }

    pub fn compression_enabled(&self) -> bool {
        self.compression.is_some()
    }

    /// Socket readiness only: all reads must go through this client's TLS and
    /// frame decoder, including plaintext already buffered inside them.
    pub fn readiness_stream(&self) -> std::io::Result<std::net::TcpStream> {
        self.stream.readiness_stream()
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

    pub(crate) fn set_poll_timeout(&self, timeout: Duration) -> Result<(), ClientWebSocketError> {
        self.stream.set_read_timeout(Some(timeout)).map_err(|_| {
            ClientWebSocketError::new(503, "native upstream websocket timeout setup failed")
        })
    }
    fn send_frame(
        &mut self,
        opcode: u8,
        payload: &[u8],
        compressed: bool,
    ) -> Result<(), ClientWebSocketError> {
        let mut mask = [0u8; 4];
        getrandom::getrandom(&mut mask).map_err(|_| {
            ClientWebSocketError::new(500, "native websocket randomness is unavailable")
        })?;
        let mut frame = vec![0x80 | if compressed { 0x40 } else { 0 } | opcode];
        let prefix = frame_length_prefix(payload.len());
        frame.push(0x80 | prefix[0]);
        frame.extend(&prefix[1..]);
        frame.extend_from_slice(&mask);
        let first = payload.len().min(64 * 1024);
        frame.extend(
            payload[..first]
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        self.stream
            .write_all(&frame)
            .and_then(|()| {
                // 64 KiB chunks preserve the four-byte mask alignment.
                for chunk in payload[first..].chunks(64 * 1024) {
                    frame.clear();
                    frame.extend(
                        chunk
                            .iter()
                            .enumerate()
                            .map(|(index, byte)| byte ^ mask[index % 4]),
                    );
                    self.stream.write_all(&frame)?;
                }
                self.stream.flush()
            })
            .map_err(|error| ClientWebSocketError {
                io_kind: Some(error.kind()),
                ..ClientWebSocketError::new(502, "native upstream websocket write failed")
            })
    }
    pub fn send_json(&mut self, value: &Value) -> Result<(), ClientWebSocketError> {
        let payload = serde_json::to_string(value).map_err(|_| {
            ClientWebSocketError::new(500, "native websocket request serialization failed")
        })?;
        self.send_text(&payload)
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), ClientWebSocketError> {
        if text.len() > self.max_message_bytes {
            return Err(ClientWebSocketError::new(
                413,
                "native websocket request is too large",
            ));
        }
        let (result, encoded_bytes) = if let Some(compression) = self.compression.as_mut() {
            let payload = compression.compress(text.as_bytes(), self.max_message_bytes)?;
            (self.send_frame(1, &payload, true), payload.len())
        } else {
            (self.send_frame(1, text.as_bytes(), false), text.len())
        };
        if result.is_ok() {
            self.traffic.decoded_sent = self
                .traffic
                .decoded_sent
                .map(|n| n.saturating_add(text.len() as u64));
            self.traffic.encoded_sent = self
                .traffic
                .encoded_sent
                .map(|n| n.saturating_add(encoded_bytes as u64));
        } else {
            self.traffic.decoded_sent = None;
            self.traffic.encoded_sent = None;
        }
        result
    }

    pub fn send_pong(&mut self, payload: &[u8]) -> Result<(), ClientWebSocketError> {
        if payload.len() > 125 {
            return Err(ClientWebSocketError::new(
                502,
                "invalid upstream websocket ping",
            ));
        }
        self.send_frame(10, payload, false)
    }

    pub fn close_with(&mut self, code: u16, reason: &str) {
        if self.closed {
            return;
        }
        let bytes = reason.as_bytes();
        let mut count = bytes.len().min(123);
        while !reason.is_char_boundary(count) {
            count -= 1;
        }
        let mut payload = Vec::with_capacity(count + 2);
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(&bytes[..count]);
        let _ = self.send_frame(8, &payload, false);
        self.closed = true;
    }

    pub fn poll_receive_text(&mut self) -> Result<WebSocketPoll<String>, ClientWebSocketError> {
        self.poll_receive_text_with(false)
    }

    /// Drain buffered frames and currently available TCP/TLS bytes without
    /// changing the blocking writes or the connection's idle timeout.
    pub fn poll_receive_text_ready(
        &mut self,
    ) -> Result<WebSocketPoll<String>, ClientWebSocketError> {
        self.poll_receive_text_with(true)
    }

    pub fn service_idle_control(&mut self) -> Result<bool, ClientWebSocketError> {
        while !self.closed {
            let poll = self
                .frame_decoder
                .poll_control(
                    &mut ReadyReader(&mut *self.stream),
                    self.compression.is_some(),
                )
                .map_err(|error| self.map_frame_error(error))?;
            match poll {
                FramePoll::Pending => return Ok(true),
                FramePoll::Ping(payload) => self.send_pong(&payload)?,
                FramePoll::Closed { code, .. } => {
                    self.peer_close_code = code;
                    return Ok(false);
                }
                FramePoll::Message { .. } => unreachable!("control frames only"),
            }
        }
        Ok(false)
    }

    fn poll_receive_text_with(
        &mut self,
        ready: bool,
    ) -> Result<WebSocketPoll<String>, ClientWebSocketError> {
        if self.closed {
            return Ok(WebSocketPoll::Closed {
                code: self.peer_close_code,
            });
        }
        let poll = if ready {
            self.frame_decoder.poll(
                &mut ReadyReader(&mut *self.stream),
                false,
                self.compression.is_some(),
            )
        } else {
            self.frame_decoder
                .poll(&mut *self.stream, false, self.compression.is_some())
        }
        .map_err(|error| self.map_frame_error(error))?;
        match poll {
            FramePoll::Pending => Ok(WebSocketPoll::Pending),
            FramePoll::Ping(payload) => Ok(WebSocketPoll::Ping(payload)),
            FramePoll::Closed { code, .. } => {
                self.peer_close_code = code;
                Ok(WebSocketPoll::Closed { code })
            }
            FramePoll::Message {
                opcode: 1,
                payload,
                compressed,
            } => {
                self.traffic.encoded_received = self
                    .traffic
                    .encoded_received
                    .map(|n| n.saturating_add(payload.len() as u64));
                let payload = if compressed {
                    match self
                        .compression
                        .as_mut()
                        .expect("compressed messages require negotiated compression")
                        .decompress(&payload, self.max_message_bytes)
                    {
                        Ok(payload) => payload,
                        Err(DecompressionError::TooLarge) => {
                            self.traffic.decoded_received = None;
                            self.close_with(1009, "message too large");
                            return Err(ClientWebSocketError::new(
                                502,
                                "native upstream websocket event is too large",
                            ));
                        }
                        Err(DecompressionError::Invalid) => {
                            self.traffic.decoded_received = None;
                            self.close_with(1002, "invalid compression");
                            return Err(ClientWebSocketError::new(
                                502,
                                "native upstream websocket compression is invalid",
                            ));
                        }
                    }
                } else {
                    payload
                };
                self.traffic.decoded_received = self
                    .traffic
                    .decoded_received
                    .map(|n| n.saturating_add(payload.len() as u64));
                match String::from_utf8(payload) {
                    Ok(text) => Ok(WebSocketPoll::Text(text)),
                    Err(_) => {
                        self.close_with(1007, "text must be UTF-8");
                        Err(ClientWebSocketError::new(
                            502,
                            "native upstream websocket event is not UTF-8",
                        ))
                    }
                }
            }
            FramePoll::Message { .. } => {
                self.close_with(1003, "unsupported data frame");
                Err(ClientWebSocketError::new(
                    502,
                    "native upstream websocket frame type is unsupported",
                ))
            }
        }
    }

    fn map_frame_error(&mut self, error: FrameDecodeError) -> ClientWebSocketError {
        // A failed/partial frame cannot be measured as a complete text payload.
        self.traffic.decoded_received = None;
        self.traffic.encoded_received = None;
        match error {
            FrameDecodeError::Protocol => {
                self.close_with(1002, "invalid frame");
                ClientWebSocketError::new(502, "native upstream websocket frame is invalid")
            }
            FrameDecodeError::TooLarge => {
                self.close_with(1009, "message too large");
                ClientWebSocketError::new(502, "native upstream websocket event is too large")
            }
            FrameDecodeError::AtCapacity => {
                ClientWebSocketError::new(503, "not enough memory for websocket message")
            }
            FrameDecodeError::Io => ClientWebSocketError::new(
                if self.local_control { 503 } else { 502 },
                "native upstream websocket closed",
            ),
        }
    }
    pub fn receive_json(&mut self) -> Result<Option<Value>, ClientWebSocketError> {
        loop {
            match self.receive_value()? {
                Some(value) if !value.is_object() => continue,
                value => return Ok(value),
            }
        }
    }

    /// Control RPC skips unrelated JSON values; native Responses requires objects.
    pub fn receive_value(&mut self) -> Result<Option<Value>, ClientWebSocketError> {
        loop {
            match self.poll_receive_text()? {
                WebSocketPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
                WebSocketPoll::Ping(payload) => self.send_pong(&payload)?,
                WebSocketPoll::Closed { code } => {
                    self.close_with(code.unwrap_or(1000), "");
                    return Ok(None);
                }
                WebSocketPoll::Text(text) => match serde_json::from_str(&text) {
                    Ok(value) => return Ok(Some(value)),
                    Err(_) if !self.local_control => continue,
                    Err(_) => {
                        return Err(ClientWebSocketError::new(
                            502,
                            "local control websocket event is invalid JSON",
                        ));
                    }
                },
            }
        }
    }
    pub fn close(&mut self) {
        self.close_with(1000, "");
    }
}
impl Drop for ClientWebSocket {
    fn drop(&mut self) {
        self.close();
    }
}
