use super::{ConnectionAdmission, ServerMode, transport::ConnectionIo};
use crate::modules::callbacks::OperationFinish;
use crate::modules::{identity::Caller, registry::ActiveModule};
use crate::services::observation::http::HttpObservation;
use axum::body::Bytes;
use emp_storage::diagnostics::Journal;
use std::{
    io,
    sync::{Arc, LockResult, Mutex, MutexGuard, atomic::AtomicBool},
    task::{Context, Poll},
};

#[cfg(test)]
pub(crate) use implementation::RECOVERY_ACCEPT_FAILURE;
pub(super) use implementation::WriteHook;
pub(crate) use implementation::{ModuleHooks, ServerHooks, ServerHooksHandle};
#[cfg(test)]
pub(super) use implementation::{ReportGate, RequestProbe, WriteProbe, WriteTrigger};

#[cfg(not(test))]
mod implementation {
    use super::*;

    #[derive(Clone, Copy, Default)]
    pub(crate) struct ServerHooks {}

    #[derive(Default)]
    pub(crate) struct ModuleHooks {}

    impl ModuleHooks {
        pub(crate) fn before_aero_status(&self) {}

        pub(crate) fn team_draining(&self) {}

        pub(crate) fn finish_team_drain(&self) -> Result<(), &'static str> {
            Ok(())
        }

        pub(crate) fn team_forward_timeout(&self) -> std::time::Duration {
            std::time::Duration::from_secs(300)
        }

        pub(crate) fn admit_team_host_call<T, E>(
            &self,
            _: &str,
            admit: impl FnOnce() -> Result<T, E>,
        ) -> Result<T, E> {
            admit()
        }

        pub(crate) fn deliver_team_notice(&self, display: impl FnOnce() -> bool) -> bool {
            display();
            true
        }

