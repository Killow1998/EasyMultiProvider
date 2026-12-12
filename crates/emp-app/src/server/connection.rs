use super::{
    BUSINESS_TOKEN, ServerControl, ServerMode, ShutdownReason, ShutdownSignal,
    disconnect::WebSocketDisconnect,
    handoff_response,
    head::GuardedHead,
    http::{
        error::{BufferedResponse, EntryError, EntryWire},
        inference::{BufferedReceipt, InferenceConnection, InferenceRoute},
        proxy::{AdmittedCallback, ConnectionIntake, RequestAccess},
        stream::{Flushed, InferencePeer, StreamConnection},
        usage, websocket,
    },
    run_blocking, take_business,
    test_hooks::WriteHook,
    transport::ConnectionIo,
};
use crate::{
    app::ServerState,
    http::request::{
        MAX_HEADER_BYTES, REQUEST_HEAD_DEADLINE, RequestMethod, RequestMethods,
        module_runtime_target,
    },
    modules::{
        callbacks::{AdmittedOperation, OperationRef},
        identity::CallLease,
    },
    services::{
        connection_admission::{BusinessToken, ConnectionSlot},
        observation::http::HttpObservation,
    },
};
use axum::{Router, extract::ConnectInfo, http::Uri};
use hyper::{
    server::conn::http1,
    upgrade::{OnUpgrade, Upgraded},
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use std::{
    borrow::Cow,
    cell::RefCell,
    future::pending,
    net::{SocketAddr, TcpStream},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, Interest},
    sync::{OwnedSemaphorePermit, oneshot, watch},
    task::JoinSet,
    time::{Duration, Instant},
};
use tower::ServiceExt;

struct HttpRequestContext {
    observation: HttpObservation,
    write_hook: WriteHook,
    delegation: Option<AdmittedCallback>,
    report_socket: Option<Arc<TcpStream>>,
    websocket_probe: Option<WebSocketDisconnect>,
    inference: Option<Arc<InferenceConnection>>,
    stream: Option<Arc<StreamConnection>>,
    module_read_probe: Option<TcpStream>,
    team_socket: Option<ConnectionIo>,
}

pub(super) async fn wait_for_team_disconnect(mut io: ConnectionIo) {
    let mut probe = tokio::time::interval(Duration::from_millis(50));
    while io.write(&[]).await.is_ok() {
        probe.tick().await;
    }
}

pub(super) enum HttpIntake {
    Public(ConnectionIntake),
    Callback(OwnedSemaphorePermit, watch::Receiver<()>),
}

type UpgradeSession = Pin<Box<dyn Future<Output = ()> + Send>>;
type RunUpgrade = Box<
    dyn FnOnce(Option<TokioIo<Upgraded>>, Option<Arc<ConnectionSlot>>) -> UpgradeSession + Send,
>;

struct PendingUpgrade {
    io: OnUpgrade,
    reserved: Option<BusinessToken>,
    request: Option<BusinessToken>,
    run: RunUpgrade,
}

#[derive(Clone)]
pub(crate) struct ConnectionContext(Arc<Connection>);

struct Connection {
    control: Arc<ServerControl>,
    upgrade: Mutex<Option<PendingUpgrade>>,
    request_access: OnceLock<RequestAccess>,
    request_slot: Mutex<Option<Arc<ConnectionSlot>>>,
    request_id: Option<String>,
    module_forwarding: Option<ModuleForwarding>,
    shutdown_after_response: Mutex<Option<oneshot::Receiver<ShutdownReason>>>,
}

pub(super) struct ModuleForwarding {
    pub(super) signal: ForwardSignal,
    pub(super) driver: OnceLock<JoinSet<()>>,
    pub(super) read_probe: Mutex<Option<TcpStream>>,
    pub(super) operation: Mutex<Option<OperationRef>>,
}

#[derive(Clone, Copy)]
pub(crate) enum ForwardCancellation {
    Peer,
    Generation,
    UploadTimeout,
    ResponseTimeout,
}

#[derive(Clone)]
pub(crate) struct ForwardSignal(watch::Sender<ForwardState>, Option<Instant>);

#[derive(Clone, Copy)]
enum ForwardState {
    Open,
    Delivered,
    Cancelled(ForwardCancellation),
}

