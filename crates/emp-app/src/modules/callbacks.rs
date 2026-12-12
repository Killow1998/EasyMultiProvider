use super::{
    registry::{Admission, GenerationLease},
    team::subscriptions::PublishSelection,
};
use crate::{
    app::ServerState,
    http::{auth::constant_time_eq, request::Request},
    modules::identity::{CallLease, CallerDelegation},
    server::connection::{ForwardCancellation, ForwardSignal},
    services::{connection_admission::BusinessToken, updates::RequestPermit},
};
use emp_modules::manifest::backend::BackendInput;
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
    admission: Arc<Admission>,
    pub(super) claude_cli: bool,
}

struct Operation {
    claude_cli: bool,
    identity: CallerDelegation,
    lease: CallLease,
    parent: ForwardSignal,
    team_publish: Option<PublishSelection>,
    history: Option<Arc<BackendInput>>,
    admission: Arc<GenerationLease>,
}

pub(crate) struct OperationRef {
    generation: GenerationCallbacks,
    pub(crate) key: String,
    parent: ForwardSignal,
    business: Option<BusinessToken>,
    admission: Option<Arc<GenerationLease>>,
}

pub(crate) struct AdmittedOperation {
    pub(crate) business: BusinessToken,
    pub(crate) identity: CallerDelegation,
    pub(crate) work: Arc<RequestPermit>,
    pub(crate) cancellation: CallbackCancel,
    pub(crate) history: Option<Arc<BackendInput>>,
}

#[derive(Clone)]
pub(crate) struct CallbackCancel {
    pub(crate) claude_cli: bool,
    parent: ForwardSignal,
    generation: watch::Receiver<bool>,
    cutoff: watch::Receiver<()>,
    _admission: Option<Arc<GenerationLease>>,
}

