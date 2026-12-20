use super::*;
use crate::release::{
    Compatibility, CoreRelease, MODULE_COMPAT, ModuleCompatibility, ModuleDownload, ModuleOffer,
    ModuleQuery, ModuleRelease, Release, api3_asset, api3_channel, compatible_asset, module_assets,
    module_version, select_asset,
};
use crate::worker::{MAX_PLAN_BYTES, Plan, ProcessIdentity};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

pub(super) enum RequestKind<'a> {
    Metadata(Option<&'a str>),
    Package(u64),
}

enum Client<'a> {
    Blocking(reqwest::blocking::Client),
    Background(reqwest::Client, &'a ShutdownRace),
}

pub(crate) enum Response<'a> {
    Blocking(reqwest::blocking::Response),
    Background(reqwest::Response, &'a ShutdownRace, io::Cursor<Vec<u8>>),
}

impl Response<'_> {
    pub(crate) fn status(&self) -> reqwest::StatusCode {
        match self {
            Self::Blocking(response) => response.status(),
            Self::Background(response, ..) => response.status(),
        }
    }

    pub(crate) fn headers(&self) -> &reqwest::header::HeaderMap {
        match self {
            Self::Blocking(response) => response.headers(),
            Self::Background(response, ..) => response.headers(),
        }
    }
}

fn until_shutdown<T: Send>(
    stop: &ShutdownRace,
    operation: impl Future<Output = T> + Send,
) -> Option<T> {
    let mut result = None;
    stop(None, pin!(async { result = Some(operation.await) }));
    result
}