impl ForwardState {
    fn cause(self) -> Option<ForwardCancellation> {
        match self {
            Self::Cancelled(reason) => Some(reason),
            Self::Open | Self::Delivered => None,
        }
    }
}

impl ForwardSignal {
    pub(crate) fn open() -> Self {
        Self(watch::Sender::new(ForwardState::Open), None)
    }

    pub(crate) fn with_deadline(mut self, deadline: Option<std::time::Instant>) -> Self {
        self.1 = deadline.map(Instant::from_std);
        self
    }

    pub(crate) fn cancel(&self, reason: ForwardCancellation) {
        self.finish(ForwardState::Cancelled(reason));
    }

    fn finish(&self, end: ForwardState) -> bool {
        self.0.send_if_modified(|current| {
            if !matches!(current, ForwardState::Open) {
                return false;
            }
            *current = end;
            true
        })
    }

    pub(crate) fn cause(&self) -> Option<ForwardCancellation> {
        self.0.borrow().cause().or_else(|| {
            self.1
                .filter(|deadline| Instant::now() >= *deadline)
                .map(|_| ForwardCancellation::ResponseTimeout)
        })
    }

    pub(crate) async fn cancelled(&self) -> ForwardCancellation {
        let mut receiver = self.0.subscribe();
        let signalled = async {
            receiver
                .wait_for(|state| state.cause().is_some())
                .await
                .expect("forwarding owns the cancellation signal")
                .cause()
                .expect("forwarding cancelled")
        };
        match self.1 {
            Some(deadline) => tokio::select! {
                reason = signalled => reason,
                () = tokio::time::sleep_until(deadline) => ForwardCancellation::ResponseTimeout,
            },
            None => signalled.await,
        }
    }
}

impl ConnectionContext {
    pub(super) fn retain_request_access(&self, access: RequestAccess) {
        assert!(self.0.request_access.set(access).is_ok());
    }

    pub(super) fn aero_call_lease(&self) -> Option<CallLease> {
        Some(CallLease {
            connection: self
                .0
                .request_slot
                .lock()
                .expect("request admission")
                .as_ref()?
                .clone(),
            work: self.0.request_access.get()?.permit.as_ref()?.clone(),
        })
    }

    pub(super) fn request_id(&self) -> Option<&str> {
        self.0.request_id.as_deref()
    }

    pub(super) fn module_forwarding(&self) -> &ModuleForwarding {
        self.0
            .module_forwarding
            .as_ref()
            .expect("module runtime route")
    }

    pub(crate) fn shutdown_after_response(&self) -> oneshot::Sender<ShutdownReason> {
        let (sender, receiver) = oneshot::channel();
        *self
            .0
            .shutdown_after_response
            .lock()
            .expect("lifecycle response") = Some(receiver);
        sender
    }

    pub(crate) fn shutdown_signal(&self) -> ShutdownSignal {
        self.0.control.signal()
    }

    #[cfg(test)]
    pub(crate) fn reserve_websocket(&self) -> Option<BusinessToken> {
        self.0.control.admission.acquire_websocket()
    }

    pub(crate) fn on_upgrade<F: Future<Output = ()> + Send + 'static>(
        &self,
        upgrade: OnUpgrade,
        reserved: Option<BusinessToken>,
        session: impl FnOnce(
            Option<TokioIo<Upgraded>>,
            Option<Arc<ConnectionSlot>>,
            ShutdownSignal,
        ) -> F
        + Send
        + 'static,
    ) {
        let shutdown = self.shutdown_signal();
        *self.0.upgrade.lock().expect("upgrade registration") = Some(PendingUpgrade {
            io: upgrade,
            reserved,
            request: None,
            run: Box::new(move |io, permit| Box::pin(session(io, permit, shutdown))),
        });
    }
}