        pub(crate) fn save_install(
            &self,
            save: impl FnOnce() -> Result<(), &'static str>,
        ) -> Result<(), &'static str> {
            save()
        }

        pub(crate) fn team_commit_fails(&self) -> bool {
            false
        }

        pub(crate) fn after_first_hook(&self) {}

        pub(crate) fn revoke(&self, revoke: impl FnOnce()) {
            revoke();
        }

        pub(crate) fn publish<T, R>(
            &self,
            lock: &Mutex<T>,
            _: &str,
            write: impl FnOnce(&mut T) -> R,
        ) -> R {
            write(&mut lock.lock().expect("module registry"))
        }

        pub(crate) fn read_slot<'a, T>(&self, slot: &'a Mutex<T>, _: &str) -> MutexGuard<'a, T> {
            slot.lock().expect("module runtime")
        }

        pub(crate) fn lock_change<'a>(
            &self,
            changes: &'a Mutex<()>,
        ) -> LockResult<MutexGuard<'a, ()>> {
            changes.lock()
        }
    }

    pub(crate) type ServerHooksHandle = ServerHooks;

    impl ServerHooks {
        #[inline]
        pub(in crate::server) fn shared(&self) -> ServerHooksHandle {
            *self
        }

        #[inline]
        pub(in crate::server) fn request(&self, _: &str, _: &HttpObservation, _: &ConnectionIo) {}

        #[inline]
        pub(in crate::server) fn module_route(
            &self,
            _: &axum::http::HeaderValue,
            _: &ActiveModule,
            _: &Caller,
        ) {
        }

        #[inline]
        pub(in crate::server) async fn health_handler(&self, _: bool) {}

        #[inline]
        pub(in crate::server) async fn before_response_receive(&self) {}

        #[inline]
        pub(in crate::server) fn finish_module_operation(
            &self,
            finish: impl FnOnce(&mut dyn FnMut(OperationFinish)),
        ) {
            finish(&mut |_| {});
        }

        #[inline]
        pub(in crate::server) fn callback_intake_stopped(&self) {}

        #[inline]
        pub(crate) fn team_background_pass(&self, _: bool) {}

        pub(crate) fn before_catalog_wait(&self) {}

        pub(crate) fn catalog_now(&self) -> f64 {
            crate::util::system_now()
        }

        pub(crate) fn before_configuration_commit(&self) {}

        #[inline]
        pub(crate) fn subscription_candidate(&self) {}

        #[inline]
        pub(crate) fn quota_target_checked(&self) {}

        #[inline]
        pub(crate) fn quota_retry(&self) {}

        #[inline]
        pub(crate) fn websocket_turn_queued(&self) {}

        #[inline]
        pub(in crate::server) fn stream_handoff(&self, _: bool) {}

        #[inline]
        pub(in crate::server) fn close_stream<T>(&self, stream: Option<T>) {
            drop(stream);
        }

        #[inline]
        pub(in crate::server) fn before_accept(&self, _: ServerMode) -> io::Result<()> {
            Ok(())
        }

        #[inline]
        pub(crate) fn spawn_price_worker<T>(
            &self,
            _: &Journal,
            spawn: impl FnOnce() -> io::Result<T>,
        ) -> io::Result<T> {
            spawn()
        }

        #[inline]
        pub(in crate::server) async fn after_upgrade_handoff(
            &self,
            _: &ConnectionAdmission,
            _: bool,
        ) {
        }

        #[inline]
        pub(in crate::server) fn after_report_progress(
            &self,
            _: &Arc<AtomicBool>,
        ) -> impl Fn(i64) + use<> {
            |_| {}
        }

        #[inline]
        pub(in crate::server) fn publish_output<T>(
            &self,
            _: Option<&WriteHook>,
            publish: impl FnOnce() -> T,
        ) -> T {
            publish()
        }

        #[inline]
        pub(crate) fn lock_callback_delegations<'a, T>(
            &self,
            delegations: &'a Mutex<T>,
        ) -> LockResult<MutexGuard<'a, T>> {
            delegations.lock()
        }
    }

    #[derive(Clone, Default)]
    pub(in crate::server) struct WriteHook {}

    impl WriteHook {
        #[inline]
        pub(in crate::server) fn publish_frame(
            &self,
            bytes: Bytes,
            publish: impl FnOnce(Bytes) -> io::Result<()>,
        ) -> io::Result<()> {
            publish(bytes)
        }

        #[inline]
        pub(in crate::server) fn write(
            &self,
            cx: &mut Context<'_>,
            _: &[u8],
            write: impl FnOnce(&mut Context<'_>) -> Poll<io::Result<usize>>,
        ) -> Poll<io::Result<usize>> {
            write(cx)
        }

        #[inline]
        pub(in crate::server) fn frame_flushed(&self) {}

        #[inline]
        pub(in crate::server) fn cancel(&self) {}
    }

    const _: () = {
        assert!(size_of::<ServerHooksHandle>() == 0);
        assert!(size_of::<WriteHook>() == 0);
    };
}

#[cfg(test)]
mod implementation {
    use super::*;
    use std::{pin::Pin, sync::TryLockError, sync::atomic::Ordering, task::ready};
    use tokio::sync::oneshot;

    pub(in crate::server) struct RequestProbe {
        pub(in crate::server) path: &'static str,
        pub(in crate::server) id: oneshot::Sender<String>,
        pub(in crate::server) write: Option<WriteProbe>,
    }

    pub(in crate::server) struct WriteProbe {
        pub(in crate::server) trigger: WriteTrigger,
        pub(in crate::server) reached: Option<oneshot::Sender<Option<Vec<u8>>>>,
        pub(in crate::server) release: Option<oneshot::Receiver<()>>,
    }

    pub(in crate::server) enum WriteTrigger {
        Bytes(&'static [u8], Option<DeliveryProbe>),
        Output,
        Frame(FrameMatcher),
    }

    #[cfg(unix)]
    impl WriteTrigger {
        pub(in crate::server) fn observe_delivery(
            marker: &'static [u8],
            confirm_sse_flush: bool,
            delivered: impl FnOnce() + Send + 'static,
        ) -> Self {
            Self::Bytes(
                marker,
                Some(DeliveryProbe {
                    confirm_sse_flush,
                    delivered: Box::new(delivered),
                }),
            )
        }
    }

    pub(in crate::server) struct DeliveryProbe {
        confirm_sse_flush: bool,
        delivered: OutputProbe,
    }

    type FrameMatcher = Box<dyn Fn(&[u8]) -> bool + Send>;
    pub(in crate::server) struct ReportGate {
        pub(in crate::server) query_paused: oneshot::Sender<Arc<AtomicBool>>,
        pub(in crate::server) release: oneshot::Receiver<()>,
    }