impl Read for Response<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Blocking(response) => response.read(buffer),
            Self::Background(response, stop, remainder) => {
                let count = remainder.read(buffer)?;
                if count > 0 || buffer.is_empty() {
                    return Ok(count);
                }
                loop {
                    let chunk = until_shutdown(*stop, response.chunk())
                        .ok_or_else(|| io::Error::from(io::ErrorKind::ConnectionAborted))?
                        .map_err(io::Error::other)?;
                    let Some(chunk) = chunk else { return Ok(0) };
                    if !chunk.is_empty() {
                        let count = buffer.len().min(chunk.len());
                        buffer[..count].copy_from_slice(&chunk[..count]);
                        remainder.get_mut().clear();
                        remainder.get_mut().extend_from_slice(&chunk[count..]);
                        remainder.set_position(0);
                        return Ok(count);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ReleaseRead {
    CorePreflight,
    ModuleManifest,
}

impl UpdateManager {
    pub fn migration_release<T: DeserializeOwned>(
        &self,
        id: &'static str,
        minimum_version: Option<String>,
        compatible: impl Fn(&ModuleCompatibility<T>) -> bool,
    ) -> std::result::Result<Option<ModuleRelease>, String> {
        let query = ModuleQuery {
            id,
            api3_version: minimum_version,
            legacy_version: None,
            repair_api3: false,
        };
        Ok(self
            .official_module_releases(&[query], None, false, compatible)
            .map_err(|error| error.to_string())?
            .pop()
            .flatten()
            .map(|offer| offer.release))
    }

    pub fn select_module<T: DeserializeOwned>(
        &self,
        query: &ModuleQuery,
        action: ModuleDownload<'_>,
        compatible: impl Fn(&ModuleCompatibility<T>) -> bool,
    ) -> Result<ModuleRelease> {
        let (updates_only, revision) = match action {
            ModuleDownload::Install => (false, None),
            ModuleDownload::Update(revision) => (true, revision),
        };
        let offer = self
            .official_module_releases(
                std::slice::from_ref(query),
                revision,
                updates_only,
                compatible,
            )?
            .pop()
            .flatten();
        if let Some(expected) = revision
            && offer
                .as_ref()
                .is_none_or(|offer| offer.release.revision() != expected)
        {
            return Err(UpdateError("module_update_changed"));
        }
        match (offer, action) {
            (Some(offer), _) => Ok(offer.release),
            (None, ModuleDownload::Install) => Err(UpdateError("incompatible_module")),
            (None, ModuleDownload::Update(_)) => Err(UpdateError("package_missing")),
        }
    }

    pub fn official_module_releases<T: DeserializeOwned>(
        &self,
        queries: &[ModuleQuery],
        revision: Option<&str>,
        updates_only: bool,
        compatible: impl Fn(&ModuleCompatibility<T>) -> bool,
    ) -> Result<Vec<Option<ModuleOffer>>> {
        use std::env::consts::{ARCH, OS};
        let mut offers: Vec<_> = queries.iter().map(|_| None).collect();
        let targets: Vec<_> = queries
            .iter()
            .enumerate()
            .filter(|(_, query)| {
                !updates_only || query.api3_version.is_some() || query.legacy_version.is_some()
            })
            .map(|(index, query)| {
                (
                    index,
                    api3_channel(query.id),
                    api3_asset(query.id, OS, ARCH),
                )
            })
            .filter(|(_, channel, _)| revision.is_none_or(|revision| revision.starts_with(channel)))
            .collect();
        if targets.is_empty() {
            return Ok(offers);
        }
        let channels: Vec<_> = targets
            .iter()
            .map(|(_, channel, name)| (channel.as_str(), name.as_str()))
            .collect();
        let fetch = || {
            self.module_releases(
                &channels,
                revision,
                |index, version| {
                    let query = &queries[targets[index].0];
                    let installed = query.api3_version.as_deref().and_then(module_version);
                    let rank = module_version(version).cmp(&installed);
                    if !updates_only || query.repair_api3 {
                        !rank.is_lt()
                    } else {
                        rank.is_gt()
                    }
                },
                |index, asset| {
                    queries[targets[index].0].id == asset.id
                        && asset.os == OS
                        && asset.arch == ARCH
                        && compatible(asset)
                },
            )
        };
        let releases = if self.0.stop_background.is_some() {
            self.retry_network(fetch)?
        } else {
            fetch()?
        };
        for ((index, _, _), release) in targets.into_iter().zip(releases) {
            if let Some(release) = release {
                let query = &queries[index];
                let current = query
                    .api3_version
                    .as_ref()
                    .or(query.legacy_version.as_ref());
                offers[index] = Some(ModuleOffer {
                    current_version: current.cloned().unwrap_or_default(),
                    release,
                });
            }
        }
        Ok(offers)
    }

    fn module_releases<T: DeserializeOwned>(
        &self,
        targets: &[(&str, &str)],
        api3_revision: Option<&str>,
        eligible: impl Fn(usize, &str) -> bool,
        compatible: impl Fn(usize, &ModuleCompatibility<T>) -> bool,
    ) -> Result<Vec<Option<ModuleRelease>>> {
        let mut best: Vec<Option<ModuleRelease>> = targets.iter().map(|_| None).collect();
        if best.is_empty() {
            return Ok(best);
        }
        let mut url = Url::parse(&self.0.endpoints.release_api_url)
            .map_err(|_| UpdateError("invalid_download_url"))?;
        let query: Vec<_> = url
            .query_pairs()
            .into_owned()
            .filter(|(key, _)| key != "page")
            .collect();
        let mut page = 1;
        loop {
            if self.0.stop_background.is_some() {
                self.stage("check_release");
            }
            let response = self.get(
                url.as_str(),
                "application/vnd.github+json",
                Duration::from_secs(25),
                if self.0.stop_background.is_some() {
                    "check_failed"
                } else {
                    "check_release"
                },
                RequestKind::Metadata(None),
            )?;
            if response.status() == reqwest::StatusCode::NOT_FOUND && page == 1 {
                break;
            }
            if !response.status().is_success() {
                if self.0.stop_background.is_some() {
                    self.http_error(response.status().as_u16());
                }
                return Err(UpdateError("check_failed"));
            }
            let has_next = response
                .headers()
                .get(reqwest::header::LINK)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|links| {
                    links
                        .split(',')
                        .any(|link| link.trim_end().ends_with("; rel=\"next\""))
                });
            let mut raw = Vec::new();
            response
                .take(MAX_RELEASE_BYTES as u64 + 1)
                .read_to_end(&mut raw)
                .map_err(|error| {
                    if self.0.stop_background.is_some() {
                        self.io_error("read_release", error)
                    } else {
                        error.into()
                    }
                })?;
            if raw.len() > MAX_RELEASE_BYTES {
                return Err(UpdateError("invalid_release"));
            }
            module_assets(
                &raw,
                targets,
                &self.0.endpoints,
                &mut best,
                &eligible,
                |index, release, manifest| {
                    let Some(manifest) = manifest else {
                        return Ok(true);
                    };
                    if api3_revision
                        .and_then(|revision| {
                            revision.rsplit_once(':').map(|(tag, _)| (tag, revision))
                        })
                        .is_some_and(|(tag, revision)| {
                            release.asset.version == tag && release.revision() != revision
                        })
                    {
                        return Ok(true);
                    }
                    Ok(self
                        .compatibility_bytes(&manifest, ReleaseRead::ModuleManifest)?
                        .and_then(|bytes| compatible_asset(&bytes, release))
                        .is_some_and(|asset| compatible(index, &asset)))
                },
            )?;
            if !has_next {
                break;
            }
            page += 1;
            url.query_pairs_mut()
                .clear()
                .extend_pairs(&query)
                .append_pair("page", &page.to_string());
        }
        Ok(best)
    }

    fn compatibility_bytes(&self, asset: &Asset, read: ReleaseRead) -> Result<Option<Vec<u8>>> {
        if asset.size > MAX_RELEASE_BYTES as u64 {
            return Ok(None);
        }
        let Some(bytes) = self.release_bytes(
            &asset.url,
            "application/octet-stream",
            asset.size,
            true,
            read,
        )?
        else {
            return Ok(None);
        };
        Ok((bytes.len() as u64 == asset.size
            && format!("{:x}", Sha256::digest(&bytes)) == asset.digest)
            .then_some(bytes))
    }

    fn release_bytes(
        &self,
        url: &str,
        accept: &str,
        limit: u64,
        exact: bool,
        read: ReleaseRead,
    ) -> Result<Option<Vec<u8>>> {
        let preflight = matches!(read, ReleaseRead::CorePreflight);
        let diagnose = preflight || self.0.stop_background.is_some();
        let fetch = || {
            if diagnose {
                self.stage("check_release");
            }
            let response = self.get(
                url,
                accept,
                Duration::from_secs(25),
                "check_failed",
                RequestKind::Metadata(None),
            )?;
            let status = response.status();
            if !status.is_success() {
                if diagnose {
                    self.http_error(status.as_u16());
                }
                return if status == reqwest::StatusCode::NOT_FOUND {
                    Ok(None)
                } else {
                    Err(UpdateError("check_failed"))
                };
            }
            if diagnose {
                self.stage("read_release");
            }
            let mut raw = Vec::new();
            response
                .take(limit + 1)
                .read_to_end(&mut raw)
                .map_err(|error| match read {
                    ReleaseRead::CorePreflight => self.io_error("read_release", error),
                    ReleaseRead::ModuleManifest => {
                        if diagnose {
                            self.io_error("read_release", error);
                        }
                        UpdateError("check_failed")
                    }
                })?;
            if diagnose && exact && (raw.len() as u64) < limit {
                self.incomplete("read_release");
                return Err(UpdateError("check_failed"));
            }
            Ok(Some(raw))
        };
        if !preflight {
            return fetch();
        }
        self.retry_network(fetch)
    }

    pub fn module_preparation_error(&self, reason: &str) -> UpdateError {
        self.trace_stage("prepare_modules");
        if let Ok(mut diagnostic) = self.0.diagnostic.lock() {
            diagnostic.stage = "prepare_modules".into();
            diagnostic.reason = Some(reason.into());
        }
        UpdateError("module_update_failed")
    }

    /// Keeps the network stage and reason of a failed Core release read; only adds module IDs.
    pub fn core_release_error(&self, error: UpdateError, modules: &str) -> UpdateError {
        if !matches!(error.0, "check_failed" | "update_failed") {
            return self.module_preparation_error(&if modules.is_empty() {
                error.to_string()
            } else {
                format!("{modules}: {error}")
            });
        }
        if let Ok(mut diagnostic) = self.0.diagnostic.lock() {
            diagnostic.modules = (!modules.is_empty()).then(|| modules.into());
        }
        UpdateError("module_update_failed")
    }

    pub fn core_release(&self, version: &str) -> Result<CoreRelease> {
        let release = self.release_tag(version, ReleaseRead::CorePreflight)?;
        let asset = select_asset(&release, MODULE_COMPAT, &self.0.endpoints)?;
        let manifest = self
            .compatibility_bytes(&asset, ReleaseRead::CorePreflight)?
            .ok_or(UpdateError("invalid_release"))?;
        Ok(CoreRelease { release, manifest })
    }

    pub fn core_module<T, H, A>(
        &self,
        target: &CoreRelease,
        manifest: &Compatibility<T, H>,
        id: &str,
        compatible: impl Fn(&ModuleCompatibility<T>) -> bool,
        probe: impl FnOnce(ModuleRelease) -> std::result::Result<A, String>,
    ) -> std::result::Result<A, String> {
        use std::env::consts::{ARCH, OS};
        let mut records = manifest
            .assets
            .iter()
            .filter(|asset| asset.id == id && asset.os == OS && asset.arch == ARCH);
        let record = records.next().ok_or("package_missing")?;
        if records.next().is_some() || !compatible(record) {
            return Err("incompatible_module".into());
        }
        let asset = select_asset(
            &target.release,
            &api3_asset(id, OS, ARCH),
            &self.0.endpoints,
        )
        .map_err(|error| error.0)?;
        let release = ModuleRelease {
            asset,
            version: record.module_version.clone(),
            notes: String::new(),
        };
        if !record.matches(&release) {
            return Err("invalid_release".into());
        }
        probe(release)
    }

    pub fn download_module(
        &self,
        id: &'static str,
        release: &ModuleRelease,
        path: &Path,
    ) -> Result<()> {
        self.download(id, &release.asset, path)
    }

    fn download(&self, id: &'static str, asset: &Asset, path: &Path) -> Result<()> {
        let result = download_package(self, asset, path, |progress| {
            if let Ok(mut snapshot) = self.0.snapshot.lock() {
                if id == "core" {
                    snapshot.progress =
                        (progress.received_bytes * 100 / progress.total_bytes).min(99) as u8;
                }
                snapshot.downloads.insert(id, progress);
            }
        });
        if let Ok(mut snapshot) = self.0.snapshot.lock() {
            snapshot.downloads.remove(id);
        }
        result
    }

    fn release_tag(&self, version: &str, read: ReleaseRead) -> Result<Release> {
        let tag = format!("v{version}");
        let list = self
            .0
            .endpoints
            .release_api_url
            .split('?')
            .next()
            .unwrap_or_default();
        let release_url = format!("{list}/tags/{tag}");
        let bytes = self
            .release_bytes(
                &release_url,
                "application/vnd.github+json",
                MAX_RELEASE_BYTES as u64,
                false,
                read,
            )?
            .ok_or(UpdateError("package_missing"))?;
        if bytes.len() > MAX_RELEASE_BYTES {
            return Err(UpdateError("invalid_release"));
        }
        Release::exact(&bytes, &tag)
    }

    pub fn start(&self, operation: &str) -> Result<Snapshot> {
        if operation == "install" && self.startup_pending() {
            return Err(UpdateError("updating"));
        }
        let _transition = self
            .0
            .start_transition
            .lock()
            .map_err(|_| UpdateError("update_failed"))?;
        let current = self.snapshot();
        if matches!(
            current.state.as_str(),
            "checking" | "downloading" | "verifying" | "waiting" | "installing"
        ) {
            return Ok(current);
        }
        let check = match operation {
            "check" => {
                *self
                    .0
                    .asset
                    .lock()
                    .map_err(|_| UpdateError("update_failed"))? = None;
                self.set("checking", "", current.latest_version, 0);
                if let Ok(mut snapshot) = self.0.snapshot.lock() {
                    snapshot.manual_update.clear();
                }
                true
            }
            "install"
                if current.supported
                    && current.manual_update.is_empty()
                    && self
                        .0
                        .asset
                        .lock()
                        .map_err(|_| UpdateError("update_failed"))?
                        .is_some() =>
            {
                self.set("downloading", "", current.latest_version, 0);
                false
            }
            _ => return Err(UpdateError("update_unavailable")),
        };
        let manager = self.clone();
        if let Ok(mut snapshot) = self.0.snapshot.lock() {
            snapshot.retry_count = 0;
        }
        if let Err(error) = std::thread::Builder::new()
            .name("emp-update".to_owned())
            .spawn(move || {
                manager.trace_start(if check { "check" } else { "install" });
                manager.stage(if check {
                    "check_release"
                } else {
                    "prepare_install"
                });
                let result = if check {
                    manager.check()
                } else {
                    manager.install()
                };
                if let Err(error) = result {
                    manager.trace_finish("failed");
                    manager.failed(error);
                    let latest = manager.snapshot().latest_version;
                    manager.set("error", error.0, latest, 0);
                } else {
                    manager.trace_finish(if check { "completed" } else { "handed_off" });
                }
            })
        {
            self.io_error("start_update", error);
            self.failed(UpdateError("update_failed"));
            let latest = self.snapshot().latest_version;
            self.set("error", "update_failed", latest, 0);
            return Err(UpdateError("update_failed"));
        }
        Ok(self.snapshot())
    }

    pub(super) fn install(&self) -> Result<()> {
        let asset = self
            .0
            .asset
            .lock()
            .map_err(|_| UpdateError("update_failed"))?
            .clone()
            .ok_or(UpdateError("update_unavailable"))?;
        let (target, relative) = installation_target(&self.0.executable)?;
        #[cfg(target_os = "linux")]
        if self.system_install_manual(&target)? {
            return Err(UpdateError("system_install_manual"));
        }
        let parent = target
            .parent()
            .ok_or(UpdateError("unsupported_installation"))?;
        if !target.exists() {
            return Err(UpdateError("directory_not_writable"));
        }
        self.stage("create_staging");
        let job = create_job(parent, self)?;
        let result = self.install_job(&asset, &target, &relative, &job);
        if result.is_err() {
            let _ = fs::remove_dir_all(&job);
        }
        result
    }

    fn install_job(&self, asset: &Asset, target: &Path, relative: &str, job: &Path) -> Result<()> {
        let prepared = if let Some(prepare) = &self.0.prepare_modules {
            self.stage("prepare_modules");
            Some(prepare(self, &asset.version)?)
        } else {
            None
        };
        let package = job.join(&asset.name);
        self.download("core", asset, &package)?;
        self.set("verifying", "", Some(asset.version.clone()), 100);
        self.stage("extract_package");
        let candidate = extract_candidate(&package, job)?;
        let binary = if relative.is_empty() {
            candidate.clone()
        } else {
            candidate.join(relative)
        };
        self.stage("verify_version");
        probe_candidate_version(
            &binary,
            &asset.version,
            job,
            Duration::from_secs(30),
            Some(self),
            |_| {},
        )?;

        let worker = job.join(if cfg!(windows) {
            "worker.exe"
        } else {
            "worker"
        });
        self.stage("prepare_worker");
        fs::copy(&self.0.executable, &worker)
            .map_err(|error| self.io_error("prepare_worker", error))?;
        let pid = std::process::id();
        let birth = created(pid).ok_or(UpdateError("worker_failed"))?;
        let update_nonce = nonce()?;
        let plan = Plan {
            target: target.to_owned(),
            candidate,
            relative_binary: relative.into(),
            parents: vec![ProcessIdentity {
                pid,
                created: birth,
            }],
            args: self.0.restart_args.clone(),
            version: asset.version.clone(),
            nonce: update_nonce,
            modules_prepared: true,
            module_preparation: prepared
                .as_ref()
                .map(|prepared| prepared.plan.as_ref().clone()),
        };
        self.stage("write_plan");
        let plan = serde_json::to_vec(&plan).map_err(|_| UpdateError("update_failed"))?;
        if plan.len() > MAX_PLAN_BYTES {
            return Err(UpdateError("invalid_update_plan"));
        }
        emp_files::atomic_write_private_state(&job.join("plan.json"), &plan).map_err(|error| {
            if let Ok(mut diagnostic) = self.0.diagnostic.lock() {
                diagnostic.reason = Some(format!("{error:?}"));
            }
            UpdateError("update_failed")
        })?;

        self.set("waiting", "", Some(asset.version.clone()), 100);
        self.stage("drain_requests");
        (self.0.begin_handoff)()?;
        let mut handoff_guard = HandoffGuard {
            reopen: Arc::clone(&self.0.reopen_handoff),
            armed: true,
        };
        let start = || self.start_worker(&worker, job, &asset.version);
        match prepared {
            Some(prepared) => (prepared.handoff)(&start)?,
            None => start()?,
        }
        handoff_guard.armed = false;
        Ok(())
    }

    fn start_worker(&self, worker: &Path, job: &Path, version: &str) -> Result<()> {
        self.stage("start_worker");
        let mut worker_process = spawn(
            worker,
            &[
                "--emp-apply-update".to_owned(),
                job.join("plan.json").to_string_lossy().into_owned(),
            ],
            &[],
            false,
        )?;
        self.stage("wait_worker");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !job.join("worker-ready").is_file() {
            let status = worker_process
                .child
                .try_wait()
                .map_err(|error| self.io_error("wait_worker", error))?;
            if status.is_some() || Instant::now() >= deadline {
                if let Ok(mut diagnostic) = self.0.diagnostic.lock() {
                    diagnostic.exit_code = status.and_then(|status| status.code());
                    if status.is_none() {
                        diagnostic.reason = Some("timeout".into());
                    }
                }
                worker_process.stop();
                return Err(UpdateError("worker_failed"));
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "更新 worker 通过就绪文件报告状态，以固定间隔轮询"
            )]
            std::thread::sleep(Duration::from_millis(100));
        }
        self.set("installing", "", Some(version.to_owned()), 100);
        self.stage("shutdown_previous");
        if let Err(error) = (self.0.handoff)() {
            worker_process.stop();
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn open_package(&self, raw_url: &str, offset: u64) -> Result<Response<'_>> {
        self.get(
            raw_url,
            "application/octet-stream",
            Duration::from_secs(600),
            "update_failed",
            RequestKind::Package(offset),
        )
    }

    pub(super) fn get(
        &self,
        raw_url: &str,
        accept: &str,
        timeout: Duration,
        transport_error: &'static str,
        kind: RequestKind<'_>,
    ) -> Result<Response<'_>> {
        if self.background_stopped(Duration::ZERO) {
            return Err(UpdateError("module_migration_stopped"));
        }
        let mut url = Url::parse(raw_url).map_err(|_| UpdateError("invalid_download_url"))?;
        for redirect in 0..=MAX_REDIRECTS {
            self.validate_url(&url)?;
            let builder = self.client_builder(&url)?;
            let client = match self.0.stop_background.as_deref() {
                Some(stop) => builder
                    .build()
                    .map(|client| Client::Background(client, stop)),
                None => reqwest::blocking::ClientBuilder::from(builder)
                    .timeout(Duration::from_secs(600))
                    .build()
                    .map(Client::Blocking),
            }
            .map_err(|_| UpdateError("update_failed"))?;
            use reqwest::header::{
                ACCEPT, ACCEPT_ENCODING, HeaderMap, HeaderValue, IF_NONE_MATCH, RANGE,
            };
            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT, accept.parse().expect("static Accept header"));
            match kind {
                RequestKind::Package(offset) => {
                    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
                    if offset > 0 {
                        headers.insert(
                            RANGE,
                            format!("bytes={offset}-").parse().expect("byte range"),
                        );
                    }
                }
                RequestKind::Metadata(Some(etag))
                    if url.as_str() == raw_url && etag.len() <= 1024 =>
                {
                    if let Ok(value) = HeaderValue::from_str(etag) {
                        headers.insert(IF_NONE_MATCH, value);
                    }
                }
                RequestKind::Metadata(_) => {}
            }
            let response = match &client {
                Client::Blocking(client) => client
                    .get(url.clone())
                    .timeout(timeout)
                    .headers(headers)
                    .send()
                    .map(Response::Blocking),
                Client::Background(client, stop) => until_shutdown(*stop, async {
                    client
                        .get(url.clone())
                        .timeout(timeout)
                        .headers(headers)
                        .send()
                        .await
                })
                .ok_or(UpdateError("module_migration_stopped"))?
                .map(|response| Response::Background(response, *stop, io::Cursor::default())),
            }
            .map_err(|error| {
                self.transport_error(&error);
                UpdateError(transport_error)
            })?;
            if !response.status().is_redirection()
                || response.status() == reqwest::StatusCode::NOT_MODIFIED
            {
                return Ok(response);
            }
            if redirect == MAX_REDIRECTS {
                return Err(UpdateError("invalid_download_url"));
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or(UpdateError("invalid_download_url"))?;
            url = url
                .join(location)
                .map_err(|_| UpdateError("invalid_download_url"))?;
        }
        Err(UpdateError("invalid_download_url"))
    }

    fn validate_url(&self, url: &Url) -> Result<()> {
        if url.username() != "" || url.password().is_some() || url.fragment().is_some() {
            return Err(UpdateError("invalid_download_url"));
        }
        if url.scheme() == "https" {
            let allowed = matches!(
                url.host_str(),
                Some(
                    "api.github.com"
                        | "github.com"
                        | "release-assets.githubusercontent.com"
                        | "objects.githubusercontent.com"
                )
            );
            if allowed && url.port_or_known_default() == Some(443) {
                return Ok(());
            }
        }
        if self.0.endpoints.allow_loopback_http
            && url.scheme() == "http"
            && url.host_str().is_some_and(is_loopback_host)
        {
            let repo = Url::parse(&self.0.endpoints.repository_url)
                .map_err(|_| UpdateError("invalid_download_url"))?;
            let api = Url::parse(&self.0.endpoints.release_api_url)
                .map_err(|_| UpdateError("invalid_download_url"))?;
            let same_origin = [repo, api].iter().any(|endpoint| {
                endpoint.scheme() == url.scheme()
                    && endpoint.host_str() == url.host_str()
                    && endpoint.port_or_known_default() == url.port_or_known_default()
            });
            if same_origin {
                return Ok(());
            }
        }
        Err(UpdateError("invalid_download_url"))
    }
}
