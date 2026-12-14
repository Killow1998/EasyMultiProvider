use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const CATALOG_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const CATALOG_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

const BASE_RETRY: Duration = Duration::from_secs(30);
const MAX_RETRY: Duration = Duration::from_secs(10 * 60);
const AUTH_RETRY: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(super) struct CatalogRefreshState {
    queue: Mutex<QueueState>,
    wake: Condvar,
    poll_gate: Mutex<()>,
    publication: Mutex<()>,
}

#[derive(Clone, Copy)]
pub(super) struct CatalogTicket(u64);

/// The publication or queue lock was poisoned; nothing was published.
#[derive(Debug)]
pub(super) struct SlotPoisoned;

pub(super) struct PublicationSlot<'a> {
    state: &'a CatalogRefreshState,
    ticket: CatalogTicket,
    _guard: MutexGuard<'a, ()>,
}

impl PublicationSlot<'_> {
    pub(super) fn succeeded(self, expires_at: Option<i64>) {
        if let Ok(mut queue) = self.state.queue.lock() {
            queue.publication_done = self.ticket.0;
            queue.catalog_expires_at = expires_at;
            self.state.wake.notify_one();
        }
    }
}

pub(super) enum Work {
    Refresh(bool),
    Publish,
}

#[derive(Default)]
struct QueueState {
    pending: bool,
    force: bool,
    running: bool,
    /// Bumped after every source change that the generated catalog must pick up.
    publication_requested: u64,
    /// Highest request number whose publication reached disk.
    publication_done: u64,
    catalog_expires_at: Option<i64>,
    account_generations: BTreeMap<String, u64>,
    polls: BTreeMap<String, PollState>,
}

#[derive(Default)]
struct PollState {
    fingerprint: String,
    generation: u64,
    expires_at: Option<Instant>,
    retry_after: Option<Instant>,
    failures: u32,
}

impl CatalogRefreshState {
    pub(super) fn request(&self, force: bool) {
        if let Ok(mut queue) = self.queue.lock() {
            if !queue.running || !force {
                queue.pending = true;
                if !queue.running {
                    queue.force |= force;
                }
            }
            self.wake.notify_one();
        }
    }

    pub(super) fn account_changed(&self, id: &str) {
        if let Ok(mut queue) = self.queue.lock() {
            let generation = queue.account_generations.entry(id.to_owned()).or_default();
            *generation = generation.wrapping_add(1);
            queue.polls.remove(id);
            queue.publication_requested += 1;
            queue.pending = true;
            self.wake.notify_one();
        }
    }

    pub(super) fn account_generation(&self, id: &str) -> u64 {
        self.queue
            .lock()
            .ok()
            .and_then(|queue| queue.account_generations.get(id).copied())
            .unwrap_or_default()
    }

