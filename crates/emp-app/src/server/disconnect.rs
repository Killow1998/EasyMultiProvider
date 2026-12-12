use crate::modules::callbacks::CallbackCancel;
use polling::{Event, Events, Poller};
use std::future::Future;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

const SPURIOUS_READINESS_PEEK_TIMEOUT: Duration = Duration::from_millis(50);
const UNREAD_DOWNSTREAM_BACKOFF: Duration = Duration::from_millis(10);

/// A registered clone never reads downstream bytes. It is deregistered and its
/// shared socket timeout restored before the clone is closed.
struct Probe {
    stream: TcpStream,
    poller: Arc<Poller>,
    previous_timeout: Option<Duration>,
}

impl Probe {
    fn new(stream: &TcpStream, poller: Arc<Poller>) -> std::io::Result<Self> {
        let stream = stream.try_clone()?;
        let previous_timeout = stream.read_timeout()?;
        // SAFETY: Probe owns the stream and deregisters it in Drop before closing it.
        unsafe {
            poller.add(&stream, Event::readable(0))?;
        }
        let probe = Self {
            stream,
            poller,
            previous_timeout,
        };
        probe
            .stream
            .set_read_timeout(Some(SPURIOUS_READINESS_PEEK_TIMEOUT))?;
        Ok(probe)
    }

    fn wait_for_disconnect(&self, stop: &AtomicBool) -> std::io::Result<bool> {
        let mut events = Events::with_capacity(std::num::NonZeroUsize::new(1).unwrap());
        let mut byte = [0_u8; 1];
        while !stop.load(Ordering::Acquire) {
            events.clear();
            match self.poller.wait(&mut events, None) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => {
                    result?;
                }
            }
            if stop.load(Ordering::Acquire) {
                return Ok(false);
            }
            if !events.iter().any(|event| event.readable) {
                continue;
            }
            match self.stream.peek(&mut byte) {
                Ok(0) => return Ok(true),
                Ok(_) => thread::park_timeout(UNREAD_DOWNSTREAM_BACKOFF),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
            if !stop.load(Ordering::Acquire) {
                self.poller.modify(&self.stream, Event::readable(0))?;
            }
        }
        Ok(false)
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = self.poller.delete(&self.stream);
        let _ = self.stream.set_read_timeout(self.previous_timeout);
    }
}

pub(crate) struct DisconnectMonitor {
    disconnected: tokio::sync::oneshot::Receiver<DisconnectReason>,
    cancelled: Arc<AtomicBool>,
    pending: Option<(Probe, tokio::sync::oneshot::Sender<DisconnectReason>)>,
    stop: Arc<AtomicBool>,
    worker: Option<(JoinHandle<()>, Arc<Poller>)>,
    interrupted: Option<Arc<AtomicBool>>,
    reason: Option<DisconnectReason>,
    generation: Option<tokio::sync::watch::Receiver<bool>>,
}

pub(crate) enum DisconnectReason {
    Client,
    Draining,
    Interrupted,
    Generation,
}

pub(crate) enum DisconnectRace<T> {
    Ready(T),
    Disconnected,
}

