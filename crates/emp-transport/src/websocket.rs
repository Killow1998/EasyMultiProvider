use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use std::fmt;

mod client;
mod compression;
mod frame;
mod local;
mod network;
mod server;
#[cfg(test)]
mod tests;

pub use client::{AsyncClientWebSocket, UploadReply, WebSocketPeerClose, WebSocketUpload};
pub use frame::WebSocketEvent;
pub use local::LocalWebSocket;
pub use network::WebSocketHandshake;
pub use server::{WebSocketReader, WebSocketWriter, split_websocket};
#[doc(hidden)]
pub mod websocket_codec {
    pub use super::{
        frame::{FrameDecodeError, FrameDecoder, FramePoll},
        frame_length_prefix,
        server::map_downstream_frame_error,
    };
}
pub const DEFAULT_WEBSOCKET_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

const WEBSOCKET_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
pub const MAX_RESPONSES_WEBSOCKET_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebSocketError {
    code: u16,
    message: &'static str,
}

impl WebSocketError {
    #[doc(hidden)]
    pub const fn new(code: u16, message: &'static str) -> Self {
        Self { code, message }
    }
    pub const fn close_code(self) -> u16 {
        self.code
    }
}

/// RFC 6455 payload length prefix: 7-bit inline, 126 + u16, or 127 + u64.
pub fn frame_length_prefix(length: usize) -> Vec<u8> {
    if length < 126 {
        vec![length as u8]
    } else if length <= u16::MAX as usize {
        let mut bytes = vec![126];
        bytes.extend_from_slice(&(length as u16).to_be_bytes());
        bytes
    } else {
        let mut bytes = vec![127];
        bytes.extend_from_slice(&(length as u64).to_be_bytes());
        bytes
    }
}

impl fmt::Display for WebSocketError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}
impl std::error::Error for WebSocketError {}

pub fn websocket_accept(key: &str) -> Result<String, WebSocketError> {
    let raw = STANDARD
        .decode(key.as_bytes())
        .map_err(|_| WebSocketError::new(1002, "invalid Sec-WebSocket-Key"))?;
    if raw.len() != 16 {
        return Err(WebSocketError::new(1002, "invalid Sec-WebSocket-Key"));
    }
    let mut source = Vec::with_capacity(key.len() + WEBSOCKET_GUID.len());
    source.extend_from_slice(key.as_bytes());
    source.extend_from_slice(WEBSOCKET_GUID.as_bytes());
    Ok(STANDARD.encode(digest(&SHA1_FOR_LEGACY_USE_ONLY, &source).as_ref()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientWebSocketError {
    status: u16,
    message: &'static str,
    upgrade_rejection: bool,
    io_kind: Option<std::io::ErrorKind>,
    handshake_failure: Option<network::HandshakeFailure>,
}
impl ClientWebSocketError {
    #[doc(hidden)]
    pub const fn new(status: u16, message: &'static str) -> Self {
        Self {
            status,
            message,
            upgrade_rejection: false,
            io_kind: None,
            handshake_failure: None,
        }
    }
    const fn upgrade_rejected(status: u16, message: &'static str) -> Self {
        Self {
            upgrade_rejection: true,
            ..Self::new(status, message)
                .with_handshake_failure(network::HandshakeFailure::HttpRejected)
        }
    }
    const fn with_handshake_failure(mut self, failure: network::HandshakeFailure) -> Self {
        self.handshake_failure = Some(failure);
        self
    }

    fn with_handshake_io(self, error: std::io::Error) -> Self {
        self.with_handshake_failure(network::HandshakeFailure::from_io(&error))
    }
    pub const fn status(self) -> u16 {
        self.status
    }
    pub const fn is_upgrade_rejection(self) -> bool {
        self.upgrade_rejection
    }
}
impl fmt::Display for ClientWebSocketError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)?;
        if let Some(kind) = self.io_kind {
            write!(formatter, " ({kind:?})")?;
        }
        Ok(())
    }
}
impl std::error::Error for ClientWebSocketError {}

/// Complete text application payload bytes. Partial writes/failed decoding
/// become unknown; framing, control, handshakes and TLS overhead are excluded.
#[derive(Clone, Copy)]
pub struct WebSocketTraffic {
    pub decoded_sent: Option<u64>,
    pub encoded_sent: Option<u64>,
    pub decoded_received: Option<u64>,
    pub encoded_received: Option<u64>,
}
impl Default for WebSocketTraffic {
    fn default() -> Self {
        Self {
            decoded_sent: Some(0),
            encoded_sent: Some(0),
            decoded_received: Some(0),
            encoded_received: Some(0),
        }
    }
}

fn local_socket_error(error: std::io::Error) -> ClientWebSocketError {
    use std::io::ErrorKind;
    let status = match error.kind() {
        ErrorKind::PermissionDenied => 403,
        ErrorKind::TimedOut | ErrorKind::WouldBlock => 504,
        ErrorKind::NotFound
        | ErrorKind::ConnectionRefused
        | ErrorKind::ConnectionReset
        | ErrorKind::UnexpectedEof => 503,
        _ => 500,
    };
    ClientWebSocketError::new(status, "local Codex control socket is unavailable")
}