pub(super) async fn drive_http(
    mut io: ConnectionIo,
    peer: SocketAddr,
    accepted: Instant,
    router: Router,
    state: Arc<ServerState>,
    intake: HttpIntake,
) {
    let Ok(mut observation) = run_blocking({
        let state = state.clone();
        move || HttpObservation::new(&state)
    })
    .await
    else {
        return;
    };
    if io.set_nodelay().is_err() {
        let _ = run_blocking(move || observation.failure("socket_setup_failed")).await;
        return;
    }
    let callback = matches!(intake, HttpIntake::Callback(..));
    let head = GuardedHead::read(
        &mut io,
        accepted + REQUEST_HEAD_DEADLINE,
        if callback {
            RequestMethods::ExtendedFor(|_| true)
        } else {
            RequestMethods::ExtendedFor(|target| module_runtime_target(target).is_some())
        },
    )
    .await;
    let request = head.as_ref().ok().map(|head| head.raw.request());
    let (permit, delegation, cancellation) = match intake {
        HttpIntake::Public(intake) => {
            let Some((permit, delegation)) = intake.admit(request, &state, Some(peer.ip())) else {
                let _ =
                    run_blocking(move || super::request_rejected(&state, "connection_capacity"))
                        .await;
                return;
            };
            (permit, delegation, None)
        }
        HttpIntake::Callback(head_permit, cutoff) => {
            drop(head_permit);
            let Some(request) = request else {
                return reject_head(io, observation, head.err().expect("invalid head")).await;
            };
            if !(request.is_model_http()
                || request.method == RequestMethod::Post
                    && request.raw_path() == emp_modules::manifest::backend::MATERIALIZE)
            {
                return reject_head(io, observation, EntryError::NotFound).await;
            }
            let callbacks = state
                .backend
                .modules
                .registry
                .callbacks
                .get()
                .expect("callback listener");
            let AdmittedOperation {
                business,
                identity,
                work,
                cancellation,
                history,
            } = match callbacks.admit(request, cutoff, &state.lifecycle.test_hooks) {
                Ok(admitted) => admitted,
                Err(status) => {
                    return reject_head(
                        io,
                        observation,
                        EntryError::Json(status, "module callback authorization failed", None),
                    )
                    .await;
                }
            };
            (
                business,
                Some(AdmittedCallback {
                    identity,
                    work: Some(work),
                    history: history.map(|history| (history, cancellation.clone())),
                }),
                Some(cancellation),
            )
        }
    };
    let head = match head {
        Ok(head) => head,
        Err(error) => {
            let _slot = permit.slot().clone();
            drop(permit);
            return reject_head(io, observation, error).await;
        }
    };
    let request = head.raw.request();
    let responses_upgrade = websocket::is_responses_upgrade(request);
    let inference = InferenceRoute::for_request(request).is_some();
    let report = (request.method == RequestMethod::Get)
        .then(|| usage::Report::for_path(request.raw_path()))
        .flatten();
    let streaming =
        inference || head.account_events || report.is_some_and(|report| report.is_stream(request));
    let watch_report = report.is_some();
    observation.received(request);
    state
        .lifecycle
        .test_hooks
        .request(request.raw_path(), &observation, &io);
    if !callback {
        crate::services::runtime::codex_contacted(request, &state);
    }
    let socket = if !callback && (watch_report || inference || responses_upgrade) {
        match io.probe() {
            Ok(socket) => Some(socket),
            Err(_) if streaming => {
                let _ = run_blocking(move || observation.failure("socket_setup_failed")).await;
                return;
            }
            Err(_) => None,
        }
    } else {
        None
    };
    let stream = streaming.then(|| Arc::new(StreamConnection::new(io.write_hook.clone())));
    let (inference, report_socket, websocket_probe) = if inference {
        (
            Some(Arc::new(InferenceConnection {
                peer: match &cancellation {
                    Some(cancel) => InferencePeer::Callback(cancel.clone()),
                    None => InferencePeer::Public(Arc::new(socket.expect("inference socket"))),
                },
                stream: stream.as_ref().expect("inference stream").clone(),
                model: Mutex::new(observation.model.take()),
                receipt: OnceLock::new(),
            })),
            None,
            None,
        )
    } else if responses_upgrade {
        (None, None, socket.and_then(WebSocketDisconnect::new))
    } else {
        (None, socket.map(Arc::new), None)
    };
    let http_context = HttpRequestContext {
        observation,
        write_hook: io.write_hook.clone(),
        delegation,
        report_socket,
        websocket_probe,
        inference,
        stream,
        module_read_probe: module_runtime_target(request.raw_path())
            .is_some()
            .then(|| io.probe().ok())
            .flatten(),
        team_socket: (request.method == RequestMethod::Post
            && request.raw_path().starts_with("/api/team/"))
        .then(|| io.clone()),
    };
    let drive = drive_connection(
        io.clone(),
        peer,
        router,
        state.lifecycle.clone(),
        permit,
        head,
        Some(http_context),
    );
    if let Some(cancellation) = cancellation {
        io.drive_until_cancelled(cancellation.cancelled(), drive)
            .await;
    } else {
        drive.await;
    }
}

