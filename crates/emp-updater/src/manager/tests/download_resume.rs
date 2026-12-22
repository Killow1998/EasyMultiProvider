#![cfg(target_os = "linux")]

use super::{UpdateManager, retry};
use crate::manager::UpdateHooks;
use crate::release::{Asset, ModuleRelease, UpdateEndpoints, current_asset_name};
use crate::{DownloadProgress, UpdateError};
use emp_test_support::{Deadline, DeadlineIo, OwnedChild, accept_blocking, test_timeout};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const ROOT: &str = "EMP_TEST_DOWNLOAD_RESUME_ROOT";
const BASE: &str = "EMP_TEST_DOWNLOAD_RESUME_BASE";
const ID: &str = "EMP_TEST_DOWNLOAD_RESUME_ID";
const RESUMED: &str = "EMP_TEST_DOWNLOAD_RESUME_BYTES";
const MIB: usize = 1024 * 1024;
const SENT_BEFORE_KILL: usize = 3 * MIB;

fn asset(id: &str, base: &str, payload: &[u8]) -> Asset {
    Asset {
        version: "9.0.0".into(),
        name: if id == "core" {
            current_asset_name().unwrap()
        } else {
            "module-fixture".into()
        },
        url: format!("{base}/package"),
        size: payload.len() as u64,
        digest: format!("{:x}", Sha256::digest(payload)),
    }
}

