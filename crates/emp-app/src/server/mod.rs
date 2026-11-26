mod accept;
pub(crate) mod claude_relay;
pub(crate) mod connection;
pub(crate) mod disconnect;
pub(crate) mod head;
pub(crate) mod http;
pub(crate) mod lan;
pub(crate) mod recovery;
pub(crate) mod team_discovery;
mod test_hooks;
#[cfg(test)]
pub(crate) use test_hooks::RECOVERY_ACCEPT_FAILURE;
pub(crate) use test_hooks::ServerHooks;
pub(crate) mod transport;

use crate::app::ServerState;
use crate::services::{
    connection_admission::{BusinessToken, ConnectionAdmission},
    management_events::ManagementEvents,
    updates::UpdateState,
};
use accept::{ACCEPT_RETRY, AcceptLog, request_rejected};
use axum::{Router, middleware::from_fn_with_state};
use std::{
    cell::RefCell,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant as DrainInstant,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{JoinError, JoinHandle, JoinSet},
    time::{Duration, Instant, sleep, sleep_until},
};

#[cfg(test)]
#[path = "../../tests/support/raw_tcp.rs"]
pub(crate) mod raw_tcp;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::ServerHandle;

pub(crate) const REQUEST_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShutdownReason {
    Requested,
    ResponseWritten,
    ResponseWriteFailed,
    RecoveryReset,
}

#[derive(Clone)]
pub(crate) struct ShutdownSignal(watch::Receiver<Option<(ShutdownReason, DrainInstant)>>);

impl ShutdownSignal {
    pub(crate) async fn wait(self) -> ShutdownReason {
        self.wait_for_stop().await.0
    }

    async fn wait_for_stop(mut self) -> (ShutdownReason, DrainInstant) {
        *self
            .0
            .wait_for(Option::is_some)
            .await
            .expect("server still owns the shutdown signal")
            .as_ref()
            .expect("shutdown was signaled")
    }
}

#[cfg(not(test))]
#[derive(Default)]
struct DrainClock {}

#[cfg(not(test))]
impl DrainClock {
    fn now(&self) -> DrainInstant {
        DrainInstant::now()
    }

    async fn wait_until(&self, deadline: DrainInstant) {
        sleep_until(deadline.into()).await;
    }
}

#[cfg(test)]
#[derive(Default)]
struct DrainClock {
    controlled: std::sync::OnceLock<Arc<tests::TestDrainClock>>,
}

#[cfg(test)]
impl DrainClock {
    fn now(&self) -> DrainInstant {
        if let Some(clock) = self.controlled.get() {
            return clock.now();
        }
        DrainInstant::now()
    }

    async fn wait_until(&self, deadline: DrainInstant) {
        if let Some(clock) = self.controlled.get() {
            clock.cutoff.notified().await;
            return;
        }
        sleep_until(deadline.into()).await;
    }
}

#[derive(Clone, Copy)]
enum ServerMode {
    Http,
    Recovery,
}

pub(crate) struct ServerControl {
    mode: ServerMode,
    pub(crate) admission: Arc<ConnectionAdmission>,
    pub(crate) shutdown: Arc<AtomicBool>,
    stopped: watch::Sender<Option<(ShutdownReason, DrainInstant)>>,
    drain_clock: DrainClock,
    pub(crate) test_hooks: test_hooks::ServerHooksHandle,
    updates: Option<UpdateState>,
    management_events: Option<Arc<ManagementEvents>>,
}

impl ServerControl {
    pub(crate) fn new(admission: Arc<ConnectionAdmission>) -> Self {
        Self {
            admission,
            mode: ServerMode::Http,
            shutdown: Arc::default(),
            stopped: watch::Sender::new(None),
            drain_clock: DrainClock::default(),
            test_hooks: Default::default(),
            updates: None,
            management_events: None,
        }
    }

    pub(crate) fn with_backend(
        self,
        updates: UpdateState,
        management_events: Arc<ManagementEvents>,
    ) -> Self {
        Self {
            updates: Some(updates),
            management_events: Some(management_events),
            ..self
        }
    }

    pub(crate) fn updates(&self) -> &UpdateState {
        self.updates.as_ref().expect("normal application lifecycle")
    }

    pub(crate) fn recovery(admission: Arc<ConnectionAdmission>) -> Self {
        Self {
            mode: ServerMode::Recovery,
            ..Self::new(admission)
        }
    }

    pub(crate) fn signal(&self) -> ShutdownSignal {
        ShutdownSignal(self.stopped.subscribe())
    }

    pub(crate) fn stop(&self, reason: ShutdownReason) {
        self.stopped.send_if_modified(|state| {
            if state.is_some() {
                return false;
            }
            self.admission.close();
            if let Some(updates) = &self.updates {
                updates.close();
            }
            self.shutdown.store(true, Ordering::Release);
            if let Some(events) = &self.management_events {
                events.close();
            }
            *state = Some((reason, self.drain_clock.now() + REQUEST_DRAIN_TIMEOUT));
            true
        });
    }
}