async fn reject_head(mut io: ConnectionIo, mut observation: HttpObservation, error: EntryError) {
    let bytes = error.reply().encode();
    let result = io.write_all(&bytes).await;
    let _ = io.shutdown().await;
    let _ = run_blocking(move || observation.response_finished(&bytes, result)).await;
}

pub(super) async fn drive(
    mut io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    peer: SocketAddr,
    accepted: Instant,
    router: Router,
    control: Arc<ServerControl>,
    permit: BusinessToken,
) {
    let mode = recovery_driver_mode(control.mode);
    let head = match GuardedHead::read(
        &mut io,
        accepted + mode.head_timeout(),
        RequestMethods::Standard,
    )
    .await
    {
        Ok(head) => head,
        Err(error) => {
            let _slot = permit.slot().clone();
            drop(permit);
            if matches!(mode, ServerMode::Http) {
                let _ = io.write_all(&error.reply().encode()).await;
            }
            let _ = io.shutdown().await;
            return;
        }
    };
    drive_connection(io, peer, router, control, permit, head, None).await;
}

pub(super) async fn wait_for_read_close(
    socket: Option<TcpStream>,
    uploaded: watch::Receiver<bool>,
) {
    if let Some(socket) = socket {
        #[cfg(windows)]
        let mut uploaded = uploaded;
        #[cfg(windows)]
        let probe = if uploaded.wait_for(|complete| *complete).await.is_ok() {
            tokio::net::TcpStream::from_std(socket).ok()
        } else {
            None
        };
        #[cfg(unix)]
        let probe = tokio::io::unix::AsyncFd::with_interest(socket, Interest::READABLE).ok();
        if let Some(probe) = probe {
            loop {
                #[cfg(unix)]
                let Ok(mut event) = probe.readable().await else {
                    break;
                };
                #[cfg(unix)]
                let ready = event.ready();
                #[cfg(windows)]
                let Ok(ready) = probe.ready(Interest::READABLE).await else {
                    break;
                };
                if ready.is_read_closed() {
                    return;
                }
                if *uploaded.borrow() {
                    #[cfg(unix)]
                    let peeked = probe.get_ref().peek(&mut [0]);
                    #[cfg(windows)]
                    let peeked = probe.peek(&mut [0]).await;
                    match peeked {
                        Ok(0) => return,
                        Ok(_) => break,
                        #[cfg(unix)]
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => return,
                    }
                }
                #[cfg(unix)]
                event.clear_ready_matching(tokio::io::Ready::READABLE);
            }
        }
    }
    pending().await
}

async fn wait_for_forwarding_cancel(forwarding: Option<&ModuleForwarding>) {
    if let Some(forwarding) = forwarding {
        forwarding.signal.cancelled().await;
        if forwarding.driver.get().is_some() {
            return;
        }
    }
    pending().await
}

#[cfg(test)]
fn recovery_driver_mode(mode: ServerMode) -> ServerMode {
    mode
}

#[cfg(not(test))]
fn recovery_driver_mode(_: ServerMode) -> ServerMode {
    ServerMode::Recovery
}

impl ServerMode {
    fn head_timeout(self) -> Duration {
        match self {
            Self::Http => REQUEST_HEAD_DEADLINE,
            Self::Recovery => Duration::from_secs(3),
        }
    }
}

