use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub(super) type Fingerprint = [u8; 32];

struct Entry {
    prefix: Fingerprint,
    units: Option<usize>,
    summary: Arc<str>,
}

#[derive(Default)]
pub struct SummaryCache {
    entries: Mutex<VecDeque<Entry>>,
}

pub(super) fn prefixes(
    scope: &[&str],
    safe_budget: u64,
    output_limit: u64,
    units: &[Vec<Value>],
) -> Vec<Fingerprint> {
    let mut hash = Sha256::new();
    hash.update(safe_budget.to_le_bytes());
    hash.update(output_limit.to_le_bytes());
    serde_json::to_writer(&mut hash, scope).expect("serialize history scope");
    units
        .iter()
        .map(|unit| {
            serde_json::to_writer(&mut hash, unit).expect("serialize visible history");
            hash.clone().finalize().into()
        })
        .collect()
}

impl SummaryCache {
    pub fn encode_checkpoints(&self) -> Vec<u8> {
        let entries = self.entries.lock().expect("history summaries");
        let checkpoints = entries
            .iter()
            .map(|entry| (entry.prefix, entry.units, entry.summary.as_ref()))
            .collect::<Vec<_>>();
        serde_json::to_vec(&checkpoints).expect("serialize history checkpoints")
    }

    pub fn from_checkpoints(bytes: &[u8]) -> Self {
        let cache = Self::default();
        if let Ok(entries) =
            serde_json::from_slice::<Vec<(Fingerprint, Option<usize>, String)>>(bytes)
        {
            for (prefix, count, summary) in entries {
                if count != Some(0) && !summary.is_empty() {
                    cache.insert(prefix, count, &summary);
                }
            }
        }
        cache
    }

    pub(super) fn longest_match(&self, prefixes: &[Fingerprint]) -> Option<(usize, Arc<str>)> {
        let entries = self.entries.lock().expect("history summaries");
        entries
            .iter()
            .filter_map(|entry| {
                let count = entry.units?;
                (prefixes.get(count - 1) == Some(&entry.prefix)).then_some((count, entry))
            })
            .max_by_key(|(count, _)| *count)
            .map(|(count, entry)| (count, Arc::clone(&entry.summary)))
    }

    pub(super) fn remove_batches(&self, keys: &[Fingerprint]) {
        self.entries
            .lock()
            .expect("history summaries")
            .retain(|entry| entry.units.is_some() || !keys.contains(&entry.prefix));
    }

    pub(super) fn batch(&self, key: Fingerprint) -> Option<Arc<str>> {
        let entries = self.entries.lock().expect("history summaries");
        entries
            .iter()
            .find(|entry| entry.prefix == key && entry.units.is_none())
            .map(|entry| Arc::clone(&entry.summary))
    }

    pub(super) fn insert(&self, prefix: Fingerprint, units: Option<usize>, summary: &str) {
        const MAX_ENTRIES: usize = 64 + super::summary::MAX_SUMMARY_REQUESTS;
        const MAX_BYTES: usize = 8 * 1024 * 1024;
        if summary.len() > MAX_BYTES {
            return;
        }
        let mut entries = self.entries.lock().expect("history summaries");
        if entries.iter().any(|entry| entry.prefix == prefix) {
            return;
        }
        let mut bytes = summary.len()
            + entries
                .iter()
                .map(|entry| entry.summary.len())
                .sum::<usize>();
        while entries.len() >= MAX_ENTRIES || bytes > MAX_BYTES {
            bytes -= entries.pop_front().expect("nonempty cache").summary.len();
        }
        entries.push_back(Entry {
            prefix,
            units,
            summary: summary.into(),
        });
    }
}
