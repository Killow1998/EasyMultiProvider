mod cpa;
pub(crate) use cpa::CpaTurn;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct RouteKey {
    pub(crate) provider: String,
    pub(crate) endpoint: String,
    pub(crate) proxy: Option<String>,
    pub(crate) identity: BTreeMap<String, String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TransportState {
    Connected,
    Interrupted,
    HttpFallback,
    HttpRequest,
}

struct Notice {
    provider: String,
    thread: String,
    state: FallbackNotice,
}

#[derive(PartialEq, Eq)]
enum FallbackNotice {
    AwaitingFallback,
    Pending,
    Delivered,
}

#[derive(Default)]
pub(crate) struct NativeConnections {
    pub(crate) cpa: cpa::Recovery,
    stateless: Mutex<BTreeMap<RouteKey, Instant>>,
    notices: Mutex<VecDeque<Notice>>,
}

impl NativeConnections {
    pub(crate) fn requires_full_history(&self, route: &RouteKey) -> bool {
        let mut stateless = self.stateless.lock().expect("continuation capabilities");
        let now = Instant::now();
        stateless.retain(|_, deadline| *deadline > now);
        stateless.contains_key(route)
    }

    pub(crate) fn unsupported_continuation(&self, route: RouteKey) {
        let mut stateless = self.stateless.lock().expect("continuation capabilities");
        if stateless.len() >= 32
            && let Some((oldest, _)) = stateless.iter().min_by_key(|(_, deadline)| *deadline)
        {
            let key = oldest.clone();
            stateless.remove(&key);
        }
        stateless.insert(route, Instant::now() + Duration::from_secs(30));
    }

    pub(crate) fn observe(&self, provider: &str, thread: Option<&str>, status: TransportState) {
        let Some(thread) = thread else {
            return;
        };
        let mut notices = self.notices.lock().expect("transport notices");
        let index = notices
            .iter()
            .position(|n| n.provider == provider && n.thread == thread);
        let state = match status {
            TransportState::Connected => {
                if let Some(index) = index {
                    notices.remove(index);
                }
                return;
            }
            TransportState::HttpRequest if index.is_none() => return,
            TransportState::HttpRequest | TransportState::HttpFallback => FallbackNotice::Pending,
            TransportState::Interrupted => FallbackNotice::AwaitingFallback,
        };
        if let Some(index) = index {
            if notices[index].state != FallbackNotice::AwaitingFallback
                || state == FallbackNotice::AwaitingFallback
            {
                return;
            }
            notices.remove(index);
        }
        if notices.len() == 32 {
            notices.pop_front();
        }
        notices.push_back(Notice {
            provider: provider.into(),
            thread: thread.into(),
            state,
        });
    }

    pub(crate) fn take_http_fallback_notice(&self) -> bool {
        let mut notices = self.notices.lock().expect("transport notices");
        let Some(next) = notices
            .iter_mut()
            .find(|n| n.state == FallbackNotice::Pending)
        else {
            return false;
        };
        next.state = FallbackNotice::Delivered;
        true
    }
}
