use crate::{
    http::response::status_text,
    modules::{
        Call, CallParent,
        callbacks::{CallbackCancel, OperationRef},
    },
    server::{
        connection::{ForwardCancellation, ForwardSignal},
        disconnect::{DisconnectMonitor, UpstreamCancel},
        http::error::response_head,
        test_hooks::{ServerHooksHandle, WriteHook},
    },
    services::{
        connection_admission::BusinessToken, observation::request::FrameDiagnostics,
        request_outcome::RequestGuard,
    },
};
use axum::{
    body::{Body, Bytes},
    http::response::Builder,
    response::Response,
};
use hyper::body::{Body as HttpBody, Frame};
use std::{
    convert::Infallible,
    io,
    net::TcpStream,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker, ready},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

pub(in crate::server) struct StreamConnection {
    pub(in crate::server) delivery: Arc<Delivery>,
    pub(in crate::server) worker: Mutex<Option<JoinHandle<()>>>,
}

impl StreamConnection {
    pub(in crate::server) fn new(write_hook: WriteHook) -> Self {
        Self {
            delivery: Arc::new(Delivery {
                write_hook,
                ..Delivery::default()
            }),
            worker: Mutex::default(),
        }
    }
}

#[derive(Default)]
pub(in crate::server) struct Delivery {
    pending: Mutex<PendingFlush>,
    backend_parent: OnceLock<ForwardSignal>,
    bytes: AtomicUsize,
    write_hook: WriteHook,
}

#[derive(Default)]
struct PendingFlush {
    frame: Option<FrameFlush>,
    body: Option<Waker>,
}

struct FrameFlush {
    diagnostics: Option<FrameDiagnostics>,
    ack: Flushed,
}

#[derive(Clone)]
pub(in crate::server) struct Flushed(mpsc::Sender<()>);

impl Delivery {
    pub(in crate::server) fn finish_response(&self, written: bool) {
        if !written && let Some(parent) = self.backend_parent.get() {
            parent.cancel(ForwardCancellation::Peer);
        }
    }

    pub(in crate::server) fn await_flush(
        &self,
        ack: Flushed,
        diagnostics: Option<FrameDiagnostics>,
    ) {
        let previous = self
            .pending
            .lock()
            .expect("HTTP flush")
            .frame
            .replace(FrameFlush { diagnostics, ack });
        assert!(previous.is_none());
    }

    pub(in crate::server) fn written(&self, count: usize) {
        self.bytes.fetch_add(count, Ordering::Relaxed);
    }

    pub(in crate::server) fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    pub(in crate::server) fn flushed(&self) {
        let PendingFlush { frame, body } =
            std::mem::take(&mut *self.pending.lock().expect("HTTP flush"));
        if let Some(FrameFlush { diagnostics, ack }) = frame {
            if let Some(diagnostics) = diagnostics {
                diagnostics.flushed();
            }
            self.write_hook.frame_flushed();
            let _ = ack.0.try_send(());
        }
        if let Some(body) = body {
            body.wake();
        }
    }

    pub(in crate::server) fn close(&self) {
        std::mem::take(&mut *self.pending.lock().expect("HTTP flush"));
    }

    fn poll_flushed(&self, cx: &Context<'_>) -> Poll<()> {
        let mut pending = self.pending.lock().expect("HTTP flush");
        if pending.frame.is_some() {
            pending.body = Some(cx.waker().clone());
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    }
}

#[derive(Clone)]
pub(in crate::server) enum InferencePeer {
    Public(Arc<TcpStream>),
    Callback(CallbackCancel),
}

pub(crate) struct BodyOutput<'a> {
    peer: InferencePeer,
    delivery: Arc<Delivery>,
    response: Option<oneshot::Sender<Response>>,
    stream: Option<StreamFrames>,
    work: Option<ResponseWork>,
    after_handoff: Option<Box<dyn FnOnce() + Send + 'a>>,
    request_activity: Option<RequestGuard<'a>>,
    frame_pending: bool,
    hooks: ServerHooksHandle,
}

enum ResponseWork {
    Request(BusinessToken),
    Delegated(Call),
    Backend(OperationRef),
}

impl ResponseWork {
    fn handoff(work: Option<Self>, delivered: bool, publish: impl FnOnce()) {
        match work {
            Some(Self::Delegated(mut call)) => call.finish_with(publish),
            Some(Self::Backend(mut operation)) => operation.finish_with(delivered, |_| {}, publish),
            Some(Self::Request(business)) => business.finish_with(publish),
            None => publish(),
        }
    }
}

