//! Last-good release metadata: local first, conditionally refreshed from its source.
use super::operations::RequestKind;
use super::*;
use crate::release::{limit_release_notes, normalize_current_version, parse_version};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

type Version = (u64, u64, u64);

#[derive(Clone, PartialEq, Deserialize, Serialize)]
pub(super) struct CachedRelease {
    source: String,
    etag: Option<String>,
    release: serde_json::Value,
    #[serde(default)]
    history: Vec<Value>,
    #[serde(default)]
    history_exhausted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    feed_coverage: Option<HistoryCoverage>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    history_pages: BTreeMap<String, CachedHistoryPage>,
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
struct HistoryCoverage {
    oldest: Option<Version>,
    exhausted: bool,
}

impl HistoryCoverage {
    fn reaches(self, current: Option<Version>) -> bool {
        self.exhausted || self.oldest.is_some_and(|oldest| Some(oldest) <= current)
    }
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
struct CachedHistoryPage {
    etag: String,
    coverage: HistoryCoverage,
}

fn stable_releases(releases: &[Value]) -> Vec<&Value> {
    let mut stable = releases
        .iter()
        .filter(|release| release["draft"] == false && release["prerelease"] == false)
        .filter_map(|release| Some((parse_version(release["tag_name"].as_str()?).ok()?, release)))
        .collect::<Vec<_>>();
    stable.sort_by_key(|(version, _)| std::cmp::Reverse(*version));
    stable.dedup_by_key(|(version, _)| *version);
    stable.into_iter().map(|(_, release)| release).collect()
}

fn notes(release: &Value) -> String {
    limit_release_notes(release["body"].as_str().unwrap_or_default())
}

fn history_notes(releases: &[&Value]) -> Vec<Value> {
    releases
        .iter()
        .map(|release| json!({"version":release["tag_name"], "body":notes(release)}))
        .collect()
}

fn note_version(note: &Value) -> Option<Version> {
    note["version"]
        .as_str()
        .and_then(|version| parse_version(version).ok())
}

impl CachedRelease {
    fn from_feed(endpoints: &UpdateEndpoints, etag: Option<String>, feed: Value) -> Result<Self> {
        let source = endpoints.release_api_url.clone();
        let Some(releases) = feed.as_array() else {
            if endpoints.github_latest() {
                parse_version(
                    feed["tag_name"]
                        .as_str()
                        .ok_or(UpdateError("invalid_release"))?,
                )?;
            }
            let history = history_notes(&[&feed]);
            let history_exhausted = !endpoints.github_latest();
            return Ok(Self {
                source,
                etag,
                feed_coverage: history_exhausted.then(|| HistoryCoverage {
                    oldest: note_version(&history[0]),
                    exhausted: true,
                }),
                history,
                release: feed,
                history_exhausted,
                history_pages: BTreeMap::new(),
            });
        };
        let stable = stable_releases(releases);
        let release = (*stable.first().ok_or(UpdateError("invalid_release"))?).clone();
        let history = history_notes(&stable);
        let history_exhausted = releases.len() < 100;
        Ok(Self {
            source,
            etag,
            release,
            feed_coverage: Some(HistoryCoverage {
                oldest: history.last().and_then(note_version),
                exhausted: history_exhausted,
            }),
            history,
            history_exhausted,
            history_pages: BTreeMap::new(),
        })
    }

    pub(super) fn history(&self, current: &str) -> Vec<Value> {
        let current = normalize_current_version(current).ok();
        let latest = self.version().and_then(|value| parse_version(&value).ok());
        let notes = self
            .history
            .iter()
            .filter(|note| {
                let version = note_version(note);
                version.is_some_and(|version| Some(version) > current && Some(version) <= latest)
            })
            .cloned()
            .collect::<Vec<_>>();
        if notes.is_empty() {
            vec![json!({"version":self.version(),"body":self.notes()})]
        } else {
            notes
        }
    }

    pub(super) fn history_complete(&self, current: &str) -> bool {
        let current = normalize_current_version(current).ok();
        self.history_exhausted
            || self
                .history
                .iter()
                .any(|note| note_version(note).is_some_and(|version| Some(version) <= current))
    }