impl DisconnectMonitor {
    /// A WebSocket turn already owns its framed reader. Reuse the cancellation
    /// race without peeking or starting a competing socket reader.
    pub(crate) fn from_signal(
        disconnected: tokio::sync::oneshot::Receiver<DisconnectReason>,
        interrupted: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            disconnected,
            cancelled: Arc::new(AtomicBool::new(false)),
            pending: None,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            interrupted,
            reason: None,
            generation: None,
        }
    }
    pub(crate) fn is_disconnected(&self) -> bool {
        self.reason.is_some()
    }

    pub(crate) fn is_draining(&self) -> bool {
        matches!(self.reason, Some(DisconnectReason::Draining))
    }

    pub(crate) fn is_interrupted(&self) -> bool {
        self.interrupted
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }
    pub(crate) fn start(stream: &TcpStream) -> std::io::Result<Self> {
        let probe = Probe::new(stream, Arc::new(Poller::new()?))?;
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, disconnected) = tokio::sync::oneshot::channel();
        Ok(Self {
            disconnected,
            cancelled: Arc::new(AtomicBool::new(false)),
            pending: Some((probe, sender)),
            stop,
            worker: None,
            interrupted: None,
            reason: None,
            generation: None,
        })
    }

    fn start_worker_for_io(&mut self) {
        let Some((probe, sender)) = self.pending.take() else {
            return;
        };
        let worker_stop = Arc::clone(&self.stop);
        let cancelled = Arc::clone(&self.cancelled);
        let wake = Arc::clone(&probe.poller);
        let worker = thread::spawn(move || {
            if !matches!(probe.wait_for_disconnect(&worker_stop), Ok(false)) {
                cancelled.store(true, Ordering::Release);
                let _ = sender.send(DisconnectReason::Client);
            }
        });
        self.worker = Some((worker, wake));
    }

    pub(crate) fn cancellation(&mut self) -> Arc<AtomicBool> {
        self.start_worker_for_io();
        Arc::clone(&self.cancelled)
    }

    pub(crate) fn bind_generation(&mut self, generation: tokio::sync::watch::Receiver<bool>) {
        self.generation = Some(generation);
    }

    pub(crate) fn generation_disconnected(&self) -> bool {
        matches!(self.reason, Some(DisconnectReason::Generation))
    }

    pub(crate) fn watches_generation(&self) -> bool {
        self.generation.is_some()
    }

    pub(crate) async fn race<F: Future>(&mut self, future: F) -> DisconnectRace<F::Output> {
        if self.reason.is_some() {
            return DisconnectRace::Disconnected;
        }
        self.start_worker_for_io();
        tokio::select! {
            biased;
            reason = &mut self.disconnected => {
                self.reason = Some(reason.unwrap_or(DisconnectReason::Client));
                DisconnectRace::Disconnected
            }
            _ = async {
                if let Some(generation) = &mut self.generation {
                    let _ = generation.wait_for(|closed| *closed).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                self.reason = Some(DisconnectReason::Generation);
                DisconnectRace::Disconnected
            }
            result = future => DisconnectRace::Ready(result),
        }
    }
}

/// Await `future`, abandoning it as soon as the monitored peer disconnects.
pub(crate) fn raced<T, F>(
    runtime: &tokio::runtime::Runtime,
    monitor: Option<&mut DisconnectMonitor>,
    future: F,
) -> DisconnectRace<T>
where
    F: Future<Output = T>,
{
    runtime.block_on(async {
        match monitor {
            Some(monitor) => monitor.race(future).await,
            None => DisconnectRace::Ready(future.await),
        }
    })
}