    pub(crate) type ServerHooksHandle = Arc<ServerHooks>;

    type UpgradeHandoffGate = (oneshot::Sender<(usize, usize)>, oneshot::Receiver<()>);
    type HandlerProbe = (oneshot::Sender<()>, oneshot::Receiver<()>);
    type OperationFinishProbe = (
        oneshot::Sender<()>,
        oneshot::Receiver<()>,
        oneshot::Sender<()>,
    );
    type OperationObservations = (
        Arc<ConnectionAdmission>,
        oneshot::Sender<Vec<(OperationFinish, Option<usize>)>>,
    );
    type OutputProbe = Box<dyn FnOnce() + Send>;
    type PublishProbe = Arc<dyn Fn(&str, bool) + Send + Sync>;

    type NoticeReceipt = Box<dyn Fn(bool) -> bool + Send>;

    #[derive(Default)]
    pub(crate) struct ModuleHooks {
        pub(crate) before_aero_status: Mutex<Option<OutputProbe>>,
        pub(crate) before_team_host_write: Mutex<Option<OutputProbe>>,
        pub(crate) before_team_host_read: Mutex<Option<OutputProbe>>,
        pub(crate) before_install_save: Mutex<Option<OutputProbe>>,
        pub(crate) after_install_save: Mutex<Option<OutputProbe>>,
        pub(crate) fail_after_install_save: AtomicBool,
        pub(crate) fail_team_commit: AtomicBool,
        pub(crate) aero_slot_contended: Mutex<Option<oneshot::Sender<bool>>>,
        pub(crate) team_drain_started: Mutex<Option<oneshot::Sender<()>>>,
        pub(crate) fail_after_team_drain: AtomicBool,
        pub(crate) team_forward_timeout: Mutex<Option<std::time::Duration>>,
        pub(crate) changes_contended: Mutex<Option<oneshot::Sender<bool>>>,
        pub(crate) after_first_hook: Mutex<Option<OutputProbe>>,
        pub(crate) before_module_revoke: Mutex<Option<OutputProbe>>,
        pub(crate) after_module_revoke: Mutex<Option<OutputProbe>>,
        pub(crate) reject_next_notice: AtomicBool,
        pub(crate) notice_receipt: Mutex<Option<NoticeReceipt>>,
        pub(crate) publish_probe: Mutex<Option<PublishProbe>>,
    }

    fn take_probe(probe: &Mutex<Option<OutputProbe>>) {
        let probe = probe.lock().unwrap().take();
        if let Some(probe) = probe {
            probe();
        }
    }

    impl ModuleHooks {
        pub(crate) fn team_draining(&self) {
            if let Some(started) = self.team_drain_started.lock().unwrap().take() {
                let _ = started.send(());
            }
        }

        pub(crate) fn finish_team_drain(&self) -> Result<(), &'static str> {
            if self
                .fail_after_team_drain
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                Err("module_unavailable")
            } else {
                Ok(())
            }
        }

        pub(crate) fn team_forward_timeout(&self) -> std::time::Duration {
            self.team_forward_timeout
                .lock()
                .unwrap()
                .take()
                .unwrap_or(std::time::Duration::from_secs(300))
        }

        pub(crate) fn before_aero_status(&self) {
            take_probe(&self.before_aero_status);
        }

        pub(crate) fn admit_team_host_call<T, E>(
            &self,
            method: &str,
            admit: impl FnOnce() -> Result<T, E>,
        ) -> Result<T, E> {
            use emp_modules::team_host::{
                CREDENTIALS_APPLY, CREDENTIALS_EXPORT, DISPLAY_NOTICE, STATE_READ, STATE_SAVE,
                USAGE_ACK,
            };
            let active = admit()?;
            if method == STATE_READ {
                take_probe(&self.before_team_host_read);
            }
            if matches!(
                method,
                STATE_SAVE | CREDENTIALS_APPLY | USAGE_ACK | CREDENTIALS_EXPORT | DISPLAY_NOTICE
            ) {
                take_probe(&self.before_team_host_write);
            }
            Ok(active)
        }

