mod accept;
pub(crate) mod claude_relay;
pub(crate) mod connection;
pub(crate) mod disconnect;
pub(crate) mod head;
pub(crate) mod http;
pub(crate) mod lan;
pub(crate) mod recovery;
mod test_hooks;
#[cfg(test)]
pub(crate) use test_hooks::RECOVERY_ACCEPT_FAILURE;
pub(crate) use test_hooks::{ModuleHooks, ServerHooks};
pub(crate) mod transport;

use crate::app::ServerState;
use crate::services::{
    connection_admission::{BusinessToken, ConnectionAdmission},
    management_events::{Change, ManagementEvents},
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
    UserQuit,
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
    pub(crate) user_quit: AtomicBool,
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
            user_quit: AtomicBool::default(),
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

    pub(crate) fn confirmed_user_quit(&self) -> bool {
        self.user_quit.load(Ordering::Acquire)
            && matches!(
                *self.stopped.borrow(),
                Some((
                    ShutdownReason::UserQuit | ShutdownReason::ResponseWritten,
                    _
                ))
            )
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
                if self.user_quit.load(Ordering::Acquire) {
                    events.publish(Change::Quit);
                }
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
    let stopped = state.lifecycle.signal();
    let feedback = state
        .backend
        .diagnostics
        .feedback
        .run(&state.backend.transport.client, stopped);
    let result = serve(
        listener,
        router,
        state.lifecycle.clone(),
        Some(state.clone()),
        callbacks,
    );
    tokio::pin!(result);
    tokio::select! {
        outcome = &mut result => outcome,
        () = feedback => result.await,
    }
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
            .merge(http::external_management::routes())
            .merge(http::feedback::routes())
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

enum ListenerIntake {
    Public(Arc<ServerState>),
    Callback(Arc<ServerState>),
    Recovery,
}

struct Listener {
    socket: TcpListener,
    router: Router,
    intake: ListenerIntake,
}

async fn serve(
    listener: TcpListener,
    router: Router,
    control: Arc<ServerControl>,
    http_state: Option<Arc<ServerState>>,
    callback_listener: Option<TcpListener>,
) -> Result<(), ServeError> {
    let callbacks = callback_listener
        .zip(http_state.clone())
        .map(|(socket, state)| Listener {
            socket,
            router: http::inference::callback_routes().with_state(state.clone()),
            intake: ListenerIntake::Callback(state),
        });
    let public = Listener {
        socket: listener,
        router,
        intake: http_state.map_or(ListenerIntake::Recovery, ListenerIntake::Public),
    };
    let (blocking_work, pending_work) = watch::channel(());
    let (cancel_transport, cutoff) = watch::channel(());
    let shutdown = control.signal();
    let finish = async {
        let serve_public = public.run(&control, pending_work.clone(), cutoff.clone(), async {
            shutdown.clone().wait().await;
        });
        let serve_callbacks = async {
            if let Some(callbacks) = callbacks {
                let mut cutoff_intake = cutoff.clone();
                let stopped = async {
                    tokio::select! {
                        _ = cutoff_intake.changed() => {}
                        () = async {
                            shutdown.clone().wait().await;
                            control.admission.wait_for_business_idle().await;
                        } => {}
                    }
                };
                callbacks.run(&control, pending_work, cutoff, stopped).await
            } else {
                drop(pending_work);
                Ok(())
            }
        };
        let (public, callbacks) = tokio::join!(serve_public, serve_callbacks);
        blocking_work.closed().await;
        public.and(callbacks)
    };
    tokio::pin!(finish);
    let deadline = tokio::select! {
        biased;
        (_, deadline) = shutdown.clone().wait_for_stop() => deadline,
        result = &mut finish => return result,
    };
    let verdict = || {
        if control.admission.business_crossed(deadline) {
            Err(ServeError::AdmissionNotDrained)
        } else {
            Ok(())
        }
    };
    tokio::select! {
        biased;
        () = control.drain_clock.wait_until(deadline) => {
            let result = verdict();
            cancel_transport.send_replace(());
            finish.await?;
            result
        }
        result = &mut finish => {
            result?;
            verdict()
        }
    }
}

impl Listener {
    async fn run(
        self,
        control: &Arc<ServerControl>,
        pending_work: watch::Receiver<()>,
        cutoff: watch::Receiver<()>,
        stopped: impl Future<Output = ()>,
    ) -> Result<(), ServeError> {
        let Self {
            socket,
            router,
            intake,
        } = self;
        let mut connections = JoinSet::new();
        let mut worker_failure = None;
        let mut accept_log = AcceptLog::default();
        let recovery = matches!(control.mode, ServerMode::Recovery);
        let accept = || async {
            control.test_hooks.before_accept(control.mode)?;
            socket.accept().await
        };
        tokio::pin!(stopped);
        'accepting: loop {
            let accept = async {
                if recovery {
                    return accept()
                        .await
                        .map(|connection| (connection, Instant::now()));
                }
                Ok(accept_with_retry(accept, |accepted| {
                    if let ListenerIntake::Public(state) = &intake {
                        accept_log.record(state, accepted);
                    }
                })
                .await)
            };
            tokio::pin!(accept);
            let ((stream, peer), accepted) = loop {
                tokio::select! {
                    biased;
                    () = &mut stopped => break 'accepting,
                    Some(result) = connections.join_next() => {
                        if let Err(error) = result {
                            worker_failure.get_or_insert(error);
                        }
                    }
                    result = &mut accept, if !recovery || connections.is_empty() => {
                        break result.map_err(ServeError::Accept)?;
                    }
                }
            };
            let (state, intake) = match &intake {
                ListenerIntake::Public(state) => {
                    let Some(intake) = http::proxy::ConnectionIntake::accept(state) else {
                        request_rejected(state, "connection_capacity");
                        continue;
                    };
                    (state.clone(), connection::HttpIntake::Public(intake))
                }
                ListenerIntake::Callback(state) => {
                    let host = state
                        .backend
                        .modules
                        .registry
                        .callbacks
                        .get()
                        .expect("callback listener");
                    let Ok(head) = host.pending_heads.clone().try_acquire_owned() else {
                        continue;
                    };
                    (
                        state.clone(),
                        connection::HttpIntake::Callback(head, cutoff.clone()),
                    )
                }
                ListenerIntake::Recovery => {
                    if let Some(permit) = control.admission.acquire_request()
                        && stream.set_nodelay(true).is_ok()
                    {
                        let router = router.clone();
                        let control = control.clone();
                        let drive = drain_connection(stream, cutoff.clone(), move |stream| {
                            connection::drive(stream, peer, accepted, router, control, permit)
                        });
                        connections.spawn(BLOCKING_WORK.scope(pending_work.clone(), drive));
                    }
                    continue;
                }
            };
            let router = router.clone();
            let drive = drain_connection(stream, cutoff.clone(), move |stream| {
                connection::drive_http(stream, peer, accepted, router, state, intake)
            });
            connections.spawn(BLOCKING_WORK.scope(pending_work.clone(), drive));
        }
        drop(socket);
        if matches!(intake, ListenerIntake::Callback(_)) {
            control.test_hooks.callback_intake_stopped();
        }
        drop(pending_work);
        while let Some(result) = connections.join_next().await {
            if let Err(error) = result {
                worker_failure.get_or_insert(error);
            }
        }
        worker_failure.map_or(Ok(()), |error| Err(ServeError::Worker(error)))
    }
}

async fn drain_connection<F: Future<Output = ()>>(
    stream: TcpStream,
    mut cancelled: watch::Receiver<()>,
    drive: impl FnOnce(transport::ConnectionIo) -> F,
) {
    let socket = transport::ConnectionIo::new(stream);
    let drive = drive(socket.clone());
    socket
        .drive_until_cancelled(cancelled.changed(), drive)
        .await;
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
    run_blocking_with_business(move |_| work()).await
}

async fn run_blocking_with_business<T: Send + 'static>(
    work: impl FnOnce(&mut Option<BusinessToken>) -> T + Send + 'static,
) -> Result<T, JoinError> {
    let mut business = take_business();
    let (result, business) = spawn_connection_work(move || {
        let result = work(&mut business);
        (result, business)
    })
    .await?;
    if let Some(business) = business {
        BUSINESS_TOKEN.with(|owner| {
            assert!(owner.replace(Some(business)).is_none());
        });
    }
    Ok(result)
}
