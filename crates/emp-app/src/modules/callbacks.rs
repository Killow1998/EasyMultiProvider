use crate::{
    http::{auth::constant_time_eq, request::Request},
    server::connection::{ForwardCancellation, ForwardSignal},
    services::{
        connection_admission::BusinessToken,
        modules::aero::{CallLease, CallerDelegation},
        updates::RequestPermit,
    },
};
use std::{
    collections::BTreeMap,
    io,
    num::NonZeroU16,
    sync::{Arc, Mutex},
};
use tokio::sync::{Semaphore, watch};

pub struct CallbackHost {
    pub(crate) port: NonZeroU16,
    pub(crate) pending_heads: Arc<Semaphore>,
    generations: Arc<Mutex<Generations>>,
}

type Generations = BTreeMap<Arc<str>, Generation>;

struct Generation {
    disconnected: watch::Receiver<bool>,
    operations: BTreeMap<String, Operation>,
}

#[derive(Clone)]
pub(crate) struct GenerationCallbacks {
    generations: Arc<Mutex<Generations>>,
    bearer: Arc<str>,
}

struct Operation {
    identity: CallerDelegation,
    lease: CallLease,
    parent: ForwardSignal,
}

pub(crate) struct OperationRef {
    generation: GenerationCallbacks,
    pub(crate) key: String,
    parent: ForwardSignal,
    business: Option<BusinessToken>,
}

pub(crate) struct AdmittedOperation {
    pub(crate) business: BusinessToken,
    pub(crate) identity: CallerDelegation,
    pub(crate) work: Arc<RequestPermit>,
    pub(crate) cancellation: CallbackCancel,
}

#[derive(Clone)]
pub(crate) struct CallbackCancel {
    parent: ForwardSignal,
    generation: watch::Receiver<bool>,
    cutoff: watch::Receiver<()>,
}

impl CallbackCancel {
    pub(crate) async fn cancelled(&self) {
        let mut generation = self.generation.clone();
        let mut cutoff = self.cutoff.clone();
        tokio::select! {
            _ = self.parent.cancelled() => {},
            _ = generation.wait_for(|closed| *closed) => {},
            _ = cutoff.changed() => {},
        }
    }
}

impl CallbackHost {
    pub(crate) fn new(port: NonZeroU16) -> Self {
        Self {
            port,
            pending_heads: Arc::new(Semaphore::new(64)),
            generations: Arc::default(),
        }
    }

    pub(crate) fn register(
        &self,
        bearer: &str,
        disconnected: watch::Receiver<bool>,
    ) -> GenerationCallbacks {
        let bearer: Arc<str> = bearer.into();
        self.generations
            .lock()
            .expect("callback generations")
            .insert(
                bearer.clone(),
                Generation {
                    disconnected,
                    operations: BTreeMap::new(),
                },
            );
        GenerationCallbacks {
            generations: self.generations.clone(),
            bearer,
        }
    }

    pub(crate) fn admit(
        &self,
        request: Request<'_>,
        cutoff: watch::Receiver<()>,
        hooks: &crate::server::ServerHooks,
    ) -> Result<AdmittedOperation, u16> {
        let bearer = (request.header_count("Authorization") == 1)
            .then(|| request.header("Authorization"))
            .flatten()
            .and_then(|header| header.strip_prefix("Bearer "))
            .ok_or(401_u16)?;
        let generations = hooks
            .lock_callback_delegations(&self.generations)
            .expect("callback generations");
        let generation = generations
            .iter()
            .find_map(|(key, generation)| {
                constant_time_eq(key.as_bytes(), bearer.as_bytes()).then_some(generation)
            })
            .ok_or(401_u16)?;
        let operation = request
            .operation_reference()
            .and_then(|key| generation.operations.get(key))
            .filter(|operation| operation.parent.cause().is_none())
            .ok_or(403_u16)?;
        Ok(AdmittedOperation {
            business: operation.lease.connection.admit_callback(),
            identity: operation.identity.clone(),
            work: operation.lease.work.clone(),
            cancellation: CallbackCancel {
                parent: operation.parent.clone(),
                generation: generation.disconnected.clone(),
                cutoff,
            },
        })
    }
}

impl GenerationCallbacks {
    pub(crate) fn issue(
        &self,
        identity: CallerDelegation,
        lease: CallLease,
        parent: ForwardSignal,
        business: impl FnOnce() -> BusinessToken,
    ) -> io::Result<Option<OperationRef>> {
        let key = crate::util::random_hex(32).map_err(io::Error::other)?;
        let mut generations = self.generations.lock().expect("callback generations");
        let Some(generation) = generations.get_mut(&self.bearer) else {
            return Ok(None);
        };
        generation.operations.insert(
            key.clone(),
            Operation {
                identity,
                lease,
                parent: parent.clone(),
            },
        );
        Ok(Some(OperationRef {
            generation: self.clone(),
            key,
            parent,
            business: Some(business()),
        }))
    }

    pub(super) fn revoke(&self) {
        self.generations
            .lock()
            .expect("callback generations")
            .remove(&self.bearer);
    }
}

impl OperationRef {
    pub(crate) fn finish(&mut self, delivered: bool, before_revoke: impl FnOnce()) {
        let Some(business) = self.business.take() else {
            return;
        };
        let mut generations = self
            .generation
            .generations
            .lock()
            .expect("callback generations");
        if !delivered {
            self.parent.cancel(ForwardCancellation::Peer);
        }
        let removed = business.finish_with(|| {
            before_revoke();
            generations
                .get_mut(&self.generation.bearer)?
                .operations
                .remove(&self.key)
        });
        drop(generations);
        drop(removed);
    }
}

impl Drop for OperationRef {
    fn drop(&mut self) {
        self.finish(false, || {});
    }
}