        pub(crate) fn deliver_team_notice(&self, display: impl FnOnce() -> bool) -> bool {
            if self.reject_next_notice.swap(false, Ordering::AcqRel) {
                return false;
            }
            let displayed = display();
            self.notice_receipt
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|receipt| receipt(displayed))
        }

        /// `fail_after_install_save` models a save that replaced the file and then reported an
        /// error (the parent-directory sync after the rename failed).
        pub(crate) fn save_install(
            &self,
            save: impl FnOnce() -> Result<(), &'static str>,
        ) -> Result<(), &'static str> {
            take_probe(&self.before_install_save);
            let result = save();
            take_probe(&self.after_install_save);
            match result {
                Ok(()) if self.fail_after_install_save.swap(false, Ordering::SeqCst) => {
                    Err("module_directory_unavailable")
                }
                result => result,
            }
        }

        /// `fail_team_commit` fails one shared-credential commit after credentials, the profile
        /// and the device file are all written, so the whole file transaction must roll back.
        pub(crate) fn team_commit_fails(&self) -> bool {
            self.fail_team_commit.swap(false, Ordering::SeqCst)
        }

        pub(crate) fn after_first_hook(&self) {
            take_probe(&self.after_first_hook);
        }

        pub(crate) fn revoke(&self, revoke: impl FnOnce()) {
            take_probe(&self.before_module_revoke);
            revoke();
            take_probe(&self.after_module_revoke);
        }

        pub(crate) fn publish<T, R>(
            &self,
            lock: &Mutex<T>,
            id: &str,
            write: impl FnOnce(&mut T) -> R,
        ) -> R {
            let probe = self.publish_probe.lock().unwrap().clone();
            let Some(probe) = probe else {
                return write(&mut lock.lock().unwrap());
            };
            probe(id, true);
            match lock.try_lock() {
                Ok(mut slot) => {
                    let result = write(&mut slot);
                    drop(slot);
                    probe(id, false);
                    result
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    probe(id, false);
                    write(&mut lock.lock().unwrap())
                }
                Err(error) => panic!("module registry: {error}"),
            }
        }

        pub(crate) fn read_slot<'a, T>(&self, slot: &'a Mutex<T>, id: &str) -> MutexGuard<'a, T> {
            let probe = (id == "aero")
                .then(|| self.aero_slot_contended.lock().unwrap().take())
                .flatten();
            observed_lock(slot, probe).unwrap()
        }

        pub(crate) fn lock_change<'a>(
            &self,
            changes: &'a Mutex<()>,
        ) -> LockResult<MutexGuard<'a, ()>> {
            let probe = self.changes_contended.lock().unwrap().take();
            observed_lock(changes, probe)
        }
    }

    fn observed_lock<T>(
        lock: &Mutex<T>,
        probe: Option<oneshot::Sender<bool>>,
    ) -> LockResult<MutexGuard<'_, T>> {
        if let Some(probe) = probe {
            match lock.try_lock() {
                Ok(lock) => {
                    let _ = probe.send(false);
                    return Ok(lock);
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    let _ = probe.send(true);
                }
                Err(std::sync::TryLockError::Poisoned(error)) => return Err(error),
            }
        }
        lock.lock()
    }

    type PriceSpawnFailure = Box<dyn FnOnce(&Journal) -> io::Error + Send>;

    #[derive(Default)]
    pub(crate) struct ServerHooks {
        pub(crate) before_catalog_wait: Mutex<Option<OutputProbe>>,
        pub(crate) catalog_clock: Mutex<Option<f64>>,
        pub(crate) before_configuration_commit: Mutex<Option<OutputProbe>>,
        pub(crate) subscription_candidate: Mutex<Option<OutputProbe>>,
        pub(crate) quota_target_checked: Mutex<Option<OutputProbe>>,
        pub(crate) quota_retry: Mutex<Option<OutputProbe>>,
        pub(crate) websocket_turn_queued: Mutex<Option<OutputProbe>>,
        pub(crate) team_background: Mutex<Option<oneshot::Sender<bool>>>,
        pub(crate) module_routes: Mutex<Vec<(String, String, u64, String)>>,
        pub(crate) module_operation_finish: Mutex<Option<OperationFinishProbe>>,
        pub(crate) module_operation_events: Mutex<Option<OperationObservations>>,
        pub(crate) callback_listener_stopped: Mutex<Option<oneshot::Sender<()>>>,
        pub(in crate::server) report_gate: Mutex<Option<ReportGate>>,
        pub(crate) upgrade_handoff: Mutex<Option<UpgradeHandoffGate>>,
        pub(in crate::server) request: Mutex<Option<RequestProbe>>,
        #[cfg(unix)]
        pub(crate) paused_response_socket: Mutex<Option<oneshot::Sender<std::net::TcpStream>>>,
        pub(in crate::server) health_handler: Mutex<Option<HandlerProbe>>,
        pub(crate) on_stream_handoff: Mutex<Option<OutputProbe>>,
        pub(in crate::server) on_stream_close: Mutex<Option<OutputProbe>>,
        pub(crate) output_queued: Mutex<Option<OutputProbe>>,
        pub(in crate::server) response_receive: Mutex<Option<HandlerProbe>>,
        pub(crate) callback_lock_contended: Mutex<Option<oneshot::Sender<bool>>>,
        pub(crate) price_spawn_failure: Mutex<Option<PriceSpawnFailure>>,
    }

    impl ServerHooks {
        pub(crate) fn before_catalog_wait(&self) {
            take_probe(&self.before_catalog_wait);
        }

        pub(crate) fn catalog_now(&self) -> f64 {
            self.catalog_clock
                .lock()
                .unwrap()
                .unwrap_or_else(crate::util::system_now)
        }

        pub(crate) fn before_configuration_commit(&self) {
            take_probe(&self.before_configuration_commit);
        }

        pub(crate) fn subscription_candidate(&self) {
            take_probe(&self.subscription_candidate);
        }

        pub(crate) fn quota_target_checked(&self) {
            take_probe(&self.quota_target_checked);
        }

        pub(crate) fn quota_retry(&self) {
            take_probe(&self.quota_retry);
        }

        pub(crate) fn websocket_turn_queued(&self) {
            take_probe(&self.websocket_turn_queued);
        }

        pub(crate) fn team_background_pass(&self, processed: bool) {
            if let Some(probe) = self.team_background.lock().unwrap().take() {
                let _ = probe.send(processed);
            }
        }

        pub(in crate::server) fn shared(self: &Arc<Self>) -> ServerHooksHandle {
            Arc::clone(self)
        }

        pub(in crate::server) fn after_report_progress(
            self: &Arc<Self>,
            cancelled: &Arc<AtomicBool>,
        ) -> impl Fn(i64) + use<> {
            let hooks = Arc::clone(self);
            let cancelled = Arc::clone(cancelled);
            move |completed| {
                if completed == 0 {
                    let gate = hooks.report_gate.lock().unwrap().take();
                    if let Some(gate) = gate {
                        let _ = gate.query_paused.send(cancelled.clone());
                        let _ = gate.release.blocking_recv();
                    }
                }
            }
        }

        pub(in crate::server) async fn after_upgrade_handoff(
            &self,
            admission: &ConnectionAdmission,
            has_request: bool,
        ) {
            if has_request {
                let gate = self.upgrade_handoff.lock().unwrap().take();
                if let Some((reached, resume)) = gate {
                    let _ =
                        reached.send((admission.active_requests(), admission.active_websockets()));
                    let _ = resume.await;
                }
            }
        }

        pub(in crate::server) fn before_accept(&self, mode: ServerMode) -> io::Result<()> {
            if matches!(mode, ServerMode::Recovery)
                && let Some(error) = RECOVERY_ACCEPT_FAILURE.get()
            {
                return Err(error.into());
            }
            Ok(())
        }

        pub(crate) fn spawn_price_worker<T>(
            &self,
            journal: &Journal,
            spawn: impl FnOnce() -> io::Result<T>,
        ) -> io::Result<T> {
            let failure = self.price_spawn_failure.lock().unwrap().take();
            #[cfg(target_os = "linux")]
            if std::env::var_os("EMP_TEST_UPDATE_PRICE_FAILURE").is_some() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            match failure {
                Some(fail) => Err(fail(journal)),
                None => spawn(),
            }
        }

        pub(in crate::server) fn request(
            &self,
            path: &str,
            observation: &HttpObservation,
            io: &ConnectionIo,
        ) {
            let mut armed = self.request.lock().unwrap();
            if armed.as_ref().is_some_and(|probe| probe.path == path) {
                let probe = armed.take().unwrap();
                if let Some(write) = probe.write {
                    *io.write_hook.0.lock().unwrap() = Some(write);
                    #[cfg(unix)]
                    if let Some(socket) = self.paused_response_socket.lock().unwrap().take() {
                        let _ = socket.send(io.probe().expect("paused response socket"));
                    }
                }
                let _ = probe.id.send(observation.request_id().unwrap().to_owned());
            }
        }

        pub(in crate::server) fn module_route(
            &self,
            id: &axum::http::HeaderValue,
            module: &ActiveModule,
            caller: &Caller,
        ) {
            self.module_routes.lock().unwrap().push((
                module.id.to_string(),
                id.to_str().expect("validated route ID").to_owned(),
                module.generation,
                caller.id.clone(),
            ));
        }

        pub(in crate::server) async fn health_handler(&self, is_health: bool) {
            if is_health {
                let probe = self.health_handler.lock().unwrap().take();
                if let Some((entered, release)) = probe {
                    let _ = entered.send(());
                    let _ = release.await;
                }
            }
        }

        pub(in crate::server) async fn before_response_receive(&self) {
            let resume = self.response_receive.lock().unwrap().take();
            if let Some((paused, resume)) = resume {
                let _ = paused.send(());
                let _ = resume.await;
            }
        }

        pub(in crate::server) fn finish_module_operation(
            &self,
            finish: impl FnOnce(&mut dyn FnMut(OperationFinish)),
        ) {
            let mut gate = self.module_operation_finish.lock().unwrap().take();
            let events = self.module_operation_events.lock().unwrap().take();
            let mut observed = Vec::new();
            let mut completed = None;
            finish(&mut |phase| {
                if let Some((admission, _)) = &events {
                    observed.push((phase, admission.request_business_count()));
                }
                if phase == OperationFinish::Revoking
                    && let Some((entered, release, finished)) = gate.take()
                {
                    let _ = entered.send(());
                    tokio::task::block_in_place(|| {
                        let _ = release.blocking_recv();
                    });
                    completed = Some(finished);
                }
            });
            if let Some((_, events)) = events {
                let _ = events.send(observed);
            }
            if let Some(finished) = completed {
                let _ = finished.send(());
            }
        }

        pub(in crate::server) fn callback_intake_stopped(&self) {
            if let Some(stopped) = self.callback_listener_stopped.lock().unwrap().take() {
                let _ = stopped.send(());
            }
        }

        #[cfg(unix)]
        pub(crate) fn pause_response_write(
            &self,
            path: &'static str,
            marker: &'static [u8],
        ) -> (oneshot::Receiver<Option<Vec<u8>>>, oneshot::Sender<()>) {
            let (reached, writing) = oneshot::channel();
            let (resume, release) = oneshot::channel();
            let (id, _) = oneshot::channel();
            let probe = RequestProbe {
                path,
                id,
                write: Some(WriteProbe {
                    trigger: WriteTrigger::Bytes(marker, None),
                    reached: Some(reached),
                    release: Some(release),
                }),
            };
            assert!(self.request.lock().unwrap().replace(probe).is_none());
            (writing, resume)
        }

        pub(in crate::server) fn stream_handoff(&self, handed_off: bool) {
            if handed_off {
                let probe = self.on_stream_handoff.lock().unwrap().take();
                if let Some(probe) = probe {
                    probe();
                }
            }
        }

        pub(in crate::server) fn close_stream<T>(&self, stream: Option<T>) {
            if let Some(stream) = stream {
                drop(stream);
                let probe = self.on_stream_close.lock().unwrap().take();
                if let Some(probe) = probe {
                    probe();
                }
            }
        }

        pub(in crate::server) fn publish_output<T>(
            &self,
            write: Option<&WriteHook>,
            publish: impl FnOnce() -> T,
        ) -> T {
            let queued = write.and_then(|write| {
                write.pause_for(|trigger| matches!(trigger, WriteTrigger::Output))
            });
            let result = publish();
            let probe = self.output_queued.lock().unwrap().take();
            if let Some(probe) = probe {
                probe();
            }
            if let Some(queued) = queued {
                let _ = queued.send(None);
            }
            result
        }

        pub(crate) fn lock_callback_delegations<'a, T>(
            &self,
            delegations: &'a Mutex<T>,
        ) -> LockResult<MutexGuard<'a, T>> {
            let probe = self.callback_lock_contended.lock().unwrap().take();
            if let Some(probe) = probe {
                match delegations.try_lock() {
                    Err(TryLockError::WouldBlock) => {
                        let _ = probe.send(true);
                    }
                    result => {
                        let _ = probe.send(false);
                        return result.map_err(|error| match error {
                            TryLockError::Poisoned(error) => error,
                            TryLockError::WouldBlock => unreachable!(),
                        });
                    }
                }
            }
            delegations.lock()
        }
    }

    #[derive(Clone, Default)]
    pub(in crate::server) struct WriteHook(Arc<Mutex<Option<WriteProbe>>>);

    impl WriteHook {
        pub(in crate::server) fn publish_frame(
            &self,
            bytes: Bytes,
            publish: impl FnOnce(Bytes) -> io::Result<()>,
        ) -> io::Result<()> {
            let queued = self.pause_for(
                |trigger| matches!(trigger, WriteTrigger::Frame(matches) if matches(&bytes)),
            );
            let observed = queued.as_ref().map(|_| bytes.to_vec());
            publish(bytes)?;
            if let Some(queued) = queued {
                let _ = queued.send(observed);
            }
            Ok(())
        }

        fn pause_for(
            &self,
            matches: impl FnOnce(&WriteTrigger) -> bool,
        ) -> Option<oneshot::Sender<Option<Vec<u8>>>> {
            let mut armed = self.0.lock().unwrap();
            let probe = armed.as_mut()?;
            if matches(&probe.trigger) {
                return probe.reached.take();
            }
            None
        }

        pub(in crate::server) fn write(
            &self,
            cx: &mut Context<'_>,
            buf: &[u8],
            write: impl FnOnce(&mut Context<'_>) -> Poll<io::Result<usize>>,
        ) -> Poll<io::Result<usize>> {
            let mut armed = self.0.lock().unwrap();
            if let Some(probe) = armed.as_mut()
                && (probe.reached.is_none()
                    || match &probe.trigger {
                        WriteTrigger::Bytes(marker, _) => {
                            buf.windows(marker.len()).any(|bytes| bytes == *marker)
                        }
                        WriteTrigger::Output | WriteTrigger::Frame(_) => false,
                    })
            {
                if let Some(reached) = probe.reached.take() {
                    let _ = reached.send(None);
                }
                if let Some(release) = &mut probe.release {
                    let _ = ready!(Pin::new(release).poll(cx));
                    probe.release = None;
                }
                if let WriteTrigger::Bytes(_, Some(delivery)) = &probe.trigger {
                    if delivery.confirm_sse_flush {
                        drop(armed);
                        return write(cx);
                    }
                    let result = ready!(write(cx));
                    if result.is_err() || result.as_ref().is_ok_and(|written| *written == buf.len())
                    {
                        if let WriteTrigger::Bytes(_, written) = &mut probe.trigger
                            && result.is_ok()
                            && let Some(delivery) = written.take()
                        {
                            (delivery.delivered)();
                        }
                        armed.take();
                    }
                    return Poll::Ready(result);
                }
                armed.take();
            }
            drop(armed);
            write(cx)
        }

        pub(in crate::server) fn frame_flushed(&self) {
            let mut armed = self.0.lock().unwrap();
            if armed.as_ref().is_some_and(|probe| {
                matches!(&probe.trigger, WriteTrigger::Bytes(_, Some(delivery)) if delivery.confirm_sse_flush)
                    && probe.reached.is_none()
                    && probe.release.is_none()
            }) && let Some(WriteProbe {
                trigger: WriteTrigger::Bytes(_, Some(delivery)),
                ..
            }) = armed.take()
            {
                drop(armed);
                (delivery.delivered)();
            }
        }

        pub(in crate::server) fn cancel(&self) {
            self.0.lock().unwrap().take();
        }
    }

    thread_local! {
        pub(crate) static RECOVERY_ACCEPT_FAILURE: std::cell::Cell<Option<io::ErrorKind>> =
            const { std::cell::Cell::new(None) };
    }
}
