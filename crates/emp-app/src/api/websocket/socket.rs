use emp_transport::{
    MAX_RESPONSES_WEBSOCKET_BYTES, RequestBudget, RequestLimits, WebSocketError, WebSocketEvent,
    WebSocketReader, WebSocketWriter, split_websocket,
};
use serde_json::Value;
use std::sync::Arc;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf},
    sync::Mutex,
};

pub(super) trait WebSocketIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> WebSocketIo for T {}

type Socket = Box<dyn WebSocketIo>;
type Reader = WebSocketReader<ReadHalf<Socket>>;

pub(super) struct Downstream {
    reader: Arc<Mutex<Reader>>,
    pub(super) writer: WebSocketWriter<WriteHalf<Socket>>,
}

pub(super) enum DownstreamEvent {
    Text(ClientRequest),
    Control,
    Closed,
}

pub(super) struct ClientRequest(pub(super) String, pub(super) Option<RequestBudget>);

impl ClientRequest {
    pub(super) fn is_interrupt(&self) -> bool {
        serde_json::from_str::<Value>(&self.0)
            .ok()
            .is_some_and(|value| value["type"] == "response.interrupt")
    }
}

#[derive(Default)]
pub(super) struct PendingTurns {
    pub(super) interrupt: Option<ClientRequest>,
    next: Option<ClientRequest>,
    blocked: Option<ClientRequest>,
}

impl PendingTurns {
    pub(super) fn pop(&mut self) -> Option<ClientRequest> {
        std::mem::replace(&mut self.next, self.blocked.take())
    }

    pub(super) fn can_read(&self) -> bool {
        self.blocked.is_none()
    }

    pub(super) fn push(&mut self, request: ClientRequest) {
        if self.next.is_none() {
            self.next = Some(request);
        } else {
            self.blocked = Some(request);
        }
    }
}

impl Downstream {
    pub(super) fn new(
        socket: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        prefix: &[u8],
        limits: Arc<RequestLimits>,
    ) -> Result<Self, WebSocketError> {
        let (reader, writer) = split_websocket(
            Box::new(socket) as Socket,
            prefix,
            MAX_RESPONSES_WEBSOCKET_BYTES,
            Some(limits),
        )?;
        Ok(Self {
            reader: Arc::new(Mutex::new(reader)),
            writer,
        })
    }

    pub(super) async fn with_keepalive<T>(
        &self,
        enabled: bool,
        work: impl Future<Output = T>,
    ) -> T {
        if !enabled {
            return work.await;
        }
        let writer = self.writer.clone();
        let (done, mut stop) = tokio::sync::oneshot::channel::<()>();
        let heartbeat = tokio::spawn(async move {
            let event = serde_json::json!({"type":"keepalive"});
            loop {
                tokio::select! {
                    _ = &mut stop => break,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                        if writer.send_json(&event).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let result = work.await;
        drop(done);
        let _ = heartbeat.await;
        result
    }

    pub(super) async fn read(&self) -> Result<WebSocketEvent, WebSocketError> {
        self.reader.lock().await.read().await
    }

    pub(super) fn reader_task(&self) -> Self {
        Self {
            reader: Arc::clone(&self.reader),
            writer: self.writer.clone(),
        }
    }

    pub(super) async fn finish_read(
        &self,
        event: Result<WebSocketEvent, WebSocketError>,
    ) -> DownstreamEvent {
        match event {
            Ok(WebSocketEvent::Text(text)) => DownstreamEvent::Text(ClientRequest(
                text,
                self.reader.lock().await.take_request_budget(),
            )),
            Ok(WebSocketEvent::Ping(payload)) => {
                if self.writer.send_pong(&payload).await.is_ok() {
                    DownstreamEvent::Control
                } else {
                    DownstreamEvent::Closed
                }
            }
            Ok(WebSocketEvent::Closed { payload, .. }) => {
                self.writer.reply_close(&payload).await;
                DownstreamEvent::Closed
            }
            Err(error) => {
                self.writer
                    .close(error.close_code(), &error.to_string())
                    .await;
                DownstreamEvent::Closed
            }
        }
    }

    pub(super) async fn send_json(&self, event: &Value) -> Result<(), WebSocketError> {
        self.writer.send_json(event).await
    }

    pub(super) async fn close(&self, code: u16, reason: &str) {
        self.writer.close(code, reason).await;
    }
}
