use super::manager::UpdateManager;
use super::release::{Asset, MAX_PACKAGE_BYTES};
use super::{DownloadProgress, Result, UpdateError};
use emp_files::IntegrationFileLock;
use emp_files::filesystem::{open_regular, open_regular_for_update};
use reqwest::{StatusCode, header::CONTENT_RANGE};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const PART_HEADER_BYTES: u64 = 64 + 32;
const CHECKPOINT_INTERVAL_BYTES: u64 = 1024 * 1024;

struct PackageCache {
    path: PathBuf,
    checkpoint: PathBuf,
    saved_size: u64,
    _lock: IntegrationFileLock,
}

struct PartialPackage {
    file: File,
    size: u64,
    digest: Sha256,
    cache: Option<PackageCache>,
}

impl PartialPackage {
    fn new(file: File, cache: Option<PackageCache>) -> Self {
        Self {
            file,
            size: 0,
            digest: Sha256::new(),
            cache,
        }
    }

    fn open_cached(path: PathBuf, asset: &Asset) -> io::Result<Self> {
        let lock = IntegrationFileLock::acquire(
            &path.with_extension("part.lock"),
            Duration::ZERO,
            Duration::ZERO,
        )
        .map_err(io::Error::other)?;
        let checkpoint = path.with_extension("part.checkpoint");
        let file = match open_regular_for_update(&path)? {
            Some(file) => file,
            None => OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)?,
        };
        let mut package = Self::new(
            file,
            Some(PackageCache {
                path,
                checkpoint,
                saved_size: 0,
                _lock: lock,
            }),
        );
        if package.restore(asset).is_err() {
            package.reset(asset)?;
        }
        Ok(package)
    }

    fn restore(&mut self, asset: &Asset) -> io::Result<()> {
        let cache = self.cache.as_mut().expect("persistent partial package");
        let mut asset_digest = [0; 64];
        let mut prefix_digest = [0; 32];
        self.file.read_exact(&mut asset_digest)?;
        self.file.read_exact(&mut prefix_digest)?;
        let available = self.file.metadata()?.len() - PART_HEADER_BYTES;
        let size = if let Some((mut checkpoint, _)) = open_regular(&cache.checkpoint)? {
            let mut size = [0; 8];
            checkpoint.read_exact(&mut size)?;
            checkpoint.read_exact(&mut prefix_digest)?;
            cache.saved_size = u64::from_le_bytes(size);
            cache.saved_size
        } else {
            available
        };
        if asset_digest != asset.digest.as_bytes() || size > available || size > asset.size {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut digest = Sha256::new();
        if io::copy(&mut Read::by_ref(&mut self.file).take(size), &mut digest)? != size
            || digest.clone().finalize()[..] != prefix_digest
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.file.set_len(PART_HEADER_BYTES + size)?;
        self.size = size;
        self.digest = digest;
        self.checkpoint()?;
        Ok(())
    }

    fn reset(&mut self, asset: &Asset) -> io::Result<()> {
        self.file.set_len(0)?;
        self.file.rewind()?;
        self.size = 0;
        self.digest.reset();
        if let Some(cache) = &mut self.cache {
            match fs::remove_file(&cache.checkpoint) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            cache.saved_size = 0;
            self.file.write_all(asset.digest.as_bytes())?;
            self.file.write_all(&self.digest.clone().finalize())?;
        }
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.digest.update(bytes);
        self.size += bytes.len() as u64;
        Ok(())
    }

    fn checkpoint(&mut self) -> io::Result<()> {
        let Some(cache) = &mut self.cache else {
            return Ok(());
        };
        if self.size == cache.saved_size {
            return Ok(());
        }
        self.file.sync_all()?;
        let mut record = [0; 8 + 32];
        record[..8].copy_from_slice(&self.size.to_le_bytes());
        record[8..].copy_from_slice(&self.digest.clone().finalize());
        emp_files::atomic_write_private_state(&cache.checkpoint, &record)
            .map_err(io::Error::other)?;
        cache.saved_size = self.size;
        Ok(())
    }

    fn checkpoint_if_due(&mut self) -> io::Result<()> {
        if self.cache.as_ref().is_some_and(|cache| {
            cache.saved_size == 0 || self.size - cache.saved_size >= CHECKPOINT_INTERVAL_BYTES
        }) {
            self.checkpoint()?;
        }
        Ok(())
    }

    fn discard(self) {
        if let Some(cache) = self.cache {
            drop(self.file);
            let _ = fs::remove_file(cache.path);
            let _ = fs::remove_file(cache.checkpoint);
        }
    }
}