    pub(super) fn poll_gate(&self) -> Option<MutexGuard<'_, ()>> {
        self.poll_gate.lock().ok()
    }

    pub(super) fn wait_for_work(
        &self,
        stopping: impl Fn() -> bool,
        before_wait: impl Fn(),
        now: impl Fn() -> f64,
    ) -> Option<Work> {
        let mut queue = self.queue.lock().ok()?;
        loop {
            if stopping() {
                return None;
            }
            let wait = queue.catalog_expires_at.map(|expiry| expiry as f64 - now());
            if wait.is_some_and(|wait| wait <= 0.0) {
                queue.catalog_expires_at = None;
                queue.publication_requested += 1;
                queue.running = true;
                return Some(Work::Publish);
            }
            if queue.pending {
                let force = queue.force;
                queue.pending = false;
                queue.force = false;
                queue.running = true;
                return Some(Work::Refresh(force));
            }
            before_wait();
            let interval = wait.map_or(CATALOG_RECONCILE_INTERVAL, |wait| {
                Duration::from_secs_f64(wait.min(CATALOG_RECONCILE_INTERVAL.as_secs_f64()))
            });
            let (next, timeout) = self.wake.wait_timeout(queue, interval).ok()?;
            queue = next;
            if timeout.timed_out() && interval == CATALOG_RECONCILE_INTERVAL {
                queue.running = true;
                return Some(Work::Refresh(false));
            }
        }
    }

    pub(super) fn finish_pass(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.running = false;
            self.wake.notify_all();
        }
    }

    pub(super) fn stop(&self) {
        if let Ok(_queue) = self.queue.lock() {
            self.wake.notify_all();
        }
    }

    /// Call after the source change is on disk, so any publication that starts
    /// later reads it.
    pub(super) fn mark_catalog_publication_pending(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.publication_requested += 1;
        }
    }

    pub(super) fn catalog_publication_pending(&self) -> bool {
        self.queue
            .lock()
            .is_ok_and(|queue| queue.publication_requested > queue.publication_done)
    }

    /// Start a publication before reading any source. The ticket covers every
    /// change marked so far; failing to finish leaves the publication pending.
    pub(super) fn begin_catalog_publication(&self) -> Option<CatalogTicket> {
        let mut queue = self.queue.lock().ok()?;
        queue.publication_requested += 1;
        Some(CatalogTicket(queue.publication_requested))
    }

    /// Serializes the compare-and-write of the generated catalog. Returns
    /// `Ok(None)` only when a publication with a newer ticket already reached
    /// disk, so this one must not overwrite it; a poisoned lock is `Err`.
    pub(super) fn publication_slot(
        &self,
        ticket: CatalogTicket,
    ) -> Result<Option<PublicationSlot<'_>>, SlotPoisoned> {
        let guard = self.publication.lock().map_err(|_| SlotPoisoned)?;
        let done = self
            .queue
            .lock()
            .map_err(|_| SlotPoisoned)?
            .publication_done;
        Ok((done < ticket.0).then_some(PublicationSlot {
            state: self,
            ticket,
            _guard: guard,
        }))
    }

    pub(super) fn due(
        &self,
        id: &str,
        fingerprint: &str,
        generation: u64,
        force: bool,
        now: Instant,
    ) -> bool {
        let Ok(mut queue) = self.queue.lock() else {
            return false;
        };
        let poll = queue.polls.entry(id.to_owned()).or_default();
        if poll.fingerprint != fingerprint || poll.generation != generation {
            *poll = PollState {
                fingerprint: fingerprint.to_owned(),
                generation,
                expires_at: Some(now),
                ..PollState::default()
            };
        }
        if !force && poll.retry_after.is_some_and(|retry| now < retry) {
            return false;
        }
        force || poll.expires_at.is_none_or(|expires| now >= expires)
    }

    pub(super) fn completed(&self, id: &str, success: bool, unauthorized: bool, now: Instant) {
        if let Ok(mut queue) = self.queue.lock() {
            let Some(poll) = queue.polls.get_mut(id) else {
                return;
            };
            if success {
                poll.failures = 0;
                poll.retry_after = None;
                poll.expires_at = Some(now + CATALOG_MAX_AGE);
            } else {
                poll.failures = poll.failures.saturating_add(1);
                let delay = if unauthorized {
                    AUTH_RETRY
                } else {
                    let factor = 1_u32 << poll.failures.saturating_sub(1).min(20);
                    BASE_RETRY.saturating_mul(factor).min(MAX_RETRY)
                };
                poll.retry_after = Some(now + delay);
            }
            self.wake.notify_all();
        }
    }

    pub(super) fn mark_fresh(&self, id: &str, fingerprint: &str, generation: u64, now: Instant) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.polls.insert(
                id.to_owned(),
                PollState {
                    fingerprint: fingerprint.to_owned(),
                    generation,
                    expires_at: Some(now + CATALOG_MAX_AGE),
                    retry_after: None,
                    failures: 0,
                },
            );
            self.wake.notify_all();
        }
    }

    pub(super) fn retain_sources(&self, present: &std::collections::BTreeSet<String>) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.polls.retain(|id, _| present.contains(id));
        }
    }
}

impl super::CatalogState {
    pub(crate) fn recheck_subscription(&self, id: &str) {
        if let Ok(mut queue) = self.refresh.queue.lock() {
            if let Some(poll) = queue.polls.get_mut(id) {
                poll.expires_at = None;
            }
            queue.pending = true;
            self.refresh.wake.notify_one();
        }
    }
}

#[cfg(test)]
mod tests;