#[derive(Debug)]
pub(crate) enum ServeError {
    Accept(io::Error),
    Worker(JoinError),
    AdmissionNotDrained,
}

async fn serve_http(
    listener: TcpListener,
    state: Arc<ServerState>,
    callbacks: Option<TcpListener>,
) -> Result<(), ServeError> {
    let router = http_router(state.clone());
    serve(
        listener,
        router,
        state.lifecycle.clone(),
        Some(state),
        callbacks,
    )
    .await
}

pub(crate) async fn serve_recovery(
    listener: TcpListener,
    router: Router,
    control: Arc<ServerControl>,
) -> Result<(), ServeError> {
    serve(listener, router, control, None, None).await
}

fn http_router(state: Arc<ServerState>) -> Router {
    http::with_entry_state(
        http::accounts::routes()
            .route(
                http::management::SESSION_PATH,
                http::management::session_route(),
            )
            .merge(http::login::routes())
            .merge(http::local_writes::routes())
            .merge(http::usage::routes())
            .merge(http::settings::routes())
            .merge(http::catalog::routes())
            .merge(http::updates::routes())
            .merge(http::lifecycle::routes())
            .merge(http::module_runtime::routes())
            .merge(http::modules::routes())
            .merge(http::gateway::routes())
            .merge(http::inspection::routes())
            .merge(http::pages::routes())
            .merge(http::team::routes())
            .merge(http::migration::routes())
            .merge(http::websocket::routes())
            .fallback(http::unmatched),
        state.clone(),
    )
    .merge(http::inference::routes())
    .method_not_allowed_fallback(http::unmatched)
    .layer(from_fn_with_state(state.clone(), http::guard_route_method))
    .with_state(state)
}

async fn serve(
    listener: TcpListener,
    router: Router,
    control: Arc<ServerControl>,
    http_state: Option<Arc<ServerState>>,
    callback_listener: Option<TcpListener>,
) -> Result<(), ServeError> {
    let mut connections = JoinSet::new();
    let (blocking_work, pending_work) = watch::channel(());
    let (cancel_transport, cancelled) = watch::channel(());
    let (stop_callbacks, callbacks_stopped) = watch::channel(());
    if let Some(listener) = callback_listener {
        let state = http_state.as_ref().expect("HTTP server state").clone();
        connections.spawn(serve_callbacks(
            listener,
            state,
            pending_work.clone(),
            callbacks_stopped,
        ));
    }
    let mut worker_failure = None;
    let shutdown = control.signal();
    let mut accept_log = AcceptLog::default();
    let accept = || async {
        control.test_hooks.before_accept(control.mode)?;
        listener.accept().await
    };
    let deadline = 'accepting: loop {
        let accept = async {
            if matches!(control.mode, ServerMode::Recovery) {
                return accept()
                    .await
                    .map(|connection| (connection, Instant::now()));
            }
            Ok(accept_with_retry(accept, |accepted| {
                if let Some(state) = &http_state {
                    accept_log.record(state, accepted);
                }
            })
            .await)
        };
        tokio::pin!(accept);
        loop {
            let recovery_busy =
                matches!(control.mode, ServerMode::Recovery) && !connections.is_empty();
            tokio::select! {
                biased;
                (_, deadline) = shutdown.clone().wait_for_stop() => break 'accepting deadline,
                completed = connections.join_next(), if !connections.is_empty() => {
                    if let Some(Err(error) | Ok(Err(error))) = completed {
                        worker_failure.get_or_insert(error);
                    }
                }
                result = &mut accept, if !recovery_busy => {
                    let ((stream, peer), accepted) = result.map_err(ServeError::Accept)?;
                    if let Some(state) = &http_state {
                        if let Some(intake) = http::proxy::ConnectionIntake::accept(state, peer.ip()) {
                            let state = state.clone();
                            let router = router.clone();
                            connections.spawn(BLOCKING_WORK.scope(pending_work.clone(), {
                                let cancelled = cancelled.clone();
                                async move {
                                    drain_connection(stream, cancelled, |stream| {
                                        connection::drive_http(stream, peer, accepted, router, state, connection::HttpIntake::Public(intake))
                                    }).await;
                                    Ok(())
                                }
                            }));
                        } else {
                            request_rejected(state, "connection_capacity");
                        }
                    } else if let Some(permit) = control.admission.acquire_request()
                        && stream.set_nodelay(true).is_ok()
                    {
                        let router = router.clone();
                        let control = control.clone();
                        let cancelled = cancelled.clone();
                        connections.spawn(BLOCKING_WORK.scope(pending_work.clone(), async move {
                            drain_connection(stream, cancelled, |stream| {
                                connection::drive(stream, peer, accepted, router, control, permit)
                            }).await;
                            Ok(())
                        }));
                    }
                    break;
                }
            }
        }
    };
    drop(listener);
    drop(pending_work);
    let verdict = || {
        if control.admission.business_crossed(deadline) {
            Err(ServeError::AdmissionNotDrained)
        } else {
            Ok(())
        }
    };
    let cutoff_result = {
        let finish_connections = async {
            while let Some(completed) = connections.join_next().await {
                if let Err(error) | Ok(Err(error)) = completed {
                    worker_failure.get_or_insert(error);
                }
            }
            blocking_work.closed().await;
        };
        tokio::pin!(finish_connections);
        tokio::select! {
            biased;
            () = control.drain_clock.wait_until(deadline) => {
                let result = verdict();
                stop_callbacks.send_replace(());
                cancel_transport.send_replace(());
                finish_connections.await;
                result
            }
            () = async {
                control.admission.wait_for_business_idle().await;
                stop_callbacks.send_replace(());
                finish_connections.as_mut().await;
            } => verdict(),
        }
    };
    if let Some(error) = worker_failure {
        return Err(ServeError::Worker(error));
    }
    cutoff_result
}