fn payload(id: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for block in 0..192 {
        bytes.extend(std::iter::repeat_n(block, 32 * 1024));
    }
    if id != "core" {
        return bytes;
    }
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::none()));
    for (path, content) in [
        ("EMP/EMP", b"#!/bin/sh\nprintf 'EMP 9.0.0\\n'\n".as_slice()),
        ("EMP/payload", bytes.as_slice()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive.append_data(&mut header, path, content).unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap()
}

fn fixture_manager(root: &Path, base: &str, asset: &Asset) -> UpdateManager {
    let staging = root.to_owned();
    let name = asset.name.clone();
    let hooks = UpdateHooks::new(
        move || {
            let verified = fs::read_dir(&staging)
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .find(|job| job.join("plan.json").is_file())
                .unwrap();
            fs::hard_link(verified.join(&name), staging.join("verified")).unwrap();
            Err(UpdateError("fixture_stop_before_install"))
        },
        || {},
        || panic!("fixture never hands off to a replacement process"),
    )
    .with_dpkg_query(root.join("missing-dpkg-query"));
    UpdateManager::with_startup_hooks(
        root.join("EMP"),
        vec![
            "--config".into(),
            root.join("config.json").to_string_lossy().into_owned(),
        ],
        env!("CARGO_PKG_VERSION"),
        UpdateEndpoints::for_source(base, format!("{base}/latest")),
        false,
        hooks,
    )
    .unwrap()
}

#[expect(
    clippy::disallowed_methods,
    reason = "独立进程测试以固定间隔等待回环连接或管理器快照"
)]
fn wait_for<T>(mut observe: impl FnMut() -> Option<T>) -> T {
    let deadline = Deadline::after(test_timeout(retry::REQUEST_MARGIN));
    loop {
        if let Some(result) = observe() {
            return deadline
                .accept(result, "updater fixture observation")
                .unwrap();
        }
        assert!(
            !deadline.is_expired(),
            "updater fixture observation missing"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn received_request(listener: &TcpListener, range: Option<&str>) -> DeadlineIo<TcpStream> {
    let connection = wait_for(|| match accept_blocking(listener) {
        Ok((connection, _)) => Some(connection),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
        Err(error) => panic!("accept fixture request: {error}"),
    });
    let deadline = Deadline::after(test_timeout(retry::REQUEST_MARGIN));
    let mut reader = BufReader::new(deadline.io(connection));
    let mut request = String::new();
    loop {
        let previous = request.len();
        assert!(reader.read_line(&mut request).unwrap() > 0);
        if &request[previous..] == "\r\n" {
            break;
        }
    }
    let request = request.to_ascii_lowercase();
    assert!(request.starts_with("get /package "));
    assert_eq!(
        request
            .lines()
            .find_map(|line| line.strip_prefix("range: ")),
        range
    );
    reader.into_inner()
}

fn observe_child(child: &OwnedChild, expected: &str) {
    let deadline = Deadline::after(test_timeout(retry::REQUEST_MARGIN));
    loop {
        let line = child.stdout_line(deadline).unwrap().expect("live fixture");
        if line == expected {
            break;
        }
    }
}

fn manager_resumes_after_sigkill(id: &'static str) {
    let root = emp_test_support::fixture_dir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let bytes = payload(id);
    let asset = asset(id, &base, &bytes);
    fs::write(root.path().join("fixture-payload"), &bytes).unwrap();
    fs::write(root.path().join("EMP"), b"original executable").unwrap();
    let command = |resumed: usize| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "manager::tests::download_resume::isolated_download_process",
                "--nocapture",
            ])
            .env(ROOT, root.path())
            .env(BASE, &base)
            .env(ID, id)
            .env(RESUMED, resumed.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    let mut first = OwnedChild::spawn(command(0)).unwrap();
    let mut response = received_request(&listener, None);
    write!(
        response,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    )
    .unwrap();
    response.write_all(&bytes[..SENT_BEFORE_KILL]).unwrap();
    observe_child(
        &first,
        &format!("{id}: {SENT_BEFORE_KILL} / {} (resumed 0)", bytes.len()),
    );
    assert_eq!(first.terminate().unwrap().signal(), Some(libc::SIGKILL));
    drop(response);

    let manager = fixture_manager(root.path(), &base, &asset);
    let cache = root
        .path()
        .join("state/update-partials")
        .join(format!("{}.part", asset.name));
    let checkpoint = cache.with_extension("part.checkpoint");
    assert_eq!(manager.partial_package_path(&asset).as_ref(), Some(&cache));
    let record = fs::read(&checkpoint).unwrap();
    let retained = u64::from_le_bytes(record[..8].try_into().unwrap()) as usize;
    assert!((2 * MIB..=SENT_BEFORE_KILL).contains(&retained));
    OpenOptions::new()
        .append(true)
        .open(&cache)
        .unwrap()
        .write_all(b"unsynced tail")
        .unwrap();

    let mut resumed = OwnedChild::spawn(command(retained)).unwrap();
    let mut response = received_request(&listener, Some(&format!("bytes={retained}-")));
    write!(
        response,
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        retained,
        bytes.len() - 1,
        bytes.len(),
        bytes.len() - retained,
    )
    .unwrap();
    observe_child(
        &resumed,
        &format!("{id}: {retained} / {} (resumed {retained})", bytes.len()),
    );
    let middle = retained + MIB;
    response.write_all(&bytes[retained..middle]).unwrap();
    observe_child(
        &resumed,
        &format!("{id}: {middle} / {} (resumed {retained})", bytes.len()),
    );
    response.write_all(&bytes[middle..]).unwrap();
    drop(response);
    let output = resumed
        .wait_until(Deadline::after(test_timeout(retry::REQUEST_MARGIN)))
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(fs::read(root.path().join("verified")).unwrap(), bytes);
    assert_eq!(
        fs::read(root.path().join("EMP")).unwrap(),
        b"original executable"
    );
    assert!(!cache.exists());
    assert!(!checkpoint.exists());
    eprintln!(
        "{id}: SIGKILL after {SENT_BEFORE_KILL}; Range bytes={retained}-; downloaded suffix {}; verified total {} sha256={} cache=state/update-partials/{}.part",
        bytes.len() - retained,
        bytes.len(),
        asset.digest,
        asset.name
    );
}

#[test]
fn core_manager_resumes_after_sigkill() {
    manager_resumes_after_sigkill("core");
}

#[test]
fn module_manager_resumes_after_sigkill() {
    manager_resumes_after_sigkill("module");
}

#[test]
fn isolated_download_process() {
    let Ok(id) = std::env::var(ID) else {
        return;
    };
    let root = std::env::var_os(ROOT).unwrap();
    let root = Path::new(&root);
    let base = std::env::var(BASE).unwrap();
    let resumed: u64 = std::env::var(RESUMED).unwrap().parse().unwrap();
    let bytes = fs::read(root.join("fixture-payload")).unwrap();
    let asset = asset(&id, &base, &bytes);
    let manager = fixture_manager(root, &base, &asset);
    assert!(manager.snapshot().downloads.is_empty());
    let module_thread = if id == "core" {
        *manager.0.asset.lock().unwrap() = Some(asset.clone());
        manager.start("install").unwrap();
        None
    } else {
        let manager = manager.clone();
        let asset = asset.clone();
        let root = root.to_owned();
        Some(thread::spawn(move || {
            let release = ModuleRelease {
                version: asset.version.clone(),
                asset,
                notes: String::new(),
            };
            let modules = root.join("state/modules");
            fs::create_dir_all(&modules).unwrap();
            let job = tempfile::tempdir_in(&modules).unwrap();
            let output = job.path().join("module");
            manager
                .download_module("module", &release, &output)
                .unwrap();
            fs::hard_link(output, root.join("verified")).unwrap();
        }))
    };
    let first_transfer = [SENT_BEFORE_KILL as u64];
    let resumed_transfer = [resumed, resumed + MIB as u64];
    let expected_received = if resumed == 0 {
        first_transfer.as_slice()
    } else {
        resumed_transfer.as_slice()
    };
    for &received_bytes in expected_received {
        let expected = DownloadProgress {
            received_bytes,
            total_bytes: bytes.len() as u64,
            resumed_bytes: resumed,
        };
        wait_for(|| {
            let snapshot = manager.snapshot();
            let current = snapshot.downloads.get(id.as_str())?;
            if current.received_bytes != expected.received_bytes {
                return None;
            }
            assert_eq!(current.total_bytes, expected.total_bytes);
            assert_eq!(current.resumed_bytes, expected.resumed_bytes);
            if id == "core" {
                assert_eq!(
                    snapshot.progress,
                    (expected.received_bytes * 100 / expected.total_bytes) as u8,
                );
            }
            Some(())
        });
        println!(
            "\n{id}: {} / {} (resumed {})",
            expected.received_bytes, expected.total_bytes, expected.resumed_bytes,
        );
    }
    if let Some(worker) = module_thread {
        worker.join().unwrap();
    } else {
        let error = wait_for(|| {
            let snapshot = manager.snapshot();
            (snapshot.state == "error").then_some(snapshot.error)
        });
        assert_eq!(error, "fixture_stop_before_install");
    }
    assert!(manager.snapshot().downloads.is_empty());
}