async fn drive_connection(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    peer: SocketAddr,
    router: Router,
    control: Arc<ServerControl>,
    permit: BusinessToken,
    head: GuardedHead,
    mut http_context: Option<HttpRequestContext>,
) {
    let mode = control.mode;
    let read_probe = http_context
        .as_mut()
        .and_then(|request| request.module_read_probe.take());
    let raw_request = head.raw.request();
    let module_runtime = module_runtime_target(raw_request.raw_path()).is_some();
    let half_close =
        matches!(mode, ServerMode::Recovery) || (http_context.is_some() && !head.account_events);
    let delegation = http_context
        .as_mut()
        .and_then(|request| request.delegation.take());
    let admitted_callback = delegation.as_ref();
    let report_socket = http_context
        .as_ref()
        .and_then(|request| request.report_socket.as_ref());
    let websocket_probe = http_context
        .as_ref()
        .and_then(|request| request.websocket_probe.as_ref());
    let inference = http_context
        .as_ref()
        .and_then(|request| request.inference.clone());
    let stream = http_context
        .as_ref()
        .and_then(|request| request.stream.as_ref());
    let delivery = stream.map(|stream| stream.delivery.clone());
    let permit = if head.account_events {
        drop(permit);
        None
    } else {
        Some(permit)
    };
    let raw = head.raw.clone();
    let write_hook = http_context.as_ref().map(|request| &request.write_hook);
    let request_id = http_context
        .as_ref()
        .and_then(|request| request.observation.request_id())
        .map(str::to_owned);
    let context = ConnectionContext(Arc::new(Connection {
        control,
        upgrade: Mutex::default(),
        request_slot: Mutex::new(permit.as_ref().map(|permit| permit.slot().clone())),
        request_access: OnceLock::new(),
        request_id,
        module_forwarding: module_runtime.then(|| ModuleForwarding {
            signal: ForwardSignal::open(),
            driver: OnceLock::new(),
            read_probe: Mutex::new(read_probe),
            operation: Mutex::default(),
        }),
        shutdown_after_response: Mutex::default(),
    }));
    let business = Mutex::new(permit);
    let encoded_reply = Arc::new(OnceLock::new());
    let team = http_context
        .as_ref()
        .and_then(|request| request.team_socket.as_ref());
    let unbuffered_status = OnceLock::new();
    let raw_request = raw.request();
    let (transport_target, routing_uri) = if http_context.is_some() {
        let uri = match super::http::routing_path(raw_request.target) {
            Cow::Borrowed(target) => Uri::try_from(target),
            Cow::Owned(target) => Uri::try_from(target),
        }
        .unwrap_or_else(|_| Uri::from_static("*"));
        ("/", Some(uri))
    } else {
        (raw_request.target, None)
    };
    let service = tower::service_fn(|mut request: axum::http::Request<hyper::body::Incoming>| {
        let router = router.clone();
        let raw = raw.clone();
        let context = context.clone();
        let encoded_reply = &encoded_reply;
        let unbuffered_status = &unbuffered_status;
        let business = &business;
        let inference = inference.as_ref();
        let routing_uri = routing_uri.as_ref();
        async move {
            request.extensions_mut().insert(ConnectInfo(peer));
            request.extensions_mut().insert(raw.clone());
            request.extensions_mut().insert(context.clone());
            if let Some(socket) = team {
                request.extensions_mut().insert(socket.clone());
            }
            if let Some(delegation) = admitted_callback {
                request.extensions_mut().insert(delegation.clone());
            }
            if let Some(socket) = report_socket {
                request.extensions_mut().insert(Arc::clone(socket));
            }
            if let Some(probe) = websocket_probe {
                request.extensions_mut().insert(probe.clone());
            }
            if let Some(inference) = inference {
                request.extensions_mut().insert(inference.clone());
            }
            if let Some(stream) = stream {
                request.extensions_mut().insert(stream.clone());
            }
            if let Some(uri) = routing_uri {
                *request.uri_mut() = uri.clone();
            }
            let token = business.lock().expect("request work").take();
            let (mut response, mut token) = BUSINESS_TOKEN
                .scope(RefCell::new(token), async {
                    let response = router.oneshot(request).await?;
                    Ok::<_, std::convert::Infallible>((response, take_business()))
                })
                .await?;
            let flushed = response.extensions_mut().remove::<Flushed>();
            let local_upgrade = {
                let mut upgrade = context.0.upgrade.lock().expect("upgrade registration");
                if let Some(upgrade) = upgrade.as_mut() {
                    upgrade.request = token.take();
                }
                upgrade.is_some()
            };
            if let Some(flushed) = flushed
                && let Some(stream) = stream
            {
                let _ = unbuffered_status.set(response.status().as_u16());
                stream.delivery.await_flush(flushed, None);
            }
            if local_upgrade {
                let _ = unbuffered_status.set(response.status().as_u16());
            }
            if module_runtime && response.extensions().get::<EntryWire>().is_none() {
                let _ = unbuffered_status.set(response.status().as_u16());
            }
            let _ = encoded_reply.set(response.extensions_mut().remove::<EntryWire>());
            if response.status().is_success() || local_upgrade {
                raw.allow_body();
            }
            if response.extensions().get::<BufferedResponse>().is_some() {
                Ok::<_, std::convert::Infallible>(handoff_response(token, || {
                    context
                        .0
                        .control
                        .test_hooks
                        .publish_output(write_hook, || response)
                }))
            } else {
                *business.lock().expect("request work") = token;
                Ok(response)
            }
        }
    });
    let websocket = websocket::is_upgrade_route(raw_request);
    let result = {
        let connection = http1::Builder::new()
            .keep_alive(websocket)
            .half_close(half_close)
            .title_case_headers(stream.is_some() || websocket)
            .max_buf_size(MAX_HEADER_BYTES + 4)
            .max_headers(MAX_HEADER_BYTES / 4)
            .timer(TokioTimer::new())
            .header_read_timeout(mode.head_timeout())
            .auto_date_header(false)
            .serve_connection(
                TokioIo::new(head.replay(
                    io,
                    transport_target,
                    Arc::clone(&encoded_reply),
                    mode,
                    delivery.clone(),
                )),
                TowerToHyperService::new(service),
            )
            .with_upgrades();
        tokio::select! {
            biased;
            _ = wait_for_forwarding_cancel(context.0.module_forwarding.as_ref()) => {
                Err(std::io::ErrorKind::ConnectionAborted.into())
            }
            result = connection => result.map_err(std::io::Error::other),
        }
    };
    drop(delegation);
    let written = result.is_ok();
    if let Some(forwarding) = &context.0.module_forwarding {
        let operation = forwarding
            .operation
            .lock()
            .expect("module operation")
            .take();
        if let Some(mut operation) = operation {
            let delivered = written && forwarding.signal.finish(ForwardState::Delivered);
            context
                .0
                .control
                .test_hooks
                .finish_module_operation(|observe| {
                    operation.finish_with(delivered, observe, || {})
                });
        }
    }
    let upgrade = context
        .0
        .upgrade
        .lock()
        .expect("upgrade registration")
        .take();
    if let Some(PendingUpgrade {
        io,
        reserved,
        request,
        run,
    }) = upgrade
    {
        let io = io.await.ok().map(TokioIo::new);
        let release_http_permit = async {
            drop(
                context
                    .0
                    .request_slot
                    .lock()
                    .expect("request admission")
                    .take(),
            );
            let control = &context.0.control;
            control
                .test_hooks
                .after_upgrade_handoff(&control.admission, http_context.is_some())
                .await;
        };
        let websocket_permit = reserved.or_else(|| {
            io.as_ref()
                .and_then(|_| context.0.control.admission.acquire_websocket())
        });
        drop(request);
        release_http_permit.await;
        let slot = websocket_permit.as_ref().map(|token| token.slot().clone());
        BUSINESS_TOKEN
            .scope(RefCell::new(websocket_permit), run(io, slot))
            .await;
    }
    drop(business.into_inner().expect("request work"));
    if let Some(HttpRequestContext {
        mut observation,
        stream,
        ..
    }) = http_context
    {
        if let Some(stream) = stream {
            let worker = stream.worker.lock().expect("stream worker").take();
            if let Some(worker) = worker {
                let _ = worker.await;
            }
            stream
                .delivery
                .finish_response(written && encoded_reply.get().is_some());
        }
        if let Some(inference) = &inference {
            observation.model = inference.model.lock().expect("model observation").take();
        }
        let _ = run_blocking(move || {
            match inference.as_ref().and_then(|request| request.receipt.get()) {
                Some(BufferedReceipt::Response { status, body }) => {
                    let result = if encoded_reply.get().is_none() {
                        Err(std::io::ErrorKind::BrokenPipe.into())
                    } else {
                        result
                    };
                    observation.buffered_finished(
                        Some(*status),
                        Some(body),
                        delivery.as_ref().expect("inference delivery").bytes(),
                        result,
                    );
                }
                Some(BufferedReceipt::Closed) => observation.response_finished(&[], Ok(())),
                None => {
                    if let Some(Some(EntryWire(wire, _))) = encoded_reply.get()
                        && (inference.is_none() || !wire.is_empty())
                    {
                        observation.response_finished(wire, result);
                    } else if let Some(status) = unbuffered_status.into_inner() {
                        let bytes = delivery.as_ref().map(|delivery| delivery.bytes());
                        observation.response_delivery(Some(status), bytes, result.is_ok());
                    }
                }
            }
        })
        .await;
    }

    let deferred = context
        .0
        .shutdown_after_response
        .lock()
        .expect("lifecycle response")
        .take();
    if let Some(deferred) = deferred
        && let Ok(reason) = deferred.await
    {
        context.0.control.stop(match reason {
            ShutdownReason::Requested if written => ShutdownReason::ResponseWritten,
            ShutdownReason::Requested => ShutdownReason::ResponseWriteFailed,
            reason => reason,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{ConnectionIo, wait_for_team_disconnect};
    use crate::server::tests::poll_once;
    use emp_test_support::test_timeout;
    use std::{net::Ipv4Addr, pin::pin, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::oneshot,
        time::timeout,
    };

    const NEXT_REQUEST: &[u8] = b"GET /api/team/status HTTP/1.1\r\nHost: localhost\r\n\r\n";

    async fn connect() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (client, server)
    }

    async fn pipeline() -> (TcpStream, TcpStream) {
        let (mut client, mut server) = connect().await;
        let first =
            b"POST /api/team/logout HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}";
        client.write_all(first).await.unwrap();
        let mut received = [0; 256];
        server
            .read_exact(&mut received[..first.len()])
            .await
            .unwrap();
        assert_eq!(&received[..first.len()], first);
        client.write_all(NEXT_REQUEST).await.unwrap();
        assert_eq!(server.peek(&mut [0]).await.unwrap(), 1);
        (client, server)
    }

    #[tokio::test]
    async fn team_disconnect_probe_allows_a_peer_to_close_its_write_half() {
        let (mut client, server) = connect().await;
        client.shutdown().await.unwrap();
        assert_eq!(server.peek(&mut [0]).await.unwrap(), 0);
        let mut disconnect = pin!(wait_for_team_disconnect(ConnectionIo::new(server)));
        assert!(poll_once(disconnect.as_mut()).await.is_pending());
    }

    #[tokio::test]
    async fn team_disconnect_probe_preserves_the_next_pipelined_request() {
        let (mut client, server) = pipeline().await;
        let mut io = ConnectionIo::new(server);
        let mut disconnect = pin!(wait_for_team_disconnect(io.clone()));
        assert!(poll_once(disconnect.as_mut()).await.is_pending());
        client.shutdown().await.unwrap();
        let mut bytes = Vec::new();
        timeout(
            test_timeout(Duration::from_secs(5)).duration(),
            io.read_to_end(&mut bytes),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(bytes, NEXT_REQUEST);
    }

    #[tokio::test]
    async fn team_disconnect_probe_notifies_when_a_reset_follows_pipelined_bytes() {
        let (client, server) = pipeline().await;
        let mut disconnect = pin!(wait_for_team_disconnect(ConnectionIo::new(server)));
        assert!(poll_once(disconnect.as_mut()).await.is_pending());
        client.set_zero_linger().unwrap();
        drop(client);
        let (online, disconnected) = oneshot::channel::<()>();
        let notify = async {
            disconnect.await;
            drop(online);
        };
        let (_, result) = timeout(test_timeout(Duration::from_secs(5)).duration(), async {
            tokio::join!(notify, disconnected)
        })
        .await
        .unwrap();
        assert!(result.is_err());
    }

    #[cfg(unix)]
    impl super::super::ServerHooks {
        pub(crate) fn observe_team_reply(
            &self,
            path: &'static str,
            marker: &'static [u8],
            written: impl FnOnce() + Send + 'static,
        ) {
            use super::super::test_hooks::{RequestProbe, WriteProbe, WriteTrigger};
            let (id, _) = tokio::sync::oneshot::channel();
            let (reached, _) = tokio::sync::oneshot::channel();
            let probe = RequestProbe {
                path,
                id,
                write: Some(WriteProbe {
                    trigger: WriteTrigger::observe_delivery(marker, false, written),
                    reached: Some(reached),
                    release: None,
                }),
            };
            assert!(self.request.lock().unwrap().replace(probe).is_none());
        }
    }
}