    fn merge_history(&mut self, mut fresh: Vec<Value>) {
        self.history = history_notes(&[&self.release]);
        self.history.append(&mut fresh);
        self.history
            .sort_by_key(|note| std::cmp::Reverse(note_version(note)));
        self.history.dedup_by_key(|note| note_version(note));
    }

    fn update_history_page(
        &mut self,
        url: String,
        page: pages::ReleasePageContent,
        github_latest: bool,
    ) -> Option<HistoryCoverage> {
        let older: Vec<Value> = serde_json::from_slice(&page.bytes).ok()?;
        let mut history = history_notes(&stable_releases(&older));
        let coverage = HistoryCoverage {
            oldest: history.last().and_then(note_version),
            exhausted: !page.has_next && (github_latest || older.len() < 100),
        };
        let mut combined = self.clone();
        if let Some(etag) = page.etag {
            combined
                .history_pages
                .insert(url, CachedHistoryPage { etag, coverage });
        } else {
            combined.history_pages.remove(&url);
        }
        history.append(&mut combined.history);
        combined.merge_history(history);
        combined.history_exhausted |= coverage.exhausted;
        if serde_json::to_vec(&combined).ok()?.len() > MAX_RELEASE_BYTES {
            return None;
        }
        *self = combined;
        Some(coverage)
    }

    pub(super) fn notes(&self) -> String {
        notes(&self.release)
    }