impl Drop for DisconnectMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some((worker, wake)) = self.worker.take() {
            let _ = wake.notify();
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

pub(crate) enum UpstreamCancel<'a> {
    HttpPeer(DisconnectMonitor),
    WebSocketPeer(&'a mut DisconnectMonitor),
    Callback(CallbackCancel),
    Response(&'a mut tokio::sync::oneshot::Sender<axum::response::Response>),
}

impl UpstreamCancel<'_> {
    pub(crate) fn raced<F: Future>(
        runtime: &tokio::runtime::Runtime,
        cancel: Option<&mut Self>,
        future: F,
    ) -> DisconnectRace<F::Output> {
        runtime.block_on(Self::race(cancel, future))
    }

    pub(crate) async fn race<F: Future>(
        cancel: Option<&mut Self>,
        future: F,
    ) -> DisconnectRace<F::Output> {
        match cancel {
            Some(Self::HttpPeer(monitor)) => monitor.race(future).await,
            Some(Self::WebSocketPeer(monitor)) => monitor.race(future).await,
            Some(Self::Response(closed)) => tokio::select! {
                biased;
                () = closed.closed() => DisconnectRace::Disconnected,
                result = future => DisconnectRace::Ready(result),
            },
            Some(Self::Callback(cancel)) => tokio::select! {
                biased;
                () = cancel.cancelled() => DisconnectRace::Disconnected,
                result = future => if cancel.is_cancelled() {
                    DisconnectRace::Disconnected
                } else {
                    DisconnectRace::Ready(result)
                },
            },
            None => DisconnectRace::Ready(future.await),
        }
    }

    pub(crate) fn peer(&mut self) -> Option<&mut DisconnectMonitor> {
        match self {
            Self::HttpPeer(monitor) => Some(monitor),
            Self::WebSocketPeer(monitor) => Some(monitor),
            Self::Callback(_) | Self::Response(_) => None,
        }
    }

    pub(crate) fn callback(&self) -> Option<&CallbackCancel> {
        match self {
            Self::Callback(cancel) => Some(cancel),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct WebSocketDisconnect(Arc<tokio::net::TcpStream>);

impl WebSocketDisconnect {
    pub(super) fn new(socket: TcpStream) -> Option<Self> {
        tokio::net::TcpStream::from_std(socket)
            .ok()
            .map(|socket| Self(Arc::new(socket)))
    }

    pub(crate) async fn watch<T>(&self, work: impl FnOnce(&mut DisconnectMonitor) -> T) -> T {
        let (mut sender, receiver) = tokio::sync::oneshot::channel();
        let mut monitor = DisconnectMonitor::from_signal(receiver, None);
        let socket = Arc::clone(&self.0);
        let watcher = tokio::spawn(async move {
            let mut byte = [0];
            let disconnected = tokio::select! {
                _ = sender.closed() => return,
                result = socket.peek(&mut byte) => result.unwrap_or(0) == 0,
            };
            if disconnected {
                let _ = sender.send(DisconnectReason::Client);
            } else {
                let _ = sender.closed().await;
            }
        });
        let result = tokio::task::block_in_place(|| work(&mut monitor));
        drop(monitor);
        let _ = watcher.await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn connection() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (listener.accept().unwrap().0, peer)
    }

    #[test]
    fn unused_monitor_leaves_the_connection_usable() {
        let (mut stream, mut peer) = connection();
        let timeout = Some(Duration::from_secs(3));
        stream.set_read_timeout(timeout).unwrap();
        drop(DisconnectMonitor::start(&stream).unwrap());
        assert_eq!(stream.read_timeout().unwrap(), timeout);
        peer.write_all(b"request").unwrap();
        let mut bytes = [0; 7];
        stream.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"request");
    }

    #[test]
    fn dropping_an_active_monitor_preserves_unread_data_and_socket_settings() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for queued in [false, true] {
            let (mut stream, mut peer) = connection();
            let timeout = Some(Duration::from_secs(3));
            stream.set_read_timeout(timeout).unwrap();
            let mut monitor = DisconnectMonitor::start(&stream).unwrap();
            if queued {
                peer.write_all(b"next").unwrap();
            }
            assert!(matches!(
                runtime.block_on(monitor.race(async {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                })),
                DisconnectRace::Ready(())
            ));
            drop(monitor);
            assert_eq!(stream.read_timeout().unwrap(), timeout);
            if !queued {
                peer.write_all(b"next").unwrap();
            }
            let mut bytes = [0; 4];
            stream.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes, b"next");
        }
    }

    #[test]
    fn monitor_can_complete_work_then_detect_a_disconnect() {
        let (stream, peer) = connection();
        let mut monitor = DisconnectMonitor::start(&stream).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert!(matches!(
                monitor.race(async { 7 }).await,
                DisconnectRace::Ready(7)
            ));
            drop(peer);
            let outcome = tokio::time::timeout(
                Duration::from_secs(2),
                monitor.race(std::future::pending::<()>()),
            )
            .await
            .unwrap();
            assert!(matches!(outcome, DisconnectRace::Disconnected));
        });
    }
}