async fn serve_callbacks(
    listener: TcpListener,
    state: Arc<ServerState>,
    pending_work: watch::Receiver<()>,
    mut stopped: watch::Receiver<()>,
) -> Result<(), JoinError> {
    let router = http::inference::callback_routes().with_state(state.clone());
    let host = state
        .backend
        .modules
        .registry
        .callbacks
        .get()
        .expect("callback listener");
    let mut connections = JoinSet::new();
    let mut worker_failure = None;
    loop {
        tokio::select! {
            biased;
            _ = stopped.changed() => break,
            Some(result) = connections.join_next() => {
                if let Err(error) = result { worker_failure.get_or_insert(error); }
            }
            ((stream, peer), accepted) = accept_with_retry(|| listener.accept(), |_| {}) => {
                if let Ok(head) = host.pending_heads.clone().try_acquire_owned() {
                    let state = state.clone();
                    let router = router.clone();
                    let stopped = stopped.clone();
                    connections.spawn(BLOCKING_WORK.scope(pending_work.clone(), async move {
                        drain_connection(stream, stopped, |stream| {
                            connection::drive_http(stream, peer, accepted, router, state, connection::HttpIntake::Callback(head))
                        }).await;
                    }));
                }
            }
        }
    }
    drop(listener);
    while let Some(result) = connections.join_next().await {
        if let Err(error) = result {
            worker_failure.get_or_insert(error);
        }
    }
    worker_failure.map_or(Ok(()), Err)
}

async fn drain_connection<F: Future<Output = ()>>(
    stream: TcpStream,
    mut cancelled: watch::Receiver<()>,
    drive: impl FnOnce(transport::ConnectionIo) -> F,
) {
    let socket = transport::ConnectionIo::new(stream);
    let drive = drive(socket.clone());
    drive_until_cancelled(socket, cancelled.changed(), drive).await;
}

async fn drive_until_cancelled<F: Future<Output = ()>>(
    socket: transport::ConnectionIo,
    cancelled: impl Future,
    drive: F,
) {
    tokio::pin!(drive);
    tokio::select! {
        biased;
        _ = cancelled => {
            socket.cancel();
            drive.await;
        }
        () = &mut drive => {}
    }
}

async fn accept_with_retry<T, F: Future<Output = io::Result<T>>>(
    mut accept: impl FnMut() -> F,
    mut record: impl FnMut(&io::Result<T>),
) -> (T, Instant) {
    loop {
        let result = accept().await;
        record(&result);
        match result {
            Ok(connection) => return (connection, Instant::now()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                tokio::task::consume_budget().await;
            }
            Err(_) => sleep(ACCEPT_RETRY).await,
        }
    }
}

tokio::task_local! {
    static BLOCKING_WORK: watch::Receiver<()>;
    static BUSINESS_TOKEN: RefCell<Option<BusinessToken>>;
}

fn take_business() -> Option<BusinessToken> {
    BUSINESS_TOKEN
        .try_with(|business| business.take())
        .ok()
        .flatten()
}

fn spawn_connection_work<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    let pending = BLOCKING_WORK.try_with(Clone::clone).ok();
    tokio::task::spawn_blocking(move || {
        let _pending = pending;
        work()
    })
}

fn spawn_response_work(work: impl FnOnce(BusinessToken) + Send + 'static) -> JoinHandle<()> {
    let business = take_business().expect("response worker owns the request");
    spawn_connection_work(move || work(business))
}

fn handoff_response<T>(business: Option<BusinessToken>, publish: impl FnOnce() -> T) -> T {
    match business {
        Some(business) => business.finish_with(publish),
        None => publish(),
    }
}

pub(crate) async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, JoinError> {
    let business = take_business();
    let (result, business) = spawn_connection_work(move || (work(), business)).await?;
    if let Some(business) = business {
        BUSINESS_TOKEN.with(|owner| {
            assert!(owner.replace(Some(business)).is_none());
        });
    }
    Ok(result)
}
