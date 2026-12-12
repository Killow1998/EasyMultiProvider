use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, sync::Mutex};

const REVISIONS_PER_MODULE: usize = 8;

pub struct RejectedModules {
    path: PathBuf,
    records: Mutex<Records>,
}

#[derive(Default, Deserialize, Serialize)]
struct Records {
    #[serde(default)]
    modules: BTreeMap<String, Vec<RejectedRevision>>,
}

#[derive(Deserialize, Serialize)]
struct RejectedRevision {
    version: String,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl RejectedModules {
    pub fn open(path: PathBuf) -> Self {
        let records = emp_files::read_file_limited(&path, 64 * 1024)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            records: Mutex::new(records),
        }
    }

    pub fn contains(&self, id: &str, version: &str, digest: &str) -> bool {
        self.records
            .lock()
            .unwrap()
            .modules
            .get(id)
            .is_some_and(|revisions| {
                revisions
                    .iter()
                    .any(|item| item.version == version && item.digest == digest)
            })
    }

    pub fn record(&self, id: &str, version: &str, digest: &str, reason: &str) {
        eprintln!("EMP rejected module {id} {version} {digest}: {reason}");
        let mut records = self.records.lock().unwrap();
        let revisions = records.modules.entry(id.into()).or_default();
        revisions.retain(|item| item.version != version || item.digest != digest);
        revisions.push(RejectedRevision {
            version: version.into(),
            digest: digest.into(),
            reason: Some(reason.into()),
        });
        let excess = revisions.len().saturating_sub(REVISIONS_PER_MODULE);
        revisions.drain(..excess);
        let bytes = serde_json::to_vec(&*records).expect("module rejections serialize");
        if let Err(error) = emp_files::atomic_write_private_state(&self.path, &bytes) {
            eprintln!("EMP could not save rejected module {id} {version} {digest}: {error}");
        }
    }
}