impl CallbackCancel {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.parent.cause().is_some() || self.retired()
    }

    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        self.generation.same_channel(&other.generation)
    }

    pub(crate) fn retired(&self) -> bool {
        *self.generation.borrow()
            || self.generation.has_changed().is_err()
            || self.cutoff.has_changed().unwrap_or(true)
    }

    pub(crate) async fn cancelled(&self) {
        let mut generation = self.generation.clone();
        let mut cutoff = self.cutoff.clone();
        while !self.is_cancelled() {
            tokio::select! {
                _ = self.parent.cancelled() => {},
                _ = generation.changed() => {},
                _ = cutoff.changed() => {},
            }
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

    pub(super) fn prepare(&self, bearer: &str, admission: Arc<Admission>) -> GenerationCallbacks {
        GenerationCallbacks {
            generations: self.generations.clone(),
            bearer: bearer.into(),
            admission,
            claude_cli: false,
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
        let history = if request.raw_path() == emp_modules::manifest::backend::MATERIALIZE {
            Some(operation.history.clone().ok_or(403_u16)?)
        } else {
            None
        };
        Ok(AdmittedOperation {
            history,
            business: operation.lease.connection.admit_callback(),
            identity: operation.identity.clone(),
            work: operation.lease.work.clone(),
            cancellation: CallbackCancel {
                claude_cli: operation.claude_cli,
                parent: operation.parent.clone(),
                generation: generation.disconnected.clone(),
                cutoff,
                _admission: Some(operation.admission.clone()),
            },
        })
    }
}

impl GenerationCallbacks {
    pub(super) fn register(&self, disconnected: watch::Receiver<bool>) {
        self.generations
            .lock()
            .expect("callback generations")
            .insert(
                self.bearer.clone(),
                Generation {
                    disconnected,
                    operations: BTreeMap::new(),
                },
            );
    }

    pub(crate) fn issue(
        &self,
        identity: CallerDelegation,
        lease: CallLease,
        parent: ForwardSignal,
        team_publish: Option<(&ServerState, Option<String>)>,
        history: Option<Arc<BackendInput>>,
        business: impl FnOnce() -> BusinessToken,
    ) -> io::Result<Option<OperationRef>> {
        let Some(admission) = self.admission.acquire() else {
            return Ok(None);
        };
        let team_publish = team_publish
            .map(|(state, account_ref)| PublishSelection::confirm(state, account_ref))
            .transpose()
            .map_err(|error| io::Error::other(error.1))?;
        let key = crate::util::random_hex(32).map_err(io::Error::other)?;
        let mut generations = self.generations.lock().expect("callback generations");
        let Some(generation) = generations.get_mut(&self.bearer) else {
            return Ok(None);
        };
        generation.operations.insert(
            key.clone(),
            Operation {
                claude_cli: self.claude_cli,
                identity,
                lease,
                parent: parent.clone(),
                team_publish,
                history,
                admission: admission.clone(),
            },
        );
        Ok(Some(OperationRef {
            generation: self.clone(),
            key,
            parent,
            business: Some(business()),
            admission: Some(admission),
        }))
    }

    pub(super) fn team_publish(&self, key: &str) -> Option<PublishSelection> {
        self.generations
            .lock()
            .expect("callback generations")
            .get(&self.bearer)
            .and_then(|generation| generation.operations.get(key))
            .filter(|operation| operation.parent.cause().is_none())
            .and_then(|operation| operation.team_publish.clone())
    }

    pub(super) fn revoke(&self) {
        self.generations
            .lock()
            .expect("callback generations")
            .remove(&self.bearer);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OperationFinish {
    Revoking,
    Revoked,
    Released,
}

impl OperationRef {
    pub(crate) fn parent_signal(&self) -> ForwardSignal {
        self.parent.clone()
    }

    pub(crate) fn finish_with(
        &mut self,
        delivered: bool,
        mut observe: impl FnMut(OperationFinish),
        publish: impl FnOnce(),
    ) {
        let Some(business) = self.business.take() else {
            publish();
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
        observe(OperationFinish::Revoking);
        let removed = generations
            .get_mut(&self.generation.bearer)
            .and_then(|generation| generation.operations.remove(&self.key));
        if removed.is_some() {
            observe(OperationFinish::Revoked);
        }
        business.finish_with(publish);
        observe(OperationFinish::Released);
        drop(generations);
        drop(removed);
        self.admission.take();
    }
}

impl Drop for OperationRef {
    fn drop(&mut self) {
        self.finish_with(false, |_| {}, || {});
    }
}

#[cfg(test)]
mod tests {
    use super::{CallbackCancel, ForwardCancellation, ForwardSignal, watch};
    use std::{future::poll_fn, pin::pin, task::Poll};
    use tokio::task::{consume_budget, coop::has_budget_remaining};

    fn callback_cancel() -> (CallbackCancel, watch::Sender<bool>, watch::Sender<()>) {
        let (generation_tx, generation) = watch::channel(false);
        let (cutoff_tx, cutoff) = watch::channel(());
        (
            CallbackCancel {
                claude_cli: false,
                parent: ForwardSignal::open(),
                generation,
                cutoff,
                _admission: None,
            },
            generation_tx,
            cutoff_tx,
        )
    }

    #[test]
    fn callback_stays_active_without_a_cancellation_signal() {
        let (cancellation, _generation_tx, _cutoff_tx) = callback_cancel();
        assert!(!cancellation.is_cancelled());
    }

    #[test]
    fn callback_detects_parent_cancellation() {
        let (cancellation, _generation_tx, _cutoff_tx) = callback_cancel();
        cancellation.parent.cancel(ForwardCancellation::Peer);
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn callback_detects_generation_disconnection() {
        let (cancellation, generation_tx, _cutoff_tx) = callback_cancel();
        generation_tx.send(true).unwrap();
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn callback_detects_closed_generation_channel() {
        let (cancellation, generation_tx, _cutoff_tx) = callback_cancel();
        drop(generation_tx);
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn callback_detects_cutoff_change() {
        let (cancellation, _generation_tx, cutoff_tx) = callback_cancel();
        cutoff_tx.send(()).unwrap();
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn callback_detects_closed_cutoff_channel() {
        let (cancellation, _generation_tx, cutoff_tx) = callback_cancel();
        drop(cutoff_tx);
        assert!(cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn callback_detects_parent_cancellation_without_cooperative_budget() {
        let (cancellation, _generation_tx, _cutoff_tx) = callback_cancel();
        cancellation.parent.cancel(ForwardCancellation::Peer);
        assert!(cancellation.is_cancelled());

        while has_budget_remaining() {
            consume_budget().await;
        }

        assert!(
            cancellation.is_cancelled(),
            "a cancelled parent must be detected with no cooperative budget"
        );
        let mut cancelled = pin!(cancellation.cancelled());
        let result = poll_fn(|cx| Poll::Ready(cancelled.as_mut().poll(cx))).await;
        assert!(result.is_ready());
    }
}
