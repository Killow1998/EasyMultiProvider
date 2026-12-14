use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct RouteKey {
    pub(crate) provider: String,
    pub(crate) endpoint: String,
    pub(crate) proxy: Option<String>,
    pub(crate) identity: BTreeMap<String, String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fallback {
    Http,
    FullHistory,
}

#[derive(Default)]
pub(crate) struct NativeConnections {
    cooldowns: Mutex<BTreeMap<RouteKey, (Instant, Fallback)>>,
}

impl NativeConnections {
    pub(crate) fn fallback(&self, route: &RouteKey) -> Option<Fallback> {
        let mut cooldowns = self.cooldowns.lock().expect("native connection cooldowns");
        let now = Instant::now();
        cooldowns.retain(|_, (deadline, _)| *deadline > now);
        cooldowns.get(route).map(|(_, mode)| *mode)
    }

    pub(crate) fn defer(&self, route: RouteKey, mode: Fallback) {
        let mut cooldowns = self.cooldowns.lock().expect("native connection cooldowns");
        if cooldowns.len() >= 32 {
            let oldest = cooldowns
                .iter()
                .min_by_key(|(_, (deadline, _))| *deadline)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                cooldowns.remove(&oldest);
            }
        }
        cooldowns.insert(route, (Instant::now() + Duration::from_secs(30), mode));
    }
}