impl<'a> BodyOutput<'a> {
    pub(super) fn new(
        peer: InferencePeer,
        delivery: Arc<Delivery>,
        response: oneshot::Sender<Response>,
        business: Option<BusinessToken>,
        hooks: ServerHooksHandle,
    ) -> Self {
        Self {
            peer,
            delivery,
            response: Some(response),
            stream: None,
            work: business.map(ResponseWork::Request),
            after_handoff: None,
            request_activity: None,
            frame_pending: false,
            hooks,
        }
    }

    pub(crate) fn disconnect(&self) -> io::Result<DisconnectMonitor> {
        let InferencePeer::Public(socket) = &self.peer else {
            unreachable!("private callbacks use process-local cancellation");
        };
        DisconnectMonitor::start(socket)
    }

    pub(crate) fn callback_cancel(&self) -> Option<&CallbackCancel> {
        match &self.peer {
            InferencePeer::Public(_) => None,
            InferencePeer::Callback(cancel) => Some(cancel),
        }
    }

    pub(crate) fn claude_callback_denied(&self) -> bool {
        self.callback_cancel()
            .is_some_and(|cancel| !cancel.claude_cli)
    }

    pub(crate) fn buffered_cancel(&mut self) -> Option<UpstreamCancel<'_>> {
        match &self.peer {
            InferencePeer::Public(_) => self.response.as_mut().map(UpstreamCancel::Response),
            InferencePeer::Callback(cancel) => Some(UpstreamCancel::Callback(cancel.clone())),
        }
    }

    pub(crate) fn upstream_cancel(&self) -> Option<UpstreamCancel<'static>> {
        match &self.peer {
            InferencePeer::Public(socket) => DisconnectMonitor::start(socket)
                .ok()
                .map(UpstreamCancel::HttpPeer),
            InferencePeer::Callback(cancel) => Some(UpstreamCancel::Callback(cancel.clone())),
        }
    }

    pub(crate) fn take_business(&mut self) -> BusinessToken {
        let Some(ResponseWork::Request(business)) = self.work.take() else {
            unreachable!("an inference request delegates once");
        };
        business
    }

    pub(crate) fn delegate(
        &mut self,
        delegate: impl FnOnce(&mut dyn FnMut() -> CallParent) -> Option<Call>,
    ) -> Option<String> {
        let call = delegate(&mut || CallParent::Request(self.take_business()))?;
        let key = call.key.clone();
        self.work = Some(ResponseWork::Delegated(call));
        Some(key)
    }

    pub(crate) fn attach_backend(&mut self, operation: OperationRef) {
        self.delivery
            .backend_parent
            .get_or_init(|| operation.parent_signal());
        self.work = Some(ResponseWork::Backend(operation));
    }

    pub(crate) fn head<'headers>(
        &mut self,
        status: u16,
        content_type: &str,
        headers: impl IntoIterator<Item = (&'headers str, &'headers str)>,
    ) -> io::Result<()> {
        let builder = response_head(status, content_type)
            .header("cache-control", "no-cache")
            .extension(hyper::ext::ReasonPhrase::from_static(
                status_text(status).as_bytes(),
            ));
        let builder = headers.into_iter().fold(builder, |builder, (name, value)| {
            builder.header(name, value)
        });
        let (response, stream) = StreamFrames::start(builder, self.delivery.clone());
        self.stream = Some(stream);
        self.response
            .take()
            .expect("response head is sent once")
            .send(response)
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        self.stream
            .as_mut()
            .expect("response stream")
            .wait_for_flush()
    }

    pub(crate) fn write_frame(
        &mut self,
        bytes: Bytes,
        diagnostics: Option<FrameDiagnostics>,
    ) -> io::Result<()> {
        self.flush_frame()?;
        let stream = self.stream.as_mut().expect("response stream");
        self.delivery.write_hook.publish_frame(bytes, |bytes| {
            stream
                .send
                .blocking_send(OutputFrame { bytes, diagnostics })
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            self.frame_pending = true;
            Ok(())
        })
    }

    pub(crate) fn flush_frame(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.frame_pending) {
            self.stream
                .as_mut()
                .expect("response stream")
                .wait_for_flush()?;
        }
        Ok(())
    }

    pub(crate) fn after_handoff(&mut self, effect: impl FnOnce() + Send + 'a) {
        self.after_handoff = Some(Box::new(effect));
    }

    pub(crate) fn retain_request(&mut self, request: RequestGuard<'a>) {
        self.request_activity = Some(request);
    }

    pub(crate) fn stream_request(&mut self) -> &mut RequestGuard<'a> {
        self.request_activity
            .as_mut()
            .expect("model stream request")
    }

    pub(super) fn finish(mut self, response: impl FnOnce() -> Response) -> io::Result<()> {
        let reply = self.response.is_some().then(response);
        self.finish_output(reply, true)
    }

    pub(crate) fn finish_producing(&mut self) -> io::Result<()> {
        ResponseWork::handoff(self.work.take(), true, || {
            self.hooks.stream_handoff(true);
        });
        self.flush_frame()
    }

    pub(crate) fn finish_module_stream(&mut self, delivered: bool) -> io::Result<()> {
        self.finish_output(None, delivered)
    }

    fn finish_output(&mut self, reply: Option<Response>, delivered: bool) -> io::Result<()> {
        let confirmation = self.close(reply, delivered);
        if std::mem::take(&mut self.frame_pending)
            && confirmation
                .expect("queued response frame")
                .blocking_recv()
                .is_none()
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }

    fn close(&mut self, reply: Option<Response>, delivered: bool) -> Option<mpsc::Receiver<()>> {
        let (mut send, confirmation) = self
            .stream
            .take()
            .map(|stream| (stream.send, stream.confirmation))
            .unzip();
        let sender = self.response.take();
        let work = self.work.take();
        let stream_handoff = send.is_some() && work.is_some();
        let after_handoff = self.after_handoff.take();
        ResponseWork::handoff(work, delivered, || {
            if let (Some(sender), Some(response)) = (sender, reply) {
                self.hooks
                    .publish_output(Some(&self.delivery.write_hook), || {
                        let _ = sender.send(response);
                    });
            }
            self.hooks.stream_handoff(stream_handoff);
            if after_handoff.is_none() {
                self.hooks.close_stream(send.take());
            }
        });
        if let Some(effect) = after_handoff {
            effect();
        }
        self.hooks.close_stream(send);
        confirmation
    }
}

