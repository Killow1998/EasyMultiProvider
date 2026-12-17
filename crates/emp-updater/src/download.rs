use super::manager::UpdateManager;
use super::release::{Asset, MAX_PACKAGE_BYTES};
use super::{Result, UpdateError};
use reqwest::{StatusCode, header::CONTENT_RANGE};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use std::time::Instant;

struct PartialPackage {
    file: File,
    size: u64,
    digest: Sha256,
}

impl Write for PartialPackage {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.digest.update(&bytes[..written]);
        self.size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl PartialPackage {
    fn reset(&mut self, manager: &UpdateManager) -> Result<()> {
        self.file
            .set_len(0)
            .and_then(|()| self.file.rewind())
            .map_err(|error| manager.io_error("write_package", error))?;
        self.size = 0;
        self.digest.reset();
        Ok(())
    }

    fn save(&mut self, path: &Path, asset: &Asset) -> io::Result<()> {
        emp_files::create_private_directory(path.parent().expect("partial package directory"))
            .map_err(io::Error::other)?;
        let mut saved = File::create_new(path)?;
        saved.write_all(asset.digest.as_bytes())?;
        saved.write_all(&self.digest.clone().finalize())?;
        self.file.rewind()?;
        io::copy(&mut self.file, &mut saved)?;
        saved.sync_all()
    }

    fn restore(&mut self, path: &Path, asset: &Asset) -> io::Result<()> {
        let Some((mut saved, metadata)) = emp_files::filesystem::open_regular(path)? else {
            return Ok(());
        };
        let mut asset_digest = [0; 64];
        let mut prefix_digest = [0; 32];
        saved.read_exact(&mut asset_digest)?;
        saved.read_exact(&mut prefix_digest)?;
        if asset_digest != asset.digest.as_bytes()
            || metadata.len() >= saved.stream_position()? + asset.size
        {
            return Ok(());
        }
        io::copy(&mut saved.take(asset.size), self)?;
        if self.digest.clone().finalize()[..] != prefix_digest {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

pub(super) fn download_package<F>(
    manager: &UpdateManager,
    asset: &Asset,
    destination: &Path,
    mut progress: F,
) -> Result<()>
where
    F: FnMut(u8),
{
    if asset.size == 0 || asset.size > MAX_PACKAGE_BYTES {
        return Err(UpdateError("invalid_package_size"));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|error| manager.io_error("write_package", error))?;
    let mut package = PartialPackage {
        file,
        size: 0,
        digest: Sha256::new(),
    };
    let partial = manager.partial_package_path(asset);
    if let Some(path) = &partial {
        if package.restore(path, asset).is_err() {
            package.reset(manager)?;
        }
        if package.size > 0 {
            progress((package.size * 100 / asset.size) as u8);
        }
    }
    let result =
        manager.retry_network(|| download_attempt(manager, asset, &mut package, &mut progress));
    if let Some(path) = &partial {
        let _ = fs::remove_file(path);
        if let Err(error) = &result
            && manager.network_failure(error.0).is_some()
            && (1..asset.size).contains(&package.size)
            && package.save(path, asset).is_err()
        {
            let _ = fs::remove_file(path);
        }
    }
    result?;
    manager.stage("verify_checksum");
    if format!("{:x}", package.digest.finalize()) != asset.digest {
        return Err(UpdateError("checksum_mismatch"));
    }
    Ok(())
}

fn download_attempt(
    manager: &UpdateManager,
    asset: &Asset,
    package: &mut PartialPackage,
    progress: &mut impl FnMut(u8),
) -> Result<()> {
    manager.stage("download_package");
    let started = Instant::now();
    let mut response = manager.open_package(&asset.url, package.size)?;
    let status = response.status();
    match status {
        StatusCode::OK if package.size > 0 => {
            package.reset(manager)?;
            progress(0);
        }
        StatusCode::OK => {}
        StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE if package.size > 0 => {
            let expected = format!("bytes {}-{}/{}", package.size, asset.size - 1, asset.size);
            let range = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok());
            if status == StatusCode::RANGE_NOT_SATISFIABLE || range != Some(expected.as_str()) {
                package.reset(manager)?;
                progress(0);
                manager.incomplete_download();
                return Err(UpdateError("update_failed"));
            }
        }
        _ => {
            manager.http_error(status.as_u16());
            return Err(UpdateError("update_failed"));
        }
    }
    let offset = package.size;
    let mut buffer = [0_u8; 256 * 1024];
    loop {
        let read = response.read(&mut buffer).map_err(|error| {
            manager.trace_download(
                offset,
                package.size,
                asset.size,
                started.elapsed(),
                "interrupted",
            );
            manager.io_error("download_package", error);
            UpdateError("update_failed")
        })?;
        if read == 0 {
            break;
        }
        if package.size + read as u64 > asset.size {
            return Err(UpdateError("invalid_package_size"));
        }
        package
            .write_all(&buffer[..read])
            .map_err(|error| manager.io_error("write_package", error))?;
        progress((package.size * 100 / asset.size).min(99) as u8);
    }
    manager.trace_download(
        offset,
        package.size,
        asset.size,
        started.elapsed(),
        "received",
    );
    if package.size < asset.size {
        manager.incomplete_download();
        return Err(UpdateError("update_failed"));
    }
    package
        .file
        .sync_all()
        .map_err(|error| manager.io_error("sync_package", error))?;
    Ok(())
}
