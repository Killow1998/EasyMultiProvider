use crate::{API, INTERNAL_ERROR, INVALID_PARAMS, rpc_error};
use axum::serve::IncomingStream;
use emp_mod_aero_api3::store::Store;
use emp_modules::{
    handshake::Initialize,
    peer::{CancellationToken, ResponseError},
};
use std::{
    convert::Infallible,
    future::ready,
    io,
    num::NonZeroU16,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{oneshot, watch},
    task::JoinHandle,
};
use tower::{ServiceExt, service_fn};

pub struct Runtime {
    endpoint: Mutex<Endpoint>,
    executor: tokio::runtime::Runtime,
}

#[derive(Default)]
enum Endpoint {
    #[default]
    Uninitialized,
    Bound {
        directory: PathBuf,
        activate: Option<oneshot::Sender<Store>>,
        stop: oneshot::Sender<()>,
        task: JoinHandle<io::Result<()>>,
        connections: watch::Receiver<usize>,
    },
    Closed,
}

impl Runtime {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            endpoint: Mutex::default(),
            executor: tokio::runtime::Runtime::new()?,
        })
    }

    pub fn initialize(
        &self,
        input: Initialize,
        cancelled: &CancellationToken,
    ) -> Result<NonZeroU16, ResponseError> {
        let mut endpoint = self.endpoint.lock().unwrap();
        let error = || rpc_error(INVALID_PARAMS, "Aero cannot initialize");
        if !matches!(*endpoint, Endpoint::Uninitialized) || cancelled.is_cancelled() {
            return Err(error());
        }
        if !API.accepts(input.host_api) {
            return Err(rpc_error(INVALID_PARAMS, "unsupported host API"));
        }
        let (listener, port) = self
            .executor
            .block_on(emp_transport::bind_loopback())
            .map_err(|_| rpc_error(INTERNAL_ERROR, "Aero could not bind data port"))?;
        if cancelled.is_cancelled() {
            return Err(error());
        }
        let (activate, activated) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        let (count, connections) = watch::channel(0);
        let directory = input.state_dir;
        let task = self.executor.spawn(async move {
            if let Ok(store) = activated.await {
                let app = crate::http::router(
                    store,
                    input.callback_port,
                    input.module_bearer,
                    input.core_bearer,
                );
                let active = count.clone();
                let connections = service_fn(move |_: IncomingStream<'_, _>| {
                    active.send_modify(|count| *count += 1);
                    let connection = Arc::new(Connection(active.clone()));
                    let app = app.clone();
                    ready(Ok::<_, Infallible>(service_fn(
                        move |mut request: axum::extract::Request| {
                            request.extensions_mut().insert(connection.clone());
                            app.clone().oneshot(request)
                        },
                    )))
                });
                axum::serve(listener, connections)
                    .with_graceful_shutdown(async {
                        let _ = stopped.await;
                    })
                    .await?;
                let _ = count.subscribe().wait_for(|active| *active == 0).await;
            }
            Ok(())
        });
        *endpoint = Endpoint::Bound {
            directory,
            activate: Some(activate),
            stop,
            task,
            connections,
        };
        Ok(port)
    }

    pub fn activate(
        &self,
        state_dir: Option<PathBuf>,
        cancelled: &CancellationToken,
    ) -> Result<(), ResponseError> {
        let mut endpoint = self.endpoint.lock().unwrap();
        let error = || rpc_error(INVALID_PARAMS, "Aero cannot activate");
        let Endpoint::Bound {
            directory,
            activate,
            ..
        } = &mut *endpoint
        else {
            return Err(error());
        };
        if activate.is_none() || cancelled.is_cancelled() {
            return Err(error());
        }
        let store = Store::check(state_dir.as_deref().unwrap_or(directory))
            .map_err(|error| rpc_error(error.activation_code(), "Aero state unavailable"))?;
        if cancelled.is_cancelled() {
            return Err(error());
        }
        activate
            .take()
            .ok_or_else(error)?
            .send(store)
            .map_err(|_| error())
    }

    pub fn drain(&self, timeout_ms: u64) -> bool {
        let mut connections = {
            let endpoint = self.endpoint.lock().unwrap();
            let Endpoint::Bound { connections, .. } = &*endpoint else {
                return true;
            };
            connections.clone()
        };
        self.executor.block_on(async {
            tokio::time::timeout(
                Duration::from_millis(timeout_ms),
                connections.wait_for(|active| *active == 0),
            )
            .await
            .is_ok_and(|result| result.is_ok())
        })
    }

    pub fn close(&self) -> io::Result<()> {
        let endpoint = std::mem::replace(&mut *self.endpoint.lock().unwrap(), Endpoint::Closed);
        if let Endpoint::Bound {
            activate,
            stop,
            task,
            ..
        } = endpoint
        {
            drop(activate);
            let _ = stop.send(());
            self.executor.block_on(task).map_err(io::Error::other)??;
        }
        Ok(())
    }
}

pub(crate) struct Connection(watch::Sender<usize>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.send_modify(|active| *active -= 1);
    }
}