    pub(super) fn version(&self) -> Option<String> {
        self.release
            .get("tag_name")
            .and_then(|tag| tag.as_str())
            .map(|tag| tag.trim_start_matches('v').to_owned())
    }
}

pub(super) fn load(
    diagnostic_path: Option<&Path>,
    endpoints: &UpdateEndpoints,
    current_version: &str,
) -> Option<CachedRelease> {
    let path = diagnostic_path?.with_file_name("update-release.json");
    let raw = emp_files::read_file_limited(&path, MAX_RELEASE_BYTES + 4096).ok()?;
    let mut cached: CachedRelease = serde_json::from_slice(&raw).ok()?;
    if cached.source
        == "https://api.github.com/repos/Killow1998/EasyMultiProvider/releases?per_page=100"
        && endpoints.release_api_url == crate::release::RELEASE_API_URL
    {
        cached.source = endpoints.release_api_url.clone();
        cached.etag = None;
    }
    if cached.source != endpoints.release_api_url
        || parse_version(&cached.version()?).ok()?
            < normalize_current_version(current_version).ok()?
    {
        return None;
    }
    let raw = serde_json::to_vec(&cached.release).ok()?;
    if raw.len() > MAX_RELEASE_BYTES {
        return None;
    }
    latest_asset(
        &raw,
        &current_asset_name().ok()?,
        current_version,
        endpoints,
    )
    .ok()?;
    Some(cached)
}

impl UpdateManager {
    fn store_release_cache(&self, cached: Option<CachedRelease>) {
        if let Some(path) = self
            .0
            .diagnostic_path
            .as_deref()
            .map(|path| path.with_file_name("update-release.json"))
        {
            if let Some(cached) = &cached {
                if let Ok(raw) = serde_json::to_vec(cached)
                    && raw.len() <= MAX_RELEASE_BYTES
                {
                    let _ = emp_files::atomic_write_private_state(&path, &raw);
                }
            } else {
                let _ = fs::remove_file(path);
            }
        }
        if let Ok(mut stored) = self.0.release_cache.lock() {
            *stored = cached;
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        self.retry_network(|| {
            self.stage("check_release");
            self.check_once()
        })
    }

    fn check_once(&self) -> Result<()> {
        let cached = self
            .0
            .release_cache
            .lock()
            .ok()
            .and_then(|value| value.clone());
        let response = self.get(
            &self.0.endpoints.release_api_url,
            "application/vnd.github+json",
            Duration::from_secs(20),
            "update_failed",
            RequestKind::Metadata(cached.as_ref().and_then(|value| value.etag.as_deref())),
        )?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return self.clear_release();
        }
        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            let previous = cached.ok_or(UpdateError("invalid_release"))?;
            let mut cached = previous.clone();
            self.revalidate_history(&mut cached);
            return self.apply_release(&cached, cached != previous);
        }
        if !response.status().is_success() {
            self.http_error(response.status().as_u16());
            return Err(UpdateError("check_failed"));
        }
        let etag = pages::etag(response.headers());
        self.stage("read_release");
        let mut raw = Vec::new();
        response
            .take((MAX_RELEASE_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .map_err(|error| {
                self.io_error("read_release", error);
                UpdateError("update_failed")
            })?;
        if raw.len() > MAX_RELEASE_BYTES {
            return Err(UpdateError("release_too_large"));
        }
        let release: Value =
            serde_json::from_slice(&raw).map_err(|_| UpdateError("update_failed"))?;
        if release.as_array().is_some_and(Vec::is_empty) {
            return self.clear_release();
        }
        let mut refreshed = CachedRelease::from_feed(&self.0.endpoints, etag, release)?;
        if let Some(previous) = &cached {
            refreshed.history_exhausted |=
                refreshed.version() == previous.version() && previous.history_exhausted;
            refreshed.history_pages.clone_from(&previous.history_pages);
            let mut history = std::mem::take(&mut refreshed.history);
            history.extend_from_slice(&previous.history);
            refreshed.merge_history(history);
        }
        self.revalidate_history(&mut refreshed);
        self.apply_release(&refreshed, cached.as_ref() != Some(&refreshed))
    }

    fn clear_release(&self) -> Result<()> {
        *self
            .0
            .asset
            .lock()
            .map_err(|_| UpdateError("update_failed"))? = None;
        self.store_release_cache(None);
        if let Ok(mut snapshot) = self.0.snapshot.lock() {
            snapshot.release_notes.clear();
            snapshot.release_history.clear();
            snapshot.release_history_complete = true;
        }
        self.set("no_release", "", None, 0);
        Ok(())
    }

    fn revalidate_history(&self, cached: &mut CachedRelease) {
        let current = normalize_current_version(&self.snapshot().current_version).ok();
        let latest = cached
            .version()
            .and_then(|version| parse_version(&version).ok());
        if current >= latest
            || cached
                .feed_coverage
                .is_some_and(|feed| feed.reaches(current))
        {
            return;
        }
        let endpoints = &self.0.endpoints;
        let github_latest = endpoints.github_latest();
        let first_page = if github_latest { 1 } else { 2 };
        let Ok(mut pages) = pages::ReleasePages::new(endpoints, first_page) else {
            return;
        };
        for _ in first_page..=5 {
            let Ok(Some(page)) = pages.read(self, Duration::from_secs(8), false, |url| {
                cached
                    .history_pages
                    .get(url)
                    .map(|entry| entry.etag.as_str())
            }) else {
                break;
            };
            let coverage = if let Some(content) = page.content {
                cached.update_history_page(page.url, content, github_latest)
            } else {
                cached
                    .history_pages
                    .get(&page.url)
                    .map(|entry| entry.coverage)
            };
            if coverage.is_none_or(|coverage| coverage.reaches(current)) {
                break;
            }
        }
    }

    fn apply_release(&self, cached: &CachedRelease, persist: bool) -> Result<()> {
        let raw =
            serde_json::to_vec(&cached.release).map_err(|_| UpdateError("invalid_release"))?;
        let snapshot = self.snapshot();
        let desired = current_asset_name()?;
        #[cfg(target_os = "linux")]
        let migration = snapshot.supported
            && self.system_install_manual(&installation_target(&self.0.executable)?.0)?;
        #[cfg(not(target_os = "linux"))]
        let migration = false;
        self.stage("parse_release");
        let asset = latest_asset(&raw, &desired, &snapshot.current_version, &self.0.endpoints)?;
        if persist {
            self.store_release_cache(Some(cached.clone()));
        }
        if let Ok(mut snapshot) = self.0.snapshot.lock() {
            snapshot.release_notes = cached.notes();
            snapshot.release_history = cached.history(&snapshot.current_version);
            snapshot.release_history_complete = cached.history_complete(&snapshot.current_version);
        }
        let state = if migration {
            "migration_required"
        } else if asset.is_some() {
            "available"
        } else {
            "current"
        };
        *self
            .0
            .asset
            .lock()
            .map_err(|_| UpdateError("update_failed"))? = asset;
        self.set_checked(state, cached.version(), migration);
        Ok(())
    }
}