pub(super) fn download_package(
    manager: &UpdateManager,
    asset: &Asset,
    destination: &Path,
    mut progress: impl FnMut(DownloadProgress),
) -> Result<()> {
    if asset.size == 0 || asset.size > MAX_PACKAGE_BYTES {
        return Err(UpdateError("invalid_package_size"));
    }
    let mut output =
        File::create_new(destination).map_err(|error| manager.io_error("write_package", error))?;
    let mut package = match manager
        .partial_package_path(asset)
        .and_then(|path| PartialPackage::open_cached(path, asset).ok())
    {
        Some(package) => package,
        None => PartialPackage::new(
            output
                .try_clone()
                .map_err(|error| manager.io_error("write_package", error))?,
            None,
        ),
    };
    if package.size < asset.size
        && let Err(error) =
            manager.retry_network(|| download_attempt(manager, asset, &mut package, &mut progress))
    {
        if package.size == 0
            || (error.0 != "module_migration_stopped" && manager.network_failure(error.0).is_none())
        {
            package.discard();
        }
        return Err(error);
    }

    manager.stage("verify_checksum");
    if format!("{:x}", package.digest.clone().finalize()) != asset.digest {
        package.discard();
        return Err(UpdateError("checksum_mismatch"));
    }
    if package.cache.is_some() {
        package
            .checkpoint()
            .map_err(|error| manager.io_error("sync_package", error))?;
        package
            .file
            .seek(SeekFrom::Start(PART_HEADER_BYTES))
            .and_then(|_| io::copy(&mut package.file, &mut output))
            .map_err(|error| manager.io_error("write_package", error))?;
    }
    output
        .sync_all()
        .map_err(|error| manager.io_error("sync_package", error))?;
    package.discard();
    Ok(())
}

fn download_attempt(
    manager: &UpdateManager,
    asset: &Asset,
    package: &mut PartialPackage,
    progress: &mut impl FnMut(DownloadProgress),
) -> Result<()> {
    manager.stage("download_package");
    let started = Instant::now();
    let mut response = manager.open_package(&asset.url, package.size)?;
    let status = response.status();
    let mut report = |received_bytes, resumed_bytes| {
        progress(DownloadProgress {
            received_bytes,
            total_bytes: asset.size,
            resumed_bytes,
        });
    };
    match status {
        StatusCode::OK if package.size > 0 => {
            package
                .reset(asset)
                .map_err(|error| manager.io_error("write_package", error))?;
            report(0, 0);
        }
        StatusCode::OK => {}
        StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE if package.size > 0 => {
            let expected = format!("bytes {}-{}/{}", package.size, asset.size - 1, asset.size);
            let range = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok());
            if status == StatusCode::RANGE_NOT_SATISFIABLE || range != Some(expected.as_str()) {
                package
                    .reset(asset)
                    .map_err(|error| manager.io_error("write_package", error))?;
                report(0, 0);
                manager.incomplete_download();
                return Err(UpdateError("update_failed"));
            }
            report(package.size, package.size);
        }
        _ => {
            manager.http_error(status.as_u16());
            return Err(UpdateError("update_failed"));
        }
    }
    let offset = package.size;
    let mut buffer = [0_u8; 256 * 1024];
    loop {
        let read = match response.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => {
                record_interrupted(manager, asset, package, offset, started)?;
                manager.io_error("download_package", error);
                return Err(UpdateError("update_failed"));
            }
        };
        if package.size + read as u64 > asset.size {
            return Err(UpdateError("invalid_package_size"));
        }
        package
            .append(&buffer[..read])
            .map_err(|error| manager.io_error("write_package", error))?;
        if package.size < asset.size {
            package
                .checkpoint_if_due()
                .map_err(|error| manager.io_error("sync_package", error))?;
        }
        report(package.size, offset);
    }
    if package.size < asset.size {
        record_interrupted(manager, asset, package, offset, started)?;
        manager.incomplete_download();
        return Err(UpdateError("update_failed"));
    }
    manager.trace_download(
        offset,
        package.size,
        asset.size,
        started.elapsed(),
        "received",
    );
    Ok(())
}

fn record_interrupted(
    manager: &UpdateManager,
    asset: &Asset,
    package: &mut PartialPackage,
    offset: u64,
    started: Instant,
) -> Result<()> {
    manager.trace_download(
        offset,
        package.size,
        asset.size,
        started.elapsed(),
        "interrupted",
    );
    if package.size < asset.size {
        package
            .checkpoint()
            .map_err(|error| manager.io_error("sync_package", error))?;
    }
    Ok(())
}
