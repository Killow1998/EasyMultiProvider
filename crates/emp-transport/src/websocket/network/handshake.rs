use crate::websocket::ClientWebSocketError;
use serde::Serialize;
use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf},
    time::{Sleep, sleep},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::websocket) enum HandshakeStage {
    Setup,
    Tcp,
    ProxyTcp,
    ProxyTls,
    ProxyConnect,
    Tls,
    Upgrade,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::websocket) enum HandshakeFailure {
    Eof,
    ConnectionReset,
    ConnectionRefused,
    BrokenPipe,
    Timeout,
    Dns,
    Certificate,
    TlsProtocol,
    HttpRejected,
    ProxyRejected,
    InvalidHandshake,
    OtherIo,
}

impl HandshakeFailure {
    pub(in crate::websocket) fn from_io(error: &io::Error) -> Self {
        if let Some(error) = error
            .get_ref()
            .and_then(|err| err.downcast_ref::<rustls::Error>())
        {
            return match error {
                rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented => {
                    Self::Certificate
                }
                _ => Self::TlsProtocol,
            };
        }
        match error.kind() {
            io::ErrorKind::UnexpectedEof => Self::Eof,
            io::ErrorKind::ConnectionReset => Self::ConnectionReset,
            io::ErrorKind::ConnectionRefused => Self::ConnectionRefused,
            io::ErrorKind::BrokenPipe => Self::BrokenPipe,
            io::ErrorKind::TimedOut => Self::Timeout,
            _ => Self::OtherIo,
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct WebSocketHandshake {
    setup_ms: Option<u64>,
    tcp_ms: Option<u64>,
    proxy_tcp_ms: Option<u64>,
    proxy_tls_ms: Option<u64>,
    proxy_connect_ms: Option<u64>,
    tls_ms: Option<u64>,
    upgrade_ms: Option<u64>,
    failed_stage: Option<HandshakeStage>,
    failure_kind: Option<HandshakeFailure>,
    failure_http_status: Option<u16>,
}

impl WebSocketHandshake {
    pub(in crate::websocket) async fn measure<T>(
        &mut self,
        stage: HandshakeStage,
        operation: impl Future<Output = Result<T, ClientWebSocketError>>,
    ) -> Result<T, ClientWebSocketError> {
        let started = Instant::now();
        let result = operation.await;
        let milliseconds = match stage {
            HandshakeStage::Setup => &mut self.setup_ms,
            HandshakeStage::Tcp => &mut self.tcp_ms,
            HandshakeStage::ProxyTcp => &mut self.proxy_tcp_ms,
            HandshakeStage::ProxyTls => &mut self.proxy_tls_ms,
            HandshakeStage::ProxyConnect => &mut self.proxy_connect_ms,
            HandshakeStage::Tls => &mut self.tls_ms,
            HandshakeStage::Upgrade => &mut self.upgrade_ms,
        };
        *milliseconds = Some(started.elapsed().as_millis() as u64);
        if let Err(error) = &result {
            let kind = error
                .handshake_failure
                .unwrap_or(HandshakeFailure::InvalidHandshake);
            self.failed_stage = Some(stage);
            self.failure_kind = Some(kind);
            self.failure_http_status =
                (kind == HandshakeFailure::HttpRejected).then_some(error.status());
        }
        result
    }
}

pub(in crate::websocket) struct HandshakeIo<S> {
    io: S,
    timeout: Option<Duration>,
    read_wait: Option<Pin<Box<Sleep>>>,
    write_wait: Option<Pin<Box<Sleep>>>,
}

impl<S> HandshakeIo<S> {
    pub(in crate::websocket) fn new(io: S, timeout: Duration) -> Self {
        Self {
            io,
            timeout: Some(timeout),
            read_wait: None,
            write_wait: None,
        }
    }

    pub(super) fn finish(&mut self) {
        self.timeout = None;
        self.read_wait = None;
        self.write_wait = None;
    }
}

impl<S: AsyncWrite + Unpin> HandshakeIo<S> {
    pub(in crate::websocket) async fn write_flushed(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.write_all(bytes).await?;
        self.flush().await
    }
}

fn with_idle_timeout<T>(
    result: Poll<io::Result<T>>,
    timeout: Option<Duration>,
    wait: &mut Option<Pin<Box<Sleep>>>,
    cx: &mut Context<'_>,
) -> Poll<io::Result<T>> {
    if result.is_ready() {
        *wait = None;
    } else if let Some(timeout) = timeout
        && wait
            .get_or_insert_with(|| Box::pin(sleep(timeout)))
            .as_mut()
            .poll(cx)
            .is_ready()
    {
        return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
    }
    result
}

impl<S: AsyncRead + Unpin> AsyncRead for HandshakeIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let read = Pin::new(&mut self.io).poll_read(cx, output);
        with_idle_timeout(read, self.timeout, &mut self.read_wait, cx)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for HandshakeIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.io).poll_write(cx, bytes);
        with_idle_timeout(written, self.timeout, &mut self.write_wait, cx)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let flushed = Pin::new(&mut self.io).poll_flush(cx);
        with_idle_timeout(flushed, self.timeout, &mut self.write_wait, cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
