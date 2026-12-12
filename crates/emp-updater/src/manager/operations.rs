use super::*;
use crate::release::{
    Compatibility, CoreRelease, MODULE_COMPAT, ModuleCompatibility, ModuleDownload, ModuleOffer,
    ModuleQuery, ModuleRelease, Release, api3_asset, api3_channel, compatible_asset, module_assets,
    module_version, select_asset,
};
use crate::worker::{MAX_PLAN_BYTES, Plan, ProcessIdentity};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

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

    pub(super) fn headers(&self) -> &reqwest::header::HeaderMap {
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
    ModuleTag,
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
            api3: Some(id),
            api3_version: minimum_version,
            ..ModuleQuery::default()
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
    ) -> Result<(bool, ModuleRelease)> {
        let (updates_only, revision) = match action {
            ModuleDownload::Install(_) => (false, None),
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
        if let Some(offer) = offer {
            return Ok((offer.api3, offer.release));
        }
        let ModuleDownload::Install(core_version) = action else {
            return Err(UpdateError("package_missing"));
        };
        let (_, asset_name) = query
            .api2
            .as_ref()
            .filter(|_| !query.repair_api3)
            .ok_or(UpdateError("incompatible_module"))?;
        let release = self.release_tag(core_version, ReleaseRead::ModuleTag)?;
        let asset = select_asset(&release, asset_name, &self.0.endpoints)?;
        Ok((
            false,
            ModuleRelease {
                asset,
                version: String::new(),
                notes: String::new(),
            },
        ))
    }

    pub fn official_module_releases<T: DeserializeOwned>(
        &self,
        queries: &[ModuleQuery],
        revision: Option<&str>,
        updates_only: bool,
        compatible: impl Fn(&ModuleCompatibility<T>) -> bool,
    ) -> Result<Vec<Option<ModuleOffer>>> {
        use std::env::consts::{ARCH, OS};
        let (primary, fallback): (Vec<_>, Vec<_>) = queries
            .iter()
            .enumerate()
            .flat_map(|(index, query)| {
                let api3 = query
                    .api3
                    .filter(|_| {
                        !updates_only
                            || query.api3_version.is_some()
                            || query.api2_version.is_some()
                    })
                    .map(|id| {
                        (
                            index,
                            true,
                            api3_channel(id),
                            api3_asset(id, OS, ARCH),
                            query.api3_version.as_deref(),
                        )
                    });
                let api2 = query
                    .api2
                    .iter()
                    .filter(|_| {
                        if updates_only {
                            query.api2_version.is_some()
                        } else {
                            !query.repair_api3
                        }
                    })
                    .map(move |(channel, asset)| {
                        (
                            index,
                            false,
                            channel.clone(),
                            asset.clone(),
                            query.api2_version.as_deref(),
                        )
                    });
                api3.into_iter().chain(api2)
            })
            .filter(|(_, _, channel, _, _)| {
                revision.is_none_or(|revision| revision.starts_with(channel))
            })
            .partition(|(index, api3, _, _, _)| *api3 || !queries[*index].repair_api3);
        let mut offers: Vec<_> = queries.iter().map(|_| None).collect();
        for mut targets in [primary, fallback] {
            targets.retain(|(index, _, _, _, _)| offers[*index].is_none());
            if targets.is_empty() {
                continue;
            }
            let channels: Vec<_> = targets
                .iter()
                .map(|(_, _, channel, name, _)| (channel.as_str(), name.as_str()))
                .collect();
            let fetch = || {
                self.module_releases(
                    &channels,
                    revision,
                    |index, version| {
                        let (query, api3, _, _, installed) = targets[index];
                        let rank = module_version(version).cmp(&installed.and_then(module_version));
                        if api3 && (!updates_only || queries[query].repair_api3) {
                            !rank.is_lt()
                        } else {
                            !updates_only || rank.is_gt()
                        }
                    },
                    |index, asset| {
                        queries[targets[index].0].api3 == Some(asset.id.as_str())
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
            for ((index, api3, _, _, installed), release) in targets.into_iter().zip(releases) {
                if let Some(release) = release {
                    let current = installed.or(queries[index].api2_version.as_deref());
                    offers[index].get_or_insert(ModuleOffer {
                        api3,
                        current_version: current.unwrap_or_default().to_owned(),
                        release,
                    });
                }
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
                None,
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
            let transport_error = match read {
                ReleaseRead::ModuleTag => "check_release",
                _ => "check_failed",
            };
            let response = self.get(url, accept, Duration::from_secs(25), transport_error, None)?;
            let status = response.status();
            if !status.is_success() {
                if diagnose {
                    self.http_error(status.as_u16());
                }
                return match read {
                    ReleaseRead::ModuleTag => Err(UpdateError("package_missing")),
                    _ if status == reqwest::StatusCode::NOT_FOUND => Ok(None),
                    _ => Err(UpdateError("check_failed")),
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
                    ReleaseRead::ModuleTag => error.into(),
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
        api2_asset: Option<&str>,
        api3: impl Fn(&ModuleCompatibility<T>) -> bool,
        mut probe: impl FnMut(bool, ModuleRelease) -> std::result::Result<A, String>,
    ) -> std::result::Result<A, String> {
        use std::env::consts::{ARCH, OS};
        let mut records = manifest
            .assets
            .iter()
            .filter(|asset| asset.id == id && asset.os == OS && asset.arch == ARCH);
        let resolve = |name: &str, version| {
            select_asset(&target.release, name, &self.0.endpoints).map(|asset| ModuleRelease {
                asset,
                version,
                notes: String::new(),
            })
        };
        let failure = if let Some(record) = records.next() {
            let candidate = (|| {
                if records.next().is_some() || !api3(record) {
                    return Err("incompatible_module".into());
                }
                let release = resolve(&api3_asset(id, OS, ARCH), record.module_version.clone())
                    .map_err(|error| error.0)?;
                if !record.matches(&release) {
                    return Err("invalid_release".into());
                }
                probe(true, release)
            })();
            match candidate {
                Ok(artifact) => return Ok(artifact),
                Err(error) => error,
            }
        } else {
            "package_missing".into()
        };
        if let Some(name) = api2_asset {
            match resolve(name, String::new()) {
                Ok(release) => {
                    self.stage("prepare_modules");
                    return probe(false, release);
                }
                Err(error) if error.0 != "package_missing" => return Err(error.0.into()),
                Err(_) => {}
            }
        }
        Err(failure)
    }

    pub fn download_module(&self, release: &ModuleRelease, path: &Path) -> Result<()> {
        download_package(self, &release.asset, path, |_| {})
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
        download_package(self, asset, &package, |progress| {
            self.set("downloading", "", Some(asset.version.clone()), progress);
        })?;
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

    pub(crate) fn open_package(&self, raw_url: &str) -> Result<Response<'_>> {
        self.get(
            raw_url,
            "application/octet-stream",
            Duration::from_secs(600),
            "update_failed",
            None,
        )
    }

    pub(super) fn get(
        &self,
        raw_url: &str,
        accept: &str,
        timeout: Duration,
        transport_error: &'static str,
        etag: Option<&str>,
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
            let etag = (url.as_str() == raw_url)
                .then_some(etag)
                .flatten()
                .filter(|value| value.len() <= 1024)
                .and_then(|value| reqwest::header::HeaderValue::from_str(value).ok());
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(
                reqwest::header::ACCEPT,
                accept.parse().expect("static Accept header"),
            );
            if let Some(etag) = etag {
                headers.insert(reqwest::header::IF_NONE_MATCH, etag);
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