impl Drop for BodyOutput<'_> {
    fn drop(&mut self) {
        drop(self.close(None, false));
    }
}

pub(super) struct StreamFrames {
    send: mpsc::Sender<OutputFrame>,
    confirmation: mpsc::Receiver<()>,
}

impl StreamFrames {
    fn wait_for_flush(&mut self) -> io::Result<()> {
        self.confirmation
            .blocking_recv()
            .ok_or(io::ErrorKind::BrokenPipe.into())
    }

    pub(super) fn start(builder: Builder, delivery: Arc<Delivery>) -> (Response, Self) {
        let (send, frames) = mpsc::channel(1);
        let (flushed, confirmation) = mpsc::channel(1);
        let flushed = Flushed(flushed);
        let response = builder
            .extension(flushed.clone())
            .body(Body::new(EventBody {
                frames,
                flushed,
                delivery,
            }))
            .expect("EMP streaming response");
        (response, Self { send, confirmation })
    }

    pub(super) async fn flushed(&mut self) -> io::Result<()> {
        self.confirmation
            .recv()
            .await
            .ok_or(io::ErrorKind::BrokenPipe.into())
    }

    pub(super) async fn frame(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        self.send
            .send(OutputFrame {
                bytes: Bytes::from(bytes),
                diagnostics: None,
            })
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        self.flushed().await
    }

    pub(super) async fn closed(&self) {
        self.send.closed().await;
    }
}

struct OutputFrame {
    bytes: Bytes,
    diagnostics: Option<FrameDiagnostics>,
}

struct EventBody {
    frames: mpsc::Receiver<OutputFrame>,
    flushed: Flushed,
    delivery: Arc<Delivery>,
}

impl HttpBody for EventBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        ready!(self.delivery.poll_flushed(cx));
        self.frames.poll_recv(cx).map(|frame| {
            frame.map(|OutputFrame { bytes, diagnostics }| {
                self.delivery.await_flush(self.flushed.clone(), diagnostics);
                Ok(Frame::data(bytes))
            })
        })
    }
}
